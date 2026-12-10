//! Opt-in local cross-encoder reranker: client and worker protocol.
//!
//! [`Reranker`] drives the `furrowly-rerank` worker through a
//! [`ProgramWorker`]: started on the first request, unloaded when idle, killed on
//! a timeout or crash, and disabled for its lifetime after 3 failures within 5
//! minutes.

pub mod proto;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::models::{ModelState, model_state, models_dir};
use crate::worker::WorkerError;
use crate::worker::program::ProgramWorker;
use proto::{MAX_DOC_CHARS, MAX_DOCS, MAX_QUERY_CHARS, RerankRequest, RerankResponse};

/// Worker memory limit.
pub(crate) const MEMORY_MB: u32 = 600;
/// The worker unloads itself after `idle_unload`; the parent kills it this much later.
pub(crate) const IDLE_GRACE: Duration = Duration::from_secs(5);
/// Failures within [`FAILURE_WINDOW`] that disable the reranker.
const FAILURE_LIMIT: usize = 3;
const FAILURE_WINDOW: Duration = Duration::from_secs(5 * 60);
/// Longest worker-reported error kept.
const MAX_ERROR_CHARS: usize = 1024;

/// Threads the worker scores with: its own default, at most 4.
pub(crate) fn worker_threads() -> usize {
    std::thread::available_parallelism().map_or(1, |n| n.get().min(4))
}

/// Caps the tokenizers (rayon) pool at the worker's thread count; the worker's
/// environment is otherwise empty, so this must always be passed.
pub(crate) fn rayon_env() -> (String, String) {
    ("RAYON_NUM_THREADS".into(), worker_threads().to_string())
}

/// How to run the reranker worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RerankerSpec {
    pub exe: PathBuf,
    pub model_dir: PathBuf,
    pub idle_unload: Duration,
    pub timeout: Duration,
    pub max_seq_len: usize,
}

impl RerankerSpec {
    /// The worker is [`worker_exe`]. The model must be installed.
    pub fn from_config(cfg: &Config) -> Result<RerankerSpec, RerankError> {
        let exe = worker_exe()
            .ok_or_else(|| RerankError::WorkerMissing(PathBuf::from("furrowly-rerank")))?;
        let ModelState::Installed { dir, .. } = model_state(&models_dir(cfg), &cfg.rerank.model)
        else {
            return Err(RerankError::NotInstalled(cfg.rerank.model.clone()));
        };
        Ok(RerankerSpec {
            exe,
            model_dir: dir,
            idle_unload: Duration::from_secs(cfg.rerank.idle_unload_secs),
            timeout: Duration::from_millis(cfg.rerank.timeout_ms),
            max_seq_len: cfg.rerank.max_seq_len,
        })
    }
}

/// Why a model is refused: release downloads ship the worker (macOS: Apple Silicon only); a
/// cargo-built `furrowly` needs it built too.
pub const WORKER_MISSING: &str = "the furrowly-rerank worker is not installed next to furrowly \
(release downloads include it); on a source build run: cargo build --release -p furrowly-rerank";

/// The worker exists where [`worker_exe`] expects it.
pub fn worker_present() -> bool {
    worker_exe().is_some_and(|exe| exe.is_file())
}

/// Where the `furrowly-rerank` worker is expected: beside this executable. Debug builds
/// honour `FURROWLY_RERANK_BIN` as a development override; release builds ignore it, so an
/// environment variable can never swap the program that scores search results.
pub fn worker_exe() -> Option<PathBuf> {
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("FURROWLY_RERANK_BIN").filter(|p| !p.is_empty()) {
        return Some(PathBuf::from(path));
    }
    Some(
        std::env::current_exe()
            .ok()?
            .with_file_name(format!("furrowly-rerank{}", std::env::consts::EXE_SUFFIX)),
    )
}

