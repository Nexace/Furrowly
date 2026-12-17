//! Background job types and their store operations.

pub mod runner;
pub mod spec;
pub mod store;
pub mod webhook;

pub use spec::{BatchSpec, CrawlSpec, ExtractJobSpec, JobsError};

// Imported for `str_enum!`, which expands to `FromStr`, `ToSql` and `FromSql` impls.
use std::str::FromStr;

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use serde::Serialize;
use serde_json::Value;

use crate::store::{ParseEnumError, str_enum};
use crate::urlnorm::Url;

str_enum! {
    /// What a job does.
    JobKind {
        Crawl => "crawl",
        BatchScrape => "batch_scrape",
        Extract => "extract",
        Dataset => "dataset",
    }
}

str_enum! {
    /// Lifecycle of a job.
    JobStatus {
        Queued => "queued",
        Running => "running",
        Interrupted => "interrupted",
        Completed => "completed",
        Failed => "failed",
        Cancelled => "cancelled",
    }
}

str_enum! {
    /// Lifecycle of one job item.
    ItemStatus {
        Pending => "pending",
        Running => "running",
        Done => "done",
        Failed => "failed",
        Skipped => "skipped",
    }
}

/// A request to create a job.
#[derive(Debug, Clone, PartialEq)]
pub struct NewJob {
    pub kind: JobKind,
    pub request: Value,
    pub webhook: Option<Value>,
    pub max_items: u32,
    /// The team key that created the job; `None` for the local API.
    pub owner: Option<String>,
}

/// Item counts by status for one job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ItemCounts {
    pub pending: u32,
    pub running: u32,
    pub done: u32,
    pub failed: u32,
    pub skipped: u32,
}

/// A stored job with its current item counts.
#[derive(Debug, Clone, PartialEq)]
pub struct JobRow {
    pub id: String,
    pub kind: JobKind,
    pub status: JobStatus,
    pub request: Value,
    pub webhook: Option<Value>,
    pub max_items: u32,
    pub error: Option<String>,
    pub webhook_seq: i64,
    pub result_bytes: u64,
    pub created_at: i64,
    pub updated_at: i64,
    pub finished_at: Option<i64>,
    pub expires_at: Option<i64>,
    pub counts: ItemCounts,
    pub owner: Option<String>,
    /// How many times a restart found this job `running` and put it back in the queue. At
    /// [`MAX_RECOVERIES`] the next restart fails it instead.
    pub recoveries: u32,
}

/// Restarts a job may survive. A job found `running` after this many recoveries is failed with
/// an explicit `interrupted: exceeded 3 recoveries` error rather than retried forever.
pub const MAX_RECOVERIES: u32 = 3;

/// A job item leased for processing.
#[derive(Debug, Clone, PartialEq)]
pub struct JobItem {
    pub seq: i64,
    pub url: Url,
    pub depth: u8,
}

/// A finished job item as returned to callers.
#[derive(Debug, Clone, PartialEq)]
pub struct ItemResult {
    pub seq: i64,
    pub url: Url,
    pub status: ItemStatus,
    pub result: Option<Value>,
    pub error: Option<String>,
}

/// One page of finished results.
#[derive(Debug, Clone, PartialEq)]
pub struct JobPage {
    pub items: Vec<ItemResult>,
    pub next_skip: Option<u64>,
}
