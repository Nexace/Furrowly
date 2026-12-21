//! Isolated worker for parsing untrusted HTML, PDF and Office files.
//!
//! [`WorkerPool`] runs extraction either in-process ([`Isolation::InProcess`]) or
//! in one child process ([`Isolation::Process`], normally `furrowly __worker`,
//! which calls [`serve_stdio`]). The child is the containment boundary for
//! failures `catch_unwind` cannot stop: stack overflow (pdf-extract recurses
//! into self-referencing Form XObjects without a depth limit), runaway memory,
//! and hangs. Child death of any kind is [`WorkerError::Crashed`], a wall-clock
//! overrun is [`WorkerError::Timeout`]; both kill and reap the child, and the
//! next job spawns a fresh one.

mod limits;
pub mod program;
pub mod proto;

use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use url::Url;

use crate::extract::{Extracted, PageSignals, extract, page_signals};
use crate::office::{OfficeKind, extract_office_kind};
use crate::pdf::extract_pdf;

/// Wall-clock limit for one HTML job.
pub const HTML_TIMEOUT: Duration = Duration::from_secs(10);
/// Wall-clock limit for one PDF job.
pub const PDF_TIMEOUT: Duration = Duration::from_secs(30);
/// Wall-clock limit for one Office job.
pub const OFFICE_TIMEOUT: Duration = Duration::from_secs(30);
/// Jobs one child serves before it is replaced.
pub const RECYCLE_AFTER_JOBS: u32 = 1_000;
/// Default child memory limit.
#[allow(dead_code)]
pub const DEFAULT_MEMORY_MB: u32 = 512;
/// How often the parent samples the child's memory where the OS cannot enforce it.
const WATCHDOG_INTERVAL: Duration = Duration::from_millis(500);
/// Stack for the child's parsing thread: large enough for deep documents,
/// bounded so runaway recursion overflows quickly and kills only the child.
const WORKER_STACK: usize = 32 * 1024 * 1024;
/// Longest error message accepted from the child.
const MAX_ERROR_CHARS: usize = 1024;
/// Child environment variable that enables [`Job::Debug`].
const HOOKS_ENV: &str = "FURROWLY_WORKER_TEST_HOOKS";

/// A parse job.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Job {
    ExtractHtml {
        html: String,
        base: Url,
    },
    ExtractPdf {
        bytes: Vec<u8>,
        base: Url,
    },
    /// A `.docx`, `.xlsx` or `.pptx` file; the package says which.
    ExtractOffice {
        bytes: Vec<u8>,
        base: Url,
    },
    /// Test hook (`panic`, `overflow`, `sleep:<secs>`, `alloc:<mb>`, `env`); refused
    /// unless the worker's environment has `FURROWLY_WORKER_TEST_HOOKS=1`.
    #[doc(hidden)]
    Debug(String),
}

