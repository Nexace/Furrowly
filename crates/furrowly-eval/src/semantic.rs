//! Semantic-search plumbing for the evaluation: the embed worker client, passage embedding over a
//! `furrowly-bm25` index, and the synthetic brute-force scan benchmark.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use furrowly_core::eval::ProgramWorker;
use furrowly_core::eval::Store;
use furrowly_core::eval::WorkerStats;
use furrowly_core::eval::document_passages;
use furrowly_core::eval::rerank_proto as proto;
use furrowly_core::eval::rerank_proto::{MAX_DOC_CHARS, MAX_DOCS, RerankRequest, RerankResponse};
use furrowly_core::eval::{DIMS, MAX_PASSAGES_PER_DOC, pack};
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use serde::{Deserialize, Serialize};

use crate::dataset::{Dataset, sha256_file};
use crate::metrics::{EvalError, percentile};
use crate::systems::{FURROWLY_DB, dir_size, doc_url};

/// Model name stored with every vector (the `models.toml` manifest name).
pub const EMBED_MODEL: &str = "minilm-l6-embed-int8";
/// Embedding statistics written into the index directory by [`embed_index`].
pub const EMBED_FILE: &str = "embed.json";
/// Worker memory limit, as for the reranker.
const MEMORY_MB: u32 = 600;
const IDLE: Duration = Duration::from_secs(600);
/// Warm-up searches discarded before the timed ones.
const SCAN_WARMUP: usize = 5;
/// Documents kept per scan, as in semantic search.
const SCAN_TOP_K: usize = 50;

/// How to run the embed worker (`furrowly-rerank --task embed`).
#[derive(Debug, Clone)]
pub struct EmbedSpec {
    pub exe: PathBuf,
    pub model_dir: PathBuf,
    pub max_seq_len: usize,
    pub timeout: Duration,
}

/// What [`embed_index`] measured.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EmbedStats {
    pub model: String,
    pub max_seq_len: usize,
    pub docs: usize,
    pub passages: usize,
    /// Wall time of the whole pass, worker start and model load included.
    pub seconds: f64,
    pub passages_per_sec: f64,
    /// On-disk growth of the index directory caused by embedding: its size after embedding
    /// (checkpointed and closed) minus `bm25_bytes`. The gate's vector bytes (ruling R21).
    pub vector_bytes: u64,
    /// On-disk size of the whole BM25 index directory before embedding, taken after a WAL
    /// checkpoint with every connection closed. The gate's denominator (ruling R21).
    pub bm25_bytes: u64,
    /// Sum of the stored vector blobs (`Store::vector_stats`), for information.
    pub vector_blob_bytes: u64,
    pub worker_peak_rss_bytes: Option<u64>,
    /// Canonical model directory (the path as given when it cannot be resolved).
    pub model_dir: String,
    /// SHA-256 of `model_dir/model.onnx`; `None` when the file is absent.
    pub model_sha256: Option<String>,
}

/// The canonical model directory and its `model.onnx` SHA-256, which queries must share with the
/// passages they are compared against.
pub fn model_identity(model_dir: &Path) -> Result<(String, Option<String>), EvalError> {
    let dir = fs::canonicalize(model_dir).unwrap_or_else(|_| model_dir.to_path_buf());
    let onnx = dir.join("model.onnx");
    let sha = if onnx.is_file() {
        Some(sha256_file(&onnx)?)
    } else {
        None
    };
    Ok((dir.to_string_lossy().into_owned(), sha))
}

/// Size of `index_dir` with the database checkpointed and no connection open, so no WAL or SHM
/// sidecar is counted. Returns the number of stored vectors as well.
fn settled_size(index_dir: &Path) -> Result<(u64, i64), EvalError> {
    let sql = |e: rusqlite::Error| EvalError::Engine(e.to_string());
    let conn = rusqlite::Connection::open(index_dir.join(FURROWLY_DB)).map_err(sql)?;
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .map_err(sql)?;
    let vectors: i64 = conn
        .query_row("SELECT count(*) FROM doc_vectors", [], |row| row.get(0))
        .map_err(sql)?;
    conn.close().map_err(|(_, e)| sql(e))?;
    Ok((dir_size(index_dir), vectors))
}

