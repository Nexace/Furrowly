//! Local IPC: a per-user Unix socket or Windows named pipe carrying API sessions.

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
    /// Unix epoch milliseconds of the last request (or disconnect); 0 if none yet.
    pub last_request_ms: AtomicI64,
}

impl Activity {
    pub fn touch(&self) {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
        self.last_request_ms.store(ms, Ordering::Relaxed);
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
        self.0.open_connections.fetch_sub(1, Ordering::SeqCst);
        // Idle time counts from the last disconnect, not from a request long before it.
        self.0.touch();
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
        let _ = data_dir;
        listen_on(&pipe_name()?, handler, activity, shutdown).await
    }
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
fn endpoint(_data_dir: &Path) -> Result<Endpoint, ListenError> {
    pipe_name()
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
