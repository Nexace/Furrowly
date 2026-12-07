//! `furrowly models`: list, install and remove the optional downloadable models.

use std::io::{BufRead, IsTerminal, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use clap::Subcommand;
use furrowly_core::config::Config;
use furrowly_core::fetch::{FetchLimits, Fetcher};
use furrowly_core::models::{
    ModelError, ModelManifest, ModelState, install_model, manifest, manifests, model_state,
    models_dir, remove_model,
};

use crate::UsageError;

#[derive(Subcommand)]
pub enum ModelsAction {
    /// Show the available models and whether each is installed.
    List,
    /// Download and verify a model.
    Install {
        name: String,
        /// Skip the confirmation prompt.
        #[arg(long)]
        yes: bool,
    },
    /// Delete an installed model.
    Remove { name: String },
}

fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.0)
}

fn find(name: &str) -> Result<&'static ModelManifest> {
    manifest(name).ok_or_else(|| UsageError(format!("unknown model: {name}")).into())
}

pub async fn run(action: &ModelsAction, config: &Config, config_path: &Path) -> Result<()> {
    let dir = models_dir(config);
    let arch = std::env::consts::ARCH;
    match action {
        ModelsAction::List => {
            for m in manifests() {
                let state = match model_state(&dir, &m.name) {
                    ModelState::Installed { bytes, .. } => format!("installed ({})", mb(bytes)),
                    ModelState::NotInstalled => "not installed".to_string(),
                };
                println!(
                    "{}  {}  {}  {}  {}",
                    m.name,
                    m.display_name,
                    mb(m.download_size(arch)),
                    m.license,
                    state
                );
            }
        }
        ModelsAction::Install { name, yes } => {
            let m = find(name)?;
            if m.files_for(arch).is_empty() {
                return Err(
                    UsageError(ModelError::UnsupportedArch(arch.into()).to_string()).into(),
                );
            }
            if !yes {
                if !std::io::stdin().is_terminal() {
                    return Err(UsageError(
                        "refusing to download without confirmation; pass --yes".into(),
                    )
                    .into());
                }
                eprint!(
                    "Download {}, {}, license {}, from huggingface.co? [y/N] ",
                    m.display_name,
                    mb(m.download_size(arch)),
                    m.license
                );
                std::io::stderr().flush()?;
                let mut answer = String::new();
                std::io::stdin().lock().read_line(&mut answer)?;
                if !matches!(answer.trim().to_lowercase().as_str(), "y" | "yes") {
                    eprintln!("Cancelled.");
                    return Ok(());
                }
            }
            let client = Fetcher::new(FetchLimits {
                timeout: Duration::from_secs(600),
                ..Default::default()
            })?
            .client()
            .clone();
            let mut shown = u64::MAX;
            let installed = install_model(&dir, m, arch, &client, &mut |done, total| {
                // Redraw once per tenth of a megabyte, not per chunk.
                if done / 100_000 != shown {
                    shown = done / 100_000;
                    eprint!("\rDownloading {} / {}", mb(done), mb(total));
                }
            })
            .await;
            eprintln!();
            let installed = installed.map_err(|e| match e {
                ModelError::UnsupportedArch(_) => anyhow::Error::from(UsageError(e.to_string())),
                e => anyhow::anyhow!("{e}"),
            })?;
            println!(
                "Installed to {}. Enable with [rerank] enabled = true in {}.",
                installed.display(),
                config_path.display()
            );
        }
        ModelsAction::Remove { name } => {
            find(name)?;
            if model_state(&dir, name) == ModelState::NotInstalled {
                println!("{name} is not installed.");
            } else {
                let freed = remove_model(&dir, name)?;
                println!("Removed {name}, freed {}.", mb(freed));
            }
        }
    }
    Ok(())
}
