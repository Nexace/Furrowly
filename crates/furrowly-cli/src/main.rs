//! Furrowly command-line interface.

mod activation;
mod api_cmd;
mod dataset_cmd;
mod docs_pack;
mod exclude_cmd;
mod imports;
mod manage;
mod mcp;
mod mcp_config;
mod models_cmd;
mod monitor_cmd;
mod ops_cmd;
mod serve;
mod service;
mod signal;
mod similar_cmd;
mod team_cmd;
mod vectors_cmd;
mod web_cmd;

use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use clap::{ArgGroup, Parser, Subcommand, ValueEnum};
use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineError, IndexOutcome, Mode};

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
        /// Include only these domains (repeatable).
        #[arg(long = "site", value_name = "DOMAIN")]
        sites: Vec<String>,
        /// Drop these domains (repeatable).
        #[arg(long = "exclude-site", value_name = "DOMAIN")]
        exclude_sites: Vec<String>,
        /// Only results from the last N days.
        #[arg(long, value_name = "N")]
        days: Option<u32>,
        /// Only results on or after this date.
        #[arg(long, value_name = "YYYY-MM-DD")]
        from: Option<String>,
        /// Only results on or before this date.
        #[arg(long, value_name = "YYYY-MM-DD")]
        to: Option<String>,
        /// Language code or name.
        #[arg(long, value_name = "L")]
        lang: Option<String>,
        /// Country code or name.
        #[arg(long, value_name = "C")]
        country: Option<String>,
        /// Result category.
        #[arg(long, value_enum, value_name = "CATEGORY")]
        category: Option<web_cmd::CategoryArg>,
        /// Add an LLM-written answer from the results (needs llm.base_url): basic or advanced.
        #[arg(
            long,
            value_enum,
            value_name = "DEPTH",
            num_args = 0..=1,
            require_equals = true,
            default_missing_value = "basic"
        )]
        answer: Option<web_cmd::AnswerArg>,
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
        /// Render JavaScript: auto, never or always.
        #[arg(long, value_enum, default_value_t = web_cmd::RenderArg::Auto)]
        render: web_cmd::RenderArg,
        /// Wait for milliseconds or a CSS selector before reading the page.
        #[arg(long, value_name = "MS|SELECTOR")]
        wait_for: Option<String>,
        /// Write a JPEG screenshot here (the file must not exist).
        #[arg(long, value_name = "FILE")]
        screenshot: Option<PathBuf>,
    },
    /// List a site's URLs from its sitemaps, the index and a short walk.
    Map {
        /// Site to map (http or https).
        url: String,
        /// Rank URLs matching these words first.
        #[arg(long, value_name = "Q")]
        search: Option<String>,
        /// Maximum URLs returned.
        #[arg(long, default_value_t = 100, value_name = "N")]
        limit: usize,
        /// Print the result as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Extract structured values from pages.
    Extract {
        /// Pages to extract from (1-20); a URL ending in /* expands through the site map.
        urls: Vec<String>,
        /// Search the web and extract from the top results instead of URLs.
        #[arg(long, value_name = "Q")]
        query: Option<String>,
        /// JSON Schema of the values to extract.
        #[arg(long, value_name = "FILE")]
        schema: Option<PathBuf>,
        /// What to extract when there is no schema (uses the configured LLM).
        #[arg(long, value_name = "TEXT")]
        instructions: Option<String>,
        /// CSS selector per field, overriding structured data (repeatable).
        #[arg(long = "selector", value_name = "FIELD=CSS")]
        selectors: Vec<String>,
        /// Render JavaScript: auto, never or always.
        #[arg(long, value_enum, default_value_t = web_cmd::RenderArg::Auto)]
        render: web_cmd::RenderArg,
        /// Print the response as JSON.
        #[arg(long)]
        json: bool,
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
    /// Show pages linked to and from one page.
    Related {
        /// Page whose links to show.
        url: String,
        /// Maximum pages per list.
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Print the untrusted-labelled JSON the MCP tool returns.
        #[arg(long)]
        json: bool,
    },
    /// Find pages similar to one page, in the local index and on the web. The web search sends
    /// a few of the page's words to your configured search provider; --local avoids that.
    Similar {
        /// Page to find look-alikes of; fetched and indexed first if it is not indexed.
        url: String,
        /// Maximum results (1-50).
        #[arg(long, default_value_t = 10)]
        limit: usize,
        /// Search the local index only: nothing is sent to a search provider.
        #[arg(long)]
        local: bool,
    },
    /// Gather and compare web sources for a question within a budget.
    Research {
        /// Question to research.
        query: String,
        /// Related query to search too (repeatable, at most 4).
        #[arg(long = "sub", value_name = "Q")]
        subqueries: Vec<String>,
        /// Maximum pages to fetch.
        #[arg(long, default_value_t = 8)]
        max_fetches: usize,
        /// Maximum tokens returned.
        #[arg(long, default_value_t = 6000)]
        max_tokens: usize,
        /// Maximum seconds the run may take.
        #[arg(long, default_value_t = 45)]
        max_seconds: u64,
        /// Print the untrusted-labelled JSON the MCP tool returns.
        #[arg(long)]
        json: bool,
    },
    /// Maintain the link graph.
    Graph {
        #[command(subcommand)]
        action: GraphAction,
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
    /// Manage domains excluded from fetching and results.
    Exclude {
        #[command(subcommand)]
        action: exclude_cmd::ExcludeAction,
    },
    /// Install the background crawl job.
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Check the index for damage (read-only; never repairs). Exit code 0 all OK, 1 degraded,
    /// 2 failed, 3 could not run.
    Doctor {
        /// Also run integrity_check, the full-text index check and the foreign key check.
        #[arg(long)]
        deep: bool,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
        /// Probe configured providers over the network (default: no network calls).
        #[arg(long)]
        network: bool,
        /// Also write a redacted local diagnostics file to FILE. Refuses to overwrite; nothing is sent anywhere.
        #[arg(long, value_name = "FILE")]
        export: Option<PathBuf>,
    },
    /// Create or verify a backup of the index.
    Backup {
        #[command(subcommand)]
        action: ops_cmd::BackupAction,
    },
    /// Replace the index with a verified backup; the old index is kept next to it.
    Restore {
        /// Backup file (its .manifest.json must sit next to it).
        file: PathBuf,
        /// Verify the backup and show what would happen; change nothing.
        #[arg(long)]
        dry_run: bool,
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
    /// Serve the HTTP API, or print its token.
    Api {
        #[command(subcommand)]
        action: Option<api_cmd::ApiAction>,
        /// Port to listen on (default: api.port).
        #[arg(long, value_name = "N")]
        port: Option<u16>,
    },
    /// List, inspect or cancel background jobs.
    Jobs {
        #[command(subcommand)]
        action: api_cmd::JobsAction,
    },
    /// Watch pages and searches for changes while the core runs.
    Monitor {
        #[command(subcommand)]
        action: monitor_cmd::MonitorAction,
    },
    /// Manage team keys and read the team listener's audit log.
    Team {
        #[command(subcommand)]
        action: team_cmd::TeamAction,
    },
    /// Inspect, build and clear the semantic (vector) index.
    Vectors {
        #[command(subcommand)]
        action: vectors_cmd::VectorsAction,
    },
    /// Build a table of entities from searches and pages.
    Dataset {
        #[command(subcommand)]
        action: dataset_cmd::DatasetAction,
    },
    /// Inspect and manage browser profiles.
    Browser {
        #[command(subcommand)]
        action: api_cmd::BrowserAction,
    },
    /// Serve the MCP interface.
    Mcp {
        #[command(subcommand)]
        action: Option<mcp_config::McpAction>,
    },
    /// Run the core: the local API socket, the background crawl, and exit when idle.
    Serve {
        /// Start the core in the background and return once it answers.
        #[arg(long)]
        detach: bool,
    },
    /// List, install and remove optional downloadable models.
    Models {
        #[command(subcommand)]
        action: models_cmd::ModelsAction,
    },
    /// Internal: isolated parse worker speaking the worker protocol on stdio.
    #[command(name = "__worker", hide = true)]
    Worker,
}

#[derive(Subcommand)]
enum GraphAction {
    /// Rebuild the link graph from every stored document.
    Rebuild,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ModeArg {
    Hybrid,
    Live,
    Local,
    Offline,
}

impl From<ModeArg> for Mode {
    fn from(value: ModeArg) -> Mode {
        match value {
            ModeArg::Hybrid => Mode::Hybrid,
            ModeArg::Live => Mode::Live,
            ModeArg::Local => Mode::Local,
            ModeArg::Offline => Mode::Offline,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum Format {
    Md,
    Text,
    Json,
}

fn main() -> ExitCode {
    // Argument parsing and the `run` future are large (one arm per command): a debug build
    // overflows Windows' 1 MiB main stack, so everything runs on a bigger one.
    std::thread::Builder::new()
        .stack_size(32 << 20)
        .spawn(real_main)
        .and_then(|handle| {
            handle
                .join()
                .map_err(|_| std::io::Error::other("main thread panicked"))
        })
        .unwrap_or_else(|error| {
            eprintln!("furrowly: {error}");
            ExitCode::from(1)
        })
}

fn real_main() -> ExitCode {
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
    // Before the runtime starts: taking it unsets systemd's `LISTEN_*` variables.
    let inherited = matches!(cli.command, Command::Serve { detach: false })
        .then(activation::take)
        .flatten();
    run_main(cli, inherited)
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
async fn run_main(cli: Cli, inherited: Option<std::net::TcpListener>) -> ExitCode {
    match run(cli, inherited).await {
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
                Some(engine_error) => {
                    // Only the public form may leave the process: the Display can carry
                    // local paths and OS text from the store, filesystem and credentials.
                    eprintln!("furrowly: {}", engine_error.public_message());
                    if let EngineError::Browser(
                        furrowly_core::browser::BrowserError::Cdp(detail)
                        | furrowly_core::browser::BrowserError::Launch(detail),
                    ) = engine_error
                    {
                        eprintln!("detail: {detail}");
                    }
                    let code = match engine_error {
                        // Invalid input and refusals (bad URL, filter, schema or selector,
                        // history off, credential URLs, bad domains) are usage errors.
                        EngineError::Url(_)
                        | EngineError::HistoryDisabled
                        | EngineError::Refused(_)
                        | EngineError::Domain(_)
                        | EngineError::InvalidFilter(_)
                        | EngineError::Extract(_)
                        | EngineError::InvalidInput(_) => 2,
                        _ => 1,
                    };
                    ExitCode::from(code)
                }
                None => {
                    eprintln!("furrowly: {error:#}");
                    ExitCode::from(1)
                }
            }
        }
    }
}

async fn run(cli: Cli, inherited: Option<std::net::TcpListener>) -> anyhow::Result<()> {
    // Commands that must not open the database (or need no config at all) run first.
    if let Command::Mcp {
        action: Some(action),
    } = &cli.command
    {
        return mcp_config::run(action);
    }
    if let Command::Secret { action } = &cli.command {
        return manage::secret(action);
    }
    // The token is printed alone: no config warning, database or log line may join it.
    if let Command::Api {
        action: Some(api_cmd::ApiAction::Token { rotate }),
        ..
    } = &cli.command
    {
        return api_cmd::token(*rotate);
    }
    let config = match Config::load(cli.config.as_deref()) {
        Ok(config) => config,
        // The doctor reports "could not run" (3) instead of an ordinary error.
        Err(error) if matches!(cli.command, Command::Doctor { .. }) => {
            eprintln!("furrowly: cannot load the configuration: {error}");
            return Err(ExitWith(3).into());
        }
        Err(error) => return Err(error.into()),
    };
    if let Command::Serve { detach } = &cli.command {
        return if *detach {
            serve::detach(&config, cli.config.as_deref()).await
        } else {
            // update_settings saves to the file this config came from.
            let path = cli.config.clone().unwrap_or_else(Config::default_path);
            serve::serve(config, path, inherited).await
        };
    }
    if let Command::Models { action } = &cli.command {
        let path = cli.config.clone().unwrap_or_else(Config::default_path);
        return models_cmd::run(action, &config, &path).await;
    }
    match &cli.command {
        Command::Service { action } => return manage::service(action, &config),
        Command::Doctor {
            deep,
            json,
            network,
            export,
        } => return ops_cmd::doctor(&config, *deep, *json, *network, export.as_deref()).await,
        Command::Restore { file, dry_run } => {
            return ops_cmd::restore(&config, file.clone(), *dry_run).await;
        }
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
    // Opens the engine itself: `team status` must still answer when the store is busy.
    if let Command::Team { action } = cli.command {
        return team_cmd::run(&config, action).await;
    }
    // Backups read the file read-only; opening the engine would migrate and write.
    if let Command::Backup { action } = cli.command {
        return ops_cmd::backup(&config, action).await;
    }
    let engine = open_engine(config.clone()).await?;
    // Long-lived server commands own the engine and shut down the browser themselves.
    match cli.command {
        Command::Api { action: None, port } => return api_cmd::api(engine, &config, port).await,
        Command::Mcp { action: None } => return mcp::serve(engine).await,
        _ => {}
    }
    let outcome: anyhow::Result<()> = async {
        match cli.command {
            Command::Search {
                query,
                mode,
                limit,
                sites,
                exclude_sites,
                days,
                from,
                to,
                lang,
                country,
                category,
                answer,
                json,
            } => {
                web_cmd::search(
                    &engine,
                    &query,
                    mode.into(),
                    limit,
                    json,
                    web_cmd::SearchOptions {
                        sites,
                        exclude_sites,
                        days,
                        from,
                        to,
                        lang,
                        country,
                        category: category.map(Into::into),
                        answer: answer.map(Into::into),
                    },
                )
                .await?
            }
            Command::Fetch {
                url,
                format,
                no_index,
                render,
                wait_for,
                screenshot,
            } => {
                let wait_for = wait_for.as_deref().map(web_cmd::wait_for_arg).transpose()?;
                web_cmd::fetch(
                    &engine,
                    &url,
                    format,
                    no_index,
                    render.into(),
                    wait_for,
                    screenshot.as_deref(),
                )
                .await?
            }
            Command::Map {
                url,
                search,
                limit,
                json,
            } => web_cmd::map(&engine, &url, search, limit, json).await?,
            Command::Extract {
                urls,
                query,
                schema,
                instructions,
                selectors,
                render,
                json,
            } => {
                web_cmd::extract(
                    &engine,
                    web_cmd::ExtractOptions {
                        urls,
                        query,
                        schema,
                        instructions,
                        selectors,
                        render: render.into(),
                        json,
                    },
                )
                .await?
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
            Command::Changes { url, since, json } => {
                manage::changes(&engine, url, since, json).await?
            }
            Command::Rule { action } => manage::rule(&engine, action).await?,
            Command::Related { url, limit, json } => {
                manage::related(&engine, &url, limit, json).await?
            }
            Command::Similar { url, limit, local } => {
                similar_cmd::similar(&engine, &url, limit, local).await?
            }
            Command::Research {
                query,
                subqueries,
                max_fetches,
                max_tokens,
                max_seconds,
                json,
            } => {
                manage::research(
                    &engine,
                    &query,
                    subqueries,
                    max_fetches,
                    max_tokens,
                    max_seconds,
                    json,
                )
                .await?
            }
            Command::Graph { action } => match action {
                GraphAction::Rebuild => manage::graph_rebuild(&engine).await?,
            },
            Command::Topic { action } => manage::topic(&engine, action).await?,
            Command::Prefs { action } => manage::prefs(&engine, action).await?,
            Command::Exclude { action } => exclude_cmd::run(&engine, action).await?,
            Command::Status { json } => {
                let status = engine.status().await?;
                let crawl = engine.crawl_status().await?;
                if json {
                    let mut value = serde_json::to_value(&status)?;
                    value["crawl"] = serde_json::to_value(&crawl)?;
                    let diag = serve::diagnostics(&config.data_dir).await;
                    value["counters"] = diag
                        .as_ref()
                        .and_then(|v| v.get("counters").cloned())
                        .unwrap_or_else(|| {
                            serde_json::to_value(furrowly_core::observability::aggregate_log(
                                &config.data_dir,
                            ))
                            .unwrap_or(serde_json::Value::Null)
                        });
                    value["provider_breakers"] = diag
                        .as_ref()
                        .and_then(|v| v.get("provider_breakers").cloned())
                        .unwrap_or(serde_json::Value::Null);
                    println!("{}", serde_json::to_string_pretty(&value)?);
                } else {
                    println!("{} documents", status.documents);
                    println!("{} passages", status.passages);
                    println!(
                        "{} MB used, {} MB budget",
                        mb(status.index_bytes()),
                        mb(status.budget_bytes)
                    );
                    if status.job_bytes > 0 {
                        println!("{} MB of job results (not counted)", mb(status.job_bytes));
                    }
                    if status.model_bytes > 0 {
                        println!("{} MB of models (not counted)", mb(status.model_bytes));
                    }
                    let r = &status.reranker;
                    if r.enabled {
                        let state = match (&r.disabled_reason, r.installed, r.running) {
                            (Some(why), _, _) => format!("disabled ({why})"),
                            (None, false, _) => "model not installed".to_owned(),
                            (None, true, true) => "running".to_owned(),
                            (None, true, false) => "idle".to_owned(),
                        };
                        println!("reranker: {state}");
                    }
                    if let Some(v) = &status.vectors {
                        println!("{}", manage::vectors_line(v));
                    }
                    manage::print_crawl_status(&crawl);
                }
            }
            Command::Docs { action } => docs_pack::docs(&engine, action).await?,
            Command::Pack { action } => docs_pack::pack(&engine, action).await?,
            Command::Api { action: None, .. } | Command::Mcp { action: None } => {
                unreachable!("dispatched above")
            }
            Command::Jobs { action } => api_cmd::jobs(&engine, action).await?,
            Command::Monitor { action } => {
                monitor_cmd::run(&engine, &config, cli.config.as_deref(), action).await?;
            }
            Command::Vectors { action } => {
                let path = cli.config.clone().unwrap_or_else(Config::default_path);
                vectors_cmd::run(&engine, &config, &path, action).await?;
            }
            Command::Dataset { action } => {
                dataset_cmd::run(&engine, &config, cli.config.as_deref(), action).await?;
            }
            Command::Browser { action } => api_cmd::browser(&engine, action).await?,
            Command::Mcp { action: Some(_) } => anyhow::bail!("dispatched before the engine opens"),
            Command::Serve { .. } => anyhow::bail!("serve is dispatched before the engine opens"),
            Command::Secret { .. }
            | Command::Doctor { .. }
            | Command::Backup { .. }
            | Command::Restore { .. }
            | Command::Service { .. }
            | Command::Models { .. }
            | Command::Team { .. } => {
                anyhow::bail!("dispatched before the engine opens")
            }
            Command::Api {
                action: Some(_), ..
            } => anyhow::bail!("the token is printed before startup"),
            Command::Worker => anyhow::bail!("__worker is dispatched before startup"),
        }
        Ok(())
    }
    .await;
    engine.browser().shutdown().await;
    outcome
}

/// The production engine. CLI integration tests point `map` and `extract` at a wiremock site
/// on loopback; debug builds only, so a release binary always uses the SSRF guard.
async fn open_engine(config: Config) -> anyhow::Result<Engine> {
    show_upgrade_progress(&config);
    #[cfg(debug_assertions)]
    {
        if std::env::var_os("FURROWLY_TEST_ALLOW_PRIVATE").is_some() {
            let mut options = furrowly_core::engine::EngineOptions {
                limits: furrowly_core::fetch::FetchLimits {
                    allow_private: true,
                    ..furrowly_core::fetch::FetchLimits::default()
                },
                ..furrowly_core::engine::EngineOptions::default()
            };
            // Opt-in: PDF and Office files parse only in the isolated `__worker` child.
            if std::env::var_os("FURROWLY_TEST_ISOLATE").is_some() {
                options.isolation =
                    furrowly_core::crawler::worker_isolation(&config, std::env::current_exe()?);
            }
            return Ok(Engine::open_with_options(config, options).await?);
        }
    }
    Ok(Engine::open(config).await?)
}

/// Upgrades an old index here, before the engine opens it, so a terminal user sees progress.
/// Only a step that runs longer than two seconds prints, and only on stderr and only on a TTY;
/// an up-to-date index is opened and closed again at once. Errors are left for the engine open.
fn show_upgrade_progress(config: &Config) {
    use std::io::{IsTerminal, Write};
    const SLOW: std::time::Duration = std::time::Duration::from_secs(2);
    let path = config.db_path();
    if !std::io::stderr().is_terminal() || !path.is_file() {
        return;
    }
    let mut started = std::time::Instant::now();
    let mut shown = false;
    let _ = furrowly_core::store::Store::open_with_progress(&path, &mut |p| {
        if p.percent == 0 {
            started = std::time::Instant::now();
        }
        if started.elapsed() > SLOW {
            eprint!(
                "\rupgrading the index (step {} of {}, {}): {}%  ",
                p.version, p.target, p.what, p.percent
            );
            shown = true;
        }
        if p.percent == 100 && shown {
            eprintln!();
            shown = false;
        }
    });
    let _ = std::io::stderr().flush();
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
