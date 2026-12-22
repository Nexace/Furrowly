//! `docs` and `pack` commands: documentation indexing/search and pack export, info and import.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::Result;
use clap::Subcommand;
use furrowly_core::docs::{DocsError, DocsIndexReport, PackageSpec, parse_spec};
use furrowly_core::engine::{Engine, EngineError};
use furrowly_core::pack::PackError;
use furrowly_core::pack::engine::PackSelection;
use furrowly_core::pack::write::PackMeta;

use crate::manage::clean;
use crate::{UsageError, unix_now};

/// Printed before a pack is written: a pack carries the pages it exports.
const REDISTRIBUTION_NOTICE: &str = "Packs redistribute the pages they contain. Share a pack only if you have the right to redistribute its content.";
/// Pause between packages, so registries are not hit in a burst.
const INDEX_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Subcommand)]
pub enum DocsAction {
    /// Download and index documentation for one or more packages.
    Index {
        /// Packages as `ecosystem:name[@version]`, such as crates:serde@1.0.210.
        #[arg(required = true)]
        specs: Vec<String>,
    },
    /// Search the passages of one indexed package version.
    Search {
        /// Package to search, such as crates:serde@1.0.210.
        spec: String,
        /// Words to search for.
        query: String,
        /// Read the version to search from this project's lockfile.
        #[arg(long, value_name = "DIR")]
        project: Option<PathBuf>,
        /// Token budget for the passages.
        #[arg(long, default_value_t = 1500)]
        budget: usize,
        /// Maximum number of passages.
        #[arg(long, default_value_t = 5)]
        max: usize,
        /// Print the response as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
pub enum PackAction {
    /// Write a pack of selected documents to a new file.
    Export {
        /// Pack file to write; it must not exist.
        out: PathBuf,
        /// Pack name, lowercase letters, digits and dashes.
        #[arg(long)]
        name: String,
        /// Human-readable title.
        #[arg(long)]
        title: String,
        /// What the pack holds.
        #[arg(long, default_value = "")]
        description: String,
        /// Pack version (semver).
        #[arg(long, default_value = "1.0.0")]
        pack_version: String,
        #[arg(long)]
        author: Option<String>,
        #[arg(long)]
        license: Option<String>,
        /// Package to include, as `ecosystem:name[@version]`; repeat for more.
        #[arg(long = "package", value_name = "SPEC")]
        packages: Vec<String>,
        /// URL prefix to include; repeat for more.
        #[arg(long = "url-prefix", value_name = "PREFIX")]
        url_prefixes: Vec<String>,
        /// Include every indexed document.
        #[arg(long)]
        all: bool,
    },
    /// Verify a pack and print its manifest.
    Info {
        /// Pack file to read.
        file: PathBuf,
        /// Print as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Verify a pack and add its documents to the index.
    Import {
        /// Pack file to read.
        file: PathBuf,
    },
}

pub async fn docs(engine: &Engine, action: DocsAction) -> Result<()> {
    match action {
        DocsAction::Index { specs } => index(engine, &specs).await,
        DocsAction::Search {
            spec,
            query,
            project,
            budget,
            max,
            json,
        } => search(engine, &spec, &query, project.as_deref(), budget, max, json).await,
    }
}

pub async fn pack(engine: &Engine, action: PackAction) -> Result<()> {
    match action {
        PackAction::Export {
            out,
            name,
            title,
            description,
            pack_version,
            author,
            license,
            packages,
            url_prefixes,
            all,
        } => {
            let meta = PackMeta {
                name,
                title,
                description,
                pack_version,
                author,
                license,
                created_at: unix_now(),
            };
            let selection = PackSelection {
                packages: specs(&packages)?,
                url_prefixes,
                all,
            };
            export(engine, &out, meta, selection).await
        }
        PackAction::Info { file, json } => info(engine, &file, json).await,
        PackAction::Import { file } => import(engine, &file).await,
    }
}

async fn index(engine: &Engine, raw_specs: &[String]) -> Result<()> {
    // Parse everything first so a typo in the last spec does not follow a run of downloads.
    let parsed = specs(raw_specs)?;
    for (position, spec) in parsed.iter().enumerate() {
        if position > 0 {
            tokio::time::sleep(INDEX_INTERVAL).await;
        }
        let report = engine.index_docs(spec).await.map_err(engine_error)?;
        let DocsIndexReport {
            package,
            documents,
            source,
            already_indexed,
            over_budget,
        } = report;
        if already_indexed {
            println!("{package}: {documents} documents (already indexed)");
        } else {
            println!("{package}: {documents} documents ({source})");
        }
        if over_budget {
            eprintln!("notice: the index is still over its storage budget");
        }
    }
    Ok(())
}

async fn search(
    engine: &Engine,
    raw_spec: &str,
    query: &str,
    project: Option<&Path>,
    budget: usize,
    max: usize,
    json: bool,
) -> Result<()> {
    let response = engine
        .search_docs(&spec(raw_spec)?, query, project, budget, max)
        .await
        .map_err(engine_error)?;
    for notice in &response.notices {
        eprintln!("notice: {notice}");
    }
    if json {
        let value = serde_json::json!({
            "package": response.package.map(|row| row.package),
            "passages": response.passages,
            "notices": response.notices,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    if response.passages.is_empty() {
        println!("No passages");
        return Ok(());
    }
    let tokens: usize = response.passages.iter().map(|p| p.est_tokens).sum();
    for (position, passage) in response.passages.iter().enumerate() {
        if position > 0 {
            println!();
        }
        println!("{}", clean(&passage.title));
        println!("{}", clean(passage.url.as_str()));
        println!("{}", clean_block(&passage.text));
    }
    println!();
    println!("{} passages · {tokens} tokens", response.passages.len());
    Ok(())
}

async fn export(
    engine: &Engine,
    out: &Path,
    meta: PackMeta,
    selection: PackSelection,
) -> Result<()> {
    eprintln!("{REDISTRIBUTION_NOTICE}");
    let report = engine
        .export_pack(out, meta, selection)
        .await
        .map_err(export_error)?;
    println!(
        "{}: {} documents, pack id {}",
        report.path.display(),
        report.documents,
        report.pack_id
    );
    Ok(())
}

async fn info(engine: &Engine, file: &Path, json: bool) -> Result<()> {
    let info = engine.inspect_pack(pack_file(file)?).await?;
    if json {
        println!("{}", serde_json::to_string_pretty(&info)?);
        return Ok(());
    }
    let manifest = &info.manifest;
    println!("{} {}", manifest.name, manifest.pack_version);
    println!("{}", manifest.title);
    println!("pack id: {}", info.pack_id);
    println!(
        "{} documents, estimated {} MB",
        manifest.documents,
        estimated_mb(info.estimated_db_bytes)
    );
    Ok(())
}

async fn import(engine: &Engine, file: &Path) -> Result<()> {
    let file = pack_file(file)?;
    let info = engine.inspect_pack(file).await?;
    println!("pack id: {}", info.pack_id);
    println!("estimated {} MB", estimated_mb(info.estimated_db_bytes));
    let report = engine.import_pack(file).await?;
    if report.pack_id != info.pack_id {
        eprintln!(
            "notice: the pack file changed while it was being imported; id {}",
            report.pack_id
        );
    }
    println!(
        "imported {} documents from {}@{} ({} skipped, {} packages)",
        report.imported, report.name, report.pack_version, report.skipped_existing, report.packages
    );
    if report.over_budget {
        eprintln!(
            "notice: the index is still over its storage budget; raise storage_budget_bytes or forget documents"
        );
    }
    Ok(())
}

/// Parse a user-written spec; an invalid one is a usage error (exit 2).
fn spec(raw: &str) -> Result<PackageSpec> {
    parse_spec(raw).map_err(|error| {
        let msg = error.to_string();
        let text = if msg.starts_with("invalid package spec") {
            msg
        } else {
            format!("invalid package spec {raw:?}: {msg}")
        };
        anyhow::Error::from(UsageError(text))
    })
}

fn specs(raw: &[String]) -> Result<Vec<PackageSpec>> {
    raw.iter().map(|raw| spec(raw)).collect()
}

/// A pack path the user named; a missing file (or a directory) is a usage error.
fn pack_file(path: &Path) -> Result<&Path> {
    if path.is_file() {
        Ok(path)
    } else {
        Err(UsageError(format!("not a pack file: {}", path.display())).into())
    }
}

/// A bad pack name or version, an output file that already exists or cannot be created: the
/// user's input, so exit 2.
fn export_error(error: EngineError) -> anyhow::Error {
    if matches!(
        &error,
        EngineError::Pack(PackError::Malformed(_) | PackError::Exists(_) | PackError::Io(_))
    ) {
        return UsageError(error.to_string()).into();
    }
    engine_error(error)
}

/// Invalid specs reported by the engine are usage errors too.
fn engine_error(error: EngineError) -> anyhow::Error {
    if matches!(
        &error,
        EngineError::Docs(DocsError::InvalidSpec(_) | DocsError::InvalidName(_))
    ) {
        return UsageError(error.to_string()).into();
    }
    error.into()
}

/// Untrusted multi-line text for the terminal: control characters other than newline and tab
/// (escape sequences, bells) become spaces.
pub(crate) fn clean_block(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() && c != '\n' && c != '\t' {
                ' '
            } else {
                c
            }
        })
        .collect()
}

/// Bytes to MB (1,000,000), rounded up like the importer's estimate.
fn estimated_mb(bytes: u64) -> u64 {
    bytes.div_ceil(1_000_000)
}

#[cfg(test)]
mod tests {
    use super::clean_block;

    #[test]
    fn clean_block_keeps_layout_and_drops_escapes() {
        assert_eq!(clean_block("a\n\tb\u{1b}[31mc\u{7}"), "a\n\tb [31mc ");
    }
}
