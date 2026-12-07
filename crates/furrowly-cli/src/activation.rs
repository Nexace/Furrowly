//! The HTTP listener a service manager may hand `furrowly serve`: systemd socket activation on
//! Linux (`LISTEN_PID` / `LISTEN_FDS`, descriptor 3) and launchd's
//! `launch_activate_socket("http")` on macOS. Only a listening TCP socket bound to 127.0.0.1
//! is taken; anything else is refused and `serve` binds the port itself. Windows has neither.
//!
//! Call [`take`] from `main` before the async runtime starts: on Linux it unsets `LISTEN_*`,
//! which is only sound while the process has a single thread.

use std::net::TcpListener;

#[cfg(target_os = "linux")]
pub fn take() -> Option<TcpListener> {
    let pid = std::env::var("LISTEN_PID").ok();
    let fds = std::env::var("LISTEN_FDS").ok();
    for name in ["LISTEN_PID", "LISTEN_FDS", "LISTEN_FDNAMES"] {
        // SAFETY: called from `main` before the runtime or any other thread exists.
        unsafe { std::env::remove_var(name) };
    }
    systemd_listener(
        std::process::id(),
        pid.as_deref(),
        fds.as_deref(),
        unix::adopt,
        // SAFETY: systemd passed these descriptors to this process; nothing else uses them.
        |fd| unsafe {
            libc::close(fd);
        },
    )
}

#[cfg(target_os = "macos")]
pub fn take() -> Option<TcpListener> {
    macos::take()
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn take() -> Option<TcpListener> {
    None
}

/// systemd's protocol: when `LISTEN_PID` is this process, `LISTEN_FDS` descriptors start at 3.
/// `adopt` inspects 3 and returns the listener if usable; `close` gets every passed descriptor
/// not adopted (3 itself when refused), so none leaks into children.
#[cfg(any(target_os = "linux", test))]
fn systemd_listener<T>(
    pid: u32,
    listen_pid: Option<&str>,
    listen_fds: Option<&str>,
    adopt: impl FnOnce(i32) -> Option<T>,
    mut close: impl FnMut(i32),
) -> Option<T> {
    const FIRST_FD: i32 = 3;
    // A bogus count must not make us close unrelated descriptors forever.
    const MAX_FDS: i32 = 64;
    let for_us = listen_pid?.trim().parse::<u32>().ok()? == pid;
    let count = listen_fds?.trim().parse::<i32>().ok()?.min(MAX_FDS);
    if !for_us || count < 1 {
        return None;
    }
    let taken = adopt(FIRST_FD);
    let first_unused = if taken.is_some() {
        FIRST_FD + 1
    } else {
        FIRST_FD
    };
    (first_unused..FIRST_FD + count).for_each(&mut close);
    taken
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix {
    use std::net::{Ipv4Addr, SocketAddr, TcpListener};
    use std::os::fd::{FromRawFd, IntoRawFd, RawFd};

    fn sockopt(fd: RawFd, name: libc::c_int) -> Option<libc::c_int> {
        let mut value: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `value` and `len` are valid for writes of a c_int and its length.
        let rc = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                name,
                (&raw mut value).cast(),
                &raw mut len,
            )
        };
        (rc == 0).then_some(value)
    }

    /// Takes `fd` only if it is a listening TCP socket bound to 127.0.0.1 (a Unix socket, UDP,
    /// a connected stream, IPv6 or a wildcard bind is refused and left open, untouched). Sets close-on-exec: a
    /// passed descriptor has none, and browsers and workers must not inherit it.
    pub(super) fn adopt(fd: RawFd) -> Option<TcpListener> {
        if sockopt(fd, libc::SO_TYPE)? != libc::SOCK_STREAM {
            return None;
        }
        // SAFETY: `fd` is an open stream socket handed to this process and owned by nothing
        // else in it; on refusal ownership goes back through `into_raw_fd`.
        let listener = unsafe { TcpListener::from_raw_fd(fd) };
        let loopback = matches!(
            listener.local_addr(),
            Ok(SocketAddr::V4(addr)) if *addr.ip() == Ipv4Addr::LOCALHOST && addr.port() != 0
        );
        // `listen` again is a no-op on a listening socket and fails on a connected one (macOS
        // has no getsockopt(SO_ACCEPTCONN)). It runs only once the 127.0.0.1 bind is known.
        // SAFETY: plain syscall on a descriptor this process owns.
        if !loopback || unsafe { libc::listen(fd, 128) } != 0 {
            let _ = listener.into_raw_fd();
            return None;
        }
        // SAFETY: plain fcntl on a descriptor this process owns.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } == -1 {
            let _ = listener.into_raw_fd();
            return None;
        }
        Some(listener)
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{c_char, c_int};
    use std::net::TcpListener;

    // <launch.h>, in libSystem since macOS 10.10.
    unsafe extern "C" {
        fn launch_activate_socket(
            name: *const c_char,
            fds: *mut *mut c_int,
            cnt: *mut libc::size_t,
        ) -> c_int;
    }

    /// The `http` socket from this job's launchd plist, if launchd started us with one; any
    /// error (not launched by launchd, no such socket name) means bind normally.
    ///
    /// The app's `dev.furrowly.core.plist` is checked in, so its socket is always
    /// 127.0.0.1:47615 whatever `api.port` says. shortcut: with another `api.port`, `serve`
    /// binds that port and accepts and closes connections on the launchd socket (no respawn
    /// loop, but no wake-on-demand on the new port either); generating the plist from the
    /// config when `SMAppService` registers it would lift this.
    pub(super) fn take() -> Option<TcpListener> {
        let mut fds: *mut c_int = std::ptr::null_mut();
        let mut count: libc::size_t = 0;
        // SAFETY: valid out-pointers; on success launchd allocates `fds`, freed below.
        let rc = unsafe { launch_activate_socket(c"http".as_ptr(), &raw mut fds, &raw mut count) };
        if rc != 0 || fds.is_null() {
            return None;
        }
        // SAFETY: launchd returned `count` descriptors at `fds`.
        let list = unsafe { std::slice::from_raw_parts(fds, count) }.to_vec();
        // SAFETY: `fds` was malloc'd by launchd for the caller to free.
        unsafe { libc::free(fds.cast()) };
        let mut taken = None;
        for fd in list {
            if taken.is_none() {
                taken = super::unix::adopt(fd);
                if taken.is_some() {
                    continue;
                }
            }
            // Ours to close (another address family, or a second listener we do not serve).
            // SAFETY: launchd handed this descriptor to us and nothing else uses it.
            unsafe { libc::close(fd) };
        }
        taken
    }
}

