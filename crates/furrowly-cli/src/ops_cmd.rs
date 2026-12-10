//! `furrowly doctor`, `furrowly backup create|verify` and `furrowly restore`.
//!
//! None of these opens the engine: the doctor and `backup` read the index read-only, and
//! `restore` swaps the file while no core runs.

use std::path::PathBuf;

use anyhow::Result;
use clap::Subcommand;
use furrowly_core::backup::{self, BackupError, RestoreOptions};
use furrowly_core::config::Config;
use furrowly_core::doctor::{self, Options};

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
pub async fn doctor(config: &Config, deep: bool, json: bool) -> Result<()> {
    let opts = Options {
        deep,
        core_running: crate::serve::answers(&config.data_dir).await,
    };
    let db = config.db_path();
    let report = tokio::task::spawn_blocking(move || doctor::run(&db, opts)).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", report.render());
    }
    match report.exit_code() {
        0 => Ok(()),
        code => Err(ExitWith(code).into()),
    }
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
    tokio::task::spawn_blocking(move || match action {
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
    })
    .await?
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
    let outcome = tokio::task::spawn_blocking(move || {
        backup::restore(&file, &db, RestoreOptions { dry_run }).map(|o| (o, db))
    })
    .await?
    .map_err(map)?;
    let (outcome, db) = outcome;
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
