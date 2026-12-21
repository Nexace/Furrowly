//! Systems under test: Furrowly BM25, Furrowly BM25 + rerank, an out-of-the-box Tantivy BM25,
//! and the semantic systems: Furrowly vector search and BM25 + vector RRF fusion.
//!
//! Every system runs the same fixed method so the numbers compare fairly: one warm-up pass over
//! all queries (discarded), then one timed pass; only the retrieval call (plus rerank) is timed,
//! and each query keeps its top 10 document ids.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::Instant;

use furrowly_core::eval::Url;
use furrowly_core::eval::chunk;
use furrowly_core::eval::rrf_fuse_local;
use furrowly_core::eval::{DocSource, NewDocument, Store};
use furrowly_core::eval::{
    LocalCandidate as Candidate, LocalFilter, apply_scores, hits_for_docs, search_candidates,
};
use furrowly_core::eval::{Reranker, RerankerSpec, WorkerStats};
use serde::{Deserialize, Serialize};
use tantivy::collector::TopDocs;
use tantivy::query::QueryParser;
use tantivy::schema::{STORED, STRING, Schema, TEXT, Value};
use tantivy::{Index, TantivyDocument, doc};

use crate::dataset::Dataset;
use crate::metrics::{EvalError, Runs, percentile};
use crate::semantic::{
    EMBED_MODEL, EmbedClient, EmbedSpec, EmbedStats, model_identity, read_embed_stats,
};

/// Documents kept per query.
const TOP_K: usize = 10;
/// Candidates the reranker rescoring starts from unless the caller overrides it.
const RERANK_CANDIDATES: usize = 30;
/// Tantivy writer heap (its documented minimum is per indexing thread; this fits three).
const TANTIVY_HEAP: usize = 50_000_000;
/// Each list fused by `furrowly-hybrid-vec` (BM25 and vector), as in the engine.
const FUSION_DEPTH: usize = 50;
const DOC_URL_PREFIX: &str = "https://eval.furrowly.invalid/nq/";
pub(crate) const FURROWLY_DB: &str = "furrowly.db";

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum SystemKind {
    FurrowlyBm25,
    FurrowlyRerank,
    TantivyBm25,
    /// Vector search alone over the `furrowly-bm25` index's embedded passages.
    FurrowlyVec,
    /// RRF of the BM25 top 50 and the vector top 50, cut to 10 (`merge::rrf_fuse_local`).
    FurrowlyHybridVec,
}

