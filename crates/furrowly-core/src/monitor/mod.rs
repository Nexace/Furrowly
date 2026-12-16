//! Page and search monitors: normalization and change verdicts.

pub mod normalize;
pub mod runner;
pub mod store;

/// Monitor failures.
#[derive(Debug, thiserror::Error)]
pub enum MonitorError {
    #[error("bad monitor spec: {0}")]
    BadSpec(String),
    #[error("bad ignore pattern: {0}")]
    BadIgnore(String),
    #[error("too many monitors (limit {0})")]
    TooMany(u32),
    #[error("monitor limit for this key reached")]
    KeyLimit,
    #[error("monitor limit for team keys reached")]
    RemoteLimit,
    #[error("monitor runner already running")]
    AlreadyRunning,
    #[error("monitor not found")]
    NotFound,
    #[error("{0}")]
    Store(#[from] crate::store::StoreError),
}
