use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

use clap::{Parser, Subcommand};
use furrowly_core::rerank::RerankerSpec;
use furrowly_eval::dataset::{
    NQ_ZIP_SHA256, NQ_ZIP_URL, build_nq_subset, check_manifest, load_dataset, sha256_file,
    write_dataset,
};
use furrowly_eval::live::{self, LiveSystem, read_queries};
use furrowly_eval::systems::{self, SystemKind};
use furrowly_eval::{EvalError, read_trec_run};

/// Offline retrieval evaluation for Furrowly search runs.
#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Build a reproducible Natural Questions subset from the BEIR archive.
    BuildDataset {
        #[arg(long, value_parser = parse_size)]
        size: usize,
        #[arg(long, default_value_t = 42)]
        seed: u64,
        #[arg(long)]
        out: PathBuf,
        /// Use this archive instead of `~/.cache/furrowly-eval/nq.zip`.
        #[arg(long)]
        source_zip: Option<PathBuf>,
    },
    /// Live track: seed the index, then run each system over the live queries.
    Live {
        #[command(subcommand)]
        command: LiveCommand,
    },
    /// Blindly judge the pooled runs, resuming where a previous session stopped.
    Judge {
        #[arg(long)]
        queries: PathBuf,
        #[arg(long, required = true, num_args = 1..)]
        runs: Vec<PathBuf>,
        #[arg(long)]
        out: PathBuf,
    },
    /// Build one system's index over a dataset.
    Ingest {
        #[arg(long)]
        dataset: PathBuf,
        #[arg(long, value_enum)]
        system: SystemKind,
        #[arg(long)]
        index_dir: PathBuf,
    },
    /// Run one system over a dataset's queries and write its result as JSON.
    Run {
        #[arg(long)]
        dataset: PathBuf,
        #[arg(long, value_enum)]
        system: SystemKind,
        #[arg(long)]
        index_dir: PathBuf,
        #[arg(long)]
        out: PathBuf,
        /// Reranker model directory (furrowly-rerank only). The worker is the
        /// `furrowly-rerank` binary next to this one.
        #[arg(long)]
        model_dir: Option<PathBuf>,
    },
    /// Export result feedback as a qrels set (`queries.jsonl` and `qrels.tsv`).
    ExportFeedback {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        out_dir: PathBuf,
    },
}

