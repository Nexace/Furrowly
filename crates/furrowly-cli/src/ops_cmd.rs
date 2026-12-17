//! `furrowly doctor`, `furrowly backup create|verify` and `furrowly restore`.
//!
//! None of these opens the engine: the doctor and `backup` read the index read-only, and
//! `restore` swaps the file while no core runs.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

use anyhow::Result;
use clap::Subcommand;
use furrowly_core::backup::{self, BackupError, RestoreOptions};
use furrowly_core::config::Config;
use furrowly_core::doctor::{self, Options};
use furrowly_core::fetch::{FetchLimits, Fetcher};
use furrowly_core::observability;

use crate::{ExitWith, UsageError};

#[derive(Subcommand)]
pub enum BackupAction {
    /// Write a consistent snapshot of the index and `<FILE>.manifest.json`. Never overwrites.
    Create {
        /// Backup file to create.
        file: PathBuf,
    },
    /// Check a backup against its manifest: checksum, schema version, quick_check.
    Verify {
        /// Backup file to check.
        file: PathBuf,
    },
}

/// Exit codes: 0 all OK, 1 degraded, 2 failed, 3 could not run.
pub async fn doctor(
    config: &Config,
    deep: bool,
    json: bool,
    network: bool,
    export: Option<&Path>,
) -> Result<()> {
    let answers = crate::serve::answers(&config.data_dir).await;
    let diag = if answers {
        crate::serve::diagnostics(&config.data_dir).await
    } else {
        None
    };
    let counters = diag
        .as_ref()
        .and_then(|v| v.get("counters"))
        .and_then(|v| serde_json::from_value(v.clone()).ok());
    let breaker_states = diag.as_ref().and_then(breakers_from_diagnostics);
    let network_probe = if network {
        // `probe_providers` takes the guarded client that follows no redirects from the
        // fetcher itself: the provider keys travel on it.
        let fetcher = Fetcher::new(FetchLimits::default()).map_err(|e| {
            eprintln!("furrowly: doctor could not run: {e}");
            anyhow::Error::from(ExitWith(3))
        })?;
        Some(doctor::probe_providers(&config.providers, &fetcher).await)
    } else {
        None
    };
    let opts = Options {
        deep,
        core_running: answers,
        storage_budget_bytes: config.storage_budget_bytes,
        providers: config.provider_summaries(),
        network_probe,
        breaker_states,
        counters,
        semantic_model: config
            .semantic
            .enabled
            .then(|| config.semantic.model.clone()),
        rerank_model: config.rerank.enabled.then(|| config.rerank.model.clone()),
        browser_executable: config.browser.executable.clone(),
        probe_browser: true,
    };
    // Blocking calls run inline: the command has nothing else to schedule.
    let report = doctor::run(&config.db_path(), opts);
    // Refuse an export before printing a report that might imply it was written.
    if let Some(path) = export {
        write_export(config, &report, path)?;
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", report.render());
    }
    if let Some(path) = export {
        let message = format!(
            "diagnostics written to {} (redacted: secrets, URL queries and bodies are removed, and your home directory shows as ~; open it and read it before sharing)",
            path.display()
        );
        if json {
            eprintln!("{message}");
        } else {
            println!("{message}");
        }
    }
    match report.exit_code() {
        0 => Ok(()),
        code => Err(ExitWith(code).into()),
    }
}

/// The provider breakers of a core's diagnostics. A core answered, so an absent or `null`
/// field means no live provider (an empty list), not "no core". Only this field is read:
/// another field a newer core changes must not hide it.
fn breakers_from_diagnostics(
    diag: &serde_json::Value,
) -> Option<Vec<furrowly_core::provider::BreakerState>> {
    let breakers = match diag.get("provider_breakers") {
        Some(v) if !v.is_null() => v.clone(),
        _ => serde_json::json!([]),
    };
    serde_json::from_value::<furrowly_api::proto::IndexStatusDto>(serde_json::json!({
        "documents": 0, "passages": 0, "db_bytes": 0, "budget_bytes": 0,
        "provider_breakers": breakers,
    }))
    .ok()
    .map(|dto| dto.provider_breakers)
}

