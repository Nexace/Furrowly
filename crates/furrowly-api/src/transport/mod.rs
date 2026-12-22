//! Local IPC: a per-user Unix socket or Windows named pipe carrying API sessions.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::session::{Handler, ServeOptions, serve_with};

#[cfg(unix)]
mod unix;
#[cfg(unix)]
pub use unix::{Endpoint, Stream, connect_to, listen_on, socket_path};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{Endpoint, Stream, connect_to, listen_on, pipe_name};

/// Connections served at once; one more is closed as soon as it is accepted.
pub const MAX_CONNECTIONS: usize = 16;
/// A connection must complete `hello` this soon after it is accepted.
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
/// Once a frame has started, the rest of it must arrive this soon.
pub(crate) const FRAME_TIMEOUT: Duration = Duration::from_secs(10);

/// What `furrowly serve` reads to decide when it is idle.
#[derive(Debug, Default)]
pub struct Activity {
    pub open_connections: AtomicUsize,
    /// Monotonic milliseconds (arbitrary origin, never 0 once set) of the last request or
    /// disconnect; 0 if none yet. Read it through [`Activity::since_last`].
    pub last_request_ms: AtomicI64,
}

/// Milliseconds on a clock that a wall-clock change cannot move; at least 1.
fn mono_ms() -> i64 {
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed();
    i64::try_from(elapsed.as_millis())
        .unwrap_or(i64::MAX - 1)
        .saturating_add(1)
}

impl Activity {
    pub fn touch(&self) {
        self.last_request_ms.store(mono_ms(), Ordering::Relaxed);
    }

    /// Time since the last request or disconnect; `None` if there has been none.
    pub fn since_last(&self) -> Option<Duration> {
        match self.last_request_ms.load(Ordering::Relaxed) {
            0 => None,
            last => Some(Duration::from_millis(
                u64::try_from(mono_ms().saturating_sub(last)).unwrap_or(0),
            )),
        }
    }
}

/// One counted connection; dropping it (even by panic or abort) frees the slot.
struct Slot(Arc<Activity>);

impl Slot {
    fn take(activity: &Arc<Activity>) -> Option<Slot> {
        // Only the accept loop takes slots, so a rejected take overshoots by one for an instant.
        if activity.open_connections.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            activity.open_connections.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(Slot(activity.clone()))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        // Touch first: a reader that sees the slot free must also see the fresh time.
        self.0.touch();
        self.0.open_connections.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Serve an accepted, already authenticated connection, or close it if every slot is taken.
fn spawn_session<S, H>(
    conns: &mut JoinSet<()>,
    stream: S,
    handler: &Arc<H>,
    activity: &Arc<Activity>,
) where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    H: Handler,
{
    while conns.try_join_next().is_some() {}
    // Over the limit: dropping the stream closes it.
    let Some(slot) = Slot::take(activity) else {
        return;
    };
    let opts = ServeOptions {
        handshake_timeout: Some(HANDSHAKE_TIMEOUT),
        frame_timeout: Some(FRAME_TIMEOUT),
        activity: Some(activity.clone()),
    };
    let handler = handler.clone();
    conns.spawn(async move {
        let _slot = slot;
        // A session error (timeout, reset, broken pipe) ends only this connection.
        // This crate has no logger, so it is dropped silently.
        let _ = serve_with(stream, handler, opts).await;
    });
}

/// Serve API sessions on this user's socket or pipe until `shutdown` is cancelled.
/// Open sessions are aborted when it returns.
pub async fn listen<H: Handler>(
    data_dir: &Path,
    handler: Arc<H>,
    activity: Arc<Activity>,
    shutdown: CancellationToken,
) -> Result<(), ListenError> {
    #[cfg(unix)]
    {
        unix::listen_default(data_dir, handler, activity, shutdown).await
    }
    #[cfg(windows)]
    {
        listen_on(&pipe_name(data_dir)?, handler, activity, shutdown).await
    }
}

/// Stable 64-bit FNV-1a hash of a normalized data directory path, used to scope the
/// Windows named pipe per index directory. Matches `PipeClient.DataDirHash` in PowerToys.
#[cfg(any(windows, test))]
pub(crate) fn dir_hash(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let trimmed = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let trimmed = trimmed.trim_end_matches(['\\', '/']);
    let mut h: u64 = 0xcbf29ce484222325;
    for b in trimmed.bytes() {
        h ^= u64::from(b.to_ascii_lowercase());
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{h:016x}")
}

/// Connect to this user's running core.
pub async fn connect(data_dir: &Path) -> Result<Stream, ConnectError> {
    let endpoint = endpoint(data_dir).map_err(|e| match e {
        ListenError::Io(e) => ConnectError::Io(e),
        other => ConnectError::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            other.to_string(),
        )),
    })?;
    connect_to(&endpoint).await
}

#[cfg(unix)]
fn endpoint(data_dir: &Path) -> Result<Endpoint, ListenError> {
    socket_path(data_dir)
}

#[cfg(windows)]
fn endpoint(data_dir: &Path) -> Result<Endpoint, ListenError> {
    pipe_name(data_dir)
}

#[derive(Debug)]
pub enum ListenError {
    AlreadyRunning,
    PathTooLong(PathBuf),
    Io(io::Error),
}

impl fmt::Display for ListenError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ListenError::AlreadyRunning => f.write_str("a furrowly core is already running"),
            ListenError::PathTooLong(p) => write!(
                f,
                "socket path {} is over 100 bytes; set FURROWLY_SOCKET to a shorter path",
                p.display()
            ),
            ListenError::Io(e) => write!(f, "cannot listen: {e}"),
        }
    }
}

impl std::error::Error for ListenError {}

impl From<io::Error> for ListenError {
    fn from(e: io::Error) -> Self {
        ListenError::Io(e)
    }
}

#[derive(Debug)]
pub enum ConnectError {
    NotRunning,
    /// The endpoint is served by another user's process.
    WrongOwner,
    Io(io::Error),
}

impl fmt::Display for ConnectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ConnectError::NotRunning => f.write_str("the furrowly core is not running"),
            ConnectError::WrongOwner => {
                f.write_str("the core endpoint is owned by another user; refusing to use it")
            }
            ConnectError::Io(e) => write!(f, "cannot connect to the core: {e}"),
        }
    }
}

impl std::error::Error for ConnectError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dir_hash_normalizes_prefix_case_and_trailing_slash() {
        let a = dir_hash(Path::new(r"\\?\C:\Users\Alice\AppData\Roaming\furrowly\"));
        let b = dir_hash(Path::new(r"c:\users\alice\appdata\roaming\furrowly"));
        assert_eq!(a, b);
        assert_eq!(a.len(), 16);
        assert_ne!(a, dir_hash(Path::new(r"C:\other\data")));
    }

    #[test]
    fn since_last_is_none_until_touched_then_counts_up() {
        let activity = Activity::default();
        assert_eq!(activity.since_last(), None);
        activity.touch();
        assert!(activity.last_request_ms.load(Ordering::Relaxed) > 0);
        std::thread::sleep(Duration::from_millis(30));
        assert!(activity.since_last().unwrap() >= Duration::from_millis(30));
    }
}