/// Talks to the embed worker through [`ProgramWorker`] directly.
pub struct EmbedClient {
    worker: ProgramWorker,
    timeout: Duration,
}

impl EmbedClient {
    /// Never spawns; the first request does.
    pub fn new(spec: &EmbedSpec) -> EmbedClient {
        let args = vec![
            "--task".into(),
            "embed".into(),
            "--model-dir".into(),
            spec.model_dir.to_string_lossy().into_owned(),
            "--idle-secs".into(),
            IDLE.as_secs().to_string(),
            "--max-len".into(),
            spec.max_seq_len.to_string(),
        ];
        let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(4));
        EmbedClient {
            worker: ProgramWorker::new(
                spec.exe.clone(),
                args,
                MEMORY_MB,
                IDLE + Duration::from_secs(5),
            )
            .with_env(vec![("RAYON_NUM_THREADS".into(), threads.to_string())]),
            timeout: spec.timeout,
        }
    }

    async fn request(&self, request: &RerankRequest) -> Result<RerankResponse, EvalError> {
        let reply = self
            .worker
            .call(&proto::encode(request), self.timeout)
            .await
            .map_err(|e| EvalError::Rerank(format!("embed worker: {e}")))?;
        match proto::decode::<RerankResponse>(&reply) {
            Ok(RerankResponse::Error { message }) => Err(EvalError::Rerank(format!(
                "embed worker error: {}",
                message.chars().take(1024).collect::<String>()
            ))),
            Ok(reply) => Ok(reply),
            Err(e) => Err(EvalError::Rerank(format!("embed worker: {e}"))),
        }
    }

    /// One `DIMS`-float vector per text, in order. Texts are cut to `MAX_DOC_CHARS` characters
    /// and sent `MAX_DOCS` at a time. Queries are cut the same way (not to `MAX_QUERY_CHARS`):
    /// the worker's `Embed` op cuts every text to `MAX_DOC_CHARS`, so this is what the engine's
    /// query embedding gets too; Task 23 must keep it that way or change both together.
    pub async fn embed(&self, texts: &[String]) -> Result<Vec<Vec<f32>>, EvalError> {
        let mut out = Vec::with_capacity(texts.len());
        for batch in texts.chunks(MAX_DOCS) {
            let request = RerankRequest::Embed {
                texts: batch
                    .iter()
                    .map(|t| t.chars().take(MAX_DOC_CHARS).collect())
                    .collect(),
            };
            match self.request(&request).await? {
                RerankResponse::Vectors { dims, vectors }
                    if dims == DIMS
                        && vectors.len() == batch.len()
                        && vectors.iter().all(|v| v.len() == DIMS) =>
                {
                    out.extend(vectors);
                }
                _ => return Err(EvalError::Rerank("embed worker: unexpected reply".into())),
            }
        }
        Ok(out)
    }

    /// The worker's process numbers (starts it if needed).
    pub async fn stats(&self) -> Result<WorkerStats, EvalError> {
        match self.request(&RerankRequest::Stats).await? {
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
            _ => Err(EvalError::Rerank("embed worker: unexpected reply".into())),
        }
    }
}

