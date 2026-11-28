//! Furrowly command-line interface.

mod docs_pack;
mod imports;
mod manage;
mod mcp;
mod service;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{ArgGroup, Parser, Subcommand, ValueEnum};
use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineError, IndexOutcome, Mode, SearchResponse};
use furrowly_core::merge::{Origin, SearchResult};
use furrowly_core::urlnorm::UrlError;

use imports::ImportSource;
use manage::{PrefsAction, RuleArg, SecretAction, ServiceAction, TopicAction};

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
    /// Fetch a page and add it to the index, or approve a whole domain for crawling.
    Index {
        /// Page to fetch and index.
        #[arg(required_unless_present = "domain")]
        url: Option<String>,
        /// Approve this domain and seed its crawl instead of indexing one page.
        #[arg(long, conflicts_with = "url")]
        domain: Option<String>,
        /// Also pin the page so eviction never removes it.
        #[arg(long, conflicts_with = "domain")]
        pin: bool,
        /// Most pages to index from the domain.
        #[arg(long)]
        max_pages: Option<u32>,
        /// Deepest link depth to follow from the domain's home page.
        #[arg(long)]
        depth: Option<u8>,
    },
    /// Import bookmarks, history, feeds and starred links.
    Import {
        #[command(subcommand)]
        source: ImportSource,
    },
    /// Store an API token (read from stdin, never from arguments).
    Secret {
        #[command(subcommand)]
        action: SecretAction,
    },
    /// Fetch queued URLs and refresh due pages and feeds.
    Crawl {
        /// Run as the quiet background job: exit at once if another crawl is running.
        #[arg(long, conflicts_with = "max_pages")]
        background: bool,
        /// Stop after about this many page requests.
        #[arg(long)]
        max_pages: Option<u32>,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Keep a page in the index: eviction never removes it.
    Pin {
        /// Page to pin (indexed first when it is not yet).
        url: String,
    },
    /// Let a pinned page be evicted again.
    Unpin {
        /// Page to unpin.
        url: String,
    },
    /// Delete indexed documents.
    #[command(group(ArgGroup::new("target").required(true).args(["url", "domain", "history"])))]
    Forget {
        /// One page.
        url: Option<String>,
        /// A domain and its subdomains.
        #[arg(long)]
        domain: Option<String>,
        /// Every document that came from browser history.
        #[arg(long)]
        history: bool,
    },
    /// Write every document as JSON lines.
    Export {
        /// File to write (default: standard output).
        #[arg(long, value_name = "FILE")]
        out: Option<PathBuf>,
    },
    /// Show what the index holds about a page or per domain.
    #[command(group(ArgGroup::new("what").required(true).args(["url", "domains"])))]
    Inspect {
        /// Page to inspect.
        url: Option<String>,
        /// List domains with their document and queue counts instead.
        #[arg(long)]
        domains: bool,
        /// Print as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show pages that changed, or one page's diff against its stored snapshot.
    Changes {
        /// Page to diff (default: list every changed page).
        url: Option<String>,
        /// Only changes within this long ago, such as 30m, 24h or 7d.
        #[arg(long, value_name = "AGE")]
        since: Option<String>,
        /// Print as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Boost, lower or block a domain in results.
    Rule {
        #[command(subcommand)]
        action: RuleArg,
    },
    /// Topics whose terms boost matching results.
    Topic {
        #[command(subcommand)]
        action: TopicAction,
    },
    /// Show or reset ranking preferences.
    Prefs {
        #[command(subcommand)]
        action: Option<PrefsAction>,
    },
    /// Install the background crawl job.
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Show index counts and storage use.
    Status {
        /// Print the status as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Index and search package documentation.
    Docs {
        #[command(subcommand)]
        action: docs_pack::DocsAction,
    },
    /// Export, inspect and import documentation packs.
    Pack {
        #[command(subcommand)]
        action: docs_pack::PackAction,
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

/// A misuse of the command line or a refused request: exit code 2.
#[derive(Debug)]
pub(crate) struct UsageError(pub String);

impl std::fmt::Display for UsageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for UsageError {}

/// Ends the process with this code after the command already printed its own output.
#[derive(Debug)]
pub(crate) struct ExitWith(pub u8);

impl std::fmt::Display for ExitWith {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exit {}", self.0)
    }
}

impl std::error::Error for ExitWith {}

#[tokio::main]
async fn run_main(cli: Cli) -> ExitCode {
    match run(cli).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            if let Some(ExitWith(code)) = error.downcast_ref::<ExitWith>() {
                return ExitCode::from(*code);
            }
            if error.downcast_ref::<UsageError>().is_some() {
                eprintln!("furrowly: {error}");
                return ExitCode::from(2);
            }
            match error.downcast_ref::<EngineError>() {
                Some(EngineError::Url(url_error)) => {
                    eprintln!("furrowly: {}", url_message(url_error));
                    ExitCode::from(2)
                }
                // Refusals (history off, credential URLs, bad domains) are usage errors.
                Some(
                    EngineError::HistoryDisabled | EngineError::Refused(_) | EngineError::Domain(_),
                ) => {
                    eprintln!("furrowly: {error:#}");
                    ExitCode::from(2)
                }
                _ => {
                    eprintln!("furrowly: {error:#}");
                    ExitCode::from(1)
                }
            }
        }
    }
}

async fn run(cli: Cli) -> anyhow::Result<()> {
    // Commands that must not open the database (or need no config at all) run first.
    if let Command::Secret { action } = &cli.command {
        return manage::secret(action);
    }
    let config = Config::load(cli.config.as_deref())?;
    match &cli.command {
        Command::Service { action } => return manage::service(action, &config),
        Command::Crawl {
            background: true, ..
        } if manage::crawl_lock_held(&config)? => {
            eprintln!("already running");
            return Ok(());
        }
        // Privacy: refuse before any browser database is discovered or read.
        Command::Import {
            source: ImportSource::Browser { history: true, .. },
        } => imports::check_history_allowed(&config, cli.config.as_deref())?,
        _ => {}
    }
    let engine = Engine::open(config.clone()).await?;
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
        Command::Index {
            url,
            domain,
            pin,
            max_pages,
            depth,
        } => manage::index(&engine, url, domain, pin, max_pages, depth).await?,
        Command::Import { source } => imports::run(&engine, &config, source).await?,
        Command::Crawl {
            background,
            max_pages,
            json,
        } => manage::crawl(&engine, &config, background, max_pages, json).await?,
        Command::Pin { url } => manage::pin(&engine, &url, true).await?,
        Command::Unpin { url } => manage::pin(&engine, &url, false).await?,
        Command::Forget {
            url,
            domain,
            history,
        } => manage::forget(&engine, url, domain, history).await?,
        Command::Export { out } => manage::export(&engine, out).await?,
        Command::Inspect { url, domains, json } => {
            manage::inspect(&engine, url, domains, json).await?
        }
        Command::Changes { url, since, json } => manage::changes(&engine, url, since, json).await?,
        Command::Rule { action } => manage::rule(&engine, action).await?,
        Command::Topic { action } => manage::topic(&engine, action).await?,
        Command::Prefs { action } => manage::prefs(&engine, action).await?,
        Command::Status { json } => {
            let status = engine.status().await?;
            let crawl = engine.crawl_status().await?;
            if json {
                let mut value = serde_json::to_value(&status)?;
                value["crawl"] = serde_json::to_value(&crawl)?;
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                println!("{} documents", status.documents);
                println!("{} passages", status.passages);
                println!(
                    "{} MB used, {} MB budget",
                    mb(status.db_bytes),
                    mb(status.budget_bytes)
                );
                manage::print_crawl_status(&crawl);
            }
        }
        Command::Docs { action } => docs_pack::docs(&engine, action).await?,
        Command::Pack { action } => docs_pack::pack(&engine, action).await?,
        Command::Mcp => mcp::serve(engine).await?,
        Command::Secret { .. } | Command::Service { .. } => {
            anyhow::bail!("dispatched before the engine opens")
        }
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
    println!();
    println!("{}", coverage_line(response));
}

/// `<n> local matches · index <N> pages · newest <age> ago`, plus ` · offline` when offline.
fn coverage_line(response: &SearchResponse) -> String {
    let coverage = &response.coverage;
    let newest = coverage
        .newest_fetched_at
        .map_or_else(|| "n/a".to_owned(), |at| format!("{} ago", age_span(at)));
    let offline = if response.offline { " · offline" } else { "" };
    format!(
        "{} local matches · index {} pages · newest {newest}{offline}",
        coverage.local_matches, coverage.index_documents
    )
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
    if unix_now().saturating_sub(fetched_at) < 60 {
        return "just now".to_owned();
    }
    format!("{} ago", age_span(fetched_at))
}

/// Whole minutes, hours or days since `at` ("3 days"); "0 minutes" under a minute.
fn age_span(at: i64) -> String {
    let seconds = unix_now().saturating_sub(at).max(0);
    let (count, unit) = match seconds {
        0..=3_599 => (seconds / 60, "minute"),
        3_600..=86_399 => (seconds / 3_600, "hour"),
        _ => (seconds / 86_400, "day"),
    };
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {unit}{plural}")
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
