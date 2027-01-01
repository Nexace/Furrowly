//! `furrowly serve`: the per-user core. It answers the local API on the IPC socket (or pipe),
//! serves the loopback HTTP API with its job runner while `http_enabled` (see
//! [`http_supervisor`]; `settings.update` toggles it live),
//! runs a background crawl every `crawl.background_interval_mins`, and exits when nothing has
//! used it for [`SERVE_IDLE_TIMEOUT`]. `furrowly serve --detach` starts one in the background.
//!
//! `crawl.lock` is taken per crawl tick (by `Engine::crawl`), never held between ticks, so
//! `furrowly crawl`, `furrowly docs add`, the scheduled one-shot and in-process callers still
//! run while a core is up. The crawl stays single-writer: the lock is exclusive during a tick.

use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use furrowly_api::proto::{Request, Response};
use furrowly_api::{
    Activity, Dispatcher, HttpStatus, ListenError, MAX_RESPONSE_FRAME, ServerContext,
    TokenProvider, connect, listen, read_frame, write_frame,
};
use furrowly_core::config::{Config, SEMANTIC_GATE_PASSED, config_dir};
use furrowly_core::crawler::RunMode;
use furrowly_core::engine::Engine;
use furrowly_core::governor::ProcessSampler;
use furrowly_core::jobs::runner::RunnerActivity;
use furrowly_core::secrets::secrets_path;
use furrowly_core::semantic::try_vectors_lock;
use furrowly_http::token::{load_or_create_token, rotate_token};
use furrowly_http::{ApiState, RequestHook};
use serde_json::json;
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::ExitWith;

/// No open connection, request or crawl tick for this long ends the process.
pub const SERVE_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
/// Overrides [`SERVE_IDLE_TIMEOUT`] in whole seconds (tests).
const IDLE_ENV: &str = "FURROWLY_SERVE_IDLE_SECS";
/// How long a stopping core waits for its listener and crawl task to finish.
const STOP_GRACE: Duration = Duration::from_secs(2);
/// How often the embedding backlog is worked on.
const SEMANTIC_TICK: Duration = Duration::from_secs(60);
/// How long `--detach` waits for the core to answer.
const DETACH_WAIT: Duration = Duration::from_secs(10);

