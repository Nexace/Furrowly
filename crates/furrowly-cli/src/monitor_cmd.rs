//! `furrowly monitor`: watch a page or a search on a schedule. The checks themselves run in
//! the core (`furrowly serve`); these commands edit and read the monitor list and can run
//! checks by hand.

use std::path::Path;

use anyhow::{Result, bail};
use clap::{Args, Subcommand};
use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineError};
use furrowly_core::jobs::webhook::WebhookTarget;
use furrowly_core::monitor::MonitorError;
use furrowly_core::monitor::runner::{CheckReport, check_due_once};
use furrowly_core::monitor::store::{Monitor, MonitorEvent, MonitorSpec, Owner};
use furrowly_core::research::sanitize;
use furrowly_core::scrape::RenderMode;
use furrowly_core::urlnorm::Url;
use serde_json::{Value, json};

use crate::manage::{clean, parse_since};
use crate::web_cmd::RenderArg;
use crate::{UsageError, age, serve, unix_now};

/// Shortest allowed interval between checks.
const MIN_EVERY_SECS: i64 = 900;
/// Events `monitor log` shows.
const LOG_LIMIT: usize = 50;

#[derive(Subcommand)]
pub enum MonitorAction {
    /// Watch a page (or a search with --query) for changes.
    Add(AddArgs),
    /// List monitors.
    List,
    /// Remove a monitor and its events.
    Rm { id: String },
    /// Show recent monitor events.
    Log {
        /// Only this monitor.
        id: Option<String>,
        /// Only events newer than this (30m, 24h, 7d).
        #[arg(long, value_name = "AGE")]
        since: Option<String>,
        /// Print as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Check one monitor now, or run every due check once and exit.
    ///
    /// `check <id>` takes no lock, so it can overlap a running core's own check of the same
    /// monitor and record a duplicate event.
    Check {
        /// The monitor to check.
        #[arg(required_unless_present = "due", conflicts_with = "due")]
        id: Option<String>,
        /// Run all due checks once (refused while a core is running monitors).
        #[arg(long)]
        due: bool,
    },
}

#[derive(Args)]
pub struct AddArgs {
    /// Page to watch (http or https).
    #[arg(required_unless_present = "query", conflicts_with = "query")]
    url: Option<String>,
    /// Watch the results of this search instead of a page.
    #[arg(long, value_name = "Q")]
    query: Option<String>,
    /// CSS selector that limits the watch to part of the page.
    #[arg(long, value_name = "CSS")]
    selector: Option<String>,
    /// Time between checks: 15m, 1h, 6h, 1d or 7d (minimum 15m, default 1h).
    #[arg(long, value_name = "DURATION")]
    every: Option<String>,
    /// Ignore changes smaller than this many characters.
    #[arg(long, value_name = "N")]
    min_change: Option<usize>,
    /// Regular expression for lines to ignore (repeatable).
    #[arg(long, value_name = "RE")]
    ignore: Vec<String>,
    /// POST each change to this URL.
    #[arg(long, value_name = "URL")]
    webhook: Option<String>,
    /// No desktop notification for this monitor.
    #[arg(long)]
    no_desktop: bool,
    /// Render JavaScript: auto, never (default) or always.
    #[arg(long, value_enum)]
    render: Option<RenderArg>,
}

/// `15m`, `1h`, `6h`, `1d` or `7d` as seconds, at least 15 minutes.
fn parse_every(text: &str) -> Result<u64, UsageError> {
    match parse_since(text) {
        Ok(secs) if secs >= MIN_EVERY_SECS => Ok(secs.unsigned_abs()),
        _ => Err(UsageError(format!(
            "invalid --every {text:?}: use a number then m, h or d (15m, 1h, 1d); minimum is 15m"
        ))),
    }
}

fn spec(args: AddArgs) -> Result<MonitorSpec> {
    let webhook = args
        .webhook
        .map(|text| {
            let url = Url::parse(&text)
                .map_err(|_| UsageError("invalid --webhook: not a URL".to_owned()))?;
            Ok::<_, UsageError>(WebhookTarget {
                url,
                headers: Default::default(),
                metadata: Value::Null,
                events: Vec::new(),
                remote: false,
            })
        })
        .transpose()?;
    Ok(MonitorSpec {
        url: args.url,
        selector: args.selector,
        query: args.query,
        filters: Default::default(),
        render: args.render.map_or(RenderMode::Never, Into::into),
        interval_secs: args.every.as_deref().map(parse_every).transpose()?,
        min_change_chars: args.min_change,
        ignore: args.ignore,
        notify_desktop: args.no_desktop.then_some(false),
        webhook,
    })
}

pub async fn run(
    engine: &Engine,
    config: &Config,
    config_arg: Option<&Path>,
    action: MonitorAction,
) -> Result<()> {
    match action {
        MonitorAction::Add(args) => add(engine, config, config_arg, args).await,
        MonitorAction::List => list(engine).await,
        MonitorAction::Rm { id } => {
            if !engine.remove_monitor(&id, Owner::All).await? {
                bail!("not found: no such monitor");
            }
            println!("Removed monitor {id}");
            Ok(())
        }
        MonitorAction::Log { id, since, json } => log(engine, id, since, json).await,
        MonitorAction::Check { id: Some(id), .. } => {
            print_report(&engine.check_monitor(&id).await?);
            Ok(())
        }
        MonitorAction::Check { id: None, .. } => check_due(engine).await,
    }
}

async fn add(
    engine: &Engine,
    config: &Config,
    config_arg: Option<&Path>,
    args: AddArgs,
) -> Result<()> {
    let monitor = engine.add_monitor(spec(args)?, None).await?;
    println!(
        "Added monitor {} ({}, every {})",
        monitor.id,
        target(&monitor),
        interval(monitor.interval_secs)
    );
    println!("Monitors run while the Furrowly core is running (furrowly serve).");
    if !config.http_enabled {
        eprintln!(
            "warning: the HTTP side is off in the config (http_enabled = false); the core runs monitors only while it is on"
        );
    }
    #[cfg(debug_assertions)]
    {
        // Tests must not leave a core behind.
        if std::env::var_os("FURROWLY_TEST_NO_DETACH").is_some() {
            return Ok(());
        }
    }
    let started = serve::detach(config, config_arg).await;
    if started.is_err() {
        eprintln!(
            "warning: no core is running, so this monitor is not checked until you run \"furrowly serve\""
        );
    }
    started
}

async fn list(engine: &Engine) -> Result<()> {
    let monitors = engine.monitors(Owner::All).await?;
    if monitors.is_empty() {
        println!("No monitors");
        return Ok(());
    }
    for m in &monitors {
        let state = match (m.enabled, m.fail_count) {
            (false, _) => "disabled".to_owned(),
            (true, 0) => "ok".to_owned(),
            (true, n) => match &m.last_error {
                Some(error) => format!("failing ({n}: {})", clean(&sanitize(error))),
                None => format!("failing ({n})"),
            },
        };
        let last = m.last_check_at.map_or("never checked".to_owned(), |at| {
            format!("checked {}", age(Some(at)))
        });
        println!(
            "{}  {}  every {}  {state}  {last}",
            m.id,
            target(m),
            interval(m.interval_secs)
        );
    }
    Ok(())
}

async fn log(engine: &Engine, id: Option<String>, since: Option<String>, json: bool) -> Result<()> {
    let since = since
        .map(|text| parse_since(&text).map(|secs| unix_now().saturating_sub(secs)))
        .transpose()?;
    let events = engine
        .monitor_events(id.as_deref(), Owner::All, since, LOG_LIMIT)
        .await?;
    if json {
        let values: Vec<Value> = events.iter().map(event_json).collect();
        println!("{}", serde_json::to_string_pretty(&values)?);
        return Ok(());
    }
    if events.is_empty() {
        println!("No events");
    }
    for e in &events {
        println!(
            "{}  {}  {}  {}",
            e.monitor_id,
            e.kind.as_str(),
            age(Some(e.at)),
            clean(&sanitize(&e.summary))
        );
    }
    Ok(())
}

/// Event text comes from pages: it is sanitized before it leaves the process.
fn event_json(e: &MonitorEvent) -> Value {
    json!({
        "id": e.id,
        "monitor_id": e.monitor_id,
        "at": e.at,
        "kind": e.kind.as_str(),
        "summary": sanitize(&e.summary),
        "added": e.added,
        "removed": e.removed,
        "diff": e.diff.as_deref().map(sanitize),
    })
}

async fn check_due(engine: &Engine) -> Result<()> {
    let reports = match check_due_once(engine).await {
        Ok(reports) => reports,
        Err(MonitorError::AlreadyRunning) => {
            return Err(UsageError(
                "a running Furrowly core is already checking monitors; use \"furrowly monitor check <id>\" to check one now"
                    .to_owned(),
            )
            .into());
        }
        // Through the engine error so only its public message leaves the process.
        Err(MonitorError::Store(error)) => return Err(EngineError::Store(error).into()),
        Err(error) => bail!("{error}"),
    };
    if reports.is_empty() {
        println!("No monitors due");
    }
    reports.iter().for_each(print_report);
    Ok(())
}

fn print_report(report: &CheckReport) {
    match &report.reason {
        Some(reason) => println!(
            "{}  {}  {}",
            report.monitor_id,
            report.verdict,
            clean(&sanitize(reason))
        ),
        None => println!("{}  {}", report.monitor_id, report.verdict),
    }
}

/// What a monitor watches, on one line.
fn target(m: &Monitor) -> String {
    match (&m.url, &m.query) {
        (Some(url), _) => clean(&sanitize(url.as_str())),
        (None, Some(query)) => format!("search \"{}\"", clean(&sanitize(query))),
        (None, None) => "unknown".to_owned(),
    }
}

/// Seconds as the largest whole unit: `1d`, `6h`, `15m`.
fn interval(secs: u64) -> String {
    match secs {
        s if s % 86_400 == 0 => format!("{}d", s / 86_400),
        s if s % 3_600 == 0 => format!("{}h", s / 3_600),
        s if s % 60 == 0 => format!("{}m", s / 60),
        s => format!("{s}s"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_parsing() {
        assert_eq!(parse_every("15m").unwrap(), 900);
        assert_eq!(parse_every("1h").unwrap(), 3_600);
        assert_eq!(parse_every("6h").unwrap(), 21_600);
        assert_eq!(parse_every("1d").unwrap(), 86_400);
        assert_eq!(parse_every("7d").unwrap(), 604_800);
        for bad in ["10s", "14m", "0d", "", "1w", "-1h"] {
            let error = parse_every(bad).unwrap_err().to_string();
            assert!(error.contains("minimum is 15m"), "{bad}: {error}");
        }
    }

    #[test]
    fn interval_uses_the_largest_whole_unit() {
        assert_eq!(interval(900), "15m");
        assert_eq!(interval(21_600), "6h");
        assert_eq!(interval(604_800), "7d");
        assert_eq!(interval(90), "90s");
    }
}
