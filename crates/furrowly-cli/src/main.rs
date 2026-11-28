//! Furrowly command-line interface.

mod mcp;
mod service;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{Parser, Subcommand, ValueEnum};
use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineError, IndexOutcome, Mode, SearchResponse};
use furrowly_core::merge::{Origin, SearchResult};
use furrowly_core::urlnorm::UrlError;

/// Local-first web search and fetching for agents.
#[derive(Parser)]
#[command(name = "furrowly", version)]
struct Cli {
    /// Config file to load (default: platform config path).
    #[arg(long, global = true, value_name = "PATH")]
    config: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Search the local index and/or the live web.
    Search {
        /// Words to search for.
        query: String,
        /// Where results come from.
        #[arg(long, value_enum, default_value_t = ModeArg::Hybrid)]
        mode: ModeArg,
        /// Maximum number of results.
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Print the response as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Fetch a page as markdown, text or JSON.
    Fetch {
        /// Page to fetch.
        url: String,
        /// Output format.
        #[arg(long, value_enum, default_value_t = Format::Md)]
        format: Format,
        /// Fetch without adding the page to the index.
        #[arg(long)]
        no_index: bool,
    },
    /// Fetch a page and add it to the index.
    Index {
        /// Page to fetch and index.
        url: String,
    },
    /// Show index counts and storage use.
    Status {
        /// Print the status as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Serve the MCP interface.
    Mcp,
    /// Internal: isolated parse worker speaking the worker protocol on stdio.
    #[command(name = "__worker", hide = true)]
    Worker,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ModeArg {
    Hybrid,
    Live,
    Local,
}

impl From<ModeArg> for Mode {
    fn from(value: ModeArg) -> Mode {
        match value {
            ModeArg::Hybrid => Mode::Hybrid,
            ModeArg::Live => Mode::Live,
            ModeArg::Local => Mode::Local,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Format {
    Md,
    Text,
    Json,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    // Before any config, database or runtime: the worker only parses stdin.
    if matches!(cli.command, Command::Worker) {
        return match furrowly_core::worker::serve_stdio() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("furrowly worker: {error}");
                ExitCode::from(1)
            }
        };
    }
    run_main(cli)
}

#[tokio::main]
async fn run_main(cli: Cli) -> ExitCode {
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => match error.downcast_ref::<EngineError>() {
            Some(EngineError::Url(url_error)) => {
                eprintln!("furrowly: {}", url_message(url_error));
                ExitCode::from(2)
            }
            _ => {
                eprintln!("furrowly: {error:#}");
                ExitCode::from(1)
            }
        },
    }
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    let config = Config::load(cli.config.as_deref())?;
    let engine = Engine::open(config).await?;
    match cli.command {
        Command::Search {
            query,
            mode,
            limit,
            json,
        } => {
            let response = engine.search(&query, mode.into(), limit).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&response)?);
            } else {
                print_search(&response);
            }
        }
        Command::Fetch {
            url,
            format,
            no_index,
        } => {
            let output = engine.fetch_page(&url, !no_index).await?;
            match format {
                Format::Json => println!("{}", serde_json::to_string_pretty(&output)?),
                // shortcut: "text" prints the extracted markdown as-is; the
                // engine exposes no plain-text body yet.
                Format::Md | Format::Text => println!("{}", output.markdown),
            }
            if format != Format::Json {
                print_index_outcome(&output.indexed);
            }
        }
        Command::Index { url } => {
            let outcome = engine.index_url(&url).await?;
            println!("{}", outcome_label(&outcome));
        }
        Command::Status { json } => {
            let status = engine.status().await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&status)?);
            } else {
                println!("{} documents", status.documents);
                println!("{} passages", status.passages);
                println!(
                    "{} MB used, {} MB budget",
                    mb(status.db_bytes),
                    mb(status.budget_bytes)
                );
            }
        }
        Command::Mcp => mcp::serve(engine).await?,
        Command::Worker => anyhow::bail!("__worker is dispatched before startup"),
    }
    Ok(())
}

fn print_search(response: &SearchResponse) {
    for notice in &response.notices {
        eprintln!("notice: {notice}");
    }
    if response.results.is_empty() {
        println!("No results");
        return;
    }
    for (index, result) in response.results.iter().enumerate() {
        if index > 0 {
            println!();
        }
        println!("{}", result.title);
        println!("{}", result.url);
        println!("{}", origin_label(result));
        println!("{}", result.snippet);
    }
}

fn origin_label(result: &SearchResult) -> String {
    match result.origin {
        Origin::Live { provider } => format!("live · {provider}"),
        Origin::Both { .. } => "both".to_owned(),
        Origin::Local => format!("local · cached {}", age(result.fetched_at)),
    }
}

fn age(fetched_at: Option<i64>) -> String {
    let Some(fetched_at) = fetched_at else {
        return "unknown".to_owned();
    };
    let seconds = unix_now().saturating_sub(fetched_at).max(0);
    let (count, unit) = match seconds {
        0..=59 => return "just now".to_owned(),
        60..=3_599 => (seconds / 60, "minute"),
        3_600..=86_399 => (seconds / 3_600, "hour"),
        _ => (seconds / 86_400, "day"),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural} ago")
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

fn print_index_outcome(outcome: &IndexOutcome) {
    match outcome {
        IndexOutcome::Indexed => eprintln!("indexed"),
        IndexOutcome::Skipped(reason) => eprintln!("not indexed: {reason}"),
        IndexOutcome::Disabled => {}
    }
}

fn outcome_label(outcome: &IndexOutcome) -> String {
    match outcome {
        IndexOutcome::Indexed => "indexed".to_owned(),
        IndexOutcome::Skipped(reason) => format!("skipped: {reason}"),
        IndexOutcome::Disabled => "indexing disabled".to_owned(),
    }
}

fn mb(bytes: u64) -> u64 {
    bytes / 1_000_000
}

fn url_message(error: &UrlError) -> String {
    match error {
        // Already reads "unsupported URL scheme: ...".
        UrlError::Scheme(_) => error.to_string(),
        UrlError::Parse(_) => format!("unsupported URL: {error}"),
    }
}
