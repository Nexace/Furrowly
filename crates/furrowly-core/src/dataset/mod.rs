//! Datasets: a question turned into a table of rows with per-cell provenance.
//! Every value here comes from untrusted pages.

use std::collections::BTreeMap;
use std::fmt::Display;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::filters::SearchFilters;
use crate::scrape::RenderMode;
use crate::structured::jschema::{ExtractSchema, FieldType};
use crate::structured::mapping::{MAX_SELECTOR_BYTES, MAX_SELECTORS};
use crate::urlnorm::canonicalize;

pub mod export;
pub mod listpage;
pub mod rows;

pub use rows::{CellSource, Dataset, PageRows, Row, RowCandidate, assemble, normalize_key};

pub const MAX_DESCRIPTION_CHARS: usize = 500;
pub const MAX_QUERIES: usize = 5;
pub const MAX_QUERY_CHARS: usize = 300;
pub const MAX_SEED_URLS: usize = 100;
pub const MAX_SEED_URL_BYTES: usize = 2_048;
pub const MAX_TOP_LEVEL_FIELDS: usize = 30;
pub const DEFAULT_MAX_ROWS: u32 = 100;
pub const DEFAULT_MAX_FETCHES: u32 = 200;
pub const DEFAULT_MAX_SECONDS: u64 = 900;
const ROWS_RANGE: (u32, u32) = (1, 1_000);
const FETCHES_RANGE: (u32, u32) = (1, 2_000);
const SECONDS_RANGE: (u64, u64) = (60, 3_600);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum DatasetError {
    #[error("{0}")]
    Invalid(String),
}

fn yes() -> bool {
    true
}

fn never() -> RenderMode {
    RenderMode::Never
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DatasetSpec {
    pub description: String,
    #[serde(default)]
    pub queries: Vec<String>,
    #[serde(default)]
    pub seed_urls: Vec<String>,
    pub schema: Value,
    pub key: String,
    #[serde(default)]
    pub filters: SearchFilters,
    pub max_rows: Option<u32>,
    pub max_fetches: Option<u32>,
    pub max_seconds: Option<u64>,
    #[serde(default = "yes")]
    pub follow_links: bool,
    #[serde(default)]
    pub use_llm: bool,
    #[serde(default)]
    pub selectors: BTreeMap<String, String>,
    #[serde(default = "never")]
    pub render: RenderMode,
}

fn invalid(msg: impl Into<String>) -> DatasetError {
    DatasetError::Invalid(msg.into())
}

/// A cap is filled with its default and refused (never clamped) outside its range.
fn cap<T: Copy + PartialOrd + Display>(
    name: &str,
    value: Option<T>,
    default: T,
    (lo, hi): (T, T),
) -> Result<T, DatasetError> {
    let v = value.unwrap_or(default);
    if v < lo {
        return Err(invalid(format!("{name} must be at least {lo}")));
    }
    if v > hi {
        return Err(invalid(format!("{name} must be at most {hi}")));
    }
    Ok(v)
}

impl DatasetSpec {
    pub fn validated(mut self) -> Result<DatasetSpec, DatasetError> {
        self.description = self.description.trim().to_owned();
        let n = self.description.chars().count();
        if !(1..=MAX_DESCRIPTION_CHARS).contains(&n) {
            return Err(invalid(format!(
                "description must be 1-{MAX_DESCRIPTION_CHARS} characters"
            )));
        }
        if self.queries.len() > MAX_QUERIES {
            return Err(invalid(format!("at most {MAX_QUERIES} queries")));
        }
        for q in &mut self.queries {
            *q = q.trim().to_owned();
            if q.is_empty() || q.chars().count() > MAX_QUERY_CHARS {
                return Err(invalid(format!(
                    "each query must be 1-{MAX_QUERY_CHARS} characters"
                )));
            }
        }
        if self.queries.is_empty() {
            self.queries = vec![self.description.chars().take(MAX_QUERY_CHARS).collect()];
        }
        if self.seed_urls.len() > MAX_SEED_URLS {
            return Err(invalid(format!("at most {MAX_SEED_URLS} seed_urls")));
        }
        let mut seeds: Vec<String> = Vec::new();
        for (i, raw) in self.seed_urls.iter().enumerate() {
            let url = (raw.len() <= MAX_SEED_URL_BYTES)
                .then(|| canonicalize(raw).ok())
                .flatten()
                .filter(|u| u.has_host() && u.username().is_empty() && u.password().is_none());
            let Some(url) = url else {
                return Err(invalid(format!(
                    "seed_urls[{i}] must be an http(s) URL of at most {MAX_SEED_URL_BYTES} bytes without credentials"
                )));
            };
            if !seeds.iter().any(|s| s == url.as_str()) {
                seeds.push(url.into());
            }
        }
        self.seed_urls = seeds;
        let schema =
            ExtractSchema::parse(&self.schema).map_err(|e| invalid(format!("schema: {e}")))?;
        let top = self
            .schema
            .get("properties")
            .and_then(Value::as_object)
            .map_or(0, |p| p.len());
        if top > MAX_TOP_LEVEL_FIELDS {
            return Err(invalid(format!(
                "schema has more than {MAX_TOP_LEVEL_FIELDS} top-level fields"
            )));
        }
        let key_ok = schema
            .fields()
            .iter()
            .any(|f| f.path.len() == 1 && f.path[0] == self.key && f.ty == FieldType::String);
        if !key_ok {
            return Err(invalid(
                "key must name a top-level string property of the schema",
            ));
        }
        if self.selectors.len() > MAX_SELECTORS
            || self
                .selectors
                .values()
                .any(|s| s.len() > MAX_SELECTOR_BYTES)
        {
            return Err(invalid(format!(
                "at most {MAX_SELECTORS} selectors of {MAX_SELECTOR_BYTES} bytes each"
            )));
        }
        self.max_rows = Some(cap(
            "max_rows",
            self.max_rows,
            DEFAULT_MAX_ROWS,
            ROWS_RANGE,
        )?);
        self.max_fetches = Some(cap(
            "max_fetches",
            self.max_fetches,
            DEFAULT_MAX_FETCHES,
            FETCHES_RANGE,
        )?);
        self.max_seconds = Some(cap(
            "max_seconds",
            self.max_seconds,
            DEFAULT_MAX_SECONDS,
            SECONDS_RANGE,
        )?);
        self.filters = self
            .filters
            .normalized()
            .map_err(|e| invalid(e.to_string()))?;
        Ok(self)
    }
}