/// Embed every dataset document of the `furrowly-bm25` index in `index_dir` and store its
/// vectors. Passages are exactly what the engine's backlog embeds: `local::document_passages`,
/// the first `MAX_PASSAGES_PER_DOC`. Writes the stats to `index_dir/embed.json`.
pub async fn embed_index(
    ds: &Dataset,
    index_dir: &Path,
    spec: &EmbedSpec,
) -> Result<EmbedStats, EvalError> {
    let engine = |e: furrowly_core::eval::StoreError| EvalError::Engine(e.to_string());
    let (model_dir, model_sha256) = model_identity(&spec.model_dir)?;
    // Measured before this process opens a Store, which would create the WAL and SHM files.
    let (_, existing) = settled_size(index_dir)?;
    if existing > 0 {
        return Err(EvalError::Parse(format!(
            "{} already holds vectors; embed a freshly ingested furrowly-bm25 index",
            index_dir.display()
        )));
    }
    let stats_path = index_dir.join(EMBED_FILE);
    if stats_path.exists() {
        fs::remove_file(&stats_path)?;
    }
    let (bm25_bytes, _) = settled_size(index_dir)?;
    let mut store = Store::open(&index_dir.join(FURROWLY_DB)).map_err(engine)?;

    let client = EmbedClient::new(spec);
    let start = Instant::now();
    let (mut docs, mut passages) = (0, 0);
    for d in &ds.corpus {
        let url = doc_url(&d.id)?;
        let record = store.doc_by_url(&url).map_err(engine)?.ok_or_else(|| {
            EvalError::Engine(format!(
                "{} is not in the index; ingest furrowly-bm25",
                d.id
            ))
        })?;
        let mut texts = document_passages(&store, &url)
            .map_err(engine)?
            .map(|p| p.passages)
            .unwrap_or_default();
        texts.truncate(MAX_PASSAGES_PER_DOC);
        if texts.is_empty() {
            continue;
        }
        let vectors = client.embed(&texts).await?;
        store
            .put_doc_vectors(
                record.id,
                EMBED_MODEL,
                &record.content_hash,
                &pack(&vectors),
            )
            .map_err(engine)?;
        docs += 1;
        passages += texts.len();
    }
    let seconds = start.elapsed().as_secs_f64();
    let worker = client.stats().await?;
    let (_, vector_blob_bytes) = store.vector_stats(EMBED_MODEL).map_err(engine)?;
    drop(store);
    let (after, _) = settled_size(index_dir)?;
    let stats = EmbedStats {
        model: EMBED_MODEL.into(),
        max_seq_len: spec.max_seq_len,
        docs,
        passages,
        seconds,
        passages_per_sec: if seconds > 0.0 {
            passages as f64 / seconds
        } else {
            0.0
        },
        vector_bytes: after.saturating_sub(bm25_bytes),
        bm25_bytes,
        vector_blob_bytes,
        worker_peak_rss_bytes: worker.peak_rss_bytes,
        model_dir,
        model_sha256,
    };
    fs::write(
        &stats_path,
        serde_json::to_string_pretty(&stats).map_err(|e| EvalError::Parse(e.to_string()))?,
    )?;
    Ok(stats)
}

/// The stats [`embed_index`] left in `index_dir`.
pub fn read_embed_stats(index_dir: &Path) -> Result<EmbedStats, EvalError> {
    let path = index_dir.join(EMBED_FILE);
    let text = fs::read_to_string(&path).map_err(|e| {
        EvalError::Parse(format!(
            "{}: {e}; run `furrowly-eval embed` on this index first",
            path.display()
        ))
    })?;
    serde_json::from_str(&text).map_err(|e| EvalError::Parse(format!("{}: {e}", path.display())))
}

/// Result of [`vector_scan`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanStats {
    /// Vectors scanned (documents x passages per document).
    pub n: usize,
    pub passages_per_doc: usize,
    pub queries: usize,
    pub p50_ms: f64,
    pub p95_ms: f64,
}

