//! Offline retrieval evaluation: qrels/runs I/O and IR metrics.

pub mod dataset;
pub mod gate;
pub mod live;
pub mod livescore;
pub mod metrics;
pub mod report;
pub mod semantic;
pub mod systems;

pub use dataset::{
    Dataset, DatasetManifest, Doc, NQ_ZIP_SHA256, NQ_ZIP_URL, Query, build_nq_subset,
    check_manifest, load_dataset, write_dataset,
};
pub use gate::{
    GATE_DATASETS, GateInputs, GateVerdict, MAX_P95_ADDED_MS, MAX_SCAN_P95_MS,
    MAX_VECTOR_INDEX_RATIO, MAX_WORKER_RSS_BYTES, MIN_NDCG_GAIN, SEMANTIC_MAX_P95_ADDED_MS,
    SEMANTIC_MIN_NDCG_GAIN, SemanticGateInputs, gate, semantic_gate,
};
pub use metrics::{
    Bootstrap, EvalError, Qrels, Runs, mrr_at, ndcg_at, paired_bootstrap, per_query, percentile,
    read_qrels, read_trec_run, recall_at, write_trec_run,
};
pub use report::{SEMANTIC_DESIGN_RULES, fmt_score, mean_score, render_report, render_semantic};
pub use systems::{IngestStats, SystemKind, SystemResult, ingest, run, run_vec};
