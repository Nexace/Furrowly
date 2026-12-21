//! Job requests, their validation at creation, and the `Engine` job API.
//!
//! Everything a job may do is checked here, once, when it is created: the runner re-runs the
//! same checks on the stored request, so a row edited behind our back is refused the same way.

use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::webhook::WebhookTarget;
use super::{ItemResult, JobKind, JobPage, JobRow, JobStatus, NewJob};
use crate::dataset::{DEFAULT_MAX_FETCHES, DatasetError, DatasetSpec};
use crate::engine::{Engine, EngineError, Mode, SearchRequest, indexable, public_text_for};
use crate::filters::host_matches;
use crate::map::{MapOptions, SitemapMode};
use crate::scrape::ScrapeOptions;
use crate::store::{Store, StoreError};
use crate::structured::Layer;
use crate::structured::extract::{
    ExtractRequest, ExtractTargets, MAX_EXTRACT_URLS, PageExtraction, QUERY_EXTRACT_URLS,
    merge_pages,
};
use crate::structured::jschema::ExtractSchema;
use crate::structured::mapping::{Fill, apply_selectors};
use crate::team::{Caller, KEY_MAX_ACTIVE_JOBS, REMOTE_MAX_ACTIVE_JOBS};
use crate::urlnorm::{Url, canonicalize};
use crate::urlpolicy::{has_credentials, is_crawlable};

pub const MAX_CRAWL_LIMIT: u32 = 1_000;
pub const DEFAULT_CRAWL_LIMIT: u32 = 100;
pub const DEFAULT_DISCOVERY_DEPTH: u8 = 3;
pub const MAX_DISCOVERY_DEPTH: u8 = 10;
pub const MAX_BATCH_URLS: usize = 1_000;
/// Queued plus running jobs.
pub const MAX_ACTIVE_JOBS: u32 = 20;
/// Include and exclude patterns together.
pub const MAX_PATTERNS: usize = 100;
pub const MAX_PATTERN_BYTES: usize = 512;
const REGEX_SIZE_LIMIT: usize = 1 << 20;
/// Mapped sitemap URLs asked for beyond the crawl limit, since scope filters drop some.
const SITEMAP_SLACK: usize = 4;
const NEEDS_INPUT: &str = "pass a schema, or instructions with an LLM configured (llm.base_url)";
const GLOB_MAP_LIMIT: usize = 200;
/// Smallest cap on stored job results, whatever the storage budget.
const MIN_JOB_BYTES_CAP: u64 = 50_000_000;

/// Messages are safe to show API callers.
#[derive(Debug, thiserror::Error)]
pub enum JobsError {
    #[error("too many active jobs (at most {MAX_ACTIVE_JOBS} queued or running)")]
    TooManyActive,
    #[error("job limit for this key reached")]
    TooManyForKey,
    #[error("job limit for remote callers reached")]
    TooManyRemote,
    #[error("the index or the stored job results are over their storage budget; jobs are refused")]
    OverBudget,
    #[error("{0}")]
    Invalid(String),
    #[error("job not found")]
    NotFound,
    #[error("index storage error")]
    Store(#[from] StoreError),
}

impl From<EngineError> for JobsError {
    fn from(e: EngineError) -> Self {
        match e {
            EngineError::Store(e) => JobsError::Store(e),
            other => JobsError::Invalid(other.public_message()),
        }
    }
}

impl JobsError {
    /// `self` as a caller that is `remote` may read it ([`public_text_for`]).
    fn for_caller(self, remote: bool) -> Self {
        match self {
            JobsError::Invalid(message) => JobsError::Invalid(public_text_for(remote, message)),
            other => other,
        }
    }
}

fn invalid<T>(msg: &str) -> Result<T, JobsError> {
    Err(JobsError::Invalid(msg.to_owned()))
}

/// A crawl, stored as the job request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrawlSpec {
    pub seed: Url,
    /// Regexes; a link must match one when the list is not empty.
    pub include: Vec<String>,
    /// Regexes; a link matching one is not crawled.
    pub exclude: Vec<String>,
    /// Match patterns against the full URL instead of its path.
    pub regex_on_full_url: bool,
    pub max_depth: u8,
    pub sitemap: SitemapMode,
    pub ignore_query: bool,
    /// Crawl outside the seed's path prefix.
    pub entire_domain: bool,
    /// Follow links to subdomains of the seed's host.
    pub subdomains: bool,
    /// Extra delay between requests to one host, on top of the politeness delay.
    pub delay_ms: u64,
    pub limit: u32,
    pub scrape: ScrapeOptions,
}

