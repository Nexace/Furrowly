//! `api`, `api token`, `jobs` and `browser` commands.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Result, bail};
use clap::Subcommand;
use furrowly_core::browser::discover::NOT_FOUND_MESSAGE;
use furrowly_core::browser::{BrowserError, BrowserManager};
use furrowly_core::config::{Config, config_dir};
use furrowly_core::engine::Engine;
use furrowly_core::jobs::JobsError;
use furrowly_core::jobs::runner::{JobRunner, RunnerActivity};
use furrowly_core::jobs::{JobRow, JobStatus, MAX_RECOVERIES};
use furrowly_core::monitor::MonitorError;
use furrowly_core::monitor::runner::MonitorRunner;
use furrowly_core::secrets::secrets_path;
use furrowly_core::team::Caller;
use furrowly_core::urlnorm::canonicalize;
use furrowly_http::token::{load_or_create_token, rotate_token};
use furrowly_http::{ApiState, HttpError};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::manage::clean;
use crate::{ExitWith, UsageError};

/// Most jobs `jobs ls` lists.
const JOBS_LIMIT: usize = 100;

#[derive(Subcommand)]
pub enum ApiAction {
    /// Print the API token (creating or rotating the stored one).
    Token {
        /// Replace the stored token with a new one.
        #[arg(long)]
        rotate: bool,
    },
}

/// `api token` must run before any config or database is opened, and prints only the token.
pub fn token(rotate: bool) -> Result<()> {
    let path = secrets_path(&config_dir());
    let token = if rotate {
        if std::env::var_os("FURROWLY_API_TOKEN").is_some() {
            eprintln!("warning: FURROWLY_API_TOKEN is set and still overrides the rotated token");
        }
        let token = rotate_token(&path)?;
        eprintln!("note: a running \"furrowly api\" keeps the old token until it is restarted");
        token
    } else {
        load_or_create_token(&path)?
    };
    println!("{token}");
    Ok(())
}

pub async fn api(engine: Engine, config: &Config, port: Option<u16>) -> Result<()> {
    let port = port.unwrap_or(config.api.port);
    if port == 0 {
        return Err(UsageError("--port must not be 0".to_owned()).into());
    }
    let token = load_or_create_token(&secrets_path(&config_dir()))?;
    let engine = Arc::new(engine);
    let signal = crate::signal::registered();
    // Fail on a busy port before printing an address that would never answer.
    let listener = match bind_loopback(port).await {
        Ok(listener) => listener,
        Err(HttpError::PortInUse(_)) => {
            eprintln!("port {port} is in use");
            return Err(ExitWith(1).into());
        }
        Err(error) => return Err(error.into()),
    };
    let shutdown = CancellationToken::new();
    let state = ApiState {
        engine: Arc::clone(&engine),
        token: Arc::new(RwLock::new(token)),
        port,
        jobs_notify: Arc::new(tokio::sync::Notify::new()),
        hook: None,
        last_search: Default::default(),
    };
    let server = run_http(state, listener, shutdown.clone(), |_, _| {
        println!(
            "Furrowly API on http://127.0.0.1:{port} (run \"furrowly api token\" for the key)"
        );
    });
    tokio::pin!(server);
    let outcome = tokio::select! {
        result = &mut server => result,
        () = signal => {
            let second = crate::signal::registered();
            shutdown.cancel();
            tokio::spawn(force_exit_on_second_signal(Arc::clone(&engine), second));
            server.await
        }
    };
    engine.browser().shutdown().await;
    outcome
}

/// `127.0.0.1:<port>` as a std listener, ready for [`run_http`].
pub(crate) async fn bind_loopback(port: u16) -> Result<std::net::TcpListener, HttpError> {
    furrowly_http::bind(port)
        .await?
        .into_std()
        .map_err(|e| HttpError::Io(e.kind().to_string()))
}

