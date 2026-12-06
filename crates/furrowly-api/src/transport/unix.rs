//! Unix domain socket transport.
//!
//! Permissions are made race-free by binding inside a directory that is `0700` and owned
//! by this user (created or tightened first), not by changing the process-wide umask: the
//! socket is unreachable by anyone else during the moment between `bind` and its `chmod 0600`.
//! A lock file next to the socket, held for the listener's lifetime, decides which of two
//! starters may unlink and bind, so neither can unlink the other's live socket.

use std::ffi::OsString;
use std::fs::{self, DirBuilder, File, Permissions, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::{Activity, ConnectError, ListenError, spawn_session};
use crate::session::Handler;

pub type Endpoint = PathBuf;
pub type Stream = UnixStream;

/// Below every platform's `sun_path` limit (104 on macOS, 108 on Linux).
const MAX_PATH: usize = 100;

/// `FURROWLY_SOCKET` if set; on Linux `$XDG_RUNTIME_DIR/furrowly/core.sock` if that is set;
/// otherwise `<data_dir>/core.sock`.
pub fn socket_path(data_dir: &Path) -> Result<PathBuf, ListenError> {
    resolve(
        data_dir,
        std::env::var_os("FURROWLY_SOCKET"),
        std::env::var_os("XDG_RUNTIME_DIR"),
    )
}

fn resolve(
    data_dir: &Path,
    over: Option<OsString>,
    xdg: Option<OsString>,
) -> Result<PathBuf, ListenError> {
    let set = |v: Option<OsString>| v.filter(|s| !s.is_empty()).map(PathBuf::from);
    let path = match (set(over), set(xdg)) {
        (Some(path), _) => path,
        (None, Some(run)) if cfg!(target_os = "linux") => run.join("furrowly").join("core.sock"),
        _ => data_dir.join("core.sock"),
    };
    check_len(&path)?;
    Ok(path)
}

fn check_len(path: &Path) -> Result<(), ListenError> {
    if path.as_os_str().len() > MAX_PATH {
        return Err(ListenError::PathTooLong(path.to_path_buf()));
    }
    Ok(())
}

pub(crate) fn peer_allowed(peer_uid: u32, my_uid: u32) -> bool {
    peer_uid == my_uid
}

fn euid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// Create `dir` as `0700`, or tighten it to `0700` if it exists and belongs to this user.
fn private_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)?;
    let meta = fs::metadata(dir)?;
    if meta.uid() != euid() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "socket directory {} is not owned by the current user",
                dir.display()
            ),
        ));
    }
    if meta.mode() & 0o777 != 0o700 {
        fs::set_permissions(dir, Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// [`super::listen`] on an explicit socket path.
pub async fn listen_on<H: Handler>(
    path: &Path,
    handler: Arc<H>,
    activity: Arc<Activity>,
    shutdown: CancellationToken,
) -> Result<(), ListenError> {
    check_len(path)?;
    let dir = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    private_dir(dir)?;

    let mut lock_path = path.as_os_str().to_owned();
    lock_path.push(".lock");
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(&lock_path)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Err(ListenError::AlreadyRunning),
        Err(TryLockError::Error(e)) => return Err(e.into()),
    }
    // We hold the lock, so any socket file left here belongs to a listener that is gone.
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let listener = UnixListener::bind(path)?;
    fs::set_permissions(path, Permissions::from_mode(0o600))?;

    let result = accept_loop(listener, handler, activity, shutdown).await;
    let _ = fs::remove_file(path);
    drop(lock);
    result
}

async fn accept_loop<H: Handler>(
    listener: UnixListener,
    handler: Arc<H>,
    activity: Arc<Activity>,
    shutdown: CancellationToken,
) -> Result<(), ListenError> {
    let me = euid();
    let mut conns = JoinSet::new();
    loop {
        let accepted = tokio::select! {
            _ = shutdown.cancelled() => return Ok(()),
            r = listener.accept() => r,
        };
        match accepted {
            // Another user's connection is dropped without a response.
            Ok((stream, _)) => {
                if stream.peer_cred().is_ok_and(|c| peer_allowed(c.uid(), me)) {
                    spawn_session(&mut conns, stream, &handler, &activity);
                }
            }
            // Transient (for example out of descriptors): back off rather than spin.
            Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
        }
    }
}

/// [`super::connect`] to an explicit socket path. Fails with `WrongOwner` if the
/// listening process runs as another user.
pub async fn connect_to(path: &Path) -> Result<Stream, ConnectError> {
    let stream = match UnixStream::connect(path).await {
        Ok(s) => s,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
            ) =>
        {
            return Err(ConnectError::NotRunning);
        }
        Err(e) => return Err(ConnectError::Io(e)),
    };
    let cred = stream.peer_cred().map_err(ConnectError::Io)?;
    if !peer_allowed(cred.uid(), euid()) {
        return Err(ConnectError::WrongOwner);
    }
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_over_100_bytes_errors() {
        let long = format!("/{}", "a".repeat(119));
        assert_eq!(long.len(), 120);
        let err = resolve(Path::new("/data"), Some(long.into()), None).unwrap_err();
        assert!(matches!(err, ListenError::PathTooLong(_)));
        assert!(err.to_string().contains("FURROWLY_SOCKET"));
    }

    #[test]
    fn override_wins_and_empty_is_unset() {
        let data = Path::new("/data");
        let got = resolve(data, Some("/run/x.sock".into()), Some("/run/user/1".into()));
        assert_eq!(got.unwrap(), PathBuf::from("/run/x.sock"));
        let got = resolve(data, Some("".into()), None).unwrap();
        assert_eq!(got, PathBuf::from("/data/core.sock"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn uses_xdg_runtime_dir() {
        let got = resolve(Path::new("/data"), None, Some("/run/user/1000".into())).unwrap();
        assert_eq!(got, PathBuf::from("/run/user/1000/furrowly/core.sock"));
        let got = resolve(Path::new("/data"), None, None).unwrap();
        assert_eq!(got, PathBuf::from("/data/core.sock"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_ignores_xdg_runtime_dir() {
        let got = resolve(Path::new("/data"), None, Some("/run/user/501".into())).unwrap();
        assert_eq!(got, PathBuf::from("/data/core.sock"));
    }

    #[test]
    fn peer_uid_must_match() {
        assert!(peer_allowed(501, 501));
        assert!(!peer_allowed(0, 501));
    }
}