#[cfg(test)]
mod tests {
    use super::systemd_listener;

    #[test]
    fn systemd_fd_needs_our_pid_and_a_count() {
        let take = |fd: i32| Some(fd);
        let keep = |fd: i32| panic!("closed {fd}");
        assert_eq!(
            systemd_listener(42, Some("42"), Some("1"), take, keep),
            Some(3)
        );
        assert_eq!(
            systemd_listener(42, Some(" 42 "), Some("1"), take, keep),
            Some(3)
        );
        for (pid, fds) in [
            (Some("41"), Some("1")),
            (Some("42"), Some("0")),
            (None, Some("1")),
            (Some("42"), None),
            (Some("x"), Some("1")),
            (Some("42"), Some("-1")),
        ] {
            assert_eq!(
                systemd_listener(42, pid, fds, take, keep),
                None,
                "{pid:?} {fds:?}"
            );
        }
    }

    #[test]
    fn systemd_closes_every_descriptor_it_does_not_serve() {
        let mut closed = Vec::new();
        let got = systemd_listener(7, Some("7"), Some("3"), Some, |fd| closed.push(fd));
        assert_eq!(got, Some(3));
        assert_eq!(closed, [4, 5]);

        let mut closed = Vec::new();
        let got = systemd_listener(
            7,
            Some("7"),
            Some("2"),
            |_| None::<i32>,
            |fd| closed.push(fd),
        );
        assert_eq!(got, None);
        assert_eq!(closed, [3, 4], "a refused listener is closed too");

        let mut closed = Vec::new();
        systemd_listener(
            7,
            Some("7"),
            Some("100000"),
            |_| None::<i32>,
            |fd| closed.push(fd),
        );
        assert_eq!(closed.len(), 64, "the count is capped");
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn adopt_takes_only_loopback_tcp_listeners() {
        use std::os::fd::{AsRawFd, IntoRawFd};
        let good = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = good.local_addr().unwrap();
        let fd = good.into_raw_fd();
        // As inherited: a passed descriptor has no close-on-exec flag.
        // SAFETY: plain fcntl on a descriptor this test owns.
        unsafe { libc::fcntl(fd, libc::F_SETFD, 0) };
        let taken = super::unix::adopt(fd).expect("a loopback listener");
        assert_eq!(taken.local_addr().unwrap(), addr);
        // SAFETY: as above.
        let flags = unsafe { libc::fcntl(taken.as_raw_fd(), libc::F_GETFD) };
        assert_ne!(flags & libc::FD_CLOEXEC, 0, "close-on-exec set");

        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        assert!(super::unix::adopt(udp.as_raw_fd()).is_none());
        let stream = std::net::TcpStream::connect(addr).unwrap();
        assert!(
            super::unix::adopt(stream.as_raw_fd()).is_none(),
            "connected, not listening"
        );
        let wildcard = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        assert!(
            super::unix::adopt(wildcard.as_raw_fd()).is_none(),
            "0.0.0.0 refused"
        );
        if let Ok(v6) = std::net::TcpListener::bind("[::1]:0") {
            assert!(super::unix::adopt(v6.as_raw_fd()).is_none());
            assert!(v6.local_addr().is_ok(), "a refused descriptor stays open");
        }
    }
}