/// Brute-force scan benchmark: `n` seeded random vectors, `passages_per_doc` per document, in a
/// fresh store at `db` (file-backed, so `Store::vector_search` may use its parallel scan). Times
/// `queries` top-50 searches after 5 discarded warm-up searches.
pub fn vector_scan(
    db: &Path,
    n: usize,
    passages_per_doc: usize,
    seed: u64,
    queries: usize,
) -> Result<ScanStats, EvalError> {
    if !(1..=MAX_PASSAGES_PER_DOC).contains(&passages_per_doc)
        || n == 0
        || !n.is_multiple_of(passages_per_doc)
        || queries == 0
    {
        return Err(EvalError::Parse(format!(
            "need n > 0 divisible by passages-per-doc 1..={MAX_PASSAGES_PER_DOC} and queries > 0"
        )));
    }
    let engine = |e: furrowly_core::eval::StoreError| EvalError::Engine(e.to_string());
    let sql = |e: rusqlite::Error| EvalError::Engine(e.to_string());
    if db.exists() {
        return Err(EvalError::Parse(format!("{} already exists", db.display())));
    }
    drop(Store::open(db).map_err(engine)?);

    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut vector = || -> Vec<f32> { (0..DIMS).map(|_| rng.random_range(-1.0..1.0)).collect() };
    let mut conn = rusqlite::Connection::open(db).map_err(sql)?;
    conn.execute_batch("PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF;")
        .map_err(sql)?;
    let tx = conn.transaction().map_err(sql)?;
    {
        let mut doc = tx
            .prepare(
                "INSERT INTO documents (id, url, title, markdown, content_hash, source, fetched_at, last_accessed)
                 VALUES (?1, ?2, 't', 'm', ?3, 'agent_fetch', 1, 1)",
            )
            .map_err(sql)?;
        let mut vecs = tx
            .prepare(
                "INSERT INTO doc_vectors (doc_id, model, content_hash, dims, count, vecs,
                                          model_version, chunker_version)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )
            .map_err(sql)?;
        for id in 1..=(n / passages_per_doc) as i64 {
            let hash = format!("h{id}");
            doc.execute(rusqlite::params![
                id,
                format!("https://scan.test/{id}"),
                hash
            ])
            .map_err(sql)?;
            let blob = pack(&(0..passages_per_doc).map(|_| vector()).collect::<Vec<_>>());
            vecs.execute(rusqlite::params![
                id,
                EMBED_MODEL,
                hash,
                DIMS as i64,
                passages_per_doc as i64,
                blob,
                furrowly_core::eval::model_version(EMBED_MODEL),
                furrowly_core::eval::CHUNKER_VERSION
            ])
            .map_err(sql)?;
        }
    }
    tx.commit().map_err(sql)?;
    drop(conn);

    let store = Store::open(db).map_err(engine)?;
    let mut times = Vec::with_capacity(queries);
    for i in 0..SCAN_WARMUP + queries {
        let query = vector();
        let start = Instant::now();
        let top = store
            .vector_search(EMBED_MODEL, &query, SCAN_TOP_K, None)
            .map_err(engine)?;
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        if top.is_empty() {
            return Err(EvalError::Engine("vector scan found nothing".into()));
        }
        if i >= SCAN_WARMUP {
            times.push(ms);
        }
    }
    times.sort_by(f64::total_cmp);
    Ok(ScanStats {
        n,
        passages_per_doc,
        queries,
        p50_ms: percentile(&times, 50.0),
        p95_ms: percentile(&times, 95.0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn vector_scan_reports_both_shapes() {
        let dir = tempfile::tempdir().unwrap();
        for (i, ppd) in [1, 10].into_iter().enumerate() {
            let db = dir.path().join(format!("scan{i}.db"));
            let s = vector_scan(&db, 200, ppd, 42, 3).unwrap();
            assert_eq!((s.n, s.passages_per_doc, s.queries), (200, ppd, 3));
            assert!(s.p50_ms <= s.p95_ms && s.p95_ms.is_finite());
            // An existing file is refused rather than appended to.
            assert!(vector_scan(&db, 200, ppd, 42, 3).is_err());
        }
        assert!(vector_scan(&dir.path().join("bad.db"), 201, 10, 42, 3).is_err());
    }
}
