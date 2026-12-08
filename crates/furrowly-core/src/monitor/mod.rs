//! Page and search monitors: normalization and change verdicts.

pub mod normalize;

/// Monitor failures. Task 4 adds the store variant.
#[derive(Debug, thiserror::Error)]
pub enum MonitorError {
    #[error("bad monitor spec: {0}")]
    BadSpec(String),
    #[error("bad ignore pattern: {0}")]
    BadIgnore(String),
    #[error("too many monitors (limit {0})")]
    TooMany(u32),
    #[error("monitor not found")]
    NotFound,
}
