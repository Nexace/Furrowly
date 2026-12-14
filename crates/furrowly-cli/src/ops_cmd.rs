//! `furrowly doctor`, `furrowly backup create|verify` and `furrowly restore`.
//!
//! None of these opens the engine: the doctor and `backup` read the index read-only, and
//! `restore` swaps the file while no core runs.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use clap::Subcommand;
use furrowly_core::backup::{self, BackupError, RestoreOptions};
use furrowly_core::config::Config;
use furrowly_core::doctor::{self, Options, ProbeOutcome};
use furrowly_core::observability;
use furrowly_core::provider::Provider;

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
    let breaker_states = diag
        .as_ref()
        .filter(|v| v.get("providers").is_some())
        .and_then(|v| serde_json::from_value::<furrowly_api::proto::IndexStatusDto>(v.clone()).ok())
        .map(|dto| dto.providers);
    let network_probe = if network {
        let client = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()?;
        let mut outcomes = Vec::new();
        for pcfg in &config.providers {
            let provider = Provider::from_config(pcfg, client.clone());
            let (ok, reason) = match tokio::time::timeout(
                Duration::from_secs(15),
                provider.search("furrowly doctor probe", 1),
            )
            .await
            {
                Ok(Ok(_)) => (true, "answered".to_owned()),
                Ok(Err(e)) => (
                    false,
                    observability::redact_text(&e.to_string())
                        .chars()
                        .take(200)
                        .collect(),
                ),
                Err(_) => (false, "timed out after 15s".to_owned()),
            };
            outcomes.push(ProbeOutcome {
                name: pcfg.name().to_string(),
                ok,
                reason,
            });
        }
        Some(outcomes)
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
            "diagnostics written to {} (redacted; review it before sharing)",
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

fn write_export(config: &Config, report: &doctor::Report, path: &Path) -> Result<()> {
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
            "data_dir": config.data_dir.display().to_string(),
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
            anyhow::Error::from(UsageError(format!(
                "diagnostics file already exists: {}",
                path.display()
            )))
        } else {
            e.into()
        }
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    writeln!(file, "{}", serde_json::to_string_pretty(&doc)?)?;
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
    let outcome = backup::restore(&file, &db, RestoreOptions { dry_run }).map_err(map)?;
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
    }
    Ok(())
}
