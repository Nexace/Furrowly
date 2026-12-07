//! Offline retrieval evaluation: qrels/runs I/O and IR metrics.

pub mod live;
pub mod metrics;

pub use metrics::{
    Bootstrap, EvalError, Qrels, Runs, mrr_at, ndcg_at, paired_bootstrap, per_query, percentile,
    read_qrels, read_trec_run, recall_at, write_trec_run,
};
