//! `furrowly serve`: the per-user core. It answers the local API on the IPC socket (or pipe),
//! serves the loopback HTTP API with its job runner when `http_enabled` (see [`start_http`]),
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
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

use anyhow::Result;
use furrowly_api::proto::{Request, Response};
use furrowly_api::{
    Activity, Dispatcher, HttpStatus, ListenError, MAX_RESPONSE_FRAME, ServerContext,
    TokenProvider, connect, listen, read_frame, write_frame,
};
use furrowly_core::config::{Config, config_dir};
use furrowly_core::crawler::RunMode;
use furrowly_core::engine::Engine;
use furrowly_core::governor::ProcessSampler;
use furrowly_core::jobs::runner::RunnerActivity;
use furrowly_core::secrets::secrets_path;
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
/// How long `--detach` waits for the core to answer.
const DETACH_WAIT: Duration = Duration::from_secs(3);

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
    };
    // Before the HTTP port and job runner: a second core must not grab them, even briefly.
    // (Two cores starting at once still race; the IPC listener below settles that.)
    if answers(&config.data_dir).await {
        println!("furrowly core already running");
        return Ok(());
    }
    let shutdown = CancellationToken::new();
    let http_busy = Arc::new(AtomicUsize::new(0));
    let jobs: Arc<OnceLock<RunnerActivity>> = Arc::default();
    let http = if config.http_enabled {
        start_http(
            &ctx,
            live_token,
            inherited,
            HttpWork {
                busy: http_busy.clone(),
                jobs: jobs.clone(),
            },
            shutdown.clone(),
        )
        .await
    } else {
        None
    };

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
                || jobs.get().is_some_and(RunnerActivity::busy)
        }, idle_timeout()) => None,
        () = crate::signal::shutdown() => None,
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
    if let Some(http) = http {
        let _ = timeout(STOP_GRACE, http).await;
    }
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

/// Starts the loopback HTTP API and the Phase 6 job runner in this process (the same
/// `api_cmd::run_http` as `furrowly api`), sharing the engine, the token lock and `activity`.
/// It serves `inherited` when given, else binds `127.0.0.1:<api.port>`. A port that cannot be
/// bound (another `furrowly api` holds it) is logged and reported in `ctx.http_status`; IPC
/// keeps running either way.
async fn start_http(
    ctx: &ServerContext,
    token: Arc<RwLock<String>>,
    inherited: Option<std::net::TcpListener>,
    work: HttpWork,
    shutdown: CancellationToken,
) -> Option<JoinHandle<()>> {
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
            return None;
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
    };
    Some(tokio::spawn(async move {
        let ready = |runner: Option<RunnerActivity>| {
            if let Some(runner) = runner {
                let _ = work.jobs.set(runner);
            }
        };
        match crate::api_cmd::run_http(state, listener, shutdown, ready).await {
            Ok(()) => set(false, port, None),
            Err(error) => {
                eprintln!("furrowly serve: HTTP API stopped: {error:#}");
                set(false, port, Some("the HTTP API stopped".to_owned()));
            }
        }
    }))
}

/// What keeps the core up on the HTTP side: requests in flight, and the job runner once
/// `run_http` started one.
struct HttpWork {
    busy: Arc<AtomicUsize>,
    jobs: Arc<OnceLock<RunnerActivity>>,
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

/// `furrowly serve --detach`: start a core if none answers, and return once it does.
pub async fn detach(config: &Config, config_arg: Option<&Path>) -> Result<()> {
    let data_dir = &config.data_dir;
    if answers(data_dir).await {
        return Ok(());
    }
    // The service manager is a blocking command.
    let managed = tokio::task::spawn_blocking(start_with_service_manager)
        .await
        .unwrap_or(false);
    let up = start_core(
        || answers(data_dir),
        managed,
        || spawn_detached(config_arg),
        DETACH_WAIT,
    )
    .await?;
    if up {
        return Ok(());
    }
    eprintln!("furrowly: the core did not answer within 3 seconds");
    Err(ExitWith(1).into())
}

/// Waits up to `window` for `probe` to see a core. When the service manager `managed` to start
/// one, it gets the first half of the window; if nothing answers by then (or nothing was
/// started) `spawn` starts a core directly, once.
async fn start_core<P, F>(
    probe: P,
    managed: bool,
    spawn: impl FnOnce() -> Result<()>,
    window: Duration,
) -> Result<bool>
where
    P: Fn() -> F,
    F: Future<Output = bool>,
{
    let end = Instant::now() + window;
    if managed && answers_before(&probe, Instant::now() + window / 2).await {
        return Ok(true);
    }
    spawn()?;
    Ok(answers_before(&probe, end).await)
}

async fn answers_before<P, F>(probe: &P, end: Instant) -> bool
where
    P: Fn() -> F,
    F: Future<Output = bool>,
{
    loop {
        if probe().await {
            return true;
        }
        if Instant::now() >= end {
            return false;
        }
        sleep(Duration::from_millis(50)).await;
    }
}

/// True when a core answers `hello` on this user's endpoint.
async fn answers(data_dir: &Path) -> bool {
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
fn spawn_detached(config_arg: Option<&Path>) -> Result<()> {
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
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        command.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
    }
    command.spawn()?;
    Ok(())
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
        Arc::new(Engine::open_with(config, limits, None).await.unwrap())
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
            Ok(())
        };
        // The service manager "started" a core that never answers: spawn directly, once.
        let none = || async { false };
        let up = start_core(none, true, spawn, Duration::from_millis(400)).await;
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
                Ok(())
            },
            Duration::from_secs(2),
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
        )
        .await;
        assert!(up.unwrap());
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