/// The path with the user's home directory written as `~`, so an export does not carry the
/// OS user name.
fn home_relative(path: &Path) -> String {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"));
    match home
        .as_ref()
        .map(Path::new)
        .and_then(|h| path.strip_prefix(h).ok())
    {
        Some(rest) => Path::new("~").join(rest).display().to_string(),
        None => path.display().to_string(),
    }
}

fn write_export(config: &Config, report: &doctor::Report, path: &Path) -> Result<()> {
    write_export_inner(config, report, path).map_err(|e| {
        if e.downcast_ref::<ExitWith>().is_some() {
            e
        } else {
            eprintln!("furrowly: doctor export failed: {e}");
            ExitWith(3).into()
        }
    })
}

fn write_export_inner(config: &Config, report: &doctor::Report, path: &Path) -> Result<()> {
    let mut logs = VecDeque::new();
    match std::fs::File::open(observability::log_path(&config.data_dir)) {
        Ok(file) => {
            for line in BufReader::new(file).lines() {
                let line = line?;
                if logs.len() == 200 {
                    logs.pop_front();
                }
                logs.push_back(
                    serde_json::from_str::<serde_json::Value>(&line)
                        .unwrap_or(serde_json::Value::String(line)),
                );
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    let mut doc = serde_json::json!({
        "doctor": report,
        "config": {
            "data_dir": home_relative(&config.data_dir),
            "storage_budget_bytes": config.storage_budget_bytes,
            "providers": config.provider_summaries(),
            "semantic_enabled": config.semantic.enabled,
            "rerank_enabled": config.rerank.enabled,
        },
        "logs": logs,
    });
    observability::redact_value(&mut doc);
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::AlreadyExists {
            // Exit 3 ("could not run"), not 2: 2 means "the index is damaged" to a script.
            eprintln!(
                "furrowly: diagnostics file already exists: {}",
                path.display()
            );
            anyhow::Error::from(ExitWith(3))
        } else {
            e.into()
        }
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    // Written in one go; a failed write must not leave a half file behind.
    let text = format!("{}\n", serde_json::to_string_pretty(&doc)?);
    if let Err(e) = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
    {
        drop(file);
        let _ = std::fs::remove_file(path);
        return Err(e.into());
    }
    Ok(())
}

/// A refusal is a usage error (exit 2); anything else is a failure (exit 1).
fn map(error: BackupError) -> anyhow::Error {
    if error.is_refusal() {
        UsageError(error.to_string()).into()
    } else {
        error.into()
    }
}

pub async fn backup(config: &Config, action: BackupAction) -> Result<()> {
    let db = config.db_path();
    match action {
        BackupAction::Create { file } => {
            let manifest = backup::create(&db, &file).map_err(map)?;
            println!(
                "backup written: {} ({} documents, schema version {}, sha256 {})",
                file.display(),
                manifest.documents,
                manifest.schema_version,
                manifest.sha256
            );
            println!("manifest: {}", backup::manifest_path(&file).display());
            println!("not included: {}", manifest.exclusions.join(", "));
            Ok(())
        }
        BackupAction::Verify { file } => {
            let manifest = backup::verify(&file).map_err(map)?;
            println!(
                "backup OK: {} documents, schema version {}, made by furrowly {} (checksum and quick_check passed)",
                manifest.documents, manifest.schema_version, manifest.furrowly_version
            );
            Ok(())
        }
    }
}

pub async fn restore(config: &Config, file: PathBuf, dry_run: bool) -> Result<()> {
    if crate::serve::answers(&config.data_dir).await {
        return Err(UsageError(
            "a furrowly core is running. Stop it first (it exits by itself when idle; stop a background service and any `furrowly mcp` or `furrowly api` process too), then retry"
                .to_owned(),
        )
        .into());
    }
    let db = config.db_path();
    let options = RestoreOptions {
        dry_run,
        job_retention_secs: i64::from(config.api.job_retention_hours) * 3600,
    };
    let outcome = backup::restore(&file, &db, options).map_err(map)?;
    let m = &outcome.manifest;
    if outcome.dry_run {
        println!(
            "dry run: the backup is valid ({} documents, schema version {}, made by furrowly {})",
            m.documents, m.schema_version, m.furrowly_version
        );
        println!("would replace {}", db.display());
        match &outcome.previous {
            Some(path) => println!("the current index would be kept as {}", path.display()),
            None => println!("there is no current index to keep"),
        }
        println!("nothing was changed");
    } else {
        println!("restored {} documents into {}", m.documents, db.display());
        match &outcome.previous {
            Some(path) => println!(
                "the previous index is kept as {} (with its -wal and -shm files); delete it yourself when you no longer need it",
                path.display()
            ),
            None => println!("there was no previous index"),
        }
        if let Some(keys) = &outcome.keys {
            print_key_carry(keys);
        }
        println!(
            "jobs and monitors resume from the backup at the next start, and webhooks it had not yet sent may be sent again (see docs/backup-and-recovery.md)"
        );
    }
    Ok(())
}

/// What the restore did to team keys (I2), so the user can re-check them.
fn print_key_carry(keys: &backup::KeyCarry) {
    let ids = |ids: &[String]| {
        if ids.is_empty() {
            "none".to_owned()
        } else {
            ids.join(", ")
        }
    };
    match keys {
        backup::KeyCarry::Carried {
            revoked,
            expiry_carried,
            live,
            expiry_sweep_failed,
        } => {
            println!(
                "team keys: revocations carried over from the previous index; revoked (revoked there, or not in it): {}",
                ids(revoked)
            );
            if !expiry_carried.is_empty() {
                println!(
                    "team keys: earlier expiry carried over for: {}",
                    ids(expiry_carried)
                );
            }
            if let Some(error) = expiry_sweep_failed {
                eprintln!(
                    "warning: the revocations above were applied, but stopping the work of keys past their expiry failed ({error}); the job and monitor runners retry it on every pass, and such keys cannot authenticate either way."
                );
            }
            println!(
                "team keys that work now: {} (check with `furrowly team key list`)",
                ids(live)
            );
        }
        backup::KeyCarry::Unchecked { reason, live } => {
            eprintln!(
                "warning: team key revocations were NOT carried over: {reason}. Keys revoked after this backup was made work again."
            );
            println!(
                "team keys that work now: {}; revoke any that should not with `furrowly team key revoke <id>`",
                ids(live)
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::breakers_from_diagnostics;

    #[test]
    fn a_core_with_no_providers_is_an_empty_list_not_no_core() {
        for diag in [
            json!({}),
            json!({"provider_breakers": null}),
            json!({"provider_breakers": []}),
        ] {
            assert_eq!(breakers_from_diagnostics(&diag), Some(Vec::new()), "{diag}");
        }
    }

    #[test]
    fn breakers_are_read_and_a_malformed_field_is_not_a_breaker_list() {
        let diag = json!({"provider_breakers": [{"name": "brave", "state": "closed",
            "cooldown_remaining_secs": 0, "auth_failed": false}]});
        assert_eq!(breakers_from_diagnostics(&diag).unwrap().len(), 1);
        assert_eq!(
            breakers_from_diagnostics(&json!({"provider_breakers": "x"})),
            None
        );
    }

    /// A refusal exits 2 (a usage error); an I/O failure, such as a failed restore that left
    /// the restored file at the live name, exits 1.
    #[test]
    fn only_a_refusal_maps_to_the_usage_exit_code() {
        use furrowly_core::backup::BackupError;
        let refused = super::map(BackupError::Refused("no".into()));
        assert!(refused.downcast_ref::<crate::UsageError>().is_some());
        let failed = super::map(BackupError::Io(std::io::Error::other(
            "the restored index was left at furrowly.db",
        )));
        assert!(failed.downcast_ref::<crate::UsageError>().is_none());
        assert!(failed.to_string().contains("left at"), "{failed}");
    }
}