/// The HTTP side `furrowly api` and `furrowly serve` share once the port is bound: expired
/// jobs dropped, the job and monitor runners started, `ready` called (with the job runner's
/// activity probe and the monitor runner's "any enabled monitor" flag, each when one started),
/// then the API served until `shutdown` (or a server error), after which the runners are
/// stopped and joined. With `team.bind` set the team listener runs beside it; one that cannot
/// start is logged and the API still serves.
pub(crate) async fn run_http(
    state: ApiState,
    listener: std::net::TcpListener,
    shutdown: CancellationToken,
    ready: impl FnOnce(Option<RunnerActivity>, Option<Arc<AtomicBool>>),
) -> Result<()> {
    // Expired job rows can hold hundreds of MB; drop them before serving, not a minute later.
    state.engine.expire_jobs().await?;
    let runner = start_runner(&state.engine, &state.jobs_notify, &shutdown)?;
    let monitors = match start_monitors(&state.engine, &shutdown) {
        Ok(monitors) => monitors,
        Err(error) => {
            // Do not leave the job runner (and its lock) running behind a failed start.
            shutdown.cancel();
            if let Some(runner) = runner {
                runner.join().await;
            }
            return Err(error);
        }
    };
    let team = state.engine.team_config().bind.is_some().then(|| {
        let cfg = state.engine.team_config().clone();
        let (state, stop) = (state.clone(), shutdown.clone());
        tokio::spawn(async move {
            if let Err(error) = furrowly_http::team::serve_team(state, cfg, stop).await {
                eprintln!("furrowly: team listener stopped: {error}");
            }
        })
    });
    ready(
        runner.as_ref().map(JobRunner::activity),
        monitors.as_ref().map(MonitorRunner::active),
    );
    let outcome = furrowly_http::serve_listener(state, listener, shutdown.clone()).await;
    shutdown.cancel();
    if let Some(team) = team {
        let _ = team.await;
    }
    if let Some(runner) = runner {
        runner.join().await;
    }
    if let Some(monitors) = monitors {
        monitors.join().await;
    }
    Ok(outcome?)
}