impl CrawlSpec {
    pub fn new(seed: Url) -> Self {
        CrawlSpec {
            seed,
            include: Vec::new(),
            exclude: Vec::new(),
            regex_on_full_url: false,
            max_depth: DEFAULT_DISCOVERY_DEPTH,
            sitemap: SitemapMode::Include,
            ignore_query: false,
            entire_domain: false,
            subdomains: false,
            delay_ms: 0,
            limit: DEFAULT_CRAWL_LIMIT,
            scrape: ScrapeOptions::default(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchSpec {
    pub urls: Vec<Url>,
    pub scrape: ScrapeOptions,
}

impl BatchSpec {
    pub fn new(urls: Vec<Url>) -> Self {
        BatchSpec {
            urls,
            scrape: ScrapeOptions::default(),
        }
    }

    pub(crate) fn validate(&self) -> Result<(), JobsError> {
        check_scrape(&self.scrape)?;
        if self.urls.is_empty() || self.urls.len() > MAX_BATCH_URLS {
            return Err(JobsError::Invalid(format!(
                "pass between 1 and {MAX_BATCH_URLS} URLs"
            )));
        }
        if self.urls.iter().any(|u| !scrapable(u)) {
            return invalid("a URL is not allowed (credentials, not crawlable, or not http(s))");
        }
        Ok(())
    }
}

/// The request's URL list is expanded at creation, so a stored job always has `Urls`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractJobSpec {
    pub request: ExtractRequest,
    /// Only shapes the HTTP status response: whether it lists per-field provenance.
    #[serde(default)]
    pub show_sources: bool,
}

fn scrapable(url: &Url) -> bool {
    !has_credentials(url) && is_crawlable(url)
}

/// Jobs index pages and keep their results, so a logged-in browser profile is never allowed.
fn check_scrape(o: &ScrapeOptions) -> Result<(), JobsError> {
    if o.profile.is_some() {
        return invalid("jobs cannot use browser profiles");
    }
    Ok(())
}

fn compile(patterns: &[String]) -> Result<Vec<Regex>, JobsError> {
    patterns
        .iter()
        .map(|p| {
            if p.len() > MAX_PATTERN_BYTES {
                return invalid("a path pattern is too long");
            }
            RegexBuilder::new(p)
                .size_limit(REGEX_SIZE_LIMIT)
                .build()
                .or_else(|_| invalid("a path pattern is not a valid regular expression"))
        })
        .collect()
}

/// A validated crawl: which links belong to it.
#[derive(Debug)]
pub(crate) struct Scope {
    include: Vec<Regex>,
    exclude: Vec<Regex>,
    on_full_url: bool,
    ignore_query: bool,
    entire_domain: bool,
    subdomains: bool,
    host: String,
    port: Option<u16>,
    /// The path a link must sit under, without a trailing slash; empty means any.
    prefix: String,
}

/// The directory of the seed's path (`/docs`, `/docs/`, `/docs/index.html` all give `/docs`).
fn path_prefix(seed: &Url) -> String {
    let trimmed = seed.path().trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some((dir, last)) if last.contains('.') => dir.to_owned(),
        _ => trimmed.to_owned(),
    }
}

impl Scope {
    pub(crate) fn compile(spec: &CrawlSpec) -> Result<Scope, JobsError> {
        check_scrape(&spec.scrape)?;
        if spec.limit == 0 || spec.limit > MAX_CRAWL_LIMIT {
            return Err(JobsError::Invalid(format!(
                "limit must be between 1 and {MAX_CRAWL_LIMIT}"
            )));
        }
        if spec.max_depth > MAX_DISCOVERY_DEPTH {
            return Err(JobsError::Invalid(format!(
                "maxDiscoveryDepth is at most {MAX_DISCOVERY_DEPTH}"
            )));
        }
        if spec.include.len() + spec.exclude.len() > MAX_PATTERNS {
            return Err(JobsError::Invalid(format!(
                "at most {MAX_PATTERNS} path patterns"
            )));
        }
        if !scrapable(&spec.seed) {
            return invalid("the seed URL is not allowed (credentials or not crawlable)");
        }
        let host = spec
            .seed
            .host_str()
            .unwrap_or_default()
            .to_ascii_lowercase();
        Ok(Scope {
            include: compile(&spec.include)?,
            exclude: compile(&spec.exclude)?,
            on_full_url: spec.regex_on_full_url,
            ignore_query: spec.ignore_query,
            entire_domain: spec.entire_domain,
            subdomains: spec.subdomains,
            host,
            port: spec.seed.port_or_known_default(),
            prefix: path_prefix(&spec.seed),
        })
    }

    /// The URL to enqueue for `link`, or `None` when the crawl does not cover it.
    pub(crate) fn admit(&self, link: &Url) -> Option<Url> {
        let mut link = link.clone();
        link.set_fragment(None);
        if self.ignore_query {
            link.set_query(None);
        }
        let link = canonicalize(link.as_str()).ok()?;
        if !scrapable(&link) || !self.host_ok(&link) || !self.path_ok(link.path()) {
            return None;
        }
        let target = if self.on_full_url {
            link.as_str()
        } else {
            link.path()
        };
        let included = self.include.is_empty() || self.include.iter().any(|r| r.is_match(target));
        (included && !self.exclude.iter().any(|r| r.is_match(target))).then_some(link)
    }

    fn host_ok(&self, link: &Url) -> bool {
        let Some(host) = link.host_str() else {
            return false;
        };
        if self.subdomains {
            return host_matches(host, self.host.strip_prefix("www.").unwrap_or(&self.host));
        }
        host.eq_ignore_ascii_case(&self.host) && link.port_or_known_default() == self.port
    }

    fn path_ok(&self, path: &str) -> bool {
        self.entire_domain
            || self.prefix.is_empty()
            || path == self.prefix
            || path
                .strip_prefix(self.prefix.as_str())
                .is_some_and(|rest| rest.starts_with('/'))
    }
}

/// Sitemap URLs for a crawl (sitemaps only; the runner adds the seed itself).
pub(crate) fn sitemap_options(spec: &CrawlSpec) -> MapOptions {
    MapOptions {
        search: None,
        limit: (spec.limit as usize).saturating_mul(SITEMAP_SLACK),
        sitemap: SitemapMode::Only,
        include_subdomains: spec.subdomains,
        ignore_query: spec.ignore_query,
        walk_pages: 0,
    }
}

fn parse_schema(req: &ExtractRequest) -> Result<Option<ExtractSchema>, JobsError> {
    req.schema
        .as_ref()
        .map(|v| ExtractSchema::parse(v).or_else(|e| invalid(&e.to_string())))
        .transpose()
}

/// The owner a new job records: the caller's key, `None` for the local user.
fn owner_of(caller: &Caller) -> Option<String> {
    caller.owner().map(str::to_owned)
}

/// The job `id` when `caller` may see it (the only ownership check on jobs).
fn visible_job(s: &Store, id: &str, caller: &Caller) -> Result<Option<JobRow>, StoreError> {
    s.job_for(id, caller.only_owner())
}

impl Engine {
    pub(crate) fn retention_secs(&self) -> i64 {
        i64::from(self.config.api.job_retention_hours) * 3600
    }

    /// A key's webhook may not use the operator's local allow-list: it is validated as if the
    /// list were empty, so a private address fails like any other (and again at delivery).
    fn check_webhook(
        &self,
        hook: Option<WebhookTarget>,
        caller: &Caller,
    ) -> Result<Option<Value>, JobsError> {
        let Some(mut hook) = hook else {
            return Ok(None);
        };
        hook.remote = caller.owner().is_some();
        hook.validate(&self.config.api.webhook_allow_local)
            .map_err(|e| JobsError::Invalid(e.to_string()))?;
        serde_json::to_value(&hook)
            .map(Some)
            .or_else(|_| invalid("webhook is not serializable"))
    }

    /// Most bytes of job results the store holds at once: a quarter of the storage budget, at
    /// least 50 MB. Results are outside the budget eviction enforces, so this bounds them.
    pub(crate) fn job_bytes_cap(&self) -> u64 {
        (self.storage_budget() / 4).max(MIN_JOB_BYTES_CAP)
    }

    /// Bytes of results all jobs hold now.
    pub(crate) async fn job_bytes_used(&self) -> Result<u64, JobsError> {
        Ok(self.with_store(|s| s.job_result_bytes()).await?)
    }

    /// Deletes finished jobs past their retention and fails stale queued ones.
    pub async fn expire_jobs(&self) -> Result<u32, JobsError> {
        let now = self.clock.now();
        Ok(self.with_store(move |s| s.expire_jobs(now)).await?)
    }

    /// Refuses when over budget, when stored job results reach their cap, or at the active-job
    /// caps (the data dir's, and a key's own), then stores the job and its first items under one store lock.
    async fn create_job(&self, job: NewJob, items: Vec<(Url, u8)>) -> Result<String, JobsError> {
        let status = self.status().await?;
        if status.index_bytes() > status.budget_bytes || status.job_bytes >= self.job_bytes_cap() {
            return Err(JobsError::OverBudget);
        }
        let now = self.clock.now();
        self.with_store(move |store| {
            store.create_job_with_items(&job, &items, now, |conn| {
                // A key's own cap first, so it learns which limit it hit.
                if let Some(key) = job.owner.as_deref() {
                    let count: i64 = conn.query_row(
                        "SELECT COUNT(*) FROM jobs WHERE status IN ('queued', 'running', 'interrupted')
                           AND owner = ?1",
                        [key],
                        |row| row.get(0),
                    )?;
                    if u32::try_from(count).unwrap_or(u32::MAX) >= KEY_MAX_ACTIVE_JOBS {
                        return Ok(Err(JobsError::TooManyForKey));
                    }
                }
                if job.owner.is_some() {
                    let count: i64 = conn.query_row(
                        &format!(
                            "SELECT COUNT(*) FROM jobs WHERE status IN ('queued', 'running', 'interrupted')
                             AND owner IS NOT NULL AND owner NOT IN ({})",
                            crate::team::keys::inactive_key_ids_sql("?1")
                        ),
                        [now],
                        |row| row.get(0),
                    )?;
                    if u32::try_from(count).unwrap_or(u32::MAX) >= REMOTE_MAX_ACTIVE_JOBS {
                        return Ok(Err(JobsError::TooManyRemote));
                    }
                }
                let count: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM jobs WHERE status IN ('queued', 'running', 'interrupted')",
                    [],
                    |row| row.get(0),
                )?;
                if u32::try_from(count).unwrap_or(u32::MAX) >= MAX_ACTIVE_JOBS {
                    return Ok(Err(JobsError::TooManyActive));
                }
                Ok(Ok(()))
            })
        })
        .await?
    }

    fn request_value<T: Serialize>(spec: &T) -> Result<Value, JobsError> {
        serde_json::to_value(spec).or_else(|_| invalid("job request is not serializable"))
    }

    /// Queues a crawl. The runner seeds it, so nothing is fetched here.
    pub async fn start_crawl(
        &self,
        spec: CrawlSpec,
        webhook: Option<WebhookTarget>,
        caller: &Caller,
    ) -> Result<String, JobsError> {
        Scope::compile(&spec)?;
        let webhook = self.check_webhook(webhook, caller)?;
        let job = NewJob {
            kind: JobKind::Crawl,
            request: Self::request_value(&spec)?,
            webhook,
            max_items: spec.limit,
            owner: owner_of(caller),
        };
        self.create_job(job, Vec::new()).await
    }

    pub async fn start_batch(
        &self,
        spec: BatchSpec,
        webhook: Option<WebhookTarget>,
        caller: &Caller,
    ) -> Result<String, JobsError> {
        spec.validate()?;
        let webhook = self.check_webhook(webhook, caller)?;
        let items: Vec<(Url, u8)> = spec.urls.iter().map(|u| (u.clone(), 0)).collect();
        let job = NewJob {
            kind: JobKind::BatchScrape,
            request: Self::request_value(&spec)?,
            webhook,
            max_items: u32::try_from(spec.urls.len()).unwrap_or(u32::MAX),
            owner: owner_of(caller),
        };
        self.create_job(job, items).await
    }

    /// Queues an extraction over at most 20 URLs. Globs and `query` targets are expanded now,
    /// and the stored request lists the resulting URLs.
    pub async fn start_extract(
        &self,
        spec: ExtractJobSpec,
        caller: &Caller,
    ) -> Result<String, JobsError> {
        let show_sources = spec.show_sources;
        let mut req = spec.request;
        let schema = parse_schema(&req)?;
        self.check_extract_inputs(schema.as_ref(), &req)?;
        // A glob is mapped now, so a refusal reaches the caller here: hide the exclusion list.
        let urls = self
            .extract_urls(&req)
            .await
            .map_err(|e| e.for_caller(caller.remote))?;
        if urls.is_empty() {
            return invalid("no URLs to extract from");
        }
        req.targets = ExtractTargets::Urls(urls.iter().map(Url::to_string).collect());
        let job = NewJob {
            kind: JobKind::Extract,
            request: Self::request_value(&ExtractJobSpec {
                request: req,
                show_sources,
            })?,
            webhook: None,
            max_items: u32::try_from(urls.len()).unwrap_or(u32::MAX),
            owner: owner_of(caller),
        };
        let items = urls.into_iter().map(|u| (u, 0)).collect();
        self.create_job(job, items).await
    }

    /// Queues a dataset. The runner seeds it from `seed_urls` and the queries' search results,
    /// so nothing is fetched here.
    pub async fn start_dataset(
        &self,
        spec: DatasetSpec,
        caller: &Caller,
    ) -> Result<String, JobsError> {
        let spec = spec
            .validated()
            .map_err(|DatasetError::Invalid(m)| JobsError::Invalid(m))?;
        let schema = ExtractSchema::parse(&spec.schema)
            .map_err(|e| JobsError::Invalid(format!("schema: {e}")))?;
        self.check_extract_inputs(Some(&schema), &spec.extract_request())?;
        let job = NewJob {
            kind: JobKind::Dataset,
            request: Self::request_value(&spec)?,
            webhook: None,
            max_items: spec.max_fetches.unwrap_or(DEFAULT_MAX_FETCHES),
            owner: owner_of(caller),
        };
        self.create_job(job, Vec::new()).await
    }

    /// The same up-front checks `Engine::extract` makes before fetching anything.
    fn check_extract_inputs(
        &self,
        schema: Option<&ExtractSchema>,
        req: &ExtractRequest,
    ) -> Result<(), JobsError> {
        match schema {
            Some(s) => {
                // Parses every selector, so a bad one fails the job before any fetch.
                let base = Url::parse("https://selectors.invalid/")
                    .map_err(|_| JobsError::Invalid("internal error".into()))?;
                apply_selectors("", &base, &req.selectors, s, &mut Fill::default(), &base)
                    .or_else(|e| invalid(&e.to_string()))
            }
            None => {
                let prompt = req
                    .instructions
                    .as_deref()
                    .is_some_and(|i| !i.trim().is_empty());
                if prompt && req.selectors.is_empty() && self.llm_client()?.is_some() {
                    Ok(())
                } else {
                    invalid(NEEDS_INPUT)
                }
            }
        }
    }

    async fn extract_urls(&self, req: &ExtractRequest) -> Result<Vec<Url>, JobsError> {
        let mut raw: Vec<String> = Vec::new();
        match &req.targets {
            ExtractTargets::Urls(list) => {
                if list.is_empty() || list.len() > MAX_EXTRACT_URLS {
                    return Err(JobsError::Invalid(format!(
                        "pass between 1 and {MAX_EXTRACT_URLS} URLs"
                    )));
                }
                for entry in list {
                    match entry.strip_suffix('*').filter(|s| s.ends_with('/')) {
                        None => raw.push(entry.clone()),
                        Some(seed) => raw.extend(self.glob_urls(seed, req).await?),
                    }
                }
            }
            ExtractTargets::Query(q) => {
                let found = self
                    .search(SearchRequest::new(q, Mode::Hybrid, QUERY_EXTRACT_URLS))
                    .await?;
                raw.extend(
                    found
                        .results
                        .into_iter()
                        .take(QUERY_EXTRACT_URLS)
                        .map(|r| r.url.to_string()),
                );
            }
        }
        let mut urls: Vec<Url> = Vec::new();
        for entry in raw {
            let url = indexable(&entry)?;
            if !urls.contains(&url) {
                urls.push(url);
            }
        }
        urls.truncate(MAX_EXTRACT_URLS);
        Ok(urls)
    }

    /// The mapped URLs under a glob's directory.
    async fn glob_urls(&self, seed: &str, req: &ExtractRequest) -> Result<Vec<String>, JobsError> {
        let opts = MapOptions {
            limit: GLOB_MAP_LIMIT,
            include_subdomains: req.include_subdomains,
            sitemap: if req.use_sitemap {
                SitemapMode::Include
            } else {
                SitemapMode::Skip
            },
            ..MapOptions::default()
        };
        let mapped = self.map_site(seed, &opts).await?;
        let prefix = Url::parse(seed)
            .map(|u| u.path().to_owned())
            .unwrap_or_default();
        Ok(mapped
            .links
            .into_iter()
            .filter(|l| l.url.path().starts_with(&prefix))
            .map(|l| l.url.to_string())
            .collect())
    }

    /// The job `id`, if `caller` may see it. Another owner's job answers exactly as an
    /// unknown id does (every reader and `cancel_job` go through this).
    pub async fn job(&self, id: &str, caller: &Caller) -> Result<Option<JobRow>, JobsError> {
        let (id, caller) = (id.to_owned(), caller.clone());
        Ok(self
            .with_store(move |s| visible_job(s, &id, &caller))
            .await?)
    }

    /// Newest first: every job for a caller that sees all, else the caller's own.
    pub async fn jobs(&self, limit: usize, caller: &Caller) -> Result<Vec<JobRow>, JobsError> {
        let only = caller.only_owner().map(str::to_owned);
        Ok(self
            .with_store(move |s| s.jobs(limit, only.as_deref()))
            .await?)
    }

    /// Done items from `skip`, at most `max_items` and about `max_bytes`.
    pub async fn job_results(
        &self,
        id: &str,
        skip: u64,
        max_items: usize,
        max_bytes: usize,
        caller: &Caller,
    ) -> Result<JobPage, JobsError> {
        let remote = caller.remote;
        let (id, caller) = (id.to_owned(), caller.clone());
        self.with_store(move |s| {
            if visible_job(s, &id, &caller)?.is_none() {
                return Ok(None);
            }
            Ok(Some(s.job_results(&id, skip, max_items, max_bytes)?))
        })
        .await?
        .map(|mut page| {
            hide_exclusions(remote, &mut page.items);
            page
        })
        .ok_or(JobsError::NotFound)
    }

    /// Done items from `skip` in `seq` order, including those above a still-unfinished item.
    /// Internal to the runner, which must resume and replay events in item order.
    pub async fn job_done_results(
        &self,
        id: &str,
        skip: u64,
        max_items: usize,
        max_bytes: usize,
    ) -> Result<JobPage, JobsError> {
        let id = id.to_owned();
        let page = self
            .with_store(move |s| s.job_done_items(&id, skip, max_items, max_bytes))
            .await?;
        Ok(page)
    }

    /// Failed and skipped items.
    pub async fn job_errors(
        &self,
        id: &str,
        caller: &Caller,
    ) -> Result<Vec<ItemResult>, JobsError> {
        let remote = caller.remote;
        let (id, caller) = (id.to_owned(), caller.clone());
        self.with_store(move |s| {
            if visible_job(s, &id, &caller)?.is_none() {
                return Ok(None);
            }
            Ok(Some(s.job_errors(&id)?))
        })
        .await?
        .map(|mut items| {
            hide_exclusions(remote, &mut items);
            items
        })
        .ok_or(JobsError::NotFound)
    }

    /// Cancels a queued or running job. False for an unknown or finished job, and for another
    /// owner's.
    pub async fn cancel_job(&self, id: &str, caller: &Caller) -> Result<bool, JobsError> {
        let (id, caller) = (id.to_owned(), caller.clone());
        let (now, keep) = (self.clock.now(), self.retention_secs());
        Ok(self
            .with_store(move |s| {
                if visible_job(s, &id, &caller)?.is_none() {
                    return Ok(false);
                }
                s.cancel_job(&id, now, keep)
            })
            .await?)
    }

    /// The merged answer of a finished or running extract job; `None` for an unknown job.
    pub async fn extract_job_result(
        &self,
        id: &str,
        caller: &Caller,
    ) -> Result<Option<ExtractJobResult>, JobsError> {
        let Some(row) = self.job(id, caller).await? else {
            return Ok(None);
        };
        if row.kind != JobKind::Extract {
            return invalid("not an extract job");
        }
        let spec: ExtractJobSpec = serde_json::from_value(row.request.clone())
            .or_else(|_| invalid("invalid job request"))?;
        let schema = parse_schema(&spec.request)?;
        let (mut pages, mut skip) = (Vec::new(), 0u64);
        loop {
            let page = self.job_results(id, skip, 100, 10 << 20, caller).await?;
            skip += page.items.len() as u64;
            pages.extend(
                page.items
                    .into_iter()
                    .filter_map(|i| i.result)
                    .filter_map(|v| serde_json::from_value::<PageExtraction>(v).ok()),
            );
            if page.next_skip.is_none() {
                break;
            }
        }
        let (data, valid, errors) = merge_pages(schema.as_ref(), &pages);
        let mut notices: Vec<String> = Vec::new();
        for n in pages.iter().flat_map(|p| &p.notices) {
            if !notices.contains(n) {
                notices.push(n.clone());
            }
        }
        let untrusted = pages
            .iter()
            .any(|p| p.provenance.iter().any(|x| x.layer == Layer::Llm));
        let done = row.status == JobStatus::Completed;
        Ok(Some(ExtractJobResult {
            data,
            valid,
            errors,
            pages,
            notices,
            untrusted,
            finished: done,
        }))
    }
}

/// The merged result of an extract job, like `ExtractResponse` for a call.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ExtractJobResult {
    pub data: Value,
    pub valid: bool,
    pub errors: Vec<String>,
    pub pages: Vec<PageExtraction>,
    pub notices: Vec<String>,
    /// Any page is untrusted (LLM-filled values).
    pub untrusted: bool,
    /// The job completed; before that the result is partial.
    pub finished: bool,
}

/// The exclusion list is the owner's private list: a team key reads the generic policy
/// refusal that any other refused URL gets, not that the domain is excluded.
fn hide_exclusions(remote: bool, items: &mut [ItemResult]) {
    if !remote {
        return;
    }
    for error in items.iter_mut().filter_map(|i| i.error.as_mut()) {
        *error = public_text_for(remote, std::mem::take(error));
    }
}
