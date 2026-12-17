//! The on-demand headless browser: discovery, the SSRF-guarded egress proxy every
//! browser request goes through, CDP interception, and the process lifecycle.

pub mod cdp;
pub mod discover;
mod intercept;
pub mod proxy;
pub mod safety;
pub mod session;

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{File, OpenOptions};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::process::{Child, Command};
use tokio::sync::oneshot;
use url::Url;

use crate::config::BrowserConfig;
use cdp::CdpConn;
use discover::{FoundBrowser, NOT_FOUND_MESSAGE, discover};
use intercept::{Interceptor, PageState, truncate};
use proxy::{EgressPolicy, EgressProxy};

const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);
const PAGE_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_HTML: usize = 5 * 1024 * 1024;
const MAX_SCREENSHOT: usize = 5 * 1024 * 1024;
const MAX_SCREENSHOT_HEIGHT: f64 = 16_384.0;
const UA_SUFFIX: &str = " Furrowly/0.1";

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BrowserError {
    #[error("{NOT_FOUND_MESSAGE}")]
    NotFound,
    #[error("the browser is disabled (browser.enabled = false)")]
    Disabled,
    #[error("browser launch failed: {0}")]
    Launch(String),
    #[error("blocked: {0}")]
    Blocked(String),
    #[error("refused: {0}")]
    Refused(String),
    #[error("limit reached: {0}")]
    LimitReached(&'static str),
    #[error("browser operation timed out")]
    Timeout,
    #[error("browser session not found")]
    SessionNotFound,
    #[error("browser profile {0:?} is in use")]
    ProfileInUse(String),
    #[error(
        "profile names are 1-32 characters of a-z, 0-9, '_' and '-', starting with a letter or digit"
    )]
    BadProfileName,
    /// Only `login` creates a profile; a scrape or session must name one that exists.
    #[error("browser profile does not exist (create it with \"furrowly browser login\")")]
    UnknownProfile,
    #[error(
        "named browser profiles are disabled on Windows because DevTools would listen on a local port; set browser.allow_devtools_port = true to allow it (any program on this PC could then control the browser)"
    )]
    NamedProfileDevToolsRefused,
    #[error("browser protocol error: {0}")]
    Cdp(String),
}

