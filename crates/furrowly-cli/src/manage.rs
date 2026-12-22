//! Index management, crawl, preference, secret and service commands.

use std::fs::{File, OpenOptions, TryLockError};
use std::future::Future;
use std::io::{BufWriter, IsTerminal, Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Result, bail};
use clap::{Subcommand, ValueEnum};
use furrowly_core::config::{Config, config_dir};
use furrowly_core::crawler::{CrawlReport, RunMode};
use furrowly_core::engine::{Changes, CrawlSummary, Engine, ForgetTarget};
use furrowly_core::prefs::{Prefs, RuleAction, Topic};
use furrowly_core::secrets::{SecretKey, SecretsError, save_secret, secrets_path};
use furrowly_core::store::VectorStatus;
use furrowly_core::tools::{ToolContent, ToolError, ToolOutput, call_tool, untrusted_header};

use crate::docs_pack::clean_block;

use crate::{ExitWith, UsageError, age, mb, outcome_label, service, unix_now};

/// Pages per `crawl` call of a foreground run, so Ctrl-C can report what was done so far.
const CRAWL_BATCH: u32 = 20;
/// Most rows `inspect --domains` and `changes` list.
const LIST_LIMIT: usize = 1_000;
const CHANGES_LIMIT: usize = 100;
/// A token longer than this is not a token.
const MAX_SECRET_BYTES: u64 = 4_096;
/// Mirrors the crawler's lock file name (`crawl.lock` in the data directory).
const LOCK_FILE: &str = "crawl.lock";

#[derive(Clone, Copy, ValueEnum)]
pub enum SecretName {
    Raindrop,
    Github,
    Llm,
    Openalex,
    Brave,
    Tavily,
    Marginalia,
    Stackexchange,
}

