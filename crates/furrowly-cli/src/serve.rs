//! `furrowly serve`: the per-user core. It answers the local API on the IPC socket (or pipe),
//! holds `crawl.lock` for its lifetime, runs a background crawl every
//! `crawl.background_interval_mins`, and exits when nothing has used it for
//! [`SERVE_IDLE_TIMEOUT`]. `furrowly serve --detach` starts one in the background.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use furrowly_api::proto::{Request, Response};
use furrowly_api::{
    Activity, Dispatcher, HttpStatus, ListenError, MAX_RESPONSE_FRAME, ServerContext,
    TokenProvider, connect, listen, read_frame, write_frame,
};
use furrowly_core::config::{Config, config_dir};
use furrowly_core::crawler::{RunMode, acquire_crawl_lock};
use furrowly_core::engine::Engine;
use furrowly_core::governor::ProcessSampler;
use furrowly_core::secrets::secrets_path;
use furrowly_http::token::{load_or_create_token, rotate_token};
use serde_json::json;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

use crate::ExitWith;

/// No open connection, request or crawl tick for this long ends the process.
pub const SERVE_IDLE_TIMEOUT: Duration = Duration::from_secs(600);
/// Overrides [`SERVE_IDLE_TIMEOUT`] in whole seconds (tests).
const IDLE_ENV: &str = "FURROWLY_SERVE_IDLE_SECS";
/// How long a stopping core waits for its listener and crawl task to finish.
const STOP_GRACE: Duration = Duration::from_secs(2);
/// How often a core that could not take `crawl.lock` tries again.
const LOCK_RETRY: Duration = Duration::from_secs(60);
/// How long `--detach` waits for the core to answer.
const DETACH_WAIT: Duration = Duration::from_secs(3);

