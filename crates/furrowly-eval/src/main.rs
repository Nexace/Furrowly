use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use furrowly_eval::live::{self, LiveSystem, read_queries};
use furrowly_eval::{EvalError, read_trec_run};

/// Offline retrieval evaluation for Furrowly search runs.
#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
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
        Err(error) => {
            eprintln!("furrowly-eval: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<(), EvalError> {
    match cli.command {
        Command::Live { command } => match command {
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
        Command::Judge { queries, runs, out } => {
            let queries = read_queries(&queries)?;
            let runs = runs
                .iter()
                .map(|path| read_trec_run(path))
                .collect::<Result<Vec<_>, _>>()?;
            let input = io::stdin();
            let judged = live::judge(&queries, &runs, &out, input.lock(), io::stdout())?;
            println!("judged {judged} pairs");
        }
        Command::ExportFeedback { db, out_dir } => {
            let (queries, pairs) = live::export_feedback(&db, &out_dir)?;
            println!(
                "wrote {pairs} feedback pairs for {queries} queries to {}",
                out_dir.display()
            );
        }
    }
    Ok(())
}
