//! `furrowly vectors`: inspect, build and clear the semantic index.

use std::path::Path;

use anyhow::Result;
use clap::Subcommand;
use furrowly_core::config::Config;
use furrowly_core::engine::Engine;
use furrowly_core::models::{ModelState, model_state, models_dir};
use furrowly_core::semantic::try_vectors_lock;
use furrowly_core::store::VectorStatus;

use crate::UsageError;
use crate::manage::{clean, plural};

#[derive(Subcommand)]
pub enum VectorsAction {
    /// Show the semantic index: model, vectors, backlog and whether it can run.
    Status,
    /// Embed documents that have no vectors yet, until none are left or --max-docs is reached.
    /// Needs [semantic] enabled = true and the model installed. Unlike the background core, a
    /// manual build ignores the battery pause; it still stops at the first error. Refused
    /// while a core is embedding.
    Build {
        /// Stop after this many documents.
        #[arg(long, value_name = "N")]
        max_docs: Option<usize>,
    },
    /// Delete the stored vectors of the configured model (other models' stay). The documents
    /// return to the backlog. Refused while a core is embedding.
    Clear,
}

const HELD: &str =
    "a core is embedding documents right now (vectors.lock is held); try again shortly";

pub async fn run(
    engine: &Engine,
    config: &Config,
    config_path: &Path,
    action: VectorsAction,
) -> Result<()> {
    match action {
        VectorsAction::Status => status(engine, config, config_path).await,
        VectorsAction::Build { max_docs } => build(engine, config, config_path, max_docs).await,
        VectorsAction::Clear => {
            let _lock = try_vectors_lock(&config.data_dir)?.ok_or(UsageError(HELD.to_owned()))?;
            let n = engine.clear_vectors().await?;
            println!(
                "Deleted vectors for {n} documents (model {})",
                clean(&config.semantic.model)
            );
            Ok(())
        }
    }
}

/// The stored counts. The worker state is left out: it describes this process only.
fn counts_line(v: &VectorStatus) -> String {
    format!(
        "vectors: {} docs, {:.1} MB, ready {}, backlog {}, failed {}",
        v.docs,
        v.bytes as f64 / 1_000_000.0,
        v.ready,
        v.backlog,
        v.failed
    )
}

fn installed(config: &Config) -> bool {
    matches!(
        model_state(&models_dir(config), &config.semantic.model),
        ModelState::Installed { .. }
    )
}

async fn status(engine: &Engine, config: &Config, config_path: &Path) -> Result<()> {
    let model = clean(&config.semantic.model);
    let on = config.semantic.enabled;
    println!("semantic: {}", if on { "enabled" } else { "off" });
    println!(
        "model: {model} ({})",
        if installed(config) {
            "installed"
        } else {
            "not installed"
        }
    );
    // Nothing here starts the worker.
    match engine.status().await?.vectors {
        Some(v) => {
            println!("{}", counts_line(&v));
            println!("(a running core's progress shows in `furrowly status`)");
        }
        None => println!(
            "Enable with [semantic] enabled = true in {}.",
            clean(&config_path.display().to_string())
        ),
    }
    Ok(())
}

async fn build(
    engine: &Engine,
    config: &Config,
    config_path: &Path,
    max_docs: Option<usize>,
) -> Result<()> {
    if !config.semantic.enabled {
        return Err(UsageError(format!(
            "semantic search is not enabled: set [semantic] enabled = true in {}",
            clean(&config_path.display().to_string())
        ))
        .into());
    }
    if !installed(config) {
        return Err(UsageError(format!(
            "the embedding model is not installed; run: furrowly models install {}",
            clean(&config.semantic.model)
        ))
        .into());
    }
    let _lock = try_vectors_lock(&config.data_dir)?.ok_or(UsageError(HELD.to_owned()))?;
    let limit = max_docs.unwrap_or(usize::MAX);
    let backlog = engine
        .status()
        .await?
        .vectors
        .map_or(0, |v| usize::try_from(v.backlog).unwrap_or(usize::MAX));
    let total = backlog.min(limit);
    let per_tick = config.semantic.backlog_docs_per_tick.max(1);
    let mut done = 0;
    while done < limit {
        match engine
            .embed_backlog_manual(per_tick.min(limit - done))
            .await
        {
            // The backlog is empty (or only documents skipped after failures remain).
            Ok(0) => break,
            Ok(n) => {
                done += n;
                eprintln!("embedded {done} of {} documents", total.max(done));
            }
            Err(error) => anyhow::bail!(
                "embedding stopped after {done} documents: {}",
                clean(&error.public_message())
            ),
        }
    }
    println!("Embedded {}", plural(done as u64, "document"));
    if let Some(v) = engine.status().await?.vectors {
        println!("{}", counts_line(&v));
    }
    Ok(())
}
