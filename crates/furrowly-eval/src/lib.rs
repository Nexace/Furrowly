//! Offline retrieval evaluation: qrels/runs I/O and IR metrics.

pub mod dataset;
pub mod live;
pub mod metrics;
pub mod systems;

pub use dataset::{
    Dataset, DatasetManifest, Doc, NQ_ZIP_SHA256, NQ_ZIP_URL, Query, build_nq_subset,
    check_manifest, load_dataset, write_dataset,
};
pub use metrics::{
    Bootstrap, EvalError, Qrels, Runs, mrr_at, ndcg_at, paired_bootstrap, per_query, percentile,
    read_qrels, read_trec_run, recall_at, write_trec_run,
};
pub use systems::{IngestStats, SystemKind, SystemResult, ingest, run};