#[derive(Subcommand)]
pub enum SecretAction {
    /// Read the token from standard input (e.g. `pbpaste | furrowly secret set raindrop`).
    Set { name: SecretName },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum RuleChoice {
    Boost,
    Lower,
    Block,
}

#[derive(Subcommand)]
pub enum RuleArg {
    /// Set a rule for a domain and its subdomains.
    Add { domain: String, action: RuleChoice },
    /// Remove a domain's rule.
    Rm { domain: String },
    /// List the rules.
    Ls,
}

#[derive(Subcommand)]
pub enum TopicAction {
    /// Results mentioning any of the terms rank higher by `weight`.
    Add {
        name: String,
        /// Comma-separated terms.
        #[arg(long, required = true, value_delimiter = ',')]
        terms: Vec<String>,
        /// Ranking weight, 0 to 3.
        #[arg(long, default_value_t = 1.5)]
        weight: f64,
    },
    Rm {
        name: String,
    },
    Ls,
}

#[derive(Subcommand)]
pub enum PrefsAction {
    /// Print rules and topics (the default).
    Show,
    /// Clear topics and access history; domain rules stay.
    Reset,
}

#[derive(Subcommand)]
pub enum ServiceAction {
    /// Run `furrowly crawl --background` on a schedule (launchd, systemd or Task Scheduler).
    Install,
    Uninstall,
    Status,
}

/// Page-derived or otherwise foreign text on one line: bidi and zero-width characters are
/// dropped and control characters become spaces.
pub fn clean(text: &str) -> String {
    furrowly_core::research::sanitize(text)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

pub(crate) fn plural(count: u64, noun: &str) -> String {
    format!("{count} {noun}{}", if count == 1 { "" } else { "s" })
}

// ---- secrets and service (no database) -------------------------------------------------------

pub fn secret(action: &SecretAction) -> Result<()> {
    let SecretAction::Set { name } = action;
    let (key, label) = match name {
        SecretName::Raindrop => (SecretKey::Raindrop, "raindrop"),
        SecretName::Github => (SecretKey::Github, "github"),
        SecretName::Llm => (SecretKey::LlmApiKey, "llm"),
        SecretName::Openalex => (SecretKey::OpenalexApiKey, "openalex"),
        SecretName::Brave => (SecretKey::Brave, "brave"),
        SecretName::Tavily => (SecretKey::Tavily, "tavily"),
        SecretName::Marginalia => (SecretKey::Marginalia, "marginalia"),
        SecretName::Stackexchange => (SecretKey::StackExchange, "stackexchange"),
    };
    if std::io::stdin().is_terminal() {
        return Err(UsageError(
            "pipe the value on standard input (for example `pbpaste | furrowly secret set \
             raindrop`); typing it here would show it on screen"
                .to_owned(),
        )
        .into());
    }
    let mut buffer = Vec::new();
    std::io::stdin()
        .lock()
        .take(MAX_SECRET_BYTES + 1)
        .read_to_end(&mut buffer)?;
    let text = String::from_utf8(buffer)
        .map_err(|_| UsageError("the input is not valid UTF-8".to_owned()))?;
    // One trailing newline is the terminator of `echo` and `pbpaste`, not part of the value.
    let value = text.strip_suffix('\n').unwrap_or(&text);
    let value = value.strip_suffix('\r').unwrap_or(value);
    if text.len() as u64 > MAX_SECRET_BYTES {
        return Err(UsageError("the input is too long".to_owned()).into());
    }
    if value.is_empty() {
        return Err(UsageError("the input is empty".to_owned()).into());
    }
    if value.chars().any(char::is_control) {
        return Err(UsageError("the input contains control characters".to_owned()).into());
    }
    save_secret(&secrets_path(&config_dir()), key, value).map_err(|error| match error {
        SecretsError::Empty | SecretsError::InvalidToken(_) => {
            anyhow::Error::from(UsageError(error.to_string()))
        }
        other => anyhow::Error::from(other),
    })?;
    println!("saved {label} token");
    Ok(())
}

pub fn service(action: &ServiceAction, config: &Config) -> Result<()> {
    let message = match action {
        ServiceAction::Install => service::install(
            config.crawl.background_interval_mins,
            &config.data_dir,
            config.api.port,
        )?,
        ServiceAction::Uninstall => service::uninstall()?,
        ServiceAction::Status => service::status()?,
    };
    println!("{message}");
    Ok(())
}

// ---- crawl -----------------------------------------------------------------------------------

/// True when another process holds `crawl.lock`. The lock is released again at once: the
/// crawler takes it for the whole run itself, so this only decides whether to start at all.
pub fn crawl_lock_held(config: &Config) -> Result<bool> {
    std::fs::create_dir_all(&config.data_dir)?;
    let file: File = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(config.data_dir.join(LOCK_FILE))?;
    match file.try_lock() {
        Ok(()) => Ok(false),
        Err(TryLockError::WouldBlock) => Ok(true),
        Err(TryLockError::Error(error)) => Err(error.into()),
    }
}

pub async fn crawl(
    engine: &Engine,
    config: &Config,
    background: bool,
    max_pages: Option<u32>,
    json: bool,
) -> Result<()> {
    if !background {
        return crawl_foreground(engine, max_pages, json).await;
    }
    let max_runtime = Duration::from_secs(u64::from(config.crawl.background_max_runtime_mins) * 60);
    let report = engine.crawl(RunMode::Background { max_runtime }).await?;
    if report.another_crawler_active {
        eprintln!("already running");
        return Ok(());
    }
    print_report(&report, json, false)
}

/// A foreground crawl in batches of pages. Ctrl-C prints what the finished batches did and
/// exits 130; the batch in flight is abandoned (its leases expire and the URLs are retried).
pub async fn crawl_foreground(engine: &Engine, max_pages: Option<u32>, json: bool) -> Result<()> {
    eprintln!("crawling; Ctrl-C stops and prints what was done");
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            // No signal handler available: never treat that as an interrupt.
            std::future::pending::<()>().await;
        }
    };
    let (report, interrupted) = crawl_batches(engine, max_pages, ctrl_c).await?;
    if report.another_crawler_active {
        eprintln!("already running");
        return Ok(());
    }
    print_report(&report, json, interrupted)?;
    if interrupted {
        eprintln!("interrupted: the report covers the finished batches");
        return Err(ExitWith(130).into());
    }
    Ok(())
}

