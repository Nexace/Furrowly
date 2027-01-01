//! The signals that stop a long-running command.

/// Resolves on the first of Ctrl-C, SIGTERM or SIGHUP (Ctrl-C or Ctrl-Break on Windows). A
/// process that dies on a signal never runs its destructors, which is what stops the headless
/// browsers it started, so the commands that own browsers wait for this and shut down.
pub async fn shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let (Ok(mut term), Ok(mut hup)) = (
            signal(SignalKind::terminate()),
            signal(SignalKind::hangup()),
        ) else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = term.recv() => {}
            _ = hup.recv() => {}
        }
    }
    #[cfg(windows)]
    {
        let Ok(mut brk) = tokio::signal::windows::ctrl_break() else {
            let _ = tokio::signal::ctrl_c().await;
            return;
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = brk.recv() => {}
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}

/// Installs the handlers before returning, so commands can call this before they expose a
/// socket or report that they are ready. `tokio::select!` polls its branches in random order.
pub(crate) fn registered() -> impl std::future::Future<Output = ()> + Send {
    use std::future::Future;
    use std::task::{Context, Poll, Waker};

    let mut future = Box::pin(shutdown());
    let initial: Poll<()> = future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()));
    async move {
        if initial.is_pending() {
            future.await;
        }
    }
}