#[derive(Debug, Subcommand)]
enum LiveCommand {
    /// Search live and index every result, simulating an agent that read them.
    Seed {
        #[arg(long)]
        queries: PathBuf,
        #[arg(long)]
        data_dir: PathBuf,
    },
    /// Run one system over the queries and write its TREC run.
    Run {
        #[arg(long)]
        queries: PathBuf,
        #[arg(long)]
        data_dir: PathBuf,
        #[arg(long, value_enum)]
        system: LiveSystem,
        #[arg(long)]
        out: PathBuf,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("furrowly-eval: {err}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
    match cli.command {
        Cmd::BuildDataset {
            size,
            seed,
            out,
            source_zip,
        } => {
            let zip = match source_zip {
                Some(path) => path,
                None => cached_zip()?,
            };
            verify_zip(&zip)?;
            let source_sha256 = sha256_file(&zip)?;

            let ds = build_nq_subset(&zip, size, seed)?;
            let mut manifest = write_dataset(&ds, &out)?;
            manifest.source_sha256 = source_sha256;
            manifest.seed = seed;
            manifest.size = size;
            fs::write(
                out.join("manifest.json"),
                serde_json::to_string_pretty(&manifest)?,
            )?;

            // Anchored at the crate so the check works from any working directory.
            let committed = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../eval/datasets"))
                .join(format!("nq-{}k.manifest.json", size / 1000));
            if committed.exists() {
                check_manifest(&committed, &manifest)?;
            } else {
                eprintln!(
                    "no committed manifest at {}, skipping equality check",
                    committed.display()
                );
            }
            println!(
                "wrote {} docs and {} queries to {}",
                ds.corpus.len(),
                ds.queries.len(),
                out.display()
            );
        }
        Cmd::Live { command } => match command {
            LiveCommand::Seed { queries, data_dir } => {
                let queries = read_queries(&queries)?;
                let indexed = live::seed(&queries, &data_dir).await?;
                println!("seeded {indexed} pages from {} queries", queries.len());
            }
            LiveCommand::Run {
                queries,
                data_dir,
                system,
                out,
            } => {
                let queries = read_queries(&queries)?;
                let runs = live::run(system, &queries, &data_dir).await?;
                live::write_run(&out, &runs, system)?;
                println!("wrote {} queries to {}", runs.len(), out.display());
            }
        },
        Cmd::Judge { queries, runs, out } => {
            let queries = read_queries(&queries)?;
            let runs = runs
                .iter()
                .map(|path| read_trec_run(path))
                .collect::<Result<Vec<_>, _>>()?;
            let input = io::stdin();
            let judged = live::judge(&queries, &runs, &out, input.lock(), io::stdout())?;
            println!("judged {judged} pairs");
        }
        Cmd::Ingest {
            dataset,
            system,
            index_dir,
        } => {
            let stats = systems::ingest(system, &load_dataset(&dataset)?, &index_dir)?;
            println!(
                "{}: ingested {} docs in {:.1}s, {} bytes on disk",
                system.name(),
                stats.docs,
                stats.seconds,
                stats.disk_bytes
            );
        }
        Cmd::Run {
            dataset,
            system,
            index_dir,
            out,
            model_dir,
        } => {
            let spec = model_dir.map(rerank_spec).transpose()?;
            let result = systems::run(system, &load_dataset(&dataset)?, &index_dir, spec).await?;
            fs::write(&out, serde_json::to_string_pretty(&result)?)?;
            println!(
                "{}: {} queries, p50 {:.2} ms, p95 {:.2} ms -> {}",
                system.name(),
                result.runs.len(),
                result.p50_ms,
                result.p95_ms,
                out.display()
            );
        }
        Cmd::ExportFeedback { db, out_dir } => {
            let (queries, pairs) = live::export_feedback(&db, &out_dir)?;
            println!(
                "wrote {pairs} feedback pairs for {queries} queries to {}",
                out_dir.display()
            );
        }
    }
    Ok(())
}

fn rerank_spec(model_dir: PathBuf) -> Result<RerankerSpec, EvalError> {
    let exe = std::env::current_exe()?
        .with_file_name("furrowly-rerank")
        .with_extension(std::env::consts::EXE_EXTENSION);
    Ok(RerankerSpec {
        exe,
        model_dir,
        idle_unload: Duration::from_secs(600),
        // A cold first call loads the model.
        timeout: Duration::from_secs(30),
        max_seq_len: 256,
    })
}

fn parse_size(value: &str) -> Result<usize, String> {
    match value.parse::<usize>() {
        Ok(size @ (1000 | 10000)) => Ok(size),
        _ => Err("size must be 1000 or 10000".to_string()),
    }
}

fn cached_zip() -> Result<PathBuf, EvalError> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| {
            EvalError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "neither HOME nor USERPROFILE is set",
            ))
        })?;
    let path = home.join(".cache/furrowly-eval/nq.zip");
    if !path.exists() {
        fs::create_dir_all(path.parent().expect("cache path has a parent"))?;
        download(&path)?;
    }
    Ok(path)
}

/// Download to `nq.zip.part` and rename only on success, so an interrupted
/// download never leaves a truncated `nq.zip` behind.
fn download(path: &Path) -> Result<(), EvalError> {
    let part = path.with_extension("zip.part");
    // shortcut: shells out to curl; swap for an HTTP crate if one is added anyway.
    let status = Command::new("curl")
        .args([
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--fail",
            "-sSL",
            "-o",
        ])
        .arg(&part)
        .arg(NQ_ZIP_URL)
        .status()
        .map_err(|err| {
            EvalError::Parse(format!(
                "curl is required to download {NQ_ZIP_URL} (or pass --source-zip): {err}"
            ))
        })?;
    if !status.success() {
        let _ = fs::remove_file(&part);
        return Err(EvalError::Parse(format!(
            "downloading {NQ_ZIP_URL} failed: {status}"
        )));
    }
    fs::rename(&part, path)?;
    Ok(())
}

fn verify_zip(path: &Path) -> Result<(), EvalError> {
    if NQ_ZIP_SHA256.is_empty() {
        eprintln!("warning: NQ_ZIP_SHA256 is not pinned yet; skipping archive verification");
        return Ok(());
    }
    let got = sha256_file(path)?;
    if got != NQ_ZIP_SHA256 {
        return Err(EvalError::Checksum(format!(
            "{}: expected {}, got {got}",
            path.display(),
            NQ_ZIP_SHA256
        )));
    }
    Ok(())
}