/// Runs foreground crawls until nothing is left, `max_pages` are fetched or `cancel` resolves.
async fn crawl_batches(
    engine: &Engine,
    max_pages: Option<u32>,
    cancel: impl Future<Output = ()>,
) -> Result<(CrawlReport, bool)> {
    tokio::pin!(cancel);
    let mut total = CrawlReport::default();
    loop {
        let batch = match max_pages {
            Some(max) if total.fetched >= max => break,
            Some(max) => (max - total.fetched).min(CRAWL_BATCH),
            None => CRAWL_BATCH,
        };
        let mode = RunMode::Foreground {
            wait_for_due: true,
            max_pages: Some(batch),
        };
        let part = tokio::select! {
            biased;
            () = &mut cancel => return Ok((total, true)),
            part = engine.crawl(mode) => part?,
        };
        let done = part.fetched == 0
            || part.another_crawler_active
            || part.paused.is_some()
            || part.budget_exhausted;
        if part.fetched > 0 {
            eprintln!("progress: {} pages fetched", total.fetched + part.fetched);
        }
        merge(&mut total, part);
        if done {
            break;
        }
    }
    Ok((total, false))
}

fn merge(total: &mut CrawlReport, part: CrawlReport) {
    total.fetched += part.fetched;
    total.indexed += part.indexed;
    total.not_modified += part.not_modified;
    total.changed += part.changed;
    total.failed += part.failed;
    total.skipped += part.skipped;
    total.deferred += part.deferred;
    total.bytes += part.bytes;
    total.budget_exhausted |= part.budget_exhausted;
    total.another_crawler_active |= part.another_crawler_active;
    total.paused = part.paused.or(total.paused);
    total.eviction = part.eviction.or(total.eviction.take());
    // The crawler caps its own list; keep the first few across batches.
    for error in part.errors {
        if total.errors.len() < 20 {
            total.errors.push(error);
        }
    }
}

