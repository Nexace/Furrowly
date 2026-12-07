//! A long-lived helper program spoken to in [`super::proto`] frames.
//!
//! [`ProgramWorker`] starts its child on the first [`ProgramWorker::call`] with the
//! same limits as [`super::WorkerPool`] (only the given environment, lower priority,
//! memory limit), sends one message and reads one reply per call, and kills the
//! child on a timeout, a protocol error, at `idle_timeout`, on
//! [`ProgramWorker::shutdown`] and on drop. A supervisor task owns each child: it
//! reaps it however it ends, keeps the last 4 KiB of its stderr for crash messages,
//! and forgets a child that exits on its own.

use std::io;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use tokio::sync::oneshot;

use super::{Lost, WorkerError, limits, over_memory, proto, spawn_limited};

/// Bytes of the child's stderr kept for crash messages.
const STDERR_TAIL: usize = 4 * 1024;
/// How long to wait for stderr to close once the child is gone.
const STDERR_GRACE: Duration = Duration::from_secs(1);

/// One helper process, started on demand. Calls are serialized.
pub struct ProgramWorker {
    program: PathBuf,
    args: Vec<String>,
    memory_mb: u32,
    idle_timeout: Duration,
    env: Vec<(String, String)>,
    inner: Arc<Inner>,
}

struct Inner {
    slot: tokio::sync::Mutex<Option<Running>>,
    /// Current child's pid, 0 when none.
    pid: AtomicU32,
}

/// The parent's side of a live child; its supervisor task owns the `Child`.
struct Running {
    stdin: ChildStdin,
    stdout: ChildStdout,
    /// Shared with the supervisor for the idle timer; also identifies this child.
    activity: Arc<Mutex<Activity>>,
    /// A message was sent but its reply not read (the caller's future was dropped).
    in_flight: bool,
    /// Dropping this tells the supervisor to kill the child.
    kill: oneshot::Sender<()>,
    exited: oneshot::Receiver<Exit>,
}

struct Activity {
    busy: bool,
    last_used: Instant,
}

/// How a child ended.
struct Exit {
    clean: bool,
    /// `exit code <n>` (or the signal), then `: <stderr tail>` when it wrote any.
    message: String,
}

impl ProgramWorker {
    /// Never spawns; the first [`call`](Self::call) does.
    pub fn new(
        program: PathBuf,
        args: Vec<String>,
        memory_mb: u32,
        idle_timeout: Duration,
    ) -> ProgramWorker {
        ProgramWorker {
            program,
            args,
            memory_mb,
            idle_timeout,
            env: Vec::new(),
            inner: Arc::new(Inner {
                slot: tokio::sync::Mutex::new(None),
                pid: AtomicU32::new(0),
            }),
        }
    }

    /// The child's whole environment (the parent's is not inherited).
    pub fn with_env(mut self, env: Vec<(String, String)>) -> Self {
        self.env = env;
        self
    }

    /// Pid of the live child, if any.
    pub fn child_pid(&self) -> Option<u32> {
        match self.inner.pid.load(Ordering::SeqCst) {
            0 => None,
            pid => Some(pid),
        }
    }

