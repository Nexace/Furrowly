//! Sentence-embedding client: the `furrowly-rerank` worker started with `--task embed`.
//!
//! [`Embedder`] shares the reranker's [`WorkerClient`]: started on the first request, unloaded
//! when idle, killed on a timeout or crash, and turned off for its lifetime after 3 failures
//! within 5 minutes.

use std::path::PathBuf;
use std::time::Duration;

use super::codec::DIMS;
use crate::config::Config;
use crate::models::{ModelState, model_state, models_dir};
use crate::rerank::proto::{MAX_DOC_CHARS, MAX_DOCS, RerankRequest, RerankResponse};
use crate::rerank::{RerankError, RerankerState, WorkerClient, cut, worker_exe};

/// Texts sent to the worker per request (its limit is [`MAX_DOCS`]).
const BATCH: usize = 32;
/// Longest sequence, in tokens, the worker embeds.
const MAX_SEQ_LEN: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SemanticError {
    #[error("semantic search is disabled")]
    Disabled,
    #[error("embedding model not installed: {0}")]
    NotInstalled(String),
    #[error("embedding worker not found: {}", .0.file_name().unwrap_or_default().to_string_lossy())]
    WorkerMissing(PathBuf),
    #[error("embedding timed out")]
    Timeout,
    #[error("embedding worker crashed: {0}")]
    Crashed(String),
    #[error("embedding protocol error: {0}")]
    Protocol(String),
    /// Turned off for this process after 3 worker failures within 5 minutes.
    #[error("semantic search turned off: {0}")]
    Off(String),
}

impl From<RerankError> for SemanticError {
    fn from(e: RerankError) -> Self {
        match e {
            RerankError::NotInstalled(model) => SemanticError::NotInstalled(model),
            RerankError::WorkerMissing(exe) => SemanticError::WorkerMissing(exe),
            RerankError::Timeout => SemanticError::Timeout,
            RerankError::Crashed(msg) => SemanticError::Crashed(msg),
            RerankError::Disabled(reason) => SemanticError::Off(reason),
            RerankError::InvalidInput(msg) | RerankError::Protocol(msg) => {
                SemanticError::Protocol(msg)
            }
        }
    }
}

/// How to run the embedding worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbedderSpec {
    pub exe: PathBuf,
    pub model_dir: PathBuf,
    pub idle_unload: Duration,
    pub timeout: Duration,
}

impl EmbedderSpec {
    /// The worker is [`worker_exe`] (the reranker's lookup, `FURROWLY_RERANK_BIN` in debug
    /// builds). `semantic.enabled` must be set and the model installed.
    pub fn from_config(cfg: &Config) -> Result<EmbedderSpec, SemanticError> {
        if !cfg.semantic.enabled {
            return Err(SemanticError::Disabled);
        }
        let exe = worker_exe()
            .ok_or_else(|| SemanticError::WorkerMissing(PathBuf::from("furrowly-rerank")))?;
        let ModelState::Installed { dir, .. } = model_state(&models_dir(cfg), &cfg.semantic.model)
        else {
            return Err(SemanticError::NotInstalled(cfg.semantic.model.clone()));
        };
        Ok(EmbedderSpec {
            exe,
            model_dir: dir,
            idle_unload: Duration::from_secs(cfg.semantic.idle_unload_secs),
            timeout: Duration::from_millis(cfg.semantic.timeout_ms),
        })
    }
}

pub struct Embedder {
    client: WorkerClient,
}

impl Embedder {
    /// Never spawns; the first request does.
    pub fn new(spec: EmbedderSpec) -> Embedder {
        let args = vec![
            "--task".into(),
            "embed".into(),
            "--model-dir".into(),
            // shortcut: a non-UTF-8 model path is mangled; switch ProgramWorker to OsString args if that matters.
            spec.model_dir.to_string_lossy().into_owned(),
            "--idle-secs".into(),
            spec.idle_unload.as_secs().to_string(),
            "--max-len".into(),
            MAX_SEQ_LEN.to_string(),
        ];
        Embedder {
            client: WorkerClient::new(spec.exe, args, spec.idle_unload, spec.timeout),
        }
    }

