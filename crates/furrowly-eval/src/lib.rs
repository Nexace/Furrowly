//! Offline retrieval evaluation: qrels/runs I/O and IR metrics.

pub mod dataset;
pub mod gate;
pub mod live;
pub mod livescore;
pub mod metrics;
pub mod report;
pub mod systems;

pub use dataset::{
    Dataset, DatasetManifest, Doc, NQ_ZIP_SHA256, NQ_ZIP_URL, Query, build_nq_subset,
    check_manifest, load_dataset, write_dataset,
};
pub use gate::{
    GATE_DATASETS, GateInputs, GateVerdict, MAX_P95_ADDED_MS, MAX_WORKER_RSS_BYTES, MIN_NDCG_GAIN,
    gate,
};
pub use metrics::{
    Bootstrap, EvalError, Qrels, Runs, mrr_at, ndcg_at, paired_bootstrap, per_query, percentile,
    read_qrels, read_trec_run, recall_at, write_trec_run,
};
pub use report::{fmt_score, mean_score, render_report};
pub use systems::{IngestStats, SystemKind, SystemResult, ingest, run};