fn devtools_port_allowed(is_windows: bool, named_profile: bool, opt_in: bool) -> bool {
    !(is_windows && named_profile && !opt_in)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WaitFor {
    Ms(u64),
    Selector(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Target {
    Ref(String),
    Selector(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PageAction {
    Wait(WaitFor),
    Click(Target),
    Write(String),
    Press(String),
    Scroll { down: bool, target: Option<Target> },
    Screenshot { full_page: bool },
    Scrape,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionResult {
    Screenshot(Screenshot),
    Scrape(String),
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Screenshot {
    #[serde(skip_deserializing, default = "jpeg")]
    pub mime: &'static str,
    pub bytes: Vec<u8>,
}

fn jpeg() -> &'static str {
    "image/jpeg"
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavOutcome {
    pub final_url: Url,
    pub status: Option<u16>,
}

#[derive(Debug, Clone)]
pub struct BrowserStatus {
    pub found: Option<FoundBrowser>,
    pub running: bool,
    pub sessions: usize,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `[a-z0-9][a-z0-9_-]{0,31}`: no path separators, dots or leading dashes.
pub(crate) fn valid_profile_name(name: &str) -> bool {
    let b = name.as_bytes();
    (1..=32).contains(&b.len())
        && (b[0].is_ascii_lowercase() || b[0].is_ascii_digit())
        && b.iter()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b'_' || *c == b'-')
}

/// One browser process with its own proxy. Dropping the last `Arc` kills the process;
/// the waiter task reaps it and only then deletes a throwaway profile dir.
struct Proc {
    conn: Arc<CdpConn>,
    intercept: Arc<Interceptor>,
    proxy: EgressProxy,
    default_ctx: String,
    alive: Arc<AtomicBool>,
    pages: AtomicUsize,
    idle_gen: AtomicU64,
    /// Fires the waiter task's kill; dropping it does too.
    kill: Mutex<Option<oneshot::Sender<()>>>,
}

impl Proc {
    fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst) && !self.conn.is_closed()
    }

    fn kill(&self) {
        if let Some(kill) = lock(&self.kill).take() {
            let _ = kill.send(());
        }
    }
}

#[derive(Default)]
struct Procs {
    throwaway: Option<Arc<Proc>>,
    named: HashMap<String, Arc<Proc>>,
    logins: HashSet<String>,
}

struct Inner {
    cfg: BrowserConfig,
    data_dir: PathBuf,
    policy: EgressPolicy,
    procs: Mutex<Procs>,
    /// Serialises launches, reaping and profile hand-offs.
    launch: tokio::sync::Mutex<()>,
    sessions: AtomicUsize,
}

/// One reserved session slot. Dropping it releases the slot, so a cancelled `open_page`
/// future or any error path gives it back exactly once; success moves it into the page.
struct SessionSlot {
    mgr: Arc<Inner>,
}

impl SessionSlot {
    fn reserve(mgr: &Arc<Inner>) -> Result<Self, BrowserError> {
        if mgr.sessions.fetch_add(1, Ordering::SeqCst) >= mgr.cfg.max_sessions {
            mgr.sessions.fetch_sub(1, Ordering::SeqCst);
            return Err(BrowserError::LimitReached("browser sessions"));
        }
        Ok(Self { mgr: mgr.clone() })
    }
}

impl Drop for SessionSlot {
    fn drop(&mut self) {
        self.mgr.sessions.fetch_sub(1, Ordering::SeqCst);
    }
}

/// One page counted on a process. Dropping it before it is disarmed (a cancelled `open_page`
/// future or a failed `new_page`) releases that page exactly once.
struct ProcLease {
    inner: Arc<Inner>,
    proc: Arc<Proc>,
    armed: bool,
}

impl Drop for ProcLease {
    fn drop(&mut self) {
        if self.armed {
            Inner::release(&self.inner, &self.proc);
        }
    }
}

pub struct BrowserManager {
    inner: Arc<Inner>,
    sessions: Arc<session::Sessions>,
    limits: safety::SessionLimits,
}

impl BrowserManager {
    /// Nothing is launched until the first `open_page`.
    pub fn new(cfg: BrowserConfig, data_dir: PathBuf, policy: EgressPolicy) -> Self {
        // A process killed by a signal or SIGKILL leaves its throwaway profile behind.
        sweep_stale_tmp(&data_dir.join("browser").join("tmp"), STALE_TMP_AGE);
        BrowserManager {
            inner: Arc::new(Inner {
                cfg,
                data_dir,
                policy,
                procs: Mutex::default(),
                launch: tokio::sync::Mutex::new(()),
                sessions: AtomicUsize::new(0),
            }),
            sessions: Arc::default(),
            limits: safety::SessionLimits::default(),
        }
    }

    /// Kills every browser process and waits (up to 3 s) until each has exited, so a process
    /// that stops on a signal leaves none behind. Pages still open fail from then on.
    pub async fn shutdown(&self) {
        let procs: Vec<Arc<Proc>> = {
            let mut procs = lock(&self.inner.procs);
            let named: Vec<_> = procs.named.drain().map(|(_, p)| p).collect();
            procs.throwaway.take().into_iter().chain(named).collect()
        };
        for proc in &procs {
            proc.kill();
        }
        for _ in 0..120 {
            if procs.iter().all(|p| !p.alive.load(Ordering::SeqCst)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    /// A throwaway page in its own browser context, or the named profile's only page.
    pub async fn open_page(&self, profile: Option<&str>) -> Result<PageHandle, BrowserError> {
        let inner = &self.inner;
        if profile.is_some_and(|n| !valid_profile_name(n)) {
            return Err(BrowserError::BadProfileName);
        }
        // A caller must not create profile directories: only `login` does.
        if profile.is_some_and(|n| !inner.profiles_root().join(n).is_dir()) {
            return Err(BrowserError::UnknownProfile);
        }
        if !devtools_port_allowed(
            cfg!(windows),
            profile.is_some(),
            inner.cfg.allow_devtools_port,
        ) {
            return Err(BrowserError::NamedProfileDevToolsRefused);
        }
        inner.found()?;
        let slot = SessionSlot::reserve(inner)?;
        let proc = inner.proc_for(profile).await?;
        let mut lease = ProcLease {
            inner: inner.clone(),
            proc: proc.clone(),
            armed: true,
        };
        match new_page(&proc, profile.is_none()).await {
            Ok((ctx, state, session, target)) => {
                lease.armed = false;
                Ok(PageHandle {
                    inner: Some(PageInner {
                        mgr: inner.clone(),
                        proc,
                        session,
                        target,
                        ctx,
                        throwaway: profile.is_none(),
                        state,
                        _slot: slot,
                    }),
                })
            }
            Err(e) => Err(e),
        }
    }

    /// A headed window on the named profile, behind the same proxy and flags (minus
    /// `--headless` and DevTools, which nothing drives). Returns when it exits.
    pub async fn login(&self, profile: &str, start_url: Option<&Url>) -> Result<(), BrowserError> {
        let inner = &self.inner;
        if !valid_profile_name(profile) {
            return Err(BrowserError::BadProfileName);
        }
        if let Some(u) = start_url.filter(|u| !matches!(u.scheme(), "http" | "https")) {
            return Err(BrowserError::Blocked(format!(
                "{} URLs are not allowed",
                u.scheme()
            )));
        }
        let found = inner.found()?;
        let _release = inner.claim_profile(profile).await?;
        let proxy = EgressProxy::start(inner.policy.clone())
            .await
            .map_err(|e| BrowserError::Launch(format!("egress proxy: {e}")))?;
        let dir = inner.profile_dir(profile)?;
        let start = start_url.map_or("about:blank", Url::as_str);
        let mut child = Command::new(&found.path)
            .args(flags(false, proxy.addr(), &dir, start))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                BrowserError::Launch(format!("could not start the browser: {}", e.kind()))
            })?;
        let _ = child.wait().await;
        Ok(())
    }

    pub fn status(&self) -> BrowserStatus {
        let procs = lock(&self.inner.procs);
        let running = procs
            .throwaway
            .iter()
            .chain(procs.named.values())
            .any(|p| p.alive());
        BrowserStatus {
            found: discover(self.inner.cfg.executable.as_deref()),
            running,
            sessions: self.inner.sessions.load(Ordering::SeqCst),
        }
    }

    pub fn profiles(&self) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(self.inner.profiles_root())
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| valid_profile_name(n))
            .collect();
        names.sort();
        names
    }

    /// `Ok(false)` when there was no such profile.
    pub fn remove_profile(&self, name: &str) -> Result<bool, BrowserError> {
        if !valid_profile_name(name) {
            return Err(BrowserError::BadProfileName);
        }
        // Held while checking and deleting, so no launch or login can start in between.
        let Ok(_l) = self.inner.launch.try_lock() else {
            return Err(BrowserError::ProfileInUse(name.to_owned()));
        };
        {
            let procs = lock(&self.inner.procs);
            if procs.named.get(name).is_some_and(|p| p.alive()) || procs.logins.contains(name) {
                return Err(BrowserError::ProfileInUse(name.to_owned()));
            }
        }
        match std::fs::remove_dir_all(self.inner.profiles_root().join(name)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(BrowserError::Launch(format!(
                "could not remove the profile: {}",
                e.kind()
            ))),
        }
    }
}

struct LoginGuard(Arc<Inner>, String);

impl Drop for LoginGuard {
    fn drop(&mut self) {
        lock(&self.0.procs).logins.remove(&self.1);
    }
}

impl Inner {
    fn found(&self) -> Result<FoundBrowser, BrowserError> {
        if !self.cfg.enabled {
            return Err(BrowserError::Disabled);
        }
        discover(self.cfg.executable.as_deref()).ok_or(BrowserError::NotFound)
    }

    fn browser_root(&self) -> Result<PathBuf, BrowserError> {
        let root = self.data_dir.join("browser");
        std::fs::create_dir_all(&root).map_err(io_launch)?;
        private(&root)?;
        Ok(root)
    }

    fn profiles_root(&self) -> PathBuf {
        self.data_dir.join("browser").join("profiles")
    }

    fn profile_dir(&self, name: &str) -> Result<PathBuf, BrowserError> {
        self.browser_root()?;
        let dir = self.profiles_root().join(name);
        std::fs::create_dir_all(&dir).map_err(io_launch)?;
        private(&dir)?;
        Ok(dir)
    }

    /// The running process for `profile` (launching or relaunching it), with one more
    /// page counted on it. Named profiles allow one page at a time.
    async fn proc_for(self: &Arc<Self>, profile: Option<&str>) -> Result<Arc<Proc>, BrowserError> {
        let _l = self.launch.lock().await;
        let existing = {
            let procs = lock(&self.procs);
            if let Some(n) = profile
                && procs.logins.contains(n)
            {
                return Err(BrowserError::ProfileInUse(n.to_owned()));
            }
            match profile {
                Some(n) => procs.named.get(n),
                None => procs.throwaway.as_ref(),
            }
            .filter(|p| p.alive())
            .cloned()
        };
        let proc = match existing {
            Some(p) => p,
            None => {
                let p = Arc::new(self.launch_proc(profile).await?);
                let mut procs = lock(&self.procs);
                match profile {
                    Some(n) => procs.named.insert(n.to_owned(), p.clone()),
                    None => procs.throwaway.replace(p.clone()),
                };
                p
            }
        };
        if let Some(n) = profile
            && proc.pages.load(Ordering::SeqCst) > 0
        {
            return Err(BrowserError::ProfileInUse(n.to_owned()));
        }
        proc.pages.fetch_add(1, Ordering::SeqCst);
        proc.idle_gen.fetch_add(1, Ordering::SeqCst);
        Ok(proc)
    }

    /// Stops an idle headless process on `profile` and reserves it for a login window.
    /// The returned guard frees the reservation even when `login` is cancelled while waiting.
    async fn claim_profile(self: &Arc<Self>, profile: &str) -> Result<LoginGuard, BrowserError> {
        let _l = self.launch.lock().await;
        let (guard, old) = {
            let mut procs = lock(&self.procs);
            if procs.logins.contains(profile)
                || procs
                    .named
                    .get(profile)
                    .is_some_and(|p| p.pages.load(Ordering::SeqCst) > 0)
            {
                return Err(BrowserError::ProfileInUse(profile.to_owned()));
            }
            procs.logins.insert(profile.to_owned());
            let guard = LoginGuard(self.clone(), profile.to_owned());
            (guard, procs.named.remove(profile))
        };
        if let Some(old) = old {
            let alive = old.alive.clone();
            old.kill();
            drop(old);
            // The profile lock is held until the old process has exited.
            for _ in 0..200 {
                if !alive.load(Ordering::SeqCst) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        Ok(guard)
    }

    /// One page fewer on `proc`; the last one starts the idle timer.
    fn release(self: &Arc<Self>, proc: &Arc<Proc>) {
        if proc.pages.fetch_sub(1, Ordering::SeqCst) != 1 {
            return;
        }
        let generation = proc.idle_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let (me, proc) = (self.clone(), proc.clone());
        // Without a runtime (a page dropped after shutdown) there is no idle timer;
        // the process dies with the last `Arc`.
        let Ok(rt) = tokio::runtime::Handle::try_current() else {
            return;
        };
        rt.spawn(async move {
            tokio::time::sleep(Duration::from_secs(me.cfg.idle_secs)).await;
            let _l = me.launch.lock().await;
            if proc.pages.load(Ordering::SeqCst) != 0
                || proc.idle_gen.load(Ordering::SeqCst) != generation
            {
                return;
            }
            let mut procs = lock(&me.procs);
            if procs
                .throwaway
                .as_ref()
                .is_some_and(|p| Arc::ptr_eq(p, &proc))
            {
                procs.throwaway = None;
            }
            procs.named.retain(|_, p| !Arc::ptr_eq(p, &proc));
        });
    }

    async fn launch_proc(&self, profile: Option<&str>) -> Result<Proc, BrowserError> {
        let found = self.found()?;
        let proxy = EgressProxy::start(self.policy.clone())
            .await
            .map_err(|e| BrowserError::Launch(format!("egress proxy: {e}")))?;
        let (dir, temp) = match profile {
            Some(n) => (self.profile_dir(n)?, None),
            None => {
                let tmp = self.browser_root()?.join("tmp");
                std::fs::create_dir_all(&tmp).map_err(io_launch)?;
                let t = tempfile::Builder::new()
                    .prefix("p")
                    .tempdir_in(&tmp)
                    .map_err(io_launch)?;
                let owner = hold_owner_lock(t.path()).map_err(io_launch)?;
                (t.path().to_path_buf(), Some((t, owner)))
            }
        };
        let mut cmd = Command::new(&found.path);
        cmd.args(flags(true, proxy.addr(), &dir, "about:blank"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .kill_on_drop(true);
        let (mut child, conn) = spawn_with_devtools(cmd).await?;
        let (kill, kill_rx) = oneshot::channel::<()>();
        let alive = Arc::new(AtomicBool::new(true));
        let setup = async {
            let conn = Arc::new(conn);
            // Over the pipe this first reply is the sign that the browser has started.
            let version = conn
                .call_within(LAUNCH_TIMEOUT, None, "Browser.getVersion", json!({}))
                .await
                .map_err(|e| startup_failed(e == BrowserError::Timeout))?;
            let ua = format!("{}{UA_SUFFIX}", version["userAgent"].as_str().unwrap_or(""));
            let targets = conn.call(None, "Target.getTargets", json!({})).await?;
            let default_ctx = targets["targetInfos"]
                .as_array()
                .and_then(|t| t.iter().find(|t| t["type"] == "page"))
                .and_then(|t| t["browserContextId"].as_str())
                .unwrap_or("")
                .to_owned();
            let intercept = Arc::new(Interceptor::new(
                conn.clone(),
                self.policy.allow.clone(),
                ua,
            ));
            let task = tokio::spawn(intercept.clone().run(conn.events()));
            conn.call(
                None,
                "Browser.setDownloadBehavior",
                json!({"behavior": "deny"}),
            )
            .await?;
            conn.call(None, "Target.setDiscoverTargets", json!({"discover": true}))
                .await?;
            conn.call(
                None,
                "Target.setAutoAttach",
                json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}),
            )
            .await?;
            Ok::<_, BrowserError>((conn, intercept, default_ctx, task))
        };
        let (conn, intercept, default_ctx, mut task) = match setup.await {
            Ok(s) => s,
            Err(e) => {
                let _ = child.kill().await;
                return Err(e);
            }
        };
        let flag = alive.clone();
        let mut closed = conn.closed_watch();
        tokio::spawn(async move {
            tokio::select! {
                _ = child.wait() => {}
                _ = kill_rx => {}
                // Without CDP, paused targets would hang and new ones run unguarded.
                _ = closed.wait_for(|c| *c) => {}
                // The interceptor stops only if it lost events: fail closed.
                _ = &mut task => {}
            }
            let _ = child.kill().await;
            task.abort();
            flag.store(false, Ordering::SeqCst);
            if let Some((t, owner)) = temp {
                // Windows keeps files of exiting browser helper processes locked for a moment,
                // and TempDir's own drop tries once: retry for up to 10 s.
                let path = t.path().to_path_buf();
                drop(owner);
                for _ in 0..40 {
                    if std::fs::remove_dir_all(&path).is_ok() || !path.exists() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                drop(t);
            }
        });
        Ok(Proc {
            conn,
            intercept,
            proxy,
            default_ctx,
            alive,
            pages: AtomicUsize::new(0),
            idle_gen: AtomicU64::new(0),
            kill: Mutex::new(Some(kill)),
        })
    }
}

fn startup_failed(timed_out: bool) -> BrowserError {
    BrowserError::Launch(if timed_out {
        "the browser did not start within 30 s".into()
    } else {
        "the browser exited during startup (is the profile open elsewhere?)".into()
    })
}

fn spawn_failed(e: std::io::Error) -> BrowserError {
    BrowserError::Launch(format!("could not start the browser: {}", e.kind()))
}

/// Starts the browser with DevTools on a pipe pair it gets as fds 3 (it reads) and 4 (it
/// writes), matching `--remote-debugging-pipe` in [`flags`].
#[cfg(unix)]
async fn spawn_with_devtools(mut cmd: Command) -> Result<(Child, CdpConn), BrowserError> {
    use std::os::fd::AsRawFd;
    let pipe_failed =
        |e: std::io::Error| BrowserError::Launch(format!("DevTools pipe: {}", e.kind()));
    // std creates both ends close-on-exec, so no other child inherits them.
    let (from_browser, browser_write) = std::io::pipe().map_err(pipe_failed)?;
    let (browser_read, to_browser) = std::io::pipe().map_err(pipe_failed)?;
    let (read, write) = (browser_read.as_raw_fd(), browser_write.as_raw_fd());
    // SAFETY: the closure runs between fork and exec and calls only async-signal-safe
    // functions (fcntl, dup2, errno); it touches no memory shared with other threads.
    unsafe {
        cmd.pre_exec(move || {
            // Moved off fd 3 first, or dup2(read, 3) would close it.
            let write = if write == 3 {
                libc::fcntl(write, libc::F_DUPFD_CLOEXEC, 5)
            } else {
                write
            };
            // dup2 onto the same fd keeps close-on-exec, so clear it on both explicitly.
            if write < 0
                || libc::dup2(read, 3) < 0
                || libc::dup2(write, 4) < 0
                || libc::fcntl(3, libc::F_SETFD, 0) < 0
                || libc::fcntl(4, libc::F_SETFD, 0) < 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let child = cmd.stderr(Stdio::null()).spawn().map_err(spawn_failed)?;
    // Only the browser holds its ends now, so its exit is an EOF here.
    drop((browser_read, browser_write));
    let conn = CdpConn::over_pipe(from_browser, to_browser).map_err(pipe_failed)?;
    Ok((child, conn))
}

/// Starts the browser and connects to the loopback DevTools port it prints on stderr.
#[cfg(not(unix))]
async fn spawn_with_devtools(mut cmd: Command) -> Result<(Child, CdpConn), BrowserError> {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut child = cmd.stderr(Stdio::piped()).spawn().map_err(spawn_failed)?;
    let Some(stderr) = child.stderr.take() else {
        return Err(BrowserError::Launch("the browser has no stderr".into()));
    };
    let mut lines = BufReader::new(stderr).lines();
    let ws = tokio::time::timeout(LAUNCH_TIMEOUT, async {
        while let Ok(Some(line)) = lines.next_line().await {
            if let Some((_, url)) = line.split_once("DevTools listening on ") {
                return Some(url.trim().to_owned());
            }
        }
        None
    })
    .await;
    let ws = match ws {
        Ok(Some(ws)) if ws.starts_with("ws://127.0.0.1:") || ws.starts_with("ws://[::1]:") => ws,
        other => {
            let _ = child.kill().await;
            return Err(startup_failed(other.is_err()));
        }
    };
    // Keep draining stderr so the browser never blocks on a full pipe.
    tokio::spawn(async move { while let Ok(Some(_)) = lines.next_line().await {} });
    match CdpConn::connect(&ws).await {
        Ok(conn) => Ok((child, conn)),
        Err(e) => {
            let _ = child.kill().await;
            Err(e)
        }
    }
}

/// Marks a throwaway profile dir as in use: the lock lives as long as the browser's waiter task
/// and the OS drops it when the process dies, however it dies.
const OWNER_LOCK: &str = ".furrowly-owner";
/// A throwaway dir with no owner lock file counts as stale after this long.
const STALE_TMP_AGE: Duration = Duration::from_secs(300);

fn hold_owner_lock(dir: &Path) -> std::io::Result<File> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(dir.join(OWNER_LOCK))?;
    file.lock()?;
    Ok(file)
}

/// Deletes the throwaway profile dirs under `tmp` that no browser owns: one whose owner lock
/// is free (its process is gone), or, with no lock file, one at least `max_age` old.
fn sweep_stale_tmp(tmp: &Path, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(tmp) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let dir = entry.path();
        let stale = match OpenOptions::new().write(true).open(dir.join(OWNER_LOCK)) {
            Ok(lock) => lock.try_lock().is_ok(),
            Err(_) => entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age >= max_age),
        };
        if stale {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

fn io_launch(e: std::io::Error) -> BrowserError {
    BrowserError::Launch(format!("profile directory: {}", e.kind()))
}

#[cfg(unix)]
fn private(dir: &Path) -> Result<(), BrowserError> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).map_err(io_launch)
}

#[cfg(not(unix))]
fn private(_: &Path) -> Result<(), BrowserError> {
    Ok(())
}

/// Never `--no-sandbox`: the renderer sandbox is the main defence against the page.
fn flags(headless: bool, proxy: SocketAddr, dir: &Path, start: &str) -> Vec<OsString> {
    let mut user_data = OsString::from("--user-data-dir=");
    user_data.push(dir);
    let mut args: Vec<OsString> = Vec::new();
    if headless {
        args.push("--headless=new".into());
        // A loopback port has no authentication: any local process could drive the browser
        // (cookies, file:// reads). The pipe is held by the browser and Furrowly only.
        #[cfg(unix)]
        args.push("--remote-debugging-pipe".into());
        // shortcut: Windows still uses a loopback port (the pipe needs inherited handles via
        // --remote-debugging-io-pipes, unverified); upgrade when it can be tested on Windows.
        #[cfg(not(unix))]
        args.push("--remote-debugging-port=0".into());
    }
    args.push(user_data);
    args.push(format!("--proxy-server=http://{proxy}").into());
    for a in [
        "--proxy-bypass-list=<-loopback>",
        "--disable-quic",
        "--dns-prefetch-disable",
        "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-extensions",
        "--disable-sync",
        "--disable-background-networking",
        "--disable-component-update",
        "--disable-default-apps",
        "--disable-features=Translate,OptimizationHints,MediaRouter,AutofillServerCommunication",
        "--password-store=basic",
        "--use-mock-keychain",
        "--mute-audio",
        // Headless needs no GPU, and a small /dev/shm (containers, CI runners) stalls Chrome's
        // startup under load.
        "--disable-gpu",
        "--disable-dev-shm-usage",
        "--window-size=1280,800",
    ] {
        args.push(a.into());
    }
    args.push(start.into());
    args
}

/// Creates the context (throwaway) and the page, and waits until the page is guarded.
async fn new_page(
    proc: &Proc,
    throwaway: bool,
) -> Result<(String, Arc<PageState>, String, String), BrowserError> {
    let conn = &proc.conn;
    let ctx = if throwaway {
        let r = conn
            .call(
                None,
                "Target.createBrowserContext",
                json!({"disposeOnDetach": true}),
            )
            .await?;
        r["browserContextId"].as_str().unwrap_or("").to_owned()
    } else {
        proc.default_ctx.clone()
    };
    let (state, rx) = proc.intercept.register(&ctx);
    let mut guard = NewPageGuard {
        proc,
        ctx: ctx.clone(),
        throwaway,
        armed: true,
    };
    let made = async {
        if throwaway {
            conn.call(
                None,
                "Browser.setDownloadBehavior",
                json!({"behavior": "deny", "browserContextId": ctx}),
            )
            .await?;
        }
        conn.call(
            None,
            "Target.createTarget",
            json!({"url": "about:blank", "browserContextId": ctx}),
        )
        .await?;
        tokio::time::timeout(PAGE_TIMEOUT, rx)
            .await
            .map_err(|_| BrowserError::Timeout)?
            .map_err(|_| BrowserError::Cdp("page could not be guarded".into()))
    }
    .await;
    match made {
        Ok((session, target)) => {
            guard.armed = false;
            Ok((ctx, state, session, target))
        }
        Err(e) => {
            proc.intercept.unregister(&ctx);
            if throwaway {
                let _ = conn
                    .call(
                        None,
                        "Target.disposeBrowserContext",
                        json!({"browserContextId": ctx}),
                    )
                    .await;
            }
            guard.armed = false;
            Err(e)
        }
    }
}

/// Cleans up a half-created page if `new_page` is cancelled while awaiting the browser.
struct NewPageGuard<'a> {
    proc: &'a Proc,
    ctx: String,
    throwaway: bool,
    armed: bool,
}

impl Drop for NewPageGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        self.proc.intercept.unregister(&self.ctx);
        if self.throwaway
            && let Ok(rt) = tokio::runtime::Handle::try_current()
        {
            let (conn, ctx) = (self.proc.conn.clone(), self.ctx.clone());
            rt.spawn(async move {
                let _ = conn
                    .call(
                        None,
                        "Target.disposeBrowserContext",
                        json!({"browserContextId": ctx}),
                    )
                    .await;
            });
        }
    }
}

/// One open page. Dropping it closes the page in the background; `close` waits.
pub struct PageHandle {
    inner: Option<PageInner>,
}

struct PageInner {
    mgr: Arc<Inner>,
    proc: Arc<Proc>,
    session: String,
    target: String,
    ctx: String,
    throwaway: bool,
    state: Arc<PageState>,
    _slot: SessionSlot,
}

impl PageInner {
    fn check(&self) -> Result<(), BrowserError> {
        match self.state.blocked() {
            Some(why) => Err(BrowserError::Blocked(why)),
            None => Ok(()),
        }
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, BrowserError> {
        self.check()?;
        let r = self
            .proc
            .conn
            .call(Some(&self.session), method, params)
            .await;
        self.check()?;
        r
    }

    async fn close(self) {
        let conn = &self.proc.conn;
        let _ = conn
            .call(None, "Target.closeTarget", json!({"targetId": self.target}))
            .await;
        if self.throwaway {
            let _ = conn
                .call(
                    None,
                    "Target.disposeBrowserContext",
                    json!({"browserContextId": self.ctx}),
                )
                .await;
        }
        self.proc.intercept.unregister(&self.ctx);
        Inner::release(&self.mgr, &self.proc);
    }
}

impl PageHandle {
    fn p(&self) -> &PageInner {
        self.inner
            .as_ref()
            .expect("page is open until close or drop")
    }

    /// http(s) only. Waits for `load`; a page that commits but never finishes loading
    /// still returns its outcome when `timeout` runs out.
    pub async fn navigate(&self, url: &Url, timeout: Duration) -> Result<NavOutcome, BrowserError> {
        let p = self.p();
        if !matches!(url.scheme(), "http" | "https") {
            return Err(BrowserError::Blocked(format!(
                "{} URLs are not allowed",
                url.scheme()
            )));
        }
        let mut events = p.proc.conn.events();
        let deadline = tokio::time::Instant::now() + timeout;
        let res = tokio::time::timeout_at(
            deadline,
            p.call("Page.navigate", json!({"url": url.as_str()})),
        )
        .await
        .map_err(|_| BrowserError::Timeout)??;
        if let Some(err) = res["errorText"].as_str() {
            p.check()?;
            return Err(if err.contains("BLOCKED_BY_CLIENT") {
                BrowserError::Blocked(format!("navigation to {url} was blocked ({err})"))
            } else {
                BrowserError::Cdp(format!("navigation failed: {err}"))
            });
        }
        // `Page.navigate` returned without an error, so the document has committed.
        loop {
            let ev = match tokio::time::timeout_at(deadline, events.recv()).await {
                Err(_) => break,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(_)) => return Err(BrowserError::Cdp("browser connection closed".into())),
                Ok(Ok(ev)) => ev,
            };
            if ev.session.as_deref() == Some(&p.session) && ev.method == "Page.loadEventFired" {
                break;
            }
        }
        p.check()?;
        // Read from the document itself so `Network.enable` (and its event volume, including
        // page-controlled WebSocket frame payloads) is never needed.
        let status = tokio::time::timeout(
            Duration::from_secs(2),
            self.eval(
                "(() => { const e = performance.getEntriesByType('navigation')[0]; \
                 return e && e.responseStatus ? e.responseStatus : null; })()",
                false,
            ),
        )
        .await
        .ok()
        .and_then(Result::ok)
        .and_then(|v| v.as_u64())
        .and_then(|s| u16::try_from(s).ok());
        let final_url = self.current_url().await?.unwrap_or_else(|| url.clone());
        Ok(NavOutcome { final_url, status })
    }

    /// The URL of the page's current history entry, fragment included.
    pub async fn current_url(&self) -> Result<Option<Url>, BrowserError> {
        let p = self.p();
        let history = p.call("Page.getNavigationHistory", json!({})).await?;
        let current = history["currentIndex"].as_u64().unwrap_or(0) as usize;
        Ok(history["entries"][current]["url"]
            .as_str()
            .and_then(|u| Url::parse(u).ok()))
    }

    pub async fn wait(&self, w: &WaitFor, timeout: Duration) -> Result<(), BrowserError> {
        self.p().check()?;
        match w {
            WaitFor::Ms(ms) => {
                tokio::time::sleep(Duration::from_millis(*ms).min(timeout)).await;
                Ok(())
            }
            WaitFor::Selector(sel) => {
                let script = format!(
                    "document.querySelector({}) !== null",
                    serde_json::to_string(sel).unwrap_or_default()
                );
                tokio::time::timeout(timeout, async {
                    loop {
                        if self.eval(&script, false).await? == Value::Bool(true) {
                            return Ok(());
                        }
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                })
                .await
                .map_err(|_| BrowserError::Timeout)?
            }
        }
    }

    /// Runs `script` in the document's `furrowly` isolated world (one per document), so
    /// the page's own globals cannot shadow or observe it. No user gesture.
    pub async fn eval_isolated(&self, script: &str) -> Result<Value, BrowserError> {
        self.eval(script, false).await
    }

    async fn eval(&self, script: &str, gesture: bool) -> Result<Value, BrowserError> {
        let p = self.p();
        let mut retried = false;
        let mut r = loop {
            let world = match p.state.world() {
                Some(w) => w,
                None => {
                    let tree = p.call("Page.getFrameTree", json!({})).await?;
                    let frame = tree["frameTree"]["frame"]["id"].as_str().unwrap_or("");
                    let made = p
                        .call(
                            "Page.createIsolatedWorld",
                            json!({"frameId": frame, "worldName": "furrowly"}),
                        )
                        .await?;
                    let id = made["executionContextId"]
                        .as_i64()
                        .ok_or_else(|| BrowserError::Cdp("no isolated world".into()))?;
                    p.state.set_world(id);
                    id
                }
            };
            let res = p
                .call(
                    "Runtime.evaluate",
                    json!({
                        "expression": script,
                        "contextId": world,
                        "returnByValue": true,
                        "awaitPromise": true,
                        "userGesture": gesture,
                    }),
                )
                .await;
            match res {
                // The cached world belonged to a document that is gone; the script never
                // ran, so one retry in a fresh world is safe.
                Err(BrowserError::Cdp(m)) if m.contains("Cannot find context") && !retried => {
                    p.state.clear_world();
                    retried = true;
                }
                Err(e) => {
                    if matches!(&e, BrowserError::Cdp(m) if m.contains("context was destroyed")) {
                        p.state.clear_world();
                    }
                    return Err(e);
                }
                Ok(r) => break r,
            }
        };
        if let Some(ex) = r.get("exceptionDetails") {
            let msg = ex["exception"]["description"]
                .as_str()
                .or(ex["text"].as_str())
                .unwrap_or("exception");
            return Err(BrowserError::Cdp(format!(
                "script error: {}",
                truncate(msg.to_owned(), 512)
            )));
        }
        Ok(r["result"]
            .get_mut("value")
            .map(Value::take)
            .unwrap_or(Value::Null))
    }

    /// The serialised DOM, truncated to 5 MiB.
    pub async fn html(&self) -> Result<String, BrowserError> {
        let script = format!(
            "(() => {{ const d = document.documentElement; return d ? d.outerHTML.slice(0, {MAX_HTML}) : ''; }})()"
        );
        let html = self.eval(&script, false).await?;
        Ok(truncate(html.as_str().unwrap_or("").to_owned(), MAX_HTML))
    }

    /// JPEG quality 80; a full page is capped at 16,384 px high and the viewport width.
    pub async fn screenshot(&self, full_page: bool) -> Result<Screenshot, BrowserError> {
        let p = self.p();
        let mut params = json!({"format": "jpeg", "quality": 80});
        if full_page {
            let m = p.call("Page.getLayoutMetrics", json!({})).await?;
            let size = &m["cssContentSize"];
            let w = size["width"].as_f64().unwrap_or(1280.0).clamp(1.0, 1280.0);
            let h = size["height"]
                .as_f64()
                .unwrap_or(800.0)
                .clamp(1.0, MAX_SCREENSHOT_HEIGHT);
            params["clip"] = json!({"x": 0, "y": 0, "width": w, "height": h, "scale": 1});
            params["captureBeyondViewport"] = json!(true);
        }
        let r = p.call("Page.captureScreenshot", params).await?;
        let data = r["data"].as_str().unwrap_or("");
        if data.len() > MAX_SCREENSHOT / 3 * 4 + 4 {
            return Err(BrowserError::LimitReached("screenshot larger than 5 MiB"));
        }
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(data)
            .map_err(|_| BrowserError::Cdp("screenshot was not base64".into()))?;
        if bytes.len() > MAX_SCREENSHOT {
            return Err(BrowserError::LimitReached("screenshot larger than 5 MiB"));
        }
        Ok(Screenshot {
            mime: jpeg(),
            bytes,
        })
    }

    /// As `eval_isolated`, but as a user gesture (transient activation), only for
    /// actions that emulate real input. The popups and downloads that allows are still
    /// closed and denied.
    pub async fn eval_isolated_with_gesture(&self, script: &str) -> Result<Value, BrowserError> {
        self.eval(script, true).await
    }

    /// Isolated worlds created so far (one per document; tests).
    #[doc(hidden)]
    pub fn isolated_worlds(&self) -> u32 {
        self.p().state.worlds()
    }

    /// Main-frame documents committed so far, including script-driven navigations.
    pub fn page_loads(&self) -> u32 {
        self.p().state.loads()
    }

    /// Blocked requests, popups and other events since the last call.
    pub fn take_notices(&self) -> Vec<String> {
        let p = self.p();
        let mut notices = p.state.take_notices();
        // shortcut: the proxy is per process, so on the shared throwaway process a
        // concurrent page may see another page's proxy refusals; give each context its
        // own proxy (`createBrowserContext.proxyServer`) if attribution ever matters.
        for t in p.proc.proxy.take_blocked() {
            notices.push(format!(
                "blocked request to {} (private or local address)",
                truncate(t, 512)
            ));
        }
        notices
    }

    pub async fn close(mut self) {
        if let Some(inner) = self.inner.take() {
            inner.close().await;
        }
    }
}

impl Drop for PageHandle {
    fn drop(&mut self) {
        if let Some(inner) = self.inner.take() {
            match tokio::runtime::Handle::try_current() {
                Ok(h) => {
                    h.spawn(inner.close());
                }
                // No runtime to close the target: free the session and the profile now.
                Err(_) => {
                    inner.proc.intercept.unregister(&inner.ctx);
                    Inner::release(&inner.mgr, &inner.proc);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn devtools_port_policy() {
        assert!(devtools_port_allowed(false, false, false));
        assert!(devtools_port_allowed(false, false, true));
        assert!(devtools_port_allowed(false, true, false));
        assert!(devtools_port_allowed(false, true, true));
        assert!(devtools_port_allowed(true, false, false));
        assert!(devtools_port_allowed(true, false, true));
        assert!(!devtools_port_allowed(true, true, false));
        assert!(devtools_port_allowed(true, true, true));
    }

    #[test]
    fn profile_names() {
        for ok in ["a", "work", "a_b-c", "0", &"x".repeat(32)] {
            assert!(valid_profile_name(ok), "{ok}");
        }
        for bad in [
            "",
            "../x",
            "a/b",
            "a\\b",
            "A",
            "-x",
            "_x",
            ".x",
            "a.b",
            &"x".repeat(33),
            "é",
        ] {
            assert!(!valid_profile_name(bad), "{bad}");
        }
    }

    #[test]
    fn sweep_removes_dirs_no_browser_owns() {
        let root = tempfile::tempdir().unwrap();
        let dir = |name: &str| {
            let d = root.path().join(name);
            std::fs::create_dir_all(d.join("Default")).unwrap();
            d
        };
        // Owner lock free: the process that held it is gone.
        let dead = dir("dead");
        drop(hold_owner_lock(&dead).unwrap());
        // Owner lock held: a live browser.
        let live = dir("live");
        let _held = hold_owner_lock(&live).unwrap();
        // No lock file: only age decides.
        let bare = dir("bare");
        let file = root.path().join("not-a-dir");
        std::fs::write(&file, "x").unwrap();

        sweep_stale_tmp(root.path(), Duration::from_secs(300));
        assert!(!dead.exists());
        assert!(live.exists());
        assert!(bare.exists(), "a recent dir without a lock is kept");
        assert!(file.exists());

        sweep_stale_tmp(root.path(), Duration::ZERO);
        assert!(!bare.exists(), "an old dir without a lock goes");
        assert!(live.exists(), "a held lock outlasts any age");
    }

    #[test]
    fn manager_start_sweeps_stale_throwaway_profiles() {
        let data = tempfile::tempdir().unwrap();
        let stale = data.path().join("browser/tmp/pstale");
        std::fs::create_dir_all(&stale).unwrap();
        drop(hold_owner_lock(&stale).unwrap());
        let _ = BrowserManager::new(
            BrowserConfig::default(),
            data.path().to_path_buf(),
            EgressPolicy::default(),
        );
        assert!(!stale.exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cancelled_open_releases_the_session_slot() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("fake-browser");
        std::fs::write(&fake, "#!/bin/sh\nexec sleep 30\n").unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mgr = BrowserManager::new(
            BrowserConfig {
                executable: Some(fake),
                max_sessions: 1,
                ..BrowserConfig::default()
            },
            dir.path().join("data"),
            EgressPolicy::default(),
        );
        for _ in 0..3 {
            let result =
                tokio::time::timeout(Duration::from_millis(150), mgr.open_page(None)).await;
            match result {
                // Cancelled while the fake browser is starting, or (under heavy load) the
                // launch itself failed before the timeout: either way the slot must be free.
                Err(_) | Ok(Err(BrowserError::Launch(_))) => {}
                other => panic!("fake browser must still be launching: {other:?}"),
            }
            assert_eq!(mgr.status().sessions, 0, "cancelled open leaked its slot");
        }
    }

    #[test]
    fn flags_never_disable_the_sandbox_and_always_proxy() {
        let addr: SocketAddr = "127.0.0.1:9".parse().unwrap();
        for headless in [true, false] {
            let args: Vec<String> = flags(headless, addr, Path::new("/d"), "about:blank")
                .into_iter()
                .map(|a| a.into_string().unwrap())
                .collect();
            assert!(!args.iter().any(|a| a.contains("no-sandbox")));
            assert!(args.contains(&"--proxy-server=http://127.0.0.1:9".to_owned()));
            assert!(args.contains(&"--proxy-bypass-list=<-loopback>".to_owned()));
            assert_eq!(args.contains(&"--headless=new".to_owned()), headless);
        }
    }

    /// Regression (C1): an unauthenticated loopback DevTools port let any local process drive
    /// the browser. On Unix DevTools is a pipe only the browser holds.
    #[cfg(unix)]
    #[test]
    fn unix_devtools_is_a_pipe_never_a_port() {
        let addr: SocketAddr = "127.0.0.1:9".parse().unwrap();
        for headless in [true, false] {
            let args: Vec<String> = flags(headless, addr, Path::new("/d"), "about:blank")
                .into_iter()
                .map(|a| a.into_string().unwrap())
                .collect();
            assert!(
                !args
                    .iter()
                    .any(|a| a.starts_with("--remote-debugging-port"))
            );
            assert!(!args.iter().any(|a| a.starts_with("--remote-allow-origins")));
            assert_eq!(
                args.contains(&"--remote-debugging-pipe".to_owned()),
                headless
            );
        }
    }

    /// The child gets the DevTools pipe as fds 3 (it reads) and 4 (it writes), and its exit
    /// is an EOF at once: the parent keeps none of the child's ends.
    #[cfg(unix)]
    #[tokio::test]
    async fn devtools_pipe_reaches_the_child_as_fds_3_and_4() {
        let sh = |script: &str| {
            let mut cmd = Command::new("sh");
            cmd.args(["-c", script]).kill_on_drop(true);
            cmd
        };
        // `cat` echoes the request back, which reads as a response with no error.
        let (_child, conn) = spawn_with_devtools(sh("cat <&3 >&4")).await.unwrap();
        let got = conn.call(None, "A.a", json!({})).await.unwrap();
        assert_eq!(got, Value::Null);
        let (_child, conn) = spawn_with_devtools(sh("exit 0")).await.unwrap();
        let got = tokio::time::timeout(Duration::from_secs(5), conn.call(None, "A.a", json!({})))
            .await
            .expect("the child's exit must close the pipe");
        assert!(matches!(got, Err(BrowserError::Cdp(_))), "{got:?}");
    }
}