    /// The worker's whole environment besides `RAYON_NUM_THREADS` (the parent's is not
    /// inherited), for example `FURROWLY_FAKE_EMBED_ALIAS` in tests.
    pub fn with_env(mut self, env: Vec<(String, String)>) -> Self {
        self.client = self.client.with_env(env);
        self
    }

    /// One unit vector of [`DIMS`] floats per text, in order, from batches of 32; each text is
    /// cut to 4,000 characters. A reply of another size, dimension or with a non-finite value is
    /// a [`SemanticError::Protocol`] failure. Nothing is spawned for no texts.
    pub async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, SemanticError> {
        let mut out = Vec::with_capacity(texts.len());
        for batch in texts.chunks(BATCH.min(MAX_DOCS)) {
            let request = RerankRequest::Embed {
                texts: batch.iter().map(|t| cut(t, MAX_DOC_CHARS)).collect(),
            };
            let vectors = self
                .client
                .request(&request, |reply| vectors_for(reply, batch.len()))
                .await?;
            out.extend(vectors);
        }
        Ok(out)
    }

    pub fn state(&self) -> RerankerState {
        self.client.state()
    }
}

/// The vectors in `reply`, if they are `texts` finite vectors of exactly [`DIMS`] values.
fn vectors_for(reply: RerankResponse, texts: usize) -> Result<Vec<Vec<f32>>, String> {
    let RerankResponse::Vectors { dims, vectors } = reply else {
        return Err("unexpected reply".into());
    };
    if dims != DIMS || vectors.len() != texts {
        return Err(format!(
            "expected {texts} vectors of {DIMS} values, got {} of {dims}",
            vectors.len()
        ));
    }
    if vectors
        .iter()
        .any(|v| v.len() != DIMS || v.iter().any(|x| !x.is_finite()))
    {
        return Err("vector has the wrong length or a non-finite value".into());
    }
    Ok(vectors)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(dims: usize, vectors: Vec<Vec<f32>>) -> RerankResponse {
        RerankResponse::Vectors { dims, vectors }
    }

    #[test]
    fn vectors_must_be_finite_and_full_size() {
        let ok = vec![vec![0.5; DIMS]; 2];
        assert_eq!(vectors_for(reply(DIMS, ok.clone()), 2), Ok(ok));
        // Wrong count, wrong declared dims, wrong actual length, non-finite value, wrong kind.
        assert!(vectors_for(reply(DIMS, vec![vec![0.5; DIMS]]), 2).is_err());
        assert!(vectors_for(reply(3, vec![vec![0.5; 3]]), 1).is_err());
        assert!(vectors_for(reply(DIMS, vec![vec![0.5; 3]]), 1).is_err());
        let mut nan = vec![0.5; DIMS];
        nan[7] = f32::NAN;
        assert!(vectors_for(reply(DIMS, vec![nan]), 1).is_err());
        let mut inf = vec![0.5; DIMS];
        inf[0] = f32::INFINITY;
        assert!(vectors_for(reply(DIMS, vec![inf]), 1).is_err());
        assert!(vectors_for(RerankResponse::Scores { scores: vec![1.0] }, 1).is_err());
    }

    #[test]
    fn rerank_errors_map_to_semantic_errors() {
        assert_eq!(
            SemanticError::from(RerankError::Disabled("x".into())),
            SemanticError::Off("x".into())
        );
        assert_eq!(
            SemanticError::from(RerankError::Timeout),
            SemanticError::Timeout
        );
    }

    #[test]
    fn spec_needs_semantic_enabled_and_an_installed_model() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        assert_eq!(
            EmbedderSpec::from_config(&cfg),
            Err(SemanticError::Disabled)
        );
        cfg.semantic.enabled = true;
        assert_eq!(
            EmbedderSpec::from_config(&cfg),
            Err(SemanticError::NotInstalled(cfg.semantic.model.clone()))
        );
    }
}