impl SystemKind {
    pub fn name(self) -> &'static str {
        match self {
            Self::FurrowlyBm25 => "furrowly-bm25",
            Self::FurrowlyRerank => "furrowly-rerank",
            Self::TantivyBm25 => "tantivy-bm25",
            Self::FurrowlyVec => "furrowly-vec",
            Self::FurrowlyHybridVec => "furrowly-hybrid-vec",
        }
    }

    pub fn is_semantic(self) -> bool {
        matches!(self, Self::FurrowlyVec | Self::FurrowlyHybridVec)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct IngestStats {
    pub docs: usize,
    pub seconds: f64,
    pub disk_bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemResult {
    pub system: String,
    pub dataset: String,
    pub runs: Runs,
    pub latency_ms: Vec<f64>,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub cold_ms: Option<f64>,
    pub disk_bytes: u64,
    pub worker: Option<WorkerStats>,
    pub peak_rss_bytes: Option<u64>,
    /// Reranker settings; `None` for systems without a reranker.
    #[serde(default)]
    pub rerank_candidates: Option<usize>,
    #[serde(default)]
    pub rerank_max_seq_len: Option<usize>,
    /// Passage embedding run behind a semantic system; `None` for the others.
    #[serde(default)]
    pub embed: Option<EmbedStats>,
}

fn engine<E: std::fmt::Display>(err: E) -> EvalError {
    EvalError::Engine(err.to_string())
}

/// Build the index for `kind` under `index_dir`. `FurrowlyRerank` reads the `furrowly-bm25` index.
pub fn ingest(kind: SystemKind, ds: &Dataset, index_dir: &Path) -> Result<IngestStats, EvalError> {
    let start = Instant::now();
    fs::create_dir_all(index_dir)?;
    match kind {
        SystemKind::FurrowlyBm25 => ingest_furrowly(ds, index_dir)?,
        SystemKind::TantivyBm25 => ingest_tantivy(ds, index_dir)?,
        SystemKind::FurrowlyRerank | SystemKind::FurrowlyVec | SystemKind::FurrowlyHybridVec => {
            return Err(EvalError::Engine(format!(
                "{} has no index of its own; ingest furrowly-bm25{}",
                kind.name(),
                if kind.is_semantic() {
                    ", then run `furrowly-eval embed`"
                } else {
                    ""
                }
            )));
        }
    }
    Ok(IngestStats {
        docs: ds.corpus.len(),
        seconds: start.elapsed().as_secs_f64(),
        disk_bytes: dir_size(index_dir),
    })
}

fn ingest_furrowly(ds: &Dataset, index_dir: &Path) -> Result<(), EvalError> {
    let mut store = Store::open(&index_dir.join(FURROWLY_DB)).map_err(engine)?;
    for batch in ds.corpus.chunks(500) {
        let docs = batch
            .iter()
            .map(|d| {
                Ok(NewDocument {
                    url: doc_url(&d.id)?,
                    title: d.title.clone(),
                    markdown: d.text.clone(),
                    text: d.text.clone(),
                    passages: chunk(&d.text),
                    fetched_at: 0,
                    source: DocSource::Explicit,
                })
            })
            .collect::<Result<Vec<_>, EvalError>>()?;
        store.upsert_batch(&docs).map_err(engine)?;
    }
    Ok(())
}

fn ingest_tantivy(ds: &Dataset, index_dir: &Path) -> Result<(), EvalError> {
    let (schema, id, title, text) = tantivy_schema();
    let index = Index::create_in_dir(index_dir, schema).map_err(engine)?;
    let mut writer = index.writer(TANTIVY_HEAP).map_err(engine)?;
    for d in &ds.corpus {
        writer
            .add_document(
                doc!(id => d.id.as_str(), title => d.title.as_str(), text => d.text.as_str()),
            )
            .map_err(engine)?;
    }
    writer.commit().map_err(engine)?;
    Ok(())
}

fn tantivy_schema() -> (
    Schema,
    tantivy::schema::Field,
    tantivy::schema::Field,
    tantivy::schema::Field,
) {
    let mut b = Schema::builder();
    let id = b.add_text_field("id", STRING | STORED);
    let title = b.add_text_field("title", TEXT);
    let text = b.add_text_field("text", TEXT);
    (b.build(), id, title, text)
}

/// One query's top ids, best first.
enum Searcher {
    Furrowly(Store),
    Rerank(Store, Box<Reranker>, usize),
    Vec {
        store: Store,
        client: Box<EmbedClient>,
        hybrid: bool,
    },
    Tantivy {
        searcher: tantivy::Searcher,
        parser: QueryParser,
        id: tantivy::schema::Field,
    },
}

impl Searcher {
    async fn top_ids(&self, query: &str) -> Result<Vec<String>, EvalError> {
        match self {
            Self::Furrowly(store) => {
                let hits = search_candidates(store, query, TOP_K).map_err(engine)?;
                hits.iter().map(candidate_id).collect()
            }
            Self::Rerank(store, reranker, candidates) => {
                let cands = search_candidates(store, query, *candidates).map_err(engine)?;
                let docs: Vec<String> = cands
                    .iter()
                    .map(|c| format!("{}\n{}", c.hit.title, c.passage))
                    .collect();
                let scores = reranker
                    .rerank(query, &docs)
                    .await
                    .map_err(|e| EvalError::Rerank(e.to_string()))?;
                apply_scores(cands, &scores)
                    .iter()
                    .take(TOP_K)
                    .map(candidate_id)
                    .collect()
            }
            Self::Vec {
                store,
                client,
                hybrid,
            } => {
                let query_vec = client
                    .embed(&[query.to_owned()])
                    .await?
                    .pop()
                    .ok_or_else(|| EvalError::Rerank("no query vector".into()))?;
                let depth = if *hybrid { FUSION_DEPTH } else { TOP_K };
                let ids = store
                    .vector_search(EMBED_MODEL, &query_vec, depth, None)
                    .map_err(engine)?;
                let mut vec = hits_for_docs(
                    store,
                    EMBED_MODEL,
                    &query_vec,
                    &ids,
                    &LocalFilter::default(),
                    &|_| false,
                )
                .map_err(engine)?;
                if *hybrid {
                    let bm25 = search_candidates(store, query, FUSION_DEPTH).map_err(engine)?;
                    vec = rrf_fuse_local(bm25, vec, TOP_K);
                }
                vec.iter().take(TOP_K).map(candidate_id).collect()
            }
            Self::Tantivy {
                searcher,
                parser,
                id,
            } => {
                let (q, _ignored_syntax_errors) = parser.parse_query_lenient(query);
                let top = searcher
                    .search(&q, &TopDocs::with_limit(TOP_K).order_by_score())
                    .map_err(engine)?;
                top.into_iter()
                    .map(|(_, addr)| {
                        let d: TantivyDocument = searcher.doc(addr).map_err(engine)?;
                        d.get_first(*id)
                            .and_then(|v| v.as_str())
                            .map(str::to_owned)
                            .ok_or_else(|| EvalError::Engine("hit without id".into()))
                    })
                    .collect()
            }
        }
    }
}

fn candidate_id(c: &Candidate) -> Result<String, EvalError> {
    decode_id(&c.hit.url)
}

/// Run `kind` over the dataset's queries against the index built by [`ingest`].
pub async fn run(
    kind: SystemKind,
    ds: &Dataset,
    index_dir: &Path,
    rerank: Option<RerankerSpec>,
) -> Result<SystemResult, EvalError> {
    run_with(kind, ds, index_dir, rerank, RERANK_CANDIDATES).await
}

/// [`run`] with an explicit rerank candidate pool (1..=64).
pub async fn run_with(
    kind: SystemKind,
    ds: &Dataset,
    index_dir: &Path,
    rerank: Option<RerankerSpec>,
    candidates: usize,
) -> Result<SystemResult, EvalError> {
    if !(1..=64).contains(&candidates) {
        return Err(EvalError::Parse(format!(
            "rerank candidates must be 1..=64, got {candidates}"
        )));
    }
    let mut disk_bytes = dir_size(index_dir);
    let mut rerank_settings = None;
    let searcher = match kind {
        SystemKind::FurrowlyBm25 => {
            Searcher::Furrowly(Store::open(&index_dir.join(FURROWLY_DB)).map_err(engine)?)
        }
        SystemKind::FurrowlyRerank => {
            let spec = rerank.ok_or_else(|| {
                EvalError::Rerank("furrowly-rerank needs a reranker spec (--model-dir)".into())
            })?;
            rerank_settings = Some((candidates, spec.max_seq_len));
            disk_bytes += dir_size(&spec.model_dir);
            Searcher::Rerank(
                Store::open(&index_dir.join(FURROWLY_DB)).map_err(engine)?,
                Box::new(Reranker::new(spec)),
                candidates,
            )
        }
        SystemKind::FurrowlyVec | SystemKind::FurrowlyHybridVec => {
            return Err(EvalError::Rerank(format!(
                "{} needs the embed model (--model-dir)",
                kind.name()
            )));
        }
        SystemKind::TantivyBm25 => {
            let index = Index::open_in_dir(index_dir).map_err(engine)?;
            let schema = index.schema();
            let field = |n| schema.get_field(n).map_err(engine);
            let (id, title, text) = (field("id")?, field("title")?, field("text")?);
            Searcher::Tantivy {
                searcher: index.reader().map_err(engine)?.searcher(),
                parser: QueryParser::for_index(&index, vec![title, text]),
                id,
            }
        }
    };
    let mut result = measure(kind, ds, searcher, disk_bytes).await?;
    result.rerank_candidates = rerank_settings.map(|(candidates, _)| candidates);
    result.rerank_max_seq_len = rerank_settings.map(|(_, max_seq_len)| max_seq_len);
    Ok(result)
}

/// Run a semantic system over the `furrowly-bm25` index in `index_dir`, whose passages
/// `furrowly-eval embed` has embedded with the same model and `max_seq_len` as `spec`.
pub async fn run_vec(
    kind: SystemKind,
    ds: &Dataset,
    index_dir: &Path,
    spec: EmbedSpec,
) -> Result<SystemResult, EvalError> {
    if !kind.is_semantic() {
        return Err(EvalError::Parse(format!(
            "{} is not a semantic system",
            kind.name()
        )));
    }
    let embed = read_embed_stats(index_dir)?;
    let (model_dir, model_sha256) = model_identity(&spec.model_dir)?;
    if embed.model != EMBED_MODEL
        || embed.max_seq_len != spec.max_seq_len
        || embed.model_dir != model_dir
        || embed.model_sha256 != model_sha256
    {
        return Err(EvalError::Parse(format!(
            "queries and passages must use the same model and max_seq_len: passages {} at {} \
             from {} (model.onnx sha256 {:?}), queries {EMBED_MODEL} at {} from {model_dir} \
             (model.onnx sha256 {model_sha256:?})",
            embed.model, embed.max_seq_len, embed.model_dir, embed.model_sha256, spec.max_seq_len
        )));
    }
    let disk_bytes = dir_size(index_dir) + dir_size(&spec.model_dir);
    let searcher = Searcher::Vec {
        store: Store::open(&index_dir.join(FURROWLY_DB)).map_err(engine)?,
        client: Box::new(EmbedClient::new(&spec)),
        hybrid: kind == SystemKind::FurrowlyHybridVec,
    };
    let mut result = measure(kind, ds, searcher, disk_bytes).await?;
    // The embedding pass and the query pass run separate workers; the gate takes the larger peak.
    result.peak_rss_bytes = match (result.peak_rss_bytes, embed.worker_peak_rss_bytes) {
        (Some(a), Some(b)) => Some(a.max(b)),
        _ => None,
    };
    result.embed = Some(embed);
    Ok(result)
}

/// The fixed method: a cold first call (worker systems), one discarded warm-up pass over all
/// queries, then one timed pass.
async fn measure(
    kind: SystemKind,
    ds: &Dataset,
    searcher: Searcher,
    disk_bytes: u64,
) -> Result<SystemResult, EvalError> {
    // Cold: the first call, including worker spawn and model load, before warm-up.
    let cold_ms = match ds.queries.first() {
        Some(q) if kind == SystemKind::FurrowlyRerank || kind.is_semantic() => {
            let t = Instant::now();
            searcher.top_ids(&q.text).await?;
            Some(t.elapsed().as_secs_f64() * 1000.0)
        }
        _ => None,
    };

    for q in &ds.queries {
        searcher.top_ids(&q.text).await?;
    }

    let mut runs = Runs::new();
    let mut latency_ms = Vec::with_capacity(ds.queries.len());
    for q in &ds.queries {
        let t = Instant::now();
        let ids = searcher.top_ids(&q.text).await?;
        latency_ms.push(t.elapsed().as_secs_f64() * 1000.0);
        runs.insert(q.id.clone(), ids);
    }

    let worker = match &searcher {
        Searcher::Rerank(_, reranker, _) => reranker.stats().await.ok(),
        Searcher::Vec { client, .. } => client.stats().await.ok(),
        _ => None,
    };
    let mut sorted = latency_ms.clone();
    sorted.sort_by(f64::total_cmp);
    Ok(SystemResult {
        system: kind.name().into(),
        dataset: ds.name.clone(),
        runs,
        p50_ms: percentile(&sorted, 50.0),
        p95_ms: percentile(&sorted, 95.0),
        latency_ms,
        cold_ms,
        disk_bytes,
        peak_rss_bytes: worker.as_ref().and_then(|w| w.peak_rss_bytes),
        worker,
        rerank_candidates: None,
        rerank_max_seq_len: None,
        embed: None,
    })
}

/// Total size of every file under `dir`; a missing directory counts as zero.
pub(crate) fn dir_size(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_size(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Percent-encode everything but RFC 3986 unreserved bytes.
fn encode_id(id: &str) -> String {
    let mut out = String::with_capacity(id.len());
    for b in id.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

/// The URL a dataset document is stored under.
pub(crate) fn doc_url(id: &str) -> Result<Url, EvalError> {
    Url::parse(&format!("{DOC_URL_PREFIX}{}", encode_id(id))).map_err(engine)
}

fn decode_id(url: &Url) -> Result<String, EvalError> {
    let bad = || EvalError::Engine(format!("not an eval document url: {url}"));
    let encoded = url.as_str().strip_prefix(DOC_URL_PREFIX).ok_or_else(bad)?;
    let bytes = encoded.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = encoded.get(i + 1..i + 3).ok_or_else(bad)?;
            out.push(u8::from_str_radix(hex, 16).map_err(|_| bad())?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| bad())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn id_round_trips_through_the_url() {
        for id in ["doc0", "a b/c?d#e%", "東京", "x:1+2"] {
            let url = Url::parse(&format!("{DOC_URL_PREFIX}{}", encode_id(id))).unwrap();
            assert_eq!(decode_id(&url).unwrap(), id);
        }
    }

    #[test]
    fn result_without_rerank_settings_still_parses() {
        let json = r#"{"system":"furrowly-bm25","dataset":"nq-1k","runs":{},"latency_ms":[],"p50_ms":0.0,"p95_ms":0.0,"cold_ms":null,"disk_bytes":0,"worker":null,"peak_rss_bytes":null}"#;
        let result: SystemResult = serde_json::from_str(json).unwrap();
        assert_eq!(result.rerank_candidates, None);
        assert_eq!(result.rerank_max_seq_len, None);
    }
}
