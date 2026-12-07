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

use crate::worker::WorkerError;
use crate::worker::program::ProgramWorker;
use proto::{MAX_DOC_CHARS, MAX_DOCS, MAX_QUERY_CHARS, RerankRequest, RerankResponse};

/// Worker memory limit.
const MEMORY_MB: u32 = 600;
/// The worker unloads itself after `idle_unload`; the parent kills it this much later.
const IDLE_GRACE: Duration = Duration::from_secs(5);
/// Failures within [`FAILURE_WINDOW`] that disable the reranker.
const FAILURE_LIMIT: usize = 3;
const FAILURE_WINDOW: Duration = Duration::from_secs(5 * 60);
/// Longest worker-reported error kept.
const MAX_ERROR_CHARS: usize = 1024;

/// How to run the reranker worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RerankerSpec {
    pub exe: PathBuf,
    pub model_dir: PathBuf,
    pub idle_unload: Duration,
    pub timeout: Duration,
    pub max_seq_len: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RerankError {
    #[error("reranker not installed: {0}")]
    NotInstalled(String),
    #[error("reranker worker not found at {}", .0.display())]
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkerStats {
    pub pid: u32,
    pub rss_bytes: u64,
    pub peak_rss_bytes: Option<u64>,
    pub model_load_ms: u64,
}

pub struct Reranker {
    exe: PathBuf,
    timeout: Duration,
    worker: ProgramWorker,
    /// Times of the last failures. Held across a request, so one runs at a time.
    failures: tokio::sync::Mutex<VecDeque<Instant>>,
    disabled: OnceLock<String>,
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
            worker: ProgramWorker::new(
                spec.exe.clone(),
                args,
                MEMORY_MB,
                spec.idle_unload + IDLE_GRACE,
            ),
            exe: spec.exe,
            timeout: spec.timeout,
            failures: tokio::sync::Mutex::new(VecDeque::new()),
            disabled: OnceLock::new(),
        }
    }

    /// The worker's whole environment (the parent's is not inherited).
    pub fn with_env(mut self, env: Vec<(String, String)>) -> Self {
        self.worker = self.worker.with_env(env);
        self
    }

    /// One relevance score per document, in order.
    pub async fn rerank(&self, query: &str, docs: &[String]) -> Result<Vec<f32>, RerankError> {
        self.check_enabled()?;
        validate(query, docs)?;
        if docs.is_empty() {
            return Ok(Vec::new());
        }
        let request = RerankRequest::Score {
            query: query.to_owned(),
            docs: docs.to_vec(),
        };
        self.request(&request, |reply| match reply {
            RerankResponse::Scores { scores } if scores.len() == docs.len() => Some(scores),
            _ => None,
        })
        .await
    }

    /// The worker's process and model numbers (starts it if needed).
    pub async fn stats(&self) -> Result<WorkerStats, RerankError> {
        self.check_enabled()?;
        self.request(&RerankRequest::Stats, |reply| match reply {
            RerankResponse::Stats {
                pid,
                rss_bytes,
                peak_rss_bytes,
                model_load_ms,
            } => Some(WorkerStats {
                pid,
                rss_bytes,
                peak_rss_bytes,
                model_load_ms,
            }),
            _ => None,
        })
        .await
    }

    pub fn state(&self) -> RerankerState {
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

    fn check_enabled(&self) -> Result<(), RerankError> {
        match self.disabled.get() {
            Some(reason) => Err(RerankError::Disabled(reason.clone())),
            None => Ok(()),
        }
    }

    /// Send one request; `accept` picks the expected reply out of the response.
    async fn request<T>(
        &self,
        request: &RerankRequest,
        accept: impl FnOnce(RerankResponse) -> Option<T>,
    ) -> Result<T, RerankError> {
        let mut failures = self.failures.lock().await;
        // Re-checked under the lock: a request may have queued behind the disabling one.
        self.check_enabled()?;
        let result = match self
            .worker
            .call(&proto::encode(request), self.timeout)
            .await
        {
            Err(e) => Err(self.map_error(e)),
            Ok(reply) => match proto::decode::<RerankResponse>(&reply) {
                Ok(RerankResponse::Error { message }) => Err(RerankError::Protocol(format!(
                    "worker error: {}",
                    message.chars().take(MAX_ERROR_CHARS).collect::<String>()
                ))),
                Ok(reply) => match accept(reply) {
                    Some(value) => Ok(value),
                    None => {
                        self.worker.shutdown().await;
                        Err(RerankError::Protocol("unexpected reply".into()))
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

fn validate(query: &str, docs: &[String]) -> Result<(), RerankError> {
    if docs.len() > MAX_DOCS {
        return Err(RerankError::InvalidInput(format!(
            "{} documents, at most {MAX_DOCS}",
            docs.len()
        )));
    }
    if query.chars().count() > MAX_QUERY_CHARS {
        return Err(RerankError::InvalidInput(format!(
            "query longer than {MAX_QUERY_CHARS} characters"
        )));
    }
    if let Some(i) = docs.iter().position(|d| d.chars().count() > MAX_DOC_CHARS) {
        return Err(RerankError::InvalidInput(format!(
            "document {i} longer than {MAX_DOC_CHARS} characters"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn validate_limits() {
        let long = "x".repeat(MAX_DOC_CHARS + 1);
        assert!(validate("q", &[long]).is_err());
        assert!(validate(&"q".repeat(MAX_QUERY_CHARS + 1), &[]).is_err());
        assert!(validate("q", &vec![String::new(); MAX_DOCS]).is_ok());
    }
}
