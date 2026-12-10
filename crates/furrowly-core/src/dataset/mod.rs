//! Datasets: a question turned into a table of rows with per-cell provenance.
//! Every value here comes from untrusted pages.

use std::collections::BTreeMap;
use std::fmt::Display;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::engine::Engine;
use crate::filters::SearchFilters;
use crate::jobs::{JobKind, JobStatus, JobsError};
use crate::scrape::RenderMode;
use crate::structured::extract::{ExtractRequest, ExtractTargets, PageExtraction};
use crate::structured::jschema::{ExtractSchema, FieldType};
use crate::structured::mapping::{MAX_SELECTOR_BYTES, MAX_SELECTORS};
use crate::team::Caller;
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
/// The `error` of a dataset job that stopped early (it still completes).
pub const STOP_MAX_ROWS: &str = "stopped: max_rows reached";
pub const STOP_MAX_SECONDS: &str = "stopped: max_seconds reached";
pub const STOP_MAX_FETCHES: &str = "stopped: max_fetches reached";
const STOP_PREFIX: &str = "stopped: ";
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

/// Whether dataset jobs add their fetched pages to the local index: always, remote (team)
/// owners included. A dataset job needs the `index` scope, so its key may write to the shared
/// index; only monitors never index.
pub(crate) fn dataset_index_default() -> bool {
    true
}

impl DatasetSpec {
    /// The per-page fill settings of this dataset (targets are unused: the job fetches).
    pub(crate) fn extract_request(&self) -> ExtractRequest {
        ExtractRequest {
            targets: ExtractTargets::Urls(Vec::new()),
            schema: None,
            instructions: Some(self.description.clone()),
            selectors: self.selectors.clone(),
            render: self.render,
            include_subdomains: false,
            use_sitemap: false,
            index: dataset_index_default(),
            use_llm: self.use_llm,
        }
    }

    /// Column order: the key first, then the schema's other top-level properties sorted by
    /// name. serde_json is built without `preserve_order` here, so the order the caller wrote
    /// the schema in is not kept (and the stored request could not keep it either).
    pub fn columns(&self) -> Vec<String> {
        let mut cols = vec![self.key.clone()];
        if let Some(props) = self.schema.get("properties").and_then(Value::as_object) {
            cols.extend(props.keys().filter(|k| **k != self.key).cloned());
        }
        cols
    }
}

/// One page extracted as a single entity, as a row candidate (sources per top-level field).
pub(crate) fn row_candidate(page: PageExtraction) -> RowCandidate {
    let mut sources = BTreeMap::new();
    for p in &page.provenance {
        let top = p.field.split('.').next().unwrap_or(&p.field).to_owned();
        sources.entry(top).or_insert_with(|| CellSource {
            url: p.url.clone(),
            layer: p.layer,
        });
    }
    RowCandidate {
        values: page.data,
        sources,
    }
}

/// A dataset job's state and its table so far.
#[derive(Debug, Clone, Serialize)]
pub struct DatasetView {
    pub id: String,
    pub status: JobStatus,
    pub fetched: u32,
    pub failed: u32,
    /// Pending and running pages.
    pub pending: u32,
    /// Why the job stopped early (`stopped: max_rows reached` and the like).
    pub stopped: Option<String>,
    pub dataset: Dataset,
    pub notices: Vec<String>,
}

/// The finished pages of a dataset job in item (`seq`) order.
pub(crate) async fn dataset_pages(
    engine: &Engine,
    id: &str,
    caller: &Caller,
) -> Result<Vec<PageRows>, JobsError> {
    let (mut pages, mut skip) = (Vec::new(), 0u64);
    loop {
        let page = engine.job_results(id, skip, 100, 10 << 20, caller).await?;
        skip += page.items.len() as u64;
        pages.extend(
            page.items
                .into_iter()
                .filter_map(|i| i.result)
                .filter_map(|v| serde_json::from_value::<PageRows>(v).ok()),
        );
        if page.next_skip.is_none() {
            return Ok(pages);
        }
    }
}

impl Engine {
    /// A dataset job's table, assembled from its finished pages; `None` for an unknown job and
    /// for another owner's.
    pub async fn dataset(
        &self,
        id: &str,
        caller: &Caller,
    ) -> Result<Option<DatasetView>, JobsError> {
        let Some(row) = self.job(id, caller).await? else {
            return Ok(None);
        };
        if row.kind != JobKind::Dataset {
            return Err(JobsError::Invalid("not a dataset job".into()));
        }
        let spec: DatasetSpec = serde_json::from_value(row.request.clone())
            .map_err(|_| JobsError::Invalid("invalid job request".into()))?;
        let pages = dataset_pages(self, id, caller).await?;
        let max_rows = spec.max_rows.unwrap_or(DEFAULT_MAX_ROWS) as usize;
        let dataset = assemble(&pages, &spec.key, &spec.columns(), max_rows);
        let (stopped, notices) = match row.error {
            Some(e) if e.starts_with(STOP_PREFIX) => (Some(e), Vec::new()),
            Some(e) => (None, vec![e]),
            None => (None, Vec::new()),
        };
        Ok(Some(DatasetView {
            id: row.id,
            status: row.status,
            fetched: row.counts.done,
            failed: row.counts.failed,
            pending: row.counts.pending + row.counts.running,
            stopped,
            dataset,
            notices,
        }))
    }
}