/// Like [`start_runner`]: a monitor runner held by another process is not an error.
pub(crate) fn start_monitors(
    engine: &Arc<Engine>,
    shutdown: &CancellationToken,
) -> Result<Option<MonitorRunner>> {
    match MonitorRunner::start(Arc::clone(engine), shutdown.clone()) {
        Ok(runner) => Ok(Some(runner)),
        Err(MonitorError::AlreadyRunning) => {
            eprintln!("notice: another process is running monitors; this one serves without them");
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

/// A second signal during the shutdown drain (requests, jobs, webhooks) ends the process at
/// once; the browsers still get a short chance to stop, since an exit never runs their drop.
async fn force_exit_on_second_signal(
    engine: Arc<Engine>,
    second: impl std::future::Future<Output = ()>,
) {
    second.await;
    eprintln!("second signal: exiting now");
    let _ = tokio::time::timeout(Duration::from_secs(2), engine.browser().shutdown()).await;
    std::process::exit(130);
}

/// A runner held by another process (its lock) is not an error: the API still serves.
pub(crate) fn start_runner(
    engine: &Arc<Engine>,
    notify: &Arc<tokio::sync::Notify>,
    shutdown: &CancellationToken,
) -> Result<Option<JobRunner>> {
    match JobRunner::start(Arc::clone(engine), Arc::clone(notify), shutdown.clone()) {
        Ok(runner) => Ok(Some(runner)),
        Err(JobsError::Invalid(message)) if message.contains("already running") => {
            eprintln!(
                "notice: another process is running jobs; the API serves without the job runner"
            );
            Ok(None)
        }
        Err(error) => Err(error.into()),
    }
}

#[derive(Subcommand)]
pub enum JobsAction {
    /// List recent jobs.
    Ls {
        /// Print as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show one job's state.
    Status {
        id: String,
        /// Print as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Cancel a queued or running job.
    Cancel { id: String },
}

pub async fn jobs(engine: &Engine, action: JobsAction) -> Result<()> {
    match action {
        JobsAction::Ls { json } => list(engine, json).await,
        JobsAction::Status { id, json } => status(engine, &id, json).await,
        JobsAction::Cancel { id } => cancel(engine, &id).await,
    }
}

async fn list(engine: &Engine, json: bool) -> Result<()> {
    let rows = engine.jobs(JOBS_LIMIT, &Caller::local()).await?;
    if json {
        let values: Vec<Value> = rows.iter().map(job_json).collect();
        println!("{}", serde_json::to_string_pretty(&values)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!("No jobs");
        return Ok(());
    }
    for row in &rows {
        let mut details = format!("{}/{} done", row.counts.done, row.max_items);
        if row.counts.failed > 0 {
            details.push_str(&format!(", {} failed", row.counts.failed));
        }
        if row.counts.skipped > 0 {
            details.push_str(&format!(", {} skipped", row.counts.skipped));
        }
        let status = if row.status == JobStatus::Completed
            && (row.counts.failed > 0 || row.counts.skipped > 0)
        {
            "partial"
        } else {
            row.status.as_str()
        };
        println!(
            "{}  {}  {}  {}  {}",
            row.id,
            row.kind.as_str(),
            status,
            details,
            crate::age(Some(row.created_at))
        );
    }
    Ok(())
}

async fn status(engine: &Engine, id: &str, json: bool) -> Result<()> {
    let Some(row) = engine.job(id, &Caller::local()).await? else {
        bail!("not found: no such job");
    };
    if json {
        let mut value = job_json(&row);
        value["request"] = row.request.clone();
        println!("{}", serde_json::to_string_pretty(&value)?);
        return Ok(());
    }
    let counts = row.counts;
    println!("id: {}", row.id);
    println!("kind: {}", row.kind.as_str());
    println!("status: {}", row.status.as_str());
    println!(
        "items: {} done · {} failed · {} skipped · {} pending · {} running (of {})",
        counts.done, counts.failed, counts.skipped, counts.pending, counts.running, row.max_items
    );
    if row.recoveries > 0 {
        println!(
            "recoveries: {} of {} (a restart that finds the job running counts one; the next after {} fails it)",
            row.recoveries, MAX_RECOVERIES, MAX_RECOVERIES
        );
    }
    if row.status == JobStatus::Interrupted {
        println!("note: interrupted by a restart; it resumes the remaining items when a core runs");
    }
    println!("created: {}", crate::age(Some(row.created_at)));
    if row.finished_at.is_some() {
        println!("finished: {}", crate::age(row.finished_at));
    }
    if let Some(error) = &row.error {
        println!("error: {}", clean(error));
    }
    Ok(())
}

async fn cancel(engine: &Engine, id: &str) -> Result<()> {
    if !engine.cancel_job(id, &Caller::local()).await? {
        bail!("not a queued or running job");
    }
    println!("cancelled");
    Ok(())
}

fn job_json(row: &JobRow) -> Value {
    let counts = row.counts;
    json!({
        "id": row.id,
        "kind": row.kind.as_str(),
        "status": row.status.as_str(),
        "max_items": row.max_items,
        "error": row.error,
        "recoveries": row.recoveries,
        "max_recoveries": MAX_RECOVERIES,
        "result_bytes": row.result_bytes,
        "created_at": row.created_at,
        "updated_at": row.updated_at,
        "finished_at": row.finished_at,
        "expires_at": row.expires_at,
        "items": {
            "pending": counts.pending,
            "running": counts.running,
            "done": counts.done,
            "failed": counts.failed,
            "skipped": counts.skipped,
        },
    })
}

#[derive(Subcommand)]
pub enum BrowserAction {
    /// Find the browser and show whether it is running.
    Status,
    /// Open a headed window to sign in to a profile; close it to return.
    Login {
        profile: String,
        /// Page to open (default: a blank page).
        #[arg(long)]
        url: Option<String>,
    },
    /// List stored profiles.
    Profiles,
    /// Delete a stored profile.
    Rm { profile: String },
}

pub async fn browser(engine: &Engine, action: BrowserAction) -> Result<()> {
    let manager = engine.browser();
    match action {
        BrowserAction::Status => {
            print_status(manager);
            Ok(())
        }
        BrowserAction::Login { profile, url } => login(manager, &profile, url.as_deref()).await,
        BrowserAction::Profiles => {
            let names = manager.profiles();
            if names.is_empty() {
                println!("No profiles");
            }
            for name in names {
                println!("{name}");
            }
            Ok(())
        }
        BrowserAction::Rm { profile } => remove(manager, &profile),
    }
}

fn print_status(manager: &BrowserManager) {
    let state = manager.status();
    match state.found {
        Some(found) => println!("browser: {}", clean(&found.path.display().to_string())),
        None => println!("{NOT_FOUND_MESSAGE}"),
    }
    println!("running: {}", if state.running { "yes" } else { "no" });
    println!("sessions: {}", state.sessions);
}

async fn login(manager: &BrowserManager, profile: &str, url: Option<&str>) -> Result<()> {
    let url = url
        .map(|text| canonicalize(text).map_err(|error| UsageError(error.to_string())))
        .transpose()?;
    manager
        .login(profile, url.as_ref())
        .await
        .map_err(browser_error)?;
    println!("closed the login window");
    Ok(())
}

fn remove(manager: &BrowserManager, profile: &str) -> Result<()> {
    match manager.remove_profile(profile) {
        Ok(true) => {
            println!("removed {profile}");
            Ok(())
        }
        Ok(false) => bail!("not found: no such profile"),
        Err(error) => Err(browser_error(error)),
    }
}

fn browser_error(error: BrowserError) -> anyhow::Error {
    match error {
        BrowserError::BadProfileName => UsageError(error.to_string()).into(),
        // Same rule as EngineError::public_message: launch and protocol text can carry
        // local paths and OS text.
        BrowserError::Launch(_) | BrowserError::Cdp(_) => {
            anyhow::anyhow!("the browser could not be driven")
        }
        other => other.into(),
    }
}