/// What `index_status` reports about the reranker.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct RerankerStatus {
    pub enabled: bool,
    pub installed: bool,
    pub running: bool,
    pub disabled_reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RerankError {
    #[error("reranker not installed: {0}")]
    NotInstalled(String),
    #[error("reranker worker not found: {}", .0.file_name().unwrap_or_default().to_string_lossy())]
    WorkerMissing(PathBuf),
    #[error("reranker timed out")]
    Timeout,
    #[error("reranker crashed: {0}")]
    Crashed(String),
    #[error("reranker disabled: {0}")]
    Disabled(String),
    #[error("invalid rerank input: {0}")]
    InvalidInput(String),
    #[error("reranker protocol error: {0}")]
    Protocol(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RerankerState {
    Idle,
    Running { pid: u32 },
    Disabled { reason: String },
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkerStats {
    pub pid: u32,
    pub rss_bytes: u64,
    pub peak_rss_bytes: Option<u64>,
    pub model_load_ms: u64,
}

pub struct Reranker {
    client: WorkerClient,
}

impl Reranker {
    /// Never spawns; the first request does.
    pub fn new(spec: RerankerSpec) -> Reranker {
        let args = vec![
            "--model-dir".into(),
            // shortcut: a non-UTF-8 model path is mangled; switch ProgramWorker to OsString args if that matters.
            spec.model_dir.to_string_lossy().into_owned(),
            "--idle-secs".into(),
            spec.idle_unload.as_secs().to_string(),
            "--max-len".into(),
            spec.max_seq_len.to_string(),
        ];
        Reranker {
            client: WorkerClient::new(spec.exe, args, spec.idle_unload, spec.timeout),
        }
    }

    /// The worker's whole environment besides `RAYON_NUM_THREADS` (the parent's is not
    /// inherited).
    pub fn with_env(mut self, env: Vec<(String, String)>) -> Self {
        self.client = self.client.with_env(env);
        self
    }

    /// One relevance score per document, in order. The query is cut to
    /// [`MAX_QUERY_CHARS`] and each document to [`MAX_DOC_CHARS`] characters.
    pub async fn rerank(&self, query: &str, docs: &[String]) -> Result<Vec<f32>, RerankError> {
        self.client.check_enabled()?;
        if docs.len() > MAX_DOCS {
            return Err(RerankError::InvalidInput(format!(
                "{} documents, at most {MAX_DOCS}",
                docs.len()
            )));
        }
        if docs.is_empty() {
            return Ok(Vec::new());
        }
        let request = RerankRequest::Score {
            query: cut(query, MAX_QUERY_CHARS),
            docs: docs.iter().map(|d| cut(d, MAX_DOC_CHARS)).collect(),
        };
        self.client
            .request(&request, self.client.timeout(), |reply| {
                scores_for(reply, docs.len()).ok_or_else(unexpected_reply)
            })
            .await
    }

    /// The worker's process and model numbers (starts it if needed).
    pub async fn stats(&self) -> Result<WorkerStats, RerankError> {
        self.client.stats().await
    }

    pub fn state(&self) -> RerankerState {
        self.client.state()
    }
}

fn unexpected_reply() -> String {
    "unexpected reply".to_owned()
}

/// The worker process behind [`Reranker`] and the embedder: started on the first request,
/// killed on a timeout or crash, and disabled for its lifetime after [`FAILURE_LIMIT`] failures
/// within [`FAILURE_WINDOW`]. The caller builds the arguments (`--task`, `--model-dir`, ...).
pub(crate) struct WorkerClient {
    exe: PathBuf,
    timeout: Duration,
    worker: ProgramWorker,
    /// Times of the last failures. Held across a request, so one runs at a time.
    failures: tokio::sync::Mutex<VecDeque<Instant>>,
    disabled: OnceLock<String>,
}

impl WorkerClient {
    /// Never spawns; the first request does. `RAYON_NUM_THREADS` is always in the environment.
    pub(crate) fn new(
        exe: PathBuf,
        args: Vec<String>,
        idle_unload: Duration,
        timeout: Duration,
    ) -> WorkerClient {
        WorkerClient {
            worker: ProgramWorker::new(exe.clone(), args, MEMORY_MB, idle_unload + IDLE_GRACE)
                .with_env(vec![rayon_env()]),
            exe,
            timeout,
            failures: tokio::sync::Mutex::new(VecDeque::new()),
            disabled: OnceLock::new(),
        }
    }

    /// The worker's whole environment besides `RAYON_NUM_THREADS` (the parent's is not
    /// inherited).
    pub(crate) fn with_env(mut self, mut env: Vec<(String, String)>) -> Self {
        env.push(rayon_env());
        self.worker = self.worker.with_env(env);
        self
    }

    pub(crate) async fn stats(&self) -> Result<WorkerStats, RerankError> {
        self.check_enabled()?;
        self.request(&RerankRequest::Stats, self.timeout, |reply| match reply {
            RerankResponse::Stats {
                pid,
                rss_bytes,
                peak_rss_bytes,
                model_load_ms,
            } => Ok(WorkerStats {
                pid,
                rss_bytes,
                peak_rss_bytes,
                model_load_ms,
            }),
            _ => Err(unexpected_reply()),
        })
        .await
    }

    /// The timeout a request gets unless its caller picks another.
    pub(crate) fn timeout(&self) -> Duration {
        self.timeout
    }

    pub(crate) fn state(&self) -> RerankerState {
        if let Some(reason) = self.disabled.get() {
            return RerankerState::Disabled {
                reason: reason.clone(),
            };
        }
        match self.worker.child_pid() {
            Some(pid) => RerankerState::Running { pid },
            None => RerankerState::Idle,
        }
    }

    pub(crate) fn check_enabled(&self) -> Result<(), RerankError> {
        match self.disabled.get() {
            Some(reason) => Err(RerankError::Disabled(reason.clone())),
            None => Ok(()),
        }
    }

    /// Send one request, waiting at most `timeout`; `accept` picks the expected reply out of the
    /// response, or says why the reply is wrong (the worker is then restarted and the failure
    /// counted). The failures lock is held across the call, so a request queued behind a slow
    /// one waits for it too.
    pub(crate) async fn request<T>(
        &self,
        request: &RerankRequest,
        timeout: Duration,
        accept: impl FnOnce(RerankResponse) -> Result<T, String>,
    ) -> Result<T, RerankError> {
        let mut failures = self.failures.lock().await;
        // Re-checked under the lock: a request may have queued behind the disabling one.
        self.check_enabled()?;
        let result = match self.worker.call(&proto::encode(request), timeout).await {
            Err(e) => Err(self.map_error(e)),
            Ok(reply) => match proto::decode::<RerankResponse>(&reply) {
                Ok(RerankResponse::Error { message }) => Err(RerankError::Protocol(format!(
                    "worker error: {}",
                    message.chars().take(MAX_ERROR_CHARS).collect::<String>()
                ))),
                Ok(reply) => match accept(reply) {
                    Ok(value) => Ok(value),
                    Err(why) => {
                        self.worker.shutdown().await;
                        Err(RerankError::Protocol(why))
                    }
                },
                Err(e) => {
                    self.worker.shutdown().await;
                    Err(RerankError::Protocol(e.to_string()))
                }
            },
        };
        if let Err(e) = &result
            && matches!(
                e,
                RerankError::Timeout | RerankError::Crashed(_) | RerankError::Protocol(_)
            )
            && record_failure(&mut failures, Instant::now())
        {
            let _ = self.disabled.set(format!(
                "{FAILURE_LIMIT} worker failures within 5 minutes; last: {e}"
            ));
            self.worker.shutdown().await;
        }
        result
    }

    fn map_error(&self, e: WorkerError) -> RerankError {
        match e {
            WorkerError::Timeout => RerankError::Timeout,
            WorkerError::Crashed(msg) => RerankError::Crashed(msg),
            WorkerError::Failed(msg) => RerankError::Protocol(msg),
            WorkerError::Spawn(_) if !self.exe.exists() => {
                RerankError::WorkerMissing(self.exe.clone())
            }
            WorkerError::Spawn(msg) => RerankError::Crashed(format!("could not start: {msg}")),
        }
    }
}

/// Note a failure; true when the last [`FAILURE_LIMIT`] fell within [`FAILURE_WINDOW`].
fn record_failure(failures: &mut VecDeque<Instant>, now: Instant) -> bool {
    failures.push_back(now);
    if failures.len() > FAILURE_LIMIT {
        failures.pop_front();
    }
    failures.len() == FAILURE_LIMIT && now.duration_since(failures[0]) <= FAILURE_WINDOW
}

/// The first `max` characters of `s`.
pub(crate) fn cut(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// The scores in `reply`, if it is one finite score per document.
fn scores_for(reply: RerankResponse, docs: usize) -> Option<Vec<f32>> {
    match reply {
        RerankResponse::Scores { scores }
            if scores.len() == docs && scores.iter().all(|s| s.is_finite()) =>
        {
            Some(scores)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worker_is_beside_this_executable() {
        // Debug builds may be overridden by FURROWLY_RERANK_BIN; nothing in these tests sets it.
        if std::env::var_os("FURROWLY_RERANK_BIN").is_none() {
            let exe = worker_exe().unwrap();
            assert_eq!(
                exe.file_name().unwrap().to_string_lossy(),
                format!("furrowly-rerank{}", std::env::consts::EXE_SUFFIX)
            );
            assert_eq!(exe.parent(), std::env::current_exe().unwrap().parent());
        }
    }

    #[test]
    fn failures_disable_only_within_window() {
        let t0 = Instant::now();
        let mut f = VecDeque::new();
        assert!(!record_failure(&mut f, t0));
        assert!(!record_failure(&mut f, t0 + Duration::from_secs(100)));
        // Third failure 6 minutes after the first: outside the window.
        assert!(!record_failure(&mut f, t0 + Duration::from_secs(360)));
        // The last three now span 100 s..400 s.
        assert!(record_failure(&mut f, t0 + Duration::from_secs(400)));
    }

    #[test]
    fn cut_counts_chars_not_bytes() {
        assert_eq!(cut("héllo", 2), "hé");
        assert_eq!(cut("ab", 5), "ab");
        assert_eq!(
            cut(&"é".repeat(MAX_DOC_CHARS + 1), MAX_DOC_CHARS)
                .chars()
                .count(),
            MAX_DOC_CHARS
        );
    }

    #[test]
    fn scores_must_be_finite_and_one_per_doc() {
        let scores = |v: Vec<f32>| RerankResponse::Scores { scores: v };
        assert_eq!(scores_for(scores(vec![1.0, 0.5]), 2), Some(vec![1.0, 0.5]));
        assert_eq!(scores_for(scores(vec![1.0]), 2), None);
        assert_eq!(scores_for(scores(vec![f32::NAN]), 1), None);
        assert_eq!(scores_for(scores(vec![f32::NEG_INFINITY]), 1), None);
        // JSON has no NaN, but an out-of-range number can still decode as infinity.
        if let Ok(reply) = proto::decode::<RerankResponse>(br#"{"kind":"scores","scores":[1e39]}"#)
        {
            assert_eq!(scores_for(reply, 1), None);
        }
    }
}
