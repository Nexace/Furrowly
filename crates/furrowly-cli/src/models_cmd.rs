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
use furrowly_core::rerank::worker_exe;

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
        /// With --yes: install even though the furrowly-rerank worker is missing.
        #[arg(long)]
        no_worker_check: bool,
    },
    /// Delete an installed model.
    Remove { name: String },
}

fn mb(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / 1_000_000.0)
}

/// Release downloads ship the worker (macOS: Apple Silicon only); a cargo-built `furrowly` needs it built too.
const WORKER_MISSING: &str = "the furrowly-rerank worker is not installed next to furrowly \
(release downloads include it); on a source build run: \
cargo build --release -p furrowly-rerank";

/// What to print after an install: how to turn the model on.
fn enable_hint(model: &str, installed: &Path, config_path: &Path) -> String {
    let (installed, config) = (installed.display(), config_path.display());
    if model == "minilm-l6-embed-int8" {
        format!(
            "Installed to {installed}. Enable with [semantic] enabled = true in {config}. \
Semantic search stays off until you enable it."
        )
    } else {
        format!("Installed to {installed}. Enable with [rerank] enabled = true in {config}.")
    }
}

fn worker_present() -> bool {
    worker_exe().is_some_and(|exe| exe.is_file())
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
            println!(
                "furrowly-rerank worker: {}",
                if worker_present() {
                    "present"
                } else {
                    "missing (release downloads include it; source builds: cargo build --release -p furrowly-rerank)"
                }
            );
        }
        ModelsAction::Install {
            name,
            yes,
            no_worker_check,
        } => {
            let m = find(name)?;
            if m.files_for(arch).is_empty() {
                return Err(
                    UsageError(ModelError::UnsupportedArch(arch.into()).to_string()).into(),
                );
            }
            // Checked before any download: without the worker the model is dead weight.
            if !(*yes && *no_worker_check) && !worker_present() {
                return Err(UsageError(WORKER_MISSING.into()).into());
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
            println!("{}", enable_hint(name, &installed, config_path));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn install_message_names_the_right_switch() {
        let (dir, cfg) = (Path::new("/m/x"), Path::new("/c/furrowly.toml"));
        let rerank = enable_hint("minilm-l6-int8", dir, cfg);
        assert!(rerank.contains("[rerank] enabled = true"), "{rerank}");
        let embed = enable_hint("minilm-l6-embed-int8", dir, cfg);
        assert!(embed.contains("[semantic] enabled = true"), "{embed}");
        assert!(embed.contains("stays off until you enable it"), "{embed}");
        assert!(!embed.contains("[rerank]"), "{embed}");
    }
}