    /// Send `header` as one frame and return the reply frame's header, starting the
    /// child if none is running. On a timeout, a crash or a malformed frame the
    /// child is killed and the next call starts a fresh one.
    pub async fn call(&self, header: &[u8], timeout: Duration) -> Result<Vec<u8>, WorkerError> {
        if header.len() > proto::MAX_FRAME {
            return Err(WorkerError::Failed("message too large".into()));
        }
        let mut slot = self.inner.slot.lock().await;
        loop {
            if let Some(stale) = slot.take_if(|r| r.in_flight) {
                self.inner.pid.store(0, Ordering::SeqCst);
                stale.stop().await;
            }
            let fresh = slot.is_none();
            let running = match slot.as_mut() {
                Some(running) => running,
                None => slot.insert(self.start()?),
            };
            let pid = self.inner.pid.load(Ordering::SeqCst);
            let limit_bytes = u64::from(self.memory_mb) * 1024 * 1024;
            running.in_flight = true;
            let busy = Busy::start(&running.activity);
            let outcome = tokio::select! {
                r = tokio::time::timeout(timeout, exchange(running, header)) => {
                    r.unwrap_or(Err(Lost::Timeout))
                }
                () = over_memory(pid, limit_bytes) => Err(Lost::Memory),
            };
            drop(busy);
            let lost = match outcome {
                Ok(reply) => {
                    running.in_flight = false;
                    return Ok(reply);
                }
                Err(lost) => lost,
            };
            self.inner.pid.store(0, Ordering::SeqCst);
            let exit = match slot.take() {
                Some(running) => running.stop().await,
                None => Exit::lost(),
            };
            return Err(match lost {
                Lost::Timeout => WorkerError::Timeout,
                Lost::Memory => {
                    WorkerError::Crashed(format!("memory limit {} MiB exceeded", self.memory_mb))
                }
                Lost::Io(e) if e.kind() == io::ErrorKind::InvalidData => {
                    WorkerError::Failed(format!("bad frame from worker: {e}"))
                }
                // A reused child that exited cleanly quit on its own (its idle
                // timer) as the message arrived: resend once to a fresh one.
                Lost::Io(_) | Lost::Eof if exit.clean && !fresh => continue,
                Lost::Io(_) | Lost::Eof => WorkerError::Crashed(exit.message),
                Lost::Garbage(why) => WorkerError::Failed(why),
            });
        }
    }

    /// Kill the child, if any, and wait until it is reaped.
    pub async fn shutdown(&self) {
        let running = self.inner.slot.lock().await.take();
        self.inner.pid.store(0, Ordering::SeqCst);
        if let Some(running) = running {
            running.stop().await;
        }
    }