fn idle_timeout() -> Duration {
    std::env::var(IDLE_ENV)
        .ok()
        .and_then(|secs| secs.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map_or(SERVE_IDLE_TIMEOUT, Duration::from_secs)
}

/// The API token in `credentials.toml`, shared with the HTTP listener through `live`.
pub struct FileToken {
    path: PathBuf,
    /// The copy the HTTP listener checks requests against.
    pub live: Arc<RwLock<String>>,
}

impl FileToken {
    /// Loads the token (`FURROWLY_API_TOKEN` wins) or creates and stores a new one.
    pub fn open(path: PathBuf) -> Result<FileToken> {
        let token = load_or_create_token(&path)?;
        Ok(FileToken {
            path,
            live: Arc::new(RwLock::new(token)),
        })
    }
}

impl TokenProvider for FileToken {
    fn get(&self) -> String {
        self.live
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn rotate(&self) -> io::Result<String> {
        if std::env::var_os("FURROWLY_API_TOKEN").is_some() {
            // The variable would keep overriding the stored token after a restart.
            return Err(io::Error::other("FURROWLY_API_TOKEN overrides the token"));
        }
        let fresh = rotate_token(&self.path).map_err(|_| io::Error::other("token not stored"))?;
        *self.live.write().unwrap_or_else(PoisonError::into_inner) = fresh.clone();
        Ok(fresh)
    }
}

/// Runs the core until it is idle, signalled, or its listener fails. `inherited` is the HTTP
/// listener a service manager handed over (`crate::activation`), if any.
pub async fn serve(
    config: Config,
    config_path: PathBuf,
    inherited: Option<std::net::TcpListener>,
) -> Result<()> {
    let engine = Arc::new(
        crate::open_engine(config.clone())
            .await?
            .with_config_path(config_path),
    );
    let token = Arc::new(FileToken::open(secrets_path(&config_dir()))?);
    let live_token = token.live.clone();
    let ctx = ServerContext {
        engine: engine.clone(),
        data_dir: config.data_dir.clone(),
        http_status: Arc::new(RwLock::new(HttpStatus {
            listening: false,
            port: config.api.port,
            error: None,
        })),
        token,
        activity: Arc::new(Activity::default()),
        sampler: Arc::new(Mutex::new(ProcessSampler::new())),
        http_enabled: Arc::new(tokio::sync::watch::Sender::new(config.http_enabled)),
    };
    // Before the HTTP port and job runner: a second core must not grab them, even briefly.
    // (Two cores starting at once still race; the IPC listener below settles that.)
    if answers(&config.data_dir).await {
        println!("furrowly core already running");
        return Ok(());
    }
    let signal = crate::signal::registered();
    let shutdown = CancellationToken::new();
    let http_busy = Arc::new(AtomicUsize::new(0));
    let jobs: Arc<Mutex<Option<RunnerActivity>>> = Arc::default();
    let monitors: Arc<Mutex<Option<Arc<AtomicBool>>>> = Arc::default();
    let http = tokio::spawn(http_supervisor(HttpSupervisor {
        ctx: ctx.clone(),
        token: live_token,
        inherited,
        work: HttpWork {
            busy: http_busy.clone(),
            jobs: jobs.clone(),
            monitors: monitors.clone(),
        },
        shutdown: shutdown.clone(),
    }));

    let ticking = Arc::new(AtomicBool::new(false));
    let interval = Duration::from_secs(u64::from(config.crawl.background_interval_mins) * 60);
    let max_runtime = Duration::from_secs(u64::from(config.crawl.background_max_runtime_mins) * 60);
    let crawl = tokio::spawn(crawl_loop(CrawlLoop {
        engine: engine.clone(),
        interval,
        max_runtime,
        ticking: ticking.clone(),
        activity: ctx.activity.clone(),
        shutdown: shutdown.clone(),
    }));

    // The engine refuses to embed while the evaluation gate has not passed; not starting the
    // loop at all keeps a gate-less build from even trying. It runs while semantic search is
    // off too, since `settings.update` can switch it on.
    let semantic = SEMANTIC_GATE_PASSED.then(|| {
        tokio::spawn(semantic_loop(SemanticLoop {
            engine: engine.clone(),
            data_dir: config.data_dir.clone(),
            every: SEMANTIC_TICK,
            docs_per_tick: config.semantic.backlog_docs_per_tick,
            activity: ctx.activity.clone(),
            shutdown: shutdown.clone(),
        }))
    });

    let listener = listen(
        &config.data_dir,
        Arc::new(Dispatcher::new(ctx.clone())),
        ctx.activity.clone(),
        shutdown.clone(),
    );
    tokio::pin!(listener);
    let ended = tokio::select! {
        result = &mut listener => Some(result),
        () = idle(&ctx.activity, || {
            ticking.load(Ordering::SeqCst)
                || http_busy.load(Ordering::SeqCst) > 0
                || jobs
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                    .is_some_and(RunnerActivity::busy)
                // A monitor only fires while a core runs, so an enabled one keeps it up.
                || monitors
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .as_ref()
                    .is_some_and(|any| any.load(Ordering::Relaxed))
        }, idle_timeout()) => None,
        () = signal => None,
    };
    let result = match ended {
        Some(result) => result,
        None => {
            shutdown.cancel();
            timeout(STOP_GRACE, &mut listener).await.unwrap_or(Ok(()))
        }
    };
    shutdown.cancel();
    let _ = timeout(STOP_GRACE, crawl).await;
    if let Some(semantic) = semantic {
        let _ = timeout(STOP_GRACE, semantic).await;
    }
    // The supervisor waits up to STOP_GRACE for its own tasks.
    let _ = timeout(STOP_GRACE * 2, http).await;
    engine.browser().shutdown().await;
    match result {
        Ok(()) => Ok(()),
        Err(ListenError::AlreadyRunning) => {
            println!("furrowly core already running");
            Ok(())
        }
        Err(error) => Err(error.into()),
    }
}

struct HttpSupervisor {
    ctx: ServerContext,
    token: Arc<RwLock<String>>,
    inherited: Option<std::net::TcpListener>,
    work: HttpWork,
    shutdown: CancellationToken,
}

/// Runs the HTTP side while `ctx.http_enabled` is on and stops it when it goes off, until
/// `shutdown`. The socket a service manager handed over (`inherited`) is served when HTTP is
/// on and it is `127.0.0.1:<api.port>`; otherwise (HTTP off, or `api.port` changed since the
/// unit was installed, when `api.port` is bound instead) its connections are accepted and
/// closed at once. A connection left pending would make launchd or systemd start the core
/// again after every idle exit.
async fn http_supervisor(s: HttpSupervisor) {
    let mut enabled = s.ctx.http_enabled.subscribe();
    let port = s
        .ctx
        .http_status
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .port;
    let inherited_fits = s
        .inherited
        .as_ref()
        .and_then(|listener| listener.local_addr().ok())
        .is_some_and(|addr| addr.port() == port);
    loop {
        let on = *enabled.borrow_and_update();
        let serve_inherited = on && inherited_fits;
        let stop = s.shutdown.child_token();
        let mut tasks = Vec::new();
        let mut retry_bind = false;
        if on {
            let listener = s
                .inherited
                .as_ref()
                .filter(|_| serve_inherited)
                .and_then(|listener| listener.try_clone().ok());
            match start_http(
                &s.ctx,
                s.token.clone(),
                listener,
                s.work.clone(),
                stop.clone(),
            )
            .await
            {
                (Some(task), bound) => {
                    tasks.push(task);
                    retry_bind = !bound;
                }
                (None, _) => retry_bind = true,
            }
        }
        if !serve_inherited && let Some(listener) = &s.inherited {
            tasks.extend(refuse_connections(listener, stop.clone()));
        }
        let again = if retry_bind {
            tokio::select! {
                changed = enabled.changed() => changed.is_ok(),
                () = s.shutdown.cancelled() => false,
                () = sleep(HTTP_RETRY_INTERVAL) => true,
            }
        } else {
            tokio::select! {
                changed = enabled.changed() => changed.is_ok(),
                () = s.shutdown.cancelled() => false,
            }
        };
        stop.cancel();
        for mut task in tasks {
            if timeout(STOP_GRACE, &mut task).await.is_err() {
                task.abort();
            }
        }
        // The runner stopped with the API (an aborted task cannot clear this itself): its
        // flag must not hold the core up.
        *s.work
            .monitors
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        *s.work.jobs.lock().unwrap_or_else(PoisonError::into_inner) = None;
        {
            let mut status = s
                .ctx
                .http_status
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            *status = HttpStatus {
                listening: false,
                port: status.port,
                error: None,
            };
        }
        if !again {
            return;
        }
    }
}

/// Accepts and at once closes every connection on `listener` until `stop`, without counting
/// it as activity.
fn refuse_connections(
    listener: &std::net::TcpListener,
    stop: CancellationToken,
) -> Option<JoinHandle<()>> {
    let listener = listener.try_clone().ok()?;
    listener.set_nonblocking(true).ok()?;
    let listener = tokio::net::TcpListener::from_std(listener).ok()?;
    Some(tokio::spawn(async move {
        loop {
            tokio::select! {
                () = stop.cancelled() => return,
                accepted = listener.accept() => if accepted.is_err() {
                    // Out of descriptors and the like: do not spin.
                    sleep(Duration::from_millis(100)).await;
                },
            }
        }
    }))
}

/// How long to wait before retrying a failed HTTP loopback bind.
const HTTP_RETRY_INTERVAL: Duration = Duration::from_secs(10);

/// Starts the loopback HTTP API and the Phase 6 job runner in this process (the same
/// `api_cmd::run_http` as `furrowly api`), sharing the engine, the token lock and `activity`.
/// It serves `inherited` when given, else binds `127.0.0.1:<api.port>`. When the port cannot
/// be bound, jobs and monitors still run and the supervisor retries binding periodically.
/// Returns `(task, bound)`.
async fn start_http(
    ctx: &ServerContext,
    token: Arc<RwLock<String>>,
    inherited: Option<std::net::TcpListener>,
    work: HttpWork,
    shutdown: CancellationToken,
) -> (Option<JoinHandle<()>>, bool) {
    let status = ctx.http_status.clone();
    let set = move |listening: bool, port: u16, error: Option<String>| {
        *status.write().unwrap_or_else(PoisonError::into_inner) = HttpStatus {
            listening,
            port,
            error,
        };
    };
    let port = ctx
        .http_status
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .port;
    let bound = match inherited {
        Some(listener) => Ok(listener),
        None => crate::api_cmd::bind_loopback(port).await,
    };
    let listener = match bound {
        Ok(listener) => listener,
        Err(error) => {
            // HttpError's text is fixed (the port and an I/O error kind), safe to show.
            eprintln!("furrowly serve: HTTP API not started: {error}");
            set(false, port, Some(error.to_string()));
            // Keep jobs and monitors running even while the HTTP port is unavailable.
            let engine = ctx.engine.clone();
            let jobs_notify = Arc::new(tokio::sync::Notify::new());
            let task = tokio::spawn(async move {
                let _ = engine.expire_jobs().await;
                let runner = crate::api_cmd::start_runner(&engine, &jobs_notify, &shutdown)
                    .ok()
                    .flatten();
                let monitors = crate::api_cmd::start_monitors(&engine, &shutdown)
                    .ok()
                    .flatten();
                *work.jobs.lock().unwrap_or_else(PoisonError::into_inner) =
                    runner.as_ref().map(|r| r.activity());
                *work.monitors.lock().unwrap_or_else(PoisonError::into_inner) =
                    monitors.as_ref().map(|m| m.active());
                shutdown.cancelled().await;
                if let Some(runner) = runner {
                    runner.join().await;
                }
                if let Some(monitors) = monitors {
                    monitors.join().await;
                }
            });
            return (Some(task), false);
        }
    };
    let port = listener.local_addr().map_or(port, |addr| addr.port());
    set(true, port, None);
    let state = ApiState {
        engine: ctx.engine.clone(),
        token,
        port,
        jobs_notify: Arc::new(tokio::sync::Notify::new()),
        hook: Some(Arc::new(HttpActivity {
            activity: ctx.activity.clone(),
            busy: work.busy,
        })),
        last_search: Default::default(),
    };
    let task = tokio::spawn(async move {
        let ready = |runner: Option<RunnerActivity>, any_monitor: Option<Arc<AtomicBool>>| {
            *work.jobs.lock().unwrap_or_else(PoisonError::into_inner) = runner;
            *work.monitors.lock().unwrap_or_else(PoisonError::into_inner) = any_monitor;
        };
        match crate::api_cmd::run_http(state, listener, shutdown, ready).await {
            Ok(()) => set(false, port, None),
            Err(error) => {
                eprintln!("furrowly serve: HTTP API stopped: {error:#}");
                set(false, port, Some("the HTTP API stopped".to_owned()));
            }
        }
    });
    (Some(task), true)
}

/// What keeps the core up on the HTTP side: requests in flight, the job runner once
/// `run_http` started one, and whether the monitor runner has an enabled monitor.
#[derive(Clone)]
struct HttpWork {
    busy: Arc<AtomicUsize>,
    jobs: Arc<Mutex<Option<RunnerActivity>>>,
    monitors: Arc<Mutex<Option<Arc<AtomicBool>>>>,
}

/// HTTP requests are use of the core: each touches `activity`, and `busy` keeps `idle` from
/// firing while one runs. A count of its own rather than `open_connections`, whose IPC
/// connection cap HTTP requests must not use up.
struct HttpActivity {
    activity: Arc<Activity>,
    busy: Arc<AtomicUsize>,
}

impl RequestHook for HttpActivity {
    fn started(&self) {
        self.busy.fetch_add(1, Ordering::SeqCst);
        self.activity.touch();
    }

    fn finished(&self) {
        // Stamp before freeing the slot, as an IPC connection does.
        self.activity.touch();
        self.busy.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Resolves once there has been no open connection, request or other work (`busy`: a crawl
/// tick, an HTTP request or visit, a running job or webhook delivery) for `after`. Work that
/// just ended counts as activity, so a queued job that starts right after another keeps the
/// core up.
async fn idle(activity: &Activity, busy: impl Fn() -> bool, after: Duration) {
    let mut last_busy = Instant::now();
    let step = (after / 4).clamp(Duration::from_millis(100), Duration::from_secs(1));
    loop {
        sleep(step).await;
        // Connections first: a closing connection stamps the time before it frees its slot, so
        // seeing the slot free means the stamp is visible too.
        if activity.open_connections.load(Ordering::SeqCst) > 0 || busy() {
            last_busy = Instant::now();
            continue;
        }
        let since_busy = last_busy.elapsed();
        let quiet = activity
            .since_last()
            .map_or(since_busy, |last| last.min(since_busy));
        if quiet >= after {
            return;
        }
    }
}

struct CrawlLoop {
    engine: Arc<Engine>,
    interval: Duration,
    max_runtime: Duration,
    ticking: Arc<AtomicBool>,
    activity: Arc<Activity>,
    shutdown: CancellationToken,
}

/// Runs one background crawl per interval, the first a full interval after start (there is no
/// record of the last crawl to date it from, and an on-demand core must not start a long
/// crawl just because a client connected). `Engine::crawl` takes `crawl.lock` for the run
/// and releases it after; a tick that finds another crawler running does nothing. The crawler
/// itself honours the power and resource policy, so a paused tick ends at once.
async fn crawl_loop(c: CrawlLoop) {
    loop {
        tokio::select! {
            () = c.shutdown.cancelled() => return,
            () = sleep(c.interval) => {}
        }
        c.ticking.store(true, Ordering::SeqCst);
        let run = c.engine.crawl(RunMode::Background {
            max_runtime: c.max_runtime,
        });
        tokio::select! {
            () = c.shutdown.cancelled() => return,
            done = run => match done {
                Ok(report) if report.another_crawler_active => {}
                Ok(_) => c.activity.touch(),
                Err(error) => {
                    eprintln!("furrowly serve: crawl failed: {}", error.public_message());
                    c.activity.touch();
                }
            }
        }
        c.ticking.store(false, Ordering::SeqCst);
    }
}

struct SemanticLoop {
    engine: Arc<Engine>,
    data_dir: PathBuf,
    every: Duration,
    docs_per_tick: usize,
    activity: Arc<Activity>,
    shutdown: CancellationToken,
}

/// Embeds up to `docs_per_tick` documents without vectors every `every`. The engine skips a tick
/// while the power policy pauses background work. A tick counts as activity only when it stored
/// something, so a core with nothing left to embed can still idle out. An error is printed once
/// until it changes (a missing model would otherwise repeat every minute).
async fn semantic_loop(s: SemanticLoop) {
    let mut last_error = None;
    let mut lock_error_logged = false;
    loop {
        tokio::select! {
            () = s.shutdown.cancelled() => return,
            () = sleep(s.every) => {}
        }
        if !s.engine.semantic_enabled() {
            continue;
        }
        // `furrowly vectors build` or clear holds the lock: skip this tick. The lock is held for
        // the tick only.
        let _lock = match try_vectors_lock(&s.data_dir) {
            Ok(Some(lock)) => {
                lock_error_logged = false;
                lock
            }
            Ok(None) => continue,
            Err(error) => {
                // Once until it clears: a broken data dir would otherwise repeat every tick.
                if !lock_error_logged {
                    eprintln!("furrowly serve: vectors lock: {}", error.kind());
                    lock_error_logged = true;
                }
                continue;
            }
        };
        let tick = s.engine.embed_backlog_tick(s.docs_per_tick);
        tokio::select! {
            () = s.shutdown.cancelled() => return,
            done = tick => match done {
                Ok(embedded) => {
                    last_error = None;
                    if embedded > 0 {
                        s.activity.touch();
                    }
                }
                Err(error) => {
                    let message = error.public_message();
                    if last_error.as_ref() != Some(&message) {
                        eprintln!("furrowly serve: embedding backlog: {message}");
                    }
                    last_error = Some(message);
                }
            }
        }
    }
}

/// `furrowly serve --detach`: start a core if none answers, and return once it does.
pub async fn detach(config: &Config, config_arg: Option<&Path>) -> Result<()> {
    let data_dir = &config.data_dir;
    #[cfg(unix)]
    furrowly_api::socket_path(data_dir)?;
    if answers(data_dir).await {
        return Ok(());
    }
    // The service manager is a blocking command, and its unit serves the default config.
    let managed = if config_arg.is_none() {
        tokio::task::spawn_blocking(start_with_service_manager)
            .await
            .unwrap_or(false)
    } else {
        false
    };
    let mut exited = None;
    let up = start_core(
        || answers(data_dir),
        managed,
        || spawn_detached(config_arg).map(Some),
        DETACH_WAIT,
        &mut exited,
    )
    .await?;
    if up {
        return Ok(());
    }
    if let Some(status) = exited {
        eprintln!("furrowly: the core exited before answering ({status})");
    } else {
        eprintln!("furrowly: the core did not answer within 10 seconds");
    }
    Err(ExitWith(1).into())
}

/// Waits up to `window` for `probe` to see a core. When the service manager `managed` to start
/// one, it gets the first half of the window; if nothing answers by then (or nothing was
/// started) `spawn` starts a core directly, once.
async fn start_core<P, F>(
    probe: P,
    managed: bool,
    spawn: impl FnOnce() -> Result<Option<std::process::Child>>,
    window: Duration,
    exited: &mut Option<std::process::ExitStatus>,
) -> Result<bool>
where
    P: Fn() -> F,
    F: Future<Output = bool>,
{
    let end = Instant::now() + window;
    if managed && answers_before(&probe, Instant::now() + window / 2, None).await {
        return Ok(true);
    }
    let mut child = spawn()?;
    if answers_before(&probe, end, child.as_mut()).await {
        return Ok(true);
    }
    *exited = child.and_then(|mut c| c.try_wait().ok().flatten());
    Ok(false)
}

async fn answers_before<P, F>(
    probe: &P,
    end: Instant,
    mut child: Option<&mut std::process::Child>,
) -> bool
where
    P: Fn() -> F,
    F: Future<Output = bool>,
{
    loop {
        if probe().await {
            return true;
        }
        if let Some(child) = child.as_deref_mut()
            && let Ok(Some(_)) = child.try_wait()
        {
            return false;
        }
        if Instant::now() >= end {
            return false;
        }
        sleep(Duration::from_millis(50)).await;
    }
}

/// True when a core answers `hello` on this user's endpoint.
pub(crate) async fn answers(data_dir: &Path) -> bool {
    let Ok(mut stream) = connect(data_dir).await else {
        return false;
    };
    let hello = Request {
        jsonrpc: "2.0".to_owned(),
        id: 1,
        method: "hello".to_owned(),
        params: json!({"client": concat!("furrowly-cli/", env!("CARGO_PKG_VERSION")), "versions": [1]}),
    };
    let Ok(bytes) = serde_json::to_vec(&hello) else {
        return false;
    };
    let reply = async {
        write_frame(&mut stream, &bytes).await.ok()?;
        read_frame(&mut stream, MAX_RESPONSE_FRAME).await.ok()?
    };
    match timeout(Duration::from_secs(1), reply).await {
        Ok(Some(frame)) => serde_json::from_slice::<Response>(&frame)
            .is_ok_and(|response| response.result.is_some()),
        _ => false,
    }
}

pub(crate) async fn diagnostics(data_dir: &Path) -> Option<serde_json::Value> {
    timeout(Duration::from_secs(2), async {
        let mut stream = connect(data_dir).await.ok()?;
        for (id, method, params) in [
            (1, "hello", json!({"client": concat!("furrowly-cli/", env!("CARGO_PKG_VERSION")), "versions": [1]})),
            (2, "index.status", json!({})),
        ] {
            let request = Request { jsonrpc: "2.0".into(), id, method: method.into(), params };
            write_frame(&mut stream, &serde_json::to_vec(&request).ok()?).await.ok()?;
            let frame = read_frame(&mut stream, MAX_RESPONSE_FRAME).await.ok()??;
            let response: Response = serde_json::from_slice(&frame).ok()?;
            if response.id != id || response.jsonrpc != "2.0" || response.error.is_some() {
                return None;
            }
            let result = response.result?;
            if id == 2 {
                return Some(result);
            }
        }
        None
    }).await.ok().flatten()
}

/// Asks the service manager to start the installed core unit; false when there is none (the
/// command fails) or on a platform without one.
fn start_with_service_manager() -> bool {
    #[cfg(debug_assertions)]
    {
        if std::env::var_os("FURROWLY_TEST_NO_SERVICE_MANAGER").is_some() {
            return false;
        }
    }
    #[cfg(target_os = "macos")]
    {
        let Ok(uid) = crate::service::uid() else {
            return false;
        };
        let target = format!("gui/{uid}/{}", crate::service::CORE_LABEL);
        std::process::Command::new("launchctl")
            .args(["kickstart", &target])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("systemctl")
            .args(["--user", "start", "furrowly-core.service"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    false
}

/// Runs `furrowly serve` in its own process group or session, without a console or stdio.
fn spawn_detached(config_arg: Option<&Path>) -> Result<std::process::Child> {
    let mut command = std::process::Command::new(std::env::current_exe()?);
    if let Some(path) = config_arg {
        command.arg("--config").arg(path);
    }
    command
        .arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
        Ok(command.spawn()?)
    }
    #[cfg(windows)]
    {
        Ok(spawn_detached_windows(&mut command)?)
    }
    #[cfg(not(any(unix, windows)))]
    {
        Ok(command.spawn()?)
    }
}

/// Clears `HANDLE_FLAG_INHERIT` on the caller's std handles around `spawn` so a caller
/// capturing stdout/stderr pipes does not hang waiting for the detached core to close them.
#[cfg(windows)]
fn spawn_detached_windows(
    command: &mut std::process::Command,
) -> std::io::Result<std::process::Child> {
    use std::os::windows::process::CommandExt;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const HANDLE_FLAG_INHERIT: u32 = 0x0000_0001;
    const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
    const STD_OUTPUT_HANDLE: u32 = (-11i32) as u32;
    const STD_ERROR_HANDLE: u32 = (-12i32) as u32;
    unsafe extern "system" {
        fn GetStdHandle(n_std_handle: u32) -> isize;
        fn GetHandleInformation(h_object: isize, lpdw_flags: *mut u32) -> i32;
        fn SetHandleInformation(h_object: isize, dw_mask: u32, dw_flags: u32) -> i32;
    }
    let mut saved = Vec::new();
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        // SAFETY: plain Win32 handle-flag queries on the process's standard handles.
        unsafe {
            let h = GetStdHandle(id);
            let mut flags = 0u32;
            if h != 0
                && h != -1
                && GetHandleInformation(h, &mut flags) != 0
                && (flags & HANDLE_FLAG_INHERIT) != 0
            {
                let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0);
                saved.push(h);
            }
        }
    }
    command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    let spawned = command.spawn();
    for h in saved {
        // SAFETY: restoring the exact inherit flag we cleared above.
        unsafe {
            let _ = SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
        }
    }
    spawned
}

#[cfg(test)]
mod tests {
    use furrowly_core::fetch::FetchLimits;
    use furrowly_core::imports::{ImportItem, ImportKind};
    use wiremock::matchers::{method as wm_method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    async fn engine_in(dir: &Path) -> Arc<Engine> {
        let config = Config {
            data_dir: dir.to_path_buf(),
            ..Config::default()
        };
        let limits = FetchLimits {
            allow_private: true,
            ..FetchLimits::default()
        };
        Arc::new(Engine::open_with(config, limits).await.unwrap())
    }

    fn loop_state(engine: Arc<Engine>, interval: Duration) -> (CrawlLoop, Arc<Activity>) {
        let activity = Arc::new(Activity::default());
        let state = CrawlLoop {
            engine,
            interval,
            max_runtime: Duration::from_secs(5),
            ticking: Arc::new(AtomicBool::new(false)),
            activity: activity.clone(),
            shutdown: CancellationToken::new(),
        };
        (state, activity)
    }

    #[tokio::test]
    async fn semantic_loop_survives_errors_and_stops_on_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let activity = Arc::new(Activity::default());
        let shutdown = CancellationToken::new();
        // Semantic search is off in this engine, so every tick is skipped.
        let task = tokio::spawn(semantic_loop(SemanticLoop {
            engine: engine_in(dir.path()).await,
            data_dir: dir.path().to_path_buf(),
            every: Duration::from_millis(20),
            docs_per_tick: 16,
            activity: activity.clone(),
            shutdown: shutdown.clone(),
        }));
        sleep(Duration::from_millis(200)).await;
        assert!(!task.is_finished());
        assert_eq!(activity.since_last(), None, "a failed tick is not activity");
        shutdown.cancel();
        assert!(timeout(Duration::from_secs(2), task).await.is_ok());
    }

    async fn wait_until(within: Duration, mut done: impl FnMut() -> bool) -> bool {
        let end = Instant::now() + within;
        while Instant::now() < end {
            if done() {
                return true;
            }
            sleep(Duration::from_millis(20)).await;
        }
        false
    }

    /// True when nobody holds `crawl.lock` (the probe lock is released at once).
    fn lock_free(dir: &Path) -> bool {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join("crawl.lock"))
            .unwrap();
        file.try_lock().is_ok()
    }

    #[tokio::test]
    async fn a_finished_tick_counts_as_activity() {
        let dir = tempfile::tempdir().unwrap();
        let (state, activity) = loop_state(engine_in(dir.path()).await, Duration::from_millis(100));
        let stop = state.shutdown.clone();
        let task = tokio::spawn(crawl_loop(state));
        assert!(wait_until(Duration::from_secs(5), || activity.since_last().is_some()).await);
        stop.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn crawl_lock_is_held_only_while_a_tick_runs() {
        let dir = tempfile::tempdir().unwrap();
        let site = MockServer::start().await;
        Mock::given(wm_method("GET"))
            .and(path("/slow"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(1500))
                    .set_body_raw(
                        b"<html><head><title>Slow</title></head><body><p>Slow page.</p></body></html>"
                            .to_vec(),
                        "text/html",
                    ),
            )
            .mount(&site)
            .await;
        let engine = engine_in(dir.path()).await;
        engine
            .import(vec![ImportItem {
                url: format!("{}/slow", site.uri()),
                title: None,
                tags: Vec::new(),
                added_at: None,
                kind: ImportKind::Bookmark,
            }])
            .await
            .unwrap();
        assert!(lock_free(dir.path()), "free before the first tick");

        let (state, _activity) = loop_state(engine, Duration::from_millis(100));
        let (ticking, stop) = (state.ticking.clone(), state.shutdown.clone());
        let task = tokio::spawn(crawl_loop(state));

        // The crawler is mid-fetch of the slow page: the lock is exclusively its.
        let mut fetching = false;
        for _ in 0..500 {
            let seen = site.received_requests().await.unwrap_or_default();
            if seen.iter().any(|r| r.url.path() == "/slow") {
                fetching = true;
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
        assert!(fetching, "the tick fetched the queued page");
        assert!(
            ticking.load(Ordering::SeqCst),
            "a tick in flight is activity"
        );
        assert!(!lock_free(dir.path()), "held during a tick");

        // Between ticks it is free again, so other commands can crawl or ingest.
        assert!(wait_until(Duration::from_secs(10), || lock_free(dir.path())).await);
        stop.cancel();
        task.await.unwrap();
        assert!(lock_free(dir.path()), "released on shutdown");
    }

    #[tokio::test]
    async fn crawl_loop_skips_a_tick_while_another_process_crawls() {
        let dir = tempfile::tempdir().unwrap();
        let one_shot = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.path().join("crawl.lock"))
            .unwrap();
        one_shot.try_lock().unwrap();
        let (state, activity) = loop_state(engine_in(dir.path()).await, Duration::from_millis(100));
        let stop = state.shutdown.clone();
        let task = tokio::spawn(crawl_loop(state));
        assert!(
            !wait_until(Duration::from_millis(600), || activity
                .since_last()
                .is_some())
            .await,
            "no tick runs while a one-shot holds the lock"
        );
        drop(one_shot);
        assert!(
            wait_until(Duration::from_secs(5), || activity.since_last().is_some()).await,
            "ticks resume once it lets go"
        );
        stop.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn idle_waits_for_connections_and_ticks() {
        let activity = Arc::new(Activity::default());
        let ticking = AtomicBool::new(false);
        let http = AtomicUsize::new(0);
        activity.open_connections.store(1, Ordering::SeqCst);
        let held = timeout(
            Duration::from_millis(600),
            idle(
                &activity,
                || ticking.load(Ordering::SeqCst) || http.load(Ordering::SeqCst) > 0,
                Duration::from_millis(200),
            ),
        )
        .await;
        assert!(held.is_err(), "an open connection is not idle");
        activity.open_connections.store(0, Ordering::SeqCst);
        ticking.store(true, Ordering::SeqCst);
        let held = timeout(
            Duration::from_millis(600),
            idle(
                &activity,
                || ticking.load(Ordering::SeqCst) || http.load(Ordering::SeqCst) > 0,
                Duration::from_millis(200),
            ),
        )
        .await;
        assert!(held.is_err(), "a crawl tick in flight is not idle");
        ticking.store(false, Ordering::SeqCst);
        http.store(1, Ordering::SeqCst);
        let held = timeout(
            Duration::from_millis(600),
            idle(
                &activity,
                || ticking.load(Ordering::SeqCst) || http.load(Ordering::SeqCst) > 0,
                Duration::from_millis(200),
            ),
        )
        .await;
        assert!(held.is_err(), "an HTTP request in flight is not idle");
        http.store(0, Ordering::SeqCst);
        timeout(
            Duration::from_secs(3),
            idle(
                &activity,
                || ticking.load(Ordering::SeqCst) || http.load(Ordering::SeqCst) > 0,
                Duration::from_millis(200),
            ),
        )
        .await
        .expect("idle once nothing is busy");
    }

    #[tokio::test]
    async fn start_core_falls_back_to_a_direct_spawn_once() {
        use std::sync::atomic::AtomicUsize;
        let spawned = AtomicUsize::new(0);
        let spawn = || {
            spawned.fetch_add(1, Ordering::SeqCst);
            Ok(None)
        };
        // The service manager "started" a core that never answers: spawn directly, once.
        let none = || async { false };
        let mut exited = None;
        let up = start_core(none, true, spawn, Duration::from_millis(400), &mut exited).await;
        assert!(!up.unwrap());
        assert_eq!(spawned.load(Ordering::SeqCst), 1);

        // No service manager: spawn at once; the core answers after the spawn.
        let spawned = AtomicUsize::new(0);
        let answers_now = || async { spawned.load(Ordering::SeqCst) > 0 };
        let up = start_core(
            answers_now,
            false,
            || {
                spawned.fetch_add(1, Ordering::SeqCst);
                Ok(None)
            },
            Duration::from_secs(2),
            &mut exited,
        )
        .await;
        assert!(up.unwrap());

        // The service manager's core answers in time: nothing is spawned.
        let probes = AtomicUsize::new(0);
        let third_probe = || async { probes.fetch_add(1, Ordering::SeqCst) >= 2 };
        let up = start_core(
            third_probe,
            true,
            || panic!("the service manager's core answered"),
            Duration::from_secs(2),
            &mut exited,
        )
        .await;
        assert!(up.unwrap());
    }

    /// A `serve` HTTP supervisor on `port`, over an engine in `dir`.
    async fn supervisor(
        dir: &Path,
        port: u16,
        on: bool,
        inherited: Option<std::net::TcpListener>,
    ) -> (ServerContext, CancellationToken, JoinHandle<()>) {
        let work = HttpWork {
            busy: Arc::new(AtomicUsize::new(0)),
            jobs: Arc::default(),
            monitors: Arc::default(),
        };
        supervisor_with(dir, port, on, inherited, work).await
    }

    async fn supervisor_with(
        dir: &Path,
        port: u16,
        on: bool,
        inherited: Option<std::net::TcpListener>,
        work: HttpWork,
    ) -> (ServerContext, CancellationToken, JoinHandle<()>) {
        let token = Arc::new(FileToken::open(secrets_path(dir)).unwrap());
        let live = token.live.clone();
        let ctx = ServerContext {
            engine: engine_in(dir).await,
            data_dir: dir.to_path_buf(),
            http_status: Arc::new(RwLock::new(HttpStatus {
                listening: false,
                port,
                error: None,
            })),
            token,
            activity: Arc::new(Activity::default()),
            sampler: Arc::new(Mutex::new(ProcessSampler::new())),
            http_enabled: Arc::new(tokio::sync::watch::Sender::new(on)),
        };
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(http_supervisor(HttpSupervisor {
            ctx: ctx.clone(),
            token: live,
            inherited,
            work,
            shutdown: shutdown.clone(),
        }));
        (ctx, shutdown, task)
    }

    fn free_port() -> u16 {
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn listening(ctx: &ServerContext) -> bool {
        ctx.http_status.read().unwrap().listening
    }

    /// Sends one request without a token and returns the raw reply.
    async fn unauthenticated_get(port: u16, path: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut s = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let r =
            format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
        s.write_all(r.as_bytes()).await.unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).await.unwrap();
        out
    }

    #[tokio::test]
    async fn http_toggles_live_and_refused_requests_are_not_activity() {
        let dir = tempfile::tempdir().unwrap();
        let port = free_port();
        let (ctx, shutdown, task) = supervisor(dir.path(), port, true, None).await;
        assert!(wait_until(Duration::from_secs(10), || listening(&ctx)).await);

        let reply = unauthenticated_get(port, "/api/v1/tools").await;
        assert!(reply.starts_with("HTTP/1.1 401"), "{reply}");
        assert_eq!(
            ctx.activity.since_last(),
            None,
            "an unauthenticated request does not keep the core up"
        );

        ctx.http_enabled.send_replace(false);
        assert!(wait_until(Duration::from_secs(10), || !listening(&ctx)).await);
        assert!(
            std::net::TcpStream::connect(("127.0.0.1", port)).is_err(),
            "HTTP off: the port is closed"
        );

        ctx.http_enabled.send_replace(true);
        assert!(wait_until(Duration::from_secs(10), || listening(&ctx)).await);
        assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_ok());
        shutdown.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn monitor_flag_is_cleared_when_http_stops() {
        let dir = tempfile::tempdir().unwrap();
        let work = HttpWork {
            busy: Arc::new(AtomicUsize::new(0)),
            jobs: Arc::default(),
            monitors: Arc::default(),
        };
        let slot = work.monitors.clone();
        let (ctx, shutdown, task) =
            supervisor_with(dir.path(), free_port(), true, None, work).await;
        assert!(wait_until(Duration::from_secs(10), || listening(&ctx)).await);
        // The real runner filled the slot; make it a flag that would hold the core up.
        *slot.lock().unwrap() = Some(Arc::new(AtomicBool::new(true)));
        ctx.http_enabled.send_replace(false);
        assert!(wait_until(Duration::from_secs(10), || slot.lock().unwrap().is_none()).await);
        shutdown.cancel();
        task.await.unwrap();
    }

    /// Connects to `addr` and expects the core to close the connection unanswered.
    async fn closed_at_once(addr: std::net::SocketAddr) -> bool {
        use tokio::io::AsyncReadExt;
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut buf = [0u8; 16];
        // A reset or an end of stream both mean closed.
        matches!(
            timeout(Duration::from_secs(5), s.read(&mut buf)).await,
            Ok(Ok(0) | Err(_))
        )
    }

    #[tokio::test]
    async fn an_inherited_socket_not_served_is_accepted_and_closed() {
        // HTTP off: the service manager's socket is drained, not left pending.
        let dir = tempfile::tempdir().unwrap();
        let inherited = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = inherited.local_addr().unwrap();
        let (ctx, shutdown, task) =
            supervisor(dir.path(), addr.port(), false, Some(inherited)).await;
        assert!(closed_at_once(addr).await);
        assert_eq!(ctx.activity.since_last(), None);
        shutdown.cancel();
        task.await.unwrap();

        // HTTP on, but `api.port` moved: the new port serves, the old socket is drained.
        let dir = tempfile::tempdir().unwrap();
        let inherited = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = inherited.local_addr().unwrap();
        let port = free_port();
        let (ctx, shutdown, task) = supervisor(dir.path(), port, true, Some(inherited)).await;
        assert!(wait_until(Duration::from_secs(10), || listening(&ctx)).await);
        assert_eq!(ctx.http_status.read().unwrap().port, port);
        assert!(closed_at_once(addr).await);
        shutdown.cancel();
        task.await.unwrap();
    }

    #[test]
    fn file_token_rotates_and_the_shared_copy_follows() {
        if std::env::var_os("FURROWLY_API_TOKEN").is_some() {
            return; // the variable would override the stored token this test reads
        }
        let dir = tempfile::tempdir().unwrap();
        let path = secrets_path(dir.path());
        let token = FileToken::open(path.clone()).unwrap();
        let first = token.get();
        assert_eq!(first.len(), 43);
        let shared = token.live.clone();
        let fresh = token.rotate().unwrap();
        assert_ne!(fresh, first);
        assert_eq!(token.get(), fresh);
        assert_eq!(*shared.read().unwrap(), fresh);
        // A restart reads the rotated token back.
        assert_eq!(FileToken::open(path).unwrap().get(), fresh);
    }
}
