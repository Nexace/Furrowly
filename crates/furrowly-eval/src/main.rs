use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use clap::{Parser, Subcommand};
use furrowly_eval::EvalError;
use furrowly_eval::dataset::{
    NQ_ZIP_SHA256, NQ_ZIP_URL, build_nq_subset, check_manifest, sha256_file, write_dataset,
};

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
}

fn main() {
    if let Err(err) = run(Cli::parse()) {
        eprintln!("furrowly-eval: {err}");
        std::process::exit(1);
    }
}

fn run(cli: Cli) -> Result<(), Box<dyn std::error::Error>> {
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
    }
    Ok(())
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