fn print_report(report: &CrawlReport, json: bool, interrupted: bool) -> Result<()> {
    if json {
        let mut value = serde_json::to_value(report)?;
        value["interrupted"] = interrupted.into();
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    println!(
        "fetched {} · indexed {} · unchanged {} · changed {} · failed {} · skipped {} · \
         deferred {} · {} bytes",
        report.fetched,
        report.indexed,
        report.not_modified,
        report.changed,
        report.failed,
        report.skipped,
        report.deferred,
        report.bytes
    );
    if let Some(reason) = report.paused {
        println!("paused: {}", serde_json::to_value(reason)?);
    }
    if report.budget_exhausted {
        println!("the daily bandwidth allowance is used up; the rest waits for tomorrow");
    }
    for error in &report.errors {
        println!("error: {}", clean(error));
    }
    Ok(())
}

/// The `furrowly status` line for the semantic index.
pub fn vectors_line(v: &VectorStatus) -> String {
    format!(
        "vectors: {} docs, {:.1} MB, backlog {}, {}",
        v.docs,
        v.bytes as f64 / 1_000_000.0,
        v.backlog,
        v.state
    )
}

pub fn print_crawl_status(crawl: &CrawlSummary) {
    let f = &crawl.frontier;
    println!(
        "crawl: {} queued ({} due, {} leased) across {}",
        f.queued,
        f.due,
        f.leased,
        plural(f.hosts, "host")
    );
    println!(
        "bandwidth today: {} MB of {} MB",
        mb(crawl.bandwidth_today),
        mb(crawl.daily_cap)
    );
    println!(
        "{}, {}, {} pinned",
        plural(crawl.feeds, "feed"),
        plural(crawl.snapshots, "snapshot"),
        crawl.pinned
    );
}

// ---- indexing and removal --------------------------------------------------------------------

pub async fn index(
    engine: &Engine,
    url: Option<String>,
    domain: Option<String>,
    pin: bool,
    max_pages: Option<u32>,
    depth: Option<u8>,
) -> Result<()> {
    match (url, domain) {
        (None, Some(domain)) => {
            let seed = engine.index_domain(&domain, max_pages, depth).await?;
            println!(
                "approved {}: {} registered, {} queued; run `furrowly crawl` to fetch pages",
                clean(domain.trim()),
                plural(u64::from(seed.sitemaps), "sitemap"),
                plural(u64::from(seed.enqueued), "seed URL"),
            );
        }
        (Some(_), None) if max_pages.is_some() || depth.is_some() => {
            return Err(UsageError("--max-pages and --depth go with --domain".to_owned()).into());
        }
        (Some(url), None) if pin => self::pin(engine, &url, true).await?,
        (Some(url), None) => {
            let outcome = engine.index_url(&url).await?;
            println!("{}", outcome_label(&outcome));
            if let furrowly_core::engine::IndexOutcome::Skipped(reason) = &outcome
                && reason != "robots.txt"
                && !reason.contains("excluded")
                && !reason.contains("not a")
            {
                return Err(ExitWith(1).into());
            }
        }
        _ => return Err(UsageError("give a URL or --domain".to_owned()).into()),
    }
    Ok(())
}

pub async fn pin(engine: &Engine, url: &str, pinned: bool) -> Result<()> {
    if !pinned {
        if engine.pin(url, false).await? {
            println!("unpinned");
            return Ok(());
        }
        bail!("not found: that page is not in the index");
    }
    use furrowly_core::engine::IndexOutcome;
    match engine.pin_with_outcome(url).await? {
        IndexOutcome::Indexed => {
            println!("pinned");
            Ok(())
        }
        IndexOutcome::Skipped(reason) => bail!("not pinned: {reason}"),
        IndexOutcome::Disabled => bail!("not pinned: indexing is disabled"),
    }
}

pub async fn forget(
    engine: &Engine,
    url: Option<String>,
    domain: Option<String>,
    history: bool,
) -> Result<()> {
    let (target, from) = match (url, domain, history) {
        (Some(url), None, false) => (ForgetTarget::Url(url), String::new()),
        (None, Some(domain), false) => {
            let from = format!(" from {}", clean(domain.trim()));
            (ForgetTarget::Domain(domain), from)
        }
        (None, None, true) => (ForgetTarget::AllHistory, " from browser history".to_owned()),
        _ => {
            return Err(
                UsageError("give exactly one of a URL, --domain or --history".to_owned()).into(),
            );
        }
    };
    let single = matches!(target, ForgetTarget::Url(_));
    let removed = engine.forget(target).await?;
    if single && removed == 0 {
        bail!("not found: that page is not in the index");
    }
    println!("forgot {}{from}", plural(removed, "document"));
    Ok(())
}

pub async fn export(engine: &Engine, out: Option<PathBuf>) -> Result<()> {
    let written = match out {
        Some(path) => {
            let mut writer = BufWriter::new(create_private(&path)?);
            let written = engine.export(&mut writer).await?;
            writer.flush()?;
            written
        }
        None => {
            let mut writer = BufWriter::new(std::io::stdout());
            let written = engine.export(&mut writer).await?;
            writer.flush()?;
            written
        }
    };
    eprintln!("exported {}", plural(written, "document"));
    Ok(())
}

/// The export holds the user's reading history, so the file is private to them.
fn create_private(path: &std::path::Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    // The mode above only applies to a file this call creates: tighten an existing one too.
    #[cfg(unix)]
    if file.metadata()?.is_file() {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

// ---- inspection ------------------------------------------------------------------------------

/// One page's outbound links, backlinks and co-cited pages, as the MCP tool reports them.
pub async fn related(engine: &Engine, url: &str, limit: usize, json: bool) -> Result<()> {
    let output = call_tool(
        engine,
        "related_pages",
        serde_json::json!({"url": url, "limit": limit}),
    )
    .await
    .map_err(|error| match error {
        ToolError::InvalidArgs(message) => anyhow::Error::from(UsageError(message)),
        other => anyhow::anyhow!(other.to_string()),
    })?;
    let text = first_text(&output);
    if json {
        println!("{text}");
        return Ok(());
    }
    let (header, _) = text.split_once("\n\n").unwrap_or((text, ""));
    println!("{header}");
    println!();
    let page = &output.structured;
    if page["indexed"].as_bool() == Some(true) {
        println!("{} (indexed)", page["url"].as_str().unwrap_or(url));
        let no_links = ["outbound", "inbound", "cocited"]
            .iter()
            .all(|key| page[key].as_array().is_none_or(Vec::is_empty));
        if no_links {
            println!(
                "no links recorded; run 'furrowly graph rebuild' if this page was indexed before link tracking."
            );
        }
    } else {
        println!("{} (not indexed)", page["url"].as_str().unwrap_or(url));
    }
    for (label, key) in [("Outbound", "outbound"), ("Inbound", "inbound")] {
        let links = page[key].as_array().map(Vec::as_slice).unwrap_or_default();
        if links.is_empty() {
            continue;
        }
        println!("\n{label} ({}):", links.len());
        for link in links {
            println!(
                "  {}  {}  [{}]",
                link["url"].as_str().unwrap_or_default(),
                link["title"].as_str().unwrap_or("not indexed"),
                link["anchor"].as_str().unwrap_or_default()
            );
        }
    }
    let cocited = page["cocited"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    if !cocited.is_empty() {
        println!("\nCo-cited ({}):", cocited.len());
        for entry in cocited {
            println!(
                "  {}  {}  (shared citers: {})",
                entry["url"].as_str().unwrap_or_default(),
                entry["title"].as_str().unwrap_or("not indexed"),
                entry["shared_citers"]
            );
        }
    }
    Ok(())
}

/// Gather sources, passages and comparisons for a question, as the MCP tool reports them.
pub async fn research(
    engine: &Engine,
    query: &str,
    subqueries: Vec<String>,
    max_fetches: usize,
    max_tokens: usize,
    max_seconds: u64,
    json: bool,
) -> Result<()> {
    let output = call_tool(
        engine,
        "research",
        serde_json::json!({
            "query": query,
            "subqueries": subqueries,
            "max_fetches": max_fetches,
            "max_tokens": max_tokens,
            "max_seconds": max_seconds,
        }),
    )
    .await
    .map_err(|error| match error {
        ToolError::InvalidArgs(message) => anyhow::Error::from(UsageError(message)),
        other => anyhow::anyhow!(other.to_string()),
    })?;
    let text = first_text(&output);
    if json {
        println!("{text}");
        return Ok(());
    }
    let (header, _) = text.split_once("\n\n").unwrap_or((text, ""));
    println!("{header}");
    println!();
    let bundle = &output.structured;
    let empty: Vec<serde_json::Value> = Vec::new();
    let sources = bundle["sources"].as_array().unwrap_or(&empty);
    for source in sources {
        println!(
            "{}  {}  {}  {}",
            source["id"].as_str().unwrap_or_default(),
            status_text(&source["status"]),
            source["url"].as_str().unwrap_or_default(),
            source["title"].as_str().unwrap_or_default()
        );
    }
    let passages = bundle["passages"].as_array().unwrap_or(&empty);
    for source in sources {
        let id = source["id"].as_str().unwrap_or_default();
        let mut group = passages
            .iter()
            .filter(|passage| passage["source"].as_str() == Some(id));
        let Some(first) = group.next() else { continue };
        println!("\nPassages from {id}:");
        for passage in std::iter::once(first).chain(group) {
            println!("  {}", passage["text"].as_str().unwrap_or_default());
        }
    }
    let comparisons = bundle["comparisons"].as_array().unwrap_or(&empty);
    if !comparisons.is_empty() {
        println!(
            "\nComparisons: {}",
            bundle["comparison_note"].as_str().unwrap_or_default()
        );
        for comparison in comparisons {
            println!(
                "  {}  {} vs {}  {}",
                comparison["kind"].as_str().unwrap_or_default(),
                comparison["a"]["source"].as_str().unwrap_or_default(),
                comparison["b"]["source"].as_str().unwrap_or_default(),
                comparison["detail"].as_str().unwrap_or_default()
            );
        }
    }
    let used = &bundle["used"];
    println!(
        "\nused: searches {}, fetches {}, elapsed_ms {}, est_tokens {}",
        used["searches"], used["fetches"], used["elapsed_ms"], used["est_tokens"]
    );
    let limits: Vec<&str> = bundle["limits_hit"]
        .as_array()
        .map(|limits| limits.iter().filter_map(|limit| limit.as_str()).collect())
        .unwrap_or_default();
    if limits.is_empty() {
        println!("limits_hit: none");
    } else {
        println!("limits_hit: {}", limits.join(", "));
    }
    Ok(())
}

/// A source status: a plain word, or `failed: message`.
fn status_text(status: &serde_json::Value) -> String {
    if let Some(word) = status.as_str() {
        return word.to_owned();
    }
    match status["failed"].as_str() {
        Some(message) => format!("failed: {message}"),
        None => "unknown".to_owned(),
    }
}

/// The one text block a tool result carries.
fn first_text(output: &ToolOutput) -> &str {
    output
        .content
        .first()
        .and_then(|content| match content {
            ToolContent::Text(text) => Some(text.as_str()),
            ToolContent::Image { .. } => None,
        })
        .unwrap_or_default()
}

/// Rebuild the link graph from every stored document.
pub async fn graph_rebuild(engine: &Engine) -> Result<()> {
    let links = engine.rebuild_links().await?;
    let documents = engine.status().await?.documents;
    println!("Rebuilt {links} links from {documents} documents");
    Ok(())
}

pub async fn inspect(
    engine: &Engine,
    url: Option<String>,
    domains: bool,
    json: bool,
) -> Result<()> {
    if domains {
        let list = engine.domains(LIST_LIMIT, 0).await?;
        if json {
            println!("{}", serde_json::to_string_pretty(&list)?);
        } else if list.is_empty() {
            println!("No domains");
        }
        for d in list.iter().filter(|_| !json) {
            let mut line = format!(
                "{}  {}  {} bytes  {} queued",
                clean(&d.host),
                plural(d.documents, "document"),
                d.bytes,
                d.queued
            );
            if d.approved {
                line.push_str("  approved");
            }
            if let Some(rule) = d.rule {
                line.push_str(&format!("  rule: {}", rule_name(rule)));
            }
            println!("{line}");
        }
        return Ok(());
    }
    let Some(url) = url else {
        return Err(UsageError("give a URL or --domains".to_owned()).into());
    };
    let Some(found) = engine.inspect(&url).await? else {
        bail!("not in the index: nothing is stored for that URL");
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&found)?);
        return Ok(());
    }
    let doc = &found.doc;
    println!("{}", doc.url);
    println!("title: {}", clean(&doc.title));
    println!("source: {}", doc.source.as_str());
    println!("fetched: {}", age(Some(doc.fetched_at)));
    println!("pinned: {}", if doc.pinned { "yes" } else { "no" });
    println!(
        "status: {} ({} failures), {} bytes",
        doc.crawl_status.as_str(),
        doc.fail_count,
        doc.bytes
    );
    if let Some(at) = doc.changed_at {
        println!("changed: {}", age(Some(at)));
    }
    println!("snapshots: {}", found.snapshots.len());
    println!(
        "queued for refetch: {}",
        if found.queued { "yes" } else { "no" }
    );
    Ok(())
}

pub async fn changes(
    engine: &Engine,
    url: Option<String>,
    since: Option<String>,
    json: bool,
) -> Result<()> {
    let since = since
        .map(|text| parse_since(&text).map(|secs| unix_now().saturating_sub(secs)))
        .transpose()?;
    match engine.changes(url.as_deref(), since, CHANGES_LIMIT).await? {
        Changes::Diff(Some(diff)) if json => println!("{}", serde_json::to_string_pretty(&diff)?),
        Changes::Diff(Some(diff)) => {
            println!(
                "{}\n\n{}",
                untrusted_header(&diff.url, diff.to_fetched_at),
                clean_block(&diff.unified)
            );
            println!("+{} -{}", diff.added_lines, diff.removed_lines);
        }
        Changes::Diff(None) if json => println!("null"),
        Changes::Diff(None) => println!("No changes recorded for that page"),
        Changes::List(list) if json => println!("{}", serde_json::to_string_pretty(&list)?),
        Changes::List(list) if list.is_empty() => println!("No changes"),
        Changes::List(list) => {
            for doc in list {
                println!(
                    "{}  {}  {}  ({})",
                    age(Some(doc.changed_at)),
                    doc.url,
                    clean(&doc.title),
                    plural(u64::from(doc.snapshots), "snapshot")
                );
            }
        }
    }
    Ok(())
}

/// `30m`, `24h` or `7d` as seconds. Anything else is a usage error.
pub fn parse_since(text: &str) -> Result<i64, UsageError> {
    let bad = || {
        UsageError(format!(
            "invalid --since {text:?}: use a number then m, h or d (30m, 24h, 7d)"
        ))
    };
    let unit = text.chars().last().ok_or_else(bad)?;
    let digits = &text[..text.len() - unit.len_utf8()];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    let count: i64 = digits.parse().map_err(|_| bad())?;
    let unit_secs = match unit {
        'm' => 60,
        'h' => 3_600,
        'd' => 86_400,
        _ => return Err(bad()),
    };
    match count.checked_mul(unit_secs) {
        Some(secs) if secs > 0 => Ok(secs),
        _ => Err(bad()),
    }
}

// ---- preferences -----------------------------------------------------------------------------

fn rule_name(action: RuleAction) -> String {
    format!("{action:?}").to_ascii_lowercase()
}

pub async fn rule(engine: &Engine, action: RuleArg) -> Result<()> {
    match action {
        RuleArg::Add { domain, action } => {
            let domain = domain_arg(&domain)?;
            let action = match action {
                RuleChoice::Boost => RuleAction::Boost,
                RuleChoice::Lower => RuleAction::Lower,
                RuleChoice::Block => RuleAction::Block,
            };
            engine.set_rule(&domain, action).await?;
            println!("{} {domain}", rule_name(action));
        }
        RuleArg::Rm { domain } => {
            if !engine.remove_rule(&domain_arg(&domain)?).await? {
                bail!("not found: no rule for that domain");
            }
            println!("removed rule");
        }
        RuleArg::Ls => print_rules(&engine.prefs().await?),
    }
    Ok(())
}

/// A bare lower-case host name, as rules store it.
fn domain_arg(text: &str) -> Result<String, UsageError> {
    let domain = text.trim().trim_end_matches('.').to_ascii_lowercase();
    if domain.is_empty() || domain.contains(|c: char| c.is_whitespace() || c == '/' || c == '@') {
        return Err(UsageError("give a domain such as example.com".to_owned()));
    }
    Ok(domain)
}

pub async fn topic(engine: &Engine, action: TopicAction) -> Result<()> {
    match action {
        TopicAction::Add {
            name,
            terms,
            weight,
        } => {
            let terms: Vec<String> = terms
                .iter()
                .map(|term| term.trim().to_owned())
                .filter(|term| !term.is_empty())
                .collect();
            if name.trim().is_empty() || terms.is_empty() || !weight.is_finite() {
                return Err(UsageError(
                    "give a topic name, at least one term and a finite weight".to_owned(),
                )
                .into());
            }
            engine
                .set_topic(Topic {
                    name: name.trim().to_owned(),
                    terms,
                    weight,
                })
                .await?;
            println!("saved topic");
        }
        TopicAction::Rm { name } => {
            if !engine.remove_topic(name.trim()).await? {
                bail!("not found: no such topic");
            }
            println!("removed topic");
        }
        TopicAction::Ls => print_topics(&engine.prefs().await?),
    }
    Ok(())
}

pub async fn prefs(engine: &Engine, action: Option<PrefsAction>) -> Result<()> {
    match action.unwrap_or(PrefsAction::Show) {
        PrefsAction::Show => {
            let prefs = engine.prefs().await?;
            println!(
                "personalized ranking: {}",
                if prefs.personalize { "on" } else { "off" }
            );
            print_rules(&prefs);
            print_topics(&prefs);
        }
        PrefsAction::Reset => {
            engine.reset_prefs().await?;
            println!("preferences reset: topics and access history cleared, domain rules kept");
        }
    }
    Ok(())
}

fn print_rules(prefs: &Prefs) {
    if prefs.rules.is_empty() {
        println!("No rules");
    }
    for rule in &prefs.rules {
        println!("{}  {}", clean(&rule.domain), rule_name(rule.action));
    }
}

fn print_topics(prefs: &Prefs) {
    if prefs.topics.is_empty() {
        println!("No topics");
    }
    for topic in &prefs.topics {
        println!(
            "{}: {} (weight {})",
            clean(&topic.name),
            clean(&topic.terms.join(", ")),
            topic.weight
        );
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    #[test]
    fn an_existing_export_file_is_made_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("export.jsonl");
        std::fs::write(&path, "old").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let _ = super::create_private(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    use super::*;

    #[test]
    fn vectors_line_reads_like_the_other_status_lines() {
        let v = VectorStatus {
            model: "m".into(),
            docs: 1234,
            bytes: 4_382_720,
            backlog: 7,
            state: "idle".into(),
            ready: 0,
            failed: 0,
        };
        assert_eq!(
            vectors_line(&v),
            "vectors: 1234 docs, 4.4 MB, backlog 7, idle"
        );
    }

    #[test]
    fn since_units() {
        assert_eq!(parse_since("30m").unwrap(), 1_800);
        assert_eq!(parse_since("24h").unwrap(), 86_400);
        assert_eq!(parse_since("7d").unwrap(), 604_800);
    }

    #[test]
    fn since_rejects_bad_input() {
        for bad in [
            "",
            "m",
            "7",
            "0d",
            "-1d",
            "1.5h",
            "7w",
            "１d",
            "9999999999999999999999d",
            "d7",
        ] {
            assert!(parse_since(bad).is_err(), "{bad:?}");
        }
        // Overflow in the multiplication, not the parse.
        assert!(parse_since("9223372036854775807d").is_err());
    }

    #[test]
    fn clean_strips_control_characters() {
        assert_eq!(clean("a\u{1b}[31mb\nc"), "a[31mb c");
    }

    #[test]
    fn merge_adds_counts_and_keeps_flags() {
        let mut total = CrawlReport {
            fetched: 2,
            errors: vec!["a".to_owned()],
            ..CrawlReport::default()
        };
        let part = CrawlReport {
            fetched: 3,
            failed: 1,
            budget_exhausted: true,
            errors: vec!["b".to_owned()],
            ..CrawlReport::default()
        };
        merge(&mut total, part);
        assert_eq!((total.fetched, total.failed), (5, 1));
        assert!(total.budget_exhausted);
        assert_eq!(total.errors, ["a", "b"]);
    }

    #[test]
    fn domain_arg_normalizes_and_refuses_urls() {
        assert_eq!(domain_arg(" Example.COM. ").unwrap(), "example.com");
        assert!(domain_arg("https://example.com/x").is_err());
        assert!(domain_arg("").is_err());
        assert!(domain_arg("user@example.com").is_err());
    }

    #[tokio::test]
    async fn interrupt_returns_partial_report() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        let engine = Engine::open(config).await.unwrap();
        // Already cancelled: nothing runs and the run reports it was interrupted.
        let (report, interrupted) = crawl_batches(&engine, None, std::future::ready(()))
            .await
            .unwrap();
        assert!(interrupted);
        assert_eq!(report.fetched, 0);
        // Not cancelled, empty index: ends by itself.
        let (_, interrupted) = crawl_batches(&engine, Some(5), std::future::pending())
            .await
            .unwrap();
        assert!(!interrupted);
    }
}