/// What a job produced.
// A frame is serialized across the worker pipe once per page; its in-memory size
// does not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum JobOutput {
    Html {
        extracted: Extracted,
        signals: PageSignals,
    },
    Pdf {
        extracted: Extracted,
    },
    Office {
        extracted: Extracted,
        /// Renamed: `kind` is the tag of this enum.
        #[serde(rename = "office_kind")]
        kind: OfficeKind,
        notices: Vec<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WorkerError {
    #[error("worker timed out")]
    Timeout,
    #[error("worker crashed: {0}")]
    Crashed(String),
    #[error("worker job failed: {0}")]
    Failed(String),
    #[error("worker could not start: {0}")]
    Spawn(String),
}

/// Where jobs run.
#[derive(Debug, Clone)]
pub enum Isolation {
    /// In this process on a blocking thread (tests, `isolate_workers = false`).
    /// Panics become `Crashed`, but stack overflow and OOM abort the process.
    InProcess,
    /// In a child process speaking [`proto`] on stdin/stdout.
    Process {
        program: PathBuf,
        args: Vec<String>,
        memory_mb: u32,
        /// The child's whole environment (the parent's is not inherited).
        env: Vec<(String, String)>,
    },
}

/// Runs jobs one at a time, in-process or in one child process.
pub struct WorkerPool {
    isolation: Isolation,
    html_timeout: Duration,
    pdf_timeout: Duration,
    office_timeout: Duration,
    recycle: u32,
    child: tokio::sync::Mutex<Option<Worker>>,
    /// Current child's pid, 0 when none.
    pid: AtomicU32,
}

struct Worker {
    // Field order: pipes and the job guard close before `child` is dropped.
    stdin: ChildStdin,
    stdout: ChildStdout,
    _guard: limits::ChildGuard,
    child: Child,
    jobs: u32,
    /// A job was sent but its answer not read (the caller's future was dropped).
    in_flight: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Request {
    Html { base: Url },
    Pdf { base: Url },
    Office { base: Url },
    Debug,
}

#[derive(Serialize, Deserialize)]
struct Response {
    ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    output: Option<JobOutput>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

impl Response {
    fn from_result(result: Result<JobOutput, String>) -> Response {
        match result {
            Ok(output) => Response {
                ok: true,
                output: Some(output),
                error: None,
            },
            Err(error) => Response {
                ok: false,
                output: None,
                error: Some(error),
            },
        }
    }
}

impl WorkerPool {
    pub fn new(isolation: Isolation) -> Self {
        WorkerPool {
            isolation,
            html_timeout: HTML_TIMEOUT,
            pdf_timeout: PDF_TIMEOUT,
            office_timeout: OFFICE_TIMEOUT,
            recycle: RECYCLE_AFTER_JOBS,
            child: tokio::sync::Mutex::new(None),
            pid: AtomicU32::new(0),
        }
    }

    /// Whether jobs run in a child process (abort-class failures cannot take the caller down).
    pub fn is_isolated(&self) -> bool {
        matches!(self.isolation, Isolation::Process { .. })
    }

    /// Per-job wall-clock limits (HTML and debug jobs use `html`; Office jobs use `pdf`).
    pub fn with_timeouts(mut self, html: Duration, pdf: Duration) -> Self {
        self.html_timeout = html;
        self.pdf_timeout = pdf;
        self.office_timeout = pdf;
        self
    }

    /// Replace the child after this many jobs (at least 1).
    pub fn with_recycle(mut self, jobs: u32) -> Self {
        self.recycle = jobs.max(1);
        self
    }

    /// Pid of the live child, if any.
    pub fn child_pid(&self) -> Option<u32> {
        match self.pid.load(Ordering::SeqCst) {
            0 => None,
            pid => Some(pid),
        }
    }

    /// Run one job. Jobs are serialized.
    pub async fn run(&self, job: Job) -> Result<JobOutput, WorkerError> {
        let limit = match job {
            Job::ExtractPdf { .. } => self.pdf_timeout,
            Job::ExtractOffice { .. } => self.office_timeout,
            _ => self.html_timeout,
        };
        match &self.isolation {
            Isolation::InProcess => run_in_process(job, limit).await,
            Isolation::Process {
                program,
                args,
                memory_mb,
                env,
            } => {
                let (header, payload) = encode(job)?;
                let mut slot = self.child.lock().await;
                if let Some(worker) = slot.take_if(|w| w.in_flight || w.jobs >= self.recycle) {
                    self.pid.store(0, Ordering::SeqCst);
                    stop(worker).await;
                }
                let worker = match slot.as_mut() {
                    Some(worker) => worker,
                    None => {
                        let worker = spawn(program, args, *memory_mb, env)?;
                        self.pid
                            .store(worker.child.id().unwrap_or(0), Ordering::SeqCst);
                        slot.insert(worker)
                    }
                };
                let pid = worker.child.id().unwrap_or(0);
                let limit_bytes = u64::from(*memory_mb) * 1024 * 1024;
                worker.in_flight = true;
                let outcome = tokio::select! {
                    r = tokio::time::timeout(limit, exchange(worker, &header, &payload)) => r,
                    () = over_memory(pid, limit_bytes) => Ok(Err(Lost::Memory)),
                };
                let lost = match outcome {
                    Ok(Ok(result)) => {
                        worker.in_flight = false;
                        worker.jobs += 1;
                        return result;
                    }
                    Ok(Err(lost)) => lost,
                    Err(_) => Lost::Timeout,
                };
                self.pid.store(0, Ordering::SeqCst);
                let status = match slot.take() {
                    Some(worker) => stop(worker).await,
                    None => String::new(),
                };
                Err(match lost {
                    Lost::Timeout => WorkerError::Timeout,
                    Lost::Memory => {
                        WorkerError::Crashed(format!("memory limit {memory_mb} MiB exceeded"))
                    }
                    Lost::Io(e) => WorkerError::Crashed(format!("{e} ({status})")),
                    Lost::Eof => WorkerError::Crashed(format!("worker exited ({status})")),
                    Lost::Garbage(why) => WorkerError::Crashed(why),
                })
            }
        }
    }
}

/// Why a child had to be discarded.
enum Lost {
    Timeout,
    Memory,
    Io(io::Error),
    Eof,
    Garbage(String),
}

fn encode(job: Job) -> Result<(Vec<u8>, Vec<u8>), WorkerError> {
    let (request, payload) = match job {
        Job::ExtractHtml { html, base } => (Request::Html { base }, html.into_bytes()),
        Job::ExtractPdf { bytes, base } => (Request::Pdf { base }, bytes),
        Job::ExtractOffice { bytes, base } => (Request::Office { base }, bytes),
        Job::Debug(command) => (Request::Debug, command.into_bytes()),
    };
    if payload.len() > proto::MAX_FRAME {
        return Err(WorkerError::Failed("input too large".into()));
    }
    let header = serde_json::to_vec(&request).map_err(|e| WorkerError::Failed(e.to_string()))?;
    Ok((header, payload))
}

fn spawn(
    program: &Path,
    args: &[String],
    memory_mb: u32,
    env: &[(String, String)],
) -> Result<Worker, WorkerError> {
    let (mut child, guard) = spawn_limited(program, args, memory_mb, env, Stdio::inherit())?;
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Err(WorkerError::Spawn("worker pipes missing".into()));
    };
    Ok(Worker {
        stdin,
        stdout,
        _guard: guard,
        child,
        jobs: 0,
        in_flight: false,
    })
}

/// Spawn `program` with the worker limits applied: an environment of only `env`,
/// lower priority, the memory limit, piped stdin/stdout, killed on drop. The guard
/// must outlive the child (on Windows dropping it kills the child).
fn spawn_limited(
    program: &Path,
    args: &[String],
    memory_mb: u32,
    env: &[(String, String)],
    stderr: Stdio,
) -> Result<(Child, limits::ChildGuard), WorkerError> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(stderr)
        .kill_on_drop(true);
    limits::configure(&mut cmd, memory_mb);
    cmd.envs(env.iter().map(|(k, v)| (k, v)));
    let spawn_err = |e: io::Error| WorkerError::Spawn(e.to_string());
    let child = cmd.spawn().map_err(spawn_err)?;
    // On error `child` drops here and kill_on_drop kills it.
    let guard = limits::attach(&child, memory_mb).map_err(spawn_err)?;
    Ok((child, guard))
}

/// Kill and reap a child; returns its exit status for error messages.
async fn stop(worker: Worker) -> String {
    let Worker { mut child, .. } = worker;
    // Fails only if already reaped; `wait` then still reports the status.
    let _ = child.start_kill();
    match child.wait().await {
        Ok(status) => status.to_string(),
        Err(e) => e.to_string(),
    }
}

/// Send one request and read its answer. `Err` means the child is unusable.
async fn exchange(
    worker: &mut Worker,
    header: &[u8],
    payload: &[u8],
) -> Result<Result<JobOutput, WorkerError>, Lost> {
    proto::write_msg_async(&mut worker.stdin, header, payload)
        .await
        .map_err(Lost::Io)?;
    let (header, _payload) = proto::read_msg_async(&mut worker.stdout)
        .await
        .map_err(Lost::Io)?
        .ok_or(Lost::Eof)?;
    let response: Response = serde_json::from_slice(&header)
        .map_err(|e| Lost::Garbage(format!("malformed worker response: {e}")))?;
    match (response.ok, response.output) {
        (true, Some(output)) => Ok(Ok(output)),
        (false, _) => {
            let error = response.error.unwrap_or_default();
            Ok(Err(WorkerError::Failed(
                error.chars().take(MAX_ERROR_CHARS).collect(),
            )))
        }
        (true, None) => Err(Lost::Garbage("worker response without output".into())),
    }
}

/// Resolves once the child's memory exceeds `limit`; never, where it cannot be sampled.
async fn over_memory(pid: u32, limit: u64) {
    let mut tick = tokio::time::interval(WATCHDOG_INTERVAL);
    loop {
        tick.tick().await;
        match limits::resident_bytes(pid) {
            Some(bytes) if bytes > limit => return,
            Some(_) => {}
            None => return std::future::pending().await,
        }
    }
}

// shortcut: a timed-out in-process job keeps running on its blocking thread
// (threads cannot be killed); only Process isolation reclaims it.
async fn run_in_process(job: Job, limit: Duration) -> Result<JobOutput, WorkerError> {
    let hooks = hooks_enabled();
    let task = tokio::task::spawn_blocking(move || execute(job, hooks));
    match tokio::time::timeout(limit, task).await {
        Err(_) => Err(WorkerError::Timeout),
        Ok(Err(join)) if join.is_panic() => Err(WorkerError::Crashed("worker panicked".into())),
        Ok(Err(join)) => Err(WorkerError::Crashed(join.to_string())),
        Ok(Ok(result)) => result.map_err(WorkerError::Failed),
    }
}

fn hooks_enabled() -> bool {
    std::env::var_os(HOOKS_ENV).is_some_and(|v| v == "1")
}

/// Run a job here. Shared by `InProcess` and the child.
fn execute(job: Job, hooks: bool) -> Result<JobOutput, String> {
    match job {
        Job::ExtractHtml { html, base } => Ok(JobOutput::Html {
            extracted: extract(&html, &base),
            signals: page_signals(&html, &base),
        }),
        Job::ExtractPdf { bytes, base } => extract_pdf(&bytes, &base)
            .map(|extracted| JobOutput::Pdf { extracted })
            .map_err(|e| e.to_string()),
        Job::ExtractOffice { bytes, base } => extract_office_kind(&bytes, &base)
            .map(|(extracted, notices, kind)| JobOutput::Office {
                extracted,
                kind,
                notices,
            })
            .map_err(|e| e.to_string()),
        Job::Debug(_) if !hooks => Err("debug jobs disabled".into()),
        Job::Debug(command) => debug_hook(&command),
    }
}

fn debug_hook(command: &str) -> Result<JobOutput, String> {
    let (name, arg) = command.split_once(':').unwrap_or((command, ""));
    let number = || arg.parse::<u64>().map_err(|e| e.to_string());
    match name {
        "panic" => panic!("debug panic"),
        "overflow" => Err(format!("overflow {}", recurse(1))),
        "sleep" => {
            std::thread::sleep(Duration::from_secs(number()?));
            Err("slept".into())
        }
        "alloc" => {
            let bytes = number()?
                .checked_mul(1024 * 1024)
                .and_then(|b| usize::try_from(b).ok())
                .ok_or("alloc size overflows")?;
            let held = std::hint::black_box(vec![1u8; bytes]);
            // Hold it long enough for a sampling watchdog to see it.
            std::thread::sleep(Duration::from_secs(5));
            Err(format!("allocated {}", held.len()))
        }
        "env" => {
            let mut names: Vec<String> = std::env::vars_os()
                .map(|(k, _)| k.to_string_lossy().into_owned())
                .collect();
            names.sort();
            Err(format!("env {}", names.join(",")))
        }
        _ => Err(format!("unknown debug job {command:?}")),
    }
}

/// Unbounded recursion that the optimizer cannot turn into a loop.
fn recurse(depth: u64) -> u64 {
    if depth == u64::MAX {
        return 0;
    }
    let frame = std::hint::black_box([depth; 64]);
    std::hint::black_box(recurse(depth + 1)) + frame[0]
}

/// Child side: serve jobs from stdin to stdout until stdin closes.
///
/// Jobs run on a dedicated thread with a bounded stack, so runaway recursion is
/// a stack overflow that ends this process. A panic also ends it (with an
/// error); the parent reports either as `Crashed`.
pub fn serve_stdio() -> io::Result<()> {
    let hooks = hooks_enabled();
    limits::exit_when_parent_dies();
    let output = limits::protocol_stdout()?;
    std::thread::Builder::new()
        .name("furrowly-worker".into())
        .stack_size(WORKER_STACK)
        .spawn(move || serve(io::stdin().lock(), output, hooks))?
        .join()
        .unwrap_or_else(|_| Err(io::Error::other("worker panicked")))
}

fn serve(mut input: impl Read, output: impl Write, hooks: bool) -> io::Result<()> {
    let mut output = BufWriter::new(output);
    while let Some((header, payload)) = proto::read_msg(&mut input)? {
        let result = decode(&header, payload).and_then(|job| execute(job, hooks));
        let mut response =
            serde_json::to_vec(&Response::from_result(result)).map_err(io::Error::other)?;
        if response.len() > proto::MAX_FRAME {
            response = serde_json::to_vec(&Response::from_result(Err("output too large".into())))
                .map_err(io::Error::other)?;
        }
        proto::write_msg(&mut output, &response, &[])?;
        output.flush()?;
    }
    Ok(())
}

fn decode(header: &[u8], payload: Vec<u8>) -> Result<Job, String> {
    let request: Request =
        serde_json::from_slice(header).map_err(|e| format!("bad request: {e}"))?;
    Ok(match request {
        Request::Html { base } => Job::ExtractHtml {
            html: String::from_utf8(payload).map_err(|_| "html is not UTF-8".to_string())?,
            base,
        },
        Request::Pdf { base } => Job::ExtractPdf {
            bytes: payload,
            base,
        },
        Request::Office { base } => Job::ExtractOffice {
            bytes: payload,
            base,
        },
        Request::Debug => Job::Debug(String::from_utf8_lossy(&payload).into_owned()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn office_jobs_follow_the_document_timeout() {
        let pool = WorkerPool::new(Isolation::InProcess);
        assert_eq!(pool.office_timeout, OFFICE_TIMEOUT);
        let pool = pool.with_timeouts(Duration::from_secs(1), Duration::from_secs(2));
        assert_eq!(pool.office_timeout, pool.pdf_timeout);
        assert_eq!(pool.office_timeout, Duration::from_secs(2));
    }
}