    fn start(&self) -> Result<Running, WorkerError> {
        let (mut child, guard) = spawn_limited(
            &self.program,
            &self.args,
            self.memory_mb,
            &self.env,
            Stdio::piped(),
        )?;
        let (Some(stdin), Some(stdout), Some(stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err(WorkerError::Spawn("worker pipes missing".into()));
        };
        let activity = Arc::new(Mutex::new(Activity {
            busy: false,
            last_used: Instant::now(),
        }));
        let (kill, kill_rx) = oneshot::channel();
        let (exit_tx, exited) = oneshot::channel();
        self.inner
            .pid
            .store(child.id().unwrap_or(0), Ordering::SeqCst);
        tokio::spawn(supervise(Supervised {
            child,
            guard,
            stderr,
            kill: kill_rx,
            exited: exit_tx,
            activity: activity.clone(),
            // At least 1 s, so a zero timeout cannot spin the idle timer.
            idle: self.idle_timeout.max(Duration::from_secs(1)),
            inner: Arc::downgrade(&self.inner),
        }));
        Ok(Running {
            stdin,
            stdout,
            activity,
            in_flight: false,
            kill,
            exited,
        })
    }
}

impl Running {
    /// Kill the child (if still alive) and wait for its supervisor's report.
    async fn stop(self) -> Exit {
        let Running {
            stdin,
            stdout,
            kill,
            exited,
            ..
        } = self;
        drop((stdin, stdout, kill));
        exited.await.unwrap_or_else(|_| Exit::lost())
    }
}

impl Exit {
    fn lost() -> Exit {
        Exit {
            clean: false,
            message: "worker lost".into(),
        }
    }
}

/// Marks the child busy for the idle timer; idle again from when it drops.
struct Busy(Arc<Mutex<Activity>>);

impl Busy {
    fn start(activity: &Arc<Mutex<Activity>>) -> Busy {
        lock(activity).busy = true;
        Busy(activity.clone())
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        let mut activity = lock(&self.0);
        activity.busy = false;
        activity.last_used = Instant::now();
    }
}

fn lock(activity: &Mutex<Activity>) -> MutexGuard<'_, Activity> {
    activity.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Send one frame and read the reply frame's header. `Err` means the child is unusable.
async fn exchange(running: &mut Running, header: &[u8]) -> Result<Vec<u8>, Lost> {
    proto::write_msg_async(&mut running.stdin, header, b"")
        .await
        .map_err(Lost::Io)?;
    let (reply, _payload) = proto::read_msg_async(&mut running.stdout)
        .await
        .map_err(Lost::Io)?
        .ok_or(Lost::Eof)?;
    Ok(reply)
}

struct Supervised {
    child: Child,
    /// Held until the child is reaped: on Windows closing it kills the child.
    guard: limits::ChildGuard,
    stderr: ChildStderr,
    kill: oneshot::Receiver<()>,
    exited: oneshot::Sender<Exit>,
    activity: Arc<Mutex<Activity>>,
    idle: Duration,
    inner: Weak<Inner>,
}

/// Own one child until it ends: kill it when asked (or when the parent side is
/// dropped) or when idle too long, reap it, report how it ended.
async fn supervise(s: Supervised) {
    let Supervised {
        mut child,
        // Dropped at the end, after the child is reaped.
        guard: _guard,
        stderr,
        mut kill,
        exited,
        activity,
        idle,
        inner,
    } = s;
    let tail = tokio::spawn(drain(stderr));
    let mut wait = idle;
    let status = loop {
        tokio::select! {
            status = child.wait() => break status,
            // Fires on send or when the sender is dropped.
            _ = &mut kill => break reap(&mut child).await,
            () = tokio::time::sleep(wait) => {
                let (busy, idle_for) = {
                    let a = lock(&activity);
                    (a.busy, a.last_used.elapsed())
                };
                if !busy && idle_for >= idle {
                    break reap(&mut child).await;
                }
                wait = if busy { idle } else { idle - idle_for };
            }
        }
    };
    let abort = tail.abort_handle();
    let tail = match tokio::time::timeout(STDERR_GRACE, tail).await {
        Ok(Ok(tail)) => tail,
        _ => {
            // Something else still holds the pipe open.
            abort.abort();
            Vec::new()
        }
    };
    let _ = exited.send(describe(status, &tail));
    // Forget a child that ended on its own (idle exit, crash between calls).
    if let Some(inner) = inner.upgrade() {
        let mut slot = inner.slot.lock().await;
        if slot
            .as_ref()
            .is_some_and(|r| Arc::ptr_eq(&r.activity, &activity))
        {
            *slot = None;
            inner.pid.store(0, Ordering::SeqCst);
        }
    }
}

async fn reap(child: &mut Child) -> io::Result<ExitStatus> {
    // Fails only if it already exited; `wait` then still reports the status.
    let _ = child.start_kill();
    child.wait().await
}

/// Read stderr to EOF, keeping the last [`STDERR_TAIL`] bytes.
async fn drain(mut stderr: ChildStderr) -> Vec<u8> {
    let mut tail = Vec::new();
    let mut buf = [0u8; 1024];
    loop {
        match stderr.read(&mut buf).await {
            Ok(0) | Err(_) => return tail,
            Ok(n) => keep_tail(&mut tail, &buf[..n]),
        }
    }
}

fn keep_tail(tail: &mut Vec<u8>, chunk: &[u8]) {
    tail.extend_from_slice(chunk);
    if tail.len() > STDERR_TAIL {
        tail.drain(..tail.len() - STDERR_TAIL);
    }
}

fn describe(status: io::Result<ExitStatus>, tail: &[u8]) -> Exit {
    let (clean, mut message) = match status {
        Ok(s) => (
            s.success(),
            match s.code() {
                Some(n) => format!("exit code {n}"),
                None => s.to_string(),
            },
        ),
        Err(e) => (false, format!("wait failed: {e}")),
    };
    let tail = String::from_utf8_lossy(tail);
    let tail = tail.trim();
    if !tail.is_empty() {
        message.push_str(": ");
        message.push_str(tail);
    }
    Exit { clean, message }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keep_tail_keeps_last_4_kib() {
        let mut tail = Vec::new();
        for i in 0..600u32 {
            keep_tail(&mut tail, format!("line{i}\n").as_bytes());
        }
        assert_eq!(tail.len(), STDERR_TAIL);
        assert!(tail.ends_with(b"line599\n"));
    }

    #[test]
    fn describe_appends_trimmed_stderr() {
        let exit = describe(Err(io::Error::other("x")), b"  boom\n");
        assert!(!exit.clean);
        assert_eq!(exit.message, "wait failed: x: boom");
    }
}