fn idle_timeout() -> Duration {
    std::env::var(IDLE_ENV)
        .ok()
        .and_then(|secs| secs.trim().parse::<u64>().ok())
        .filter(|secs| *secs > 0)
        .map_or(SERVE_IDLE_TIMEOUT, Duration::from_secs)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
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

/// Runs the core until it is idle, signalled, or its listener fails.
pub async fn serve(config: Config, config_path: PathBuf) -> Result<()> {
    let engine = Arc::new(
        crate::open_engine(config.clone())
            .await?
            .with_config_path(config_path),
    );
    let token = Arc::new(FileToken::open(secrets_path(&config_dir()))?);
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
    start_http(&ctx);

    let shutdown = CancellationToken::new();
    let ticking = Arc::new(AtomicBool::new(false));
    // `None` when a one-shot crawl holds the lock; the loop tries again later.
    let lock = acquire_crawl_lock(&config.data_dir).ok().flatten();
    let interval = Duration::from_secs(u64::from(config.crawl.background_interval_mins) * 60);
    let max_runtime = Duration::from_secs(u64::from(config.crawl.background_max_runtime_mins) * 60);
    let crawl = tokio::spawn(crawl_loop(CrawlLoop {
        engine: engine.clone(),
        data_dir: config.data_dir.clone(),
        lock,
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
        () = idle(&ctx.activity, &ticking, idle_timeout()) => None,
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

/// The seam where the loopback HTTP listener and the job runner join this process: they will
/// bind `ctx.http_status` port, fill in `listening` and `error`, and touch `ctx.activity` for
/// every request. Until then the endpoint reports that nothing listens.
fn start_http(ctx: &ServerContext) {
    let mut status = ctx
        .http_status
        .write()
        .unwrap_or_else(PoisonError::into_inner);
    status.listening = false;
    status.error = None;
}

/// Resolves once there has been no open connection, request or crawl tick for `after`.
async fn idle(activity: &Activity, ticking: &AtomicBool, after: Duration) {
    let started = now_ms();
    let limit = i64::try_from(after.as_millis()).unwrap_or(i64::MAX);
    let step = (after / 4).clamp(Duration::from_millis(100), Duration::from_secs(1));
    loop {
        sleep(step).await;
        let busy =
            activity.open_connections.load(Ordering::SeqCst) > 0 || ticking.load(Ordering::SeqCst);
        let last = activity
            .last_request_ms
            .load(Ordering::Relaxed)
            .max(started);
        if !busy && now_ms().saturating_sub(last) >= limit {
            return;
        }
    }
}

struct CrawlLoop {
    engine: Arc<Engine>,
    data_dir: PathBuf,
    lock: Option<File>,
    interval: Duration,
    max_runtime: Duration,
    ticking: Arc<AtomicBool>,
    activity: Arc<Activity>,
    shutdown: CancellationToken,
}

/// Holds `crawl.lock` (taking it as soon as a one-shot crawl lets go) and runs one background
/// crawl per interval, the first one a full interval after start. The crawler itself honours
/// the power and resource policy, so a paused tick ends at once.
async fn crawl_loop(mut c: CrawlLoop) {
    let mut due = Instant::now() + c.interval;
    loop {
        let wake = if c.lock.is_some() {
            due
        } else {
            (Instant::now() + LOCK_RETRY.min(c.interval)).min(due)
        };
        tokio::select! {
            () = c.shutdown.cancelled() => return,
            () = tokio::time::sleep_until(wake.into()) => {}
        }
        if c.lock.is_none() {
            c.lock = acquire_crawl_lock(&c.data_dir).ok().flatten();
        }
        if Instant::now() < due {
            continue;
        }
        if c.lock.is_some() {
            c.ticking.store(true, Ordering::SeqCst);
            let run = c.engine.crawl_locked(RunMode::Background {
                max_runtime: c.max_runtime,
            });
            tokio::select! {
                () = c.shutdown.cancelled() => return,
                done = run => {
                    if let Err(error) = done {
                        eprintln!("furrowly serve: crawl failed: {}", error.public_message());
                    }
                }
            }
            c.ticking.store(false, Ordering::SeqCst);
            c.activity.touch();
        }
        // A full interval after the tick ends, so a long tick never runs back to back.
        due = Instant::now() + c.interval;
    }
}

/// `furrowly serve --detach`: start a core if none answers, and return once it does.
pub async fn detach(config: &Config, config_arg: Option<&Path>) -> Result<()> {
    if answers(&config.data_dir).await {
        return Ok(());
    }
    if !start_with_service_manager() {
        spawn_detached(config_arg)?;
    }
    let end = Instant::now() + DETACH_WAIT;
    while Instant::now() < end {
        if answers(&config.data_dir).await {
            return Ok(());
        }
        sleep(Duration::from_millis(50)).await;
    }
    eprintln!("furrowly: the core did not answer within 3 seconds");
    Err(ExitWith(1).into())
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
    use super::*;

    async fn loop_state(
        dir: &Path,
        lock: Option<File>,
        interval: Duration,
    ) -> (CrawlLoop, Arc<Activity>) {
        let config = Config {
            data_dir: dir.to_path_buf(),
            ..Config::default()
        };
        let engine = Engine::open_with(config, Default::default(), None)
            .await
            .unwrap();
        let activity = Arc::new(Activity::default());
        let state = CrawlLoop {
            engine: Arc::new(engine),
            data_dir: dir.to_path_buf(),
            lock,
            interval,
            max_runtime: Duration::from_secs(5),
            ticking: Arc::new(AtomicBool::new(false)),
            activity: activity.clone(),
            shutdown: CancellationToken::new(),
        };
        (state, activity)
    }

    async fn wait_for(activity: &Activity, within: Duration) -> bool {
        let end = Instant::now() + within;
        while Instant::now() < end {
            if activity.last_request_ms.load(Ordering::Relaxed) != 0 {
                return true;
            }
            sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[tokio::test]
    async fn crawl_loop_ticks_when_it_holds_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let lock = acquire_crawl_lock(dir.path()).unwrap();
        assert!(lock.is_some());
        let (state, activity) = loop_state(dir.path(), lock, Duration::from_millis(100)).await;
        let stop = state.shutdown.clone();
        let task = tokio::spawn(crawl_loop(state));
        // A finished tick counts as activity.
        assert!(wait_for(&activity, Duration::from_secs(5)).await);
        stop.cancel();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn crawl_loop_skips_ticks_until_the_lock_is_free() {
        let dir = tempfile::tempdir().unwrap();
        let one_shot = acquire_crawl_lock(dir.path()).unwrap().unwrap();
        let (state, activity) = loop_state(dir.path(), None, Duration::from_millis(100)).await;
        let stop = state.shutdown.clone();
        let task = tokio::spawn(crawl_loop(state));
        assert!(
            !wait_for(&activity, Duration::from_millis(600)).await,
            "no tick while a one-shot holds the lock"
        );
        drop(one_shot);
        assert!(wait_for(&activity, Duration::from_secs(5)).await);
        // The loop now holds the lock itself.
        assert!(acquire_crawl_lock(dir.path()).unwrap().is_none());
        stop.cancel();
        task.await.unwrap();
        assert!(acquire_crawl_lock(dir.path()).unwrap().is_some());
    }

    #[tokio::test]
    async fn idle_waits_for_connections_and_ticks() {
        let activity = Arc::new(Activity::default());
        let ticking = AtomicBool::new(false);
        activity.open_connections.store(1, Ordering::SeqCst);
        let held = timeout(
            Duration::from_millis(600),
            idle(&activity, &ticking, Duration::from_millis(200)),
        )
        .await;
        assert!(held.is_err(), "an open connection is not idle");
        activity.open_connections.store(0, Ordering::SeqCst);
        ticking.store(true, Ordering::SeqCst);
        let held = timeout(
            Duration::from_millis(600),
            idle(&activity, &ticking, Duration::from_millis(200)),
        )
        .await;
        assert!(held.is_err(), "a crawl tick in flight is not idle");
        ticking.store(false, Ordering::SeqCst);
        timeout(
            Duration::from_secs(3),
            idle(&activity, &ticking, Duration::from_millis(200)),
        )
        .await
        .expect("idle once nothing is busy");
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
