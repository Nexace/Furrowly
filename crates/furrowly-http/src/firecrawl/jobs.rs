//! Firecrawl v2 crawl, batch scrape and extract jobs. Request bodies are hostile and job rows
//! come back out of the database, so every error is a fixed or `public_message` text, every
//! list is bounded, and ids and `skip` are validated before they reach the store.

use std::collections::BTreeMap;

use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{Path, RawQuery, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Json, Response};
use axum::routing::{get, post};
use chrono::{DateTime, SecondsFormat};
use furrowly_core::jobs::webhook::{WebhookEvent, WebhookTarget};
use furrowly_core::jobs::{
    BatchSpec, CrawlSpec, ExtractJobSpec, ItemStatus, JobKind, JobRow, JobStatus, JobsError,
    MAX_RECOVERIES,
};
use furrowly_core::map::SitemapMode;
use furrowly_core::structured::extract::{ExtractRequest, ExtractTargets, PageExtraction};
use furrowly_core::team::{Caller, restrict_scrape};
use furrowly_core::urlnorm::{Url, canonicalize};
use furrowly_core::urlpolicy::{has_credentials, is_crawlable};
use serde_json::{Map, Value, json};

use super::dto::{
    BatchScrapeRequestDto, CrawlRequestDto, ExtractRequestDto, ExtractStatusDto, FormatSpec,
    JobStartedDto, JobStatusDto, ScrapeOptionsDto, WebhookDto, batch_ignored_and_rejected,
    crawl_ignored_and_rejected, extract_ignored_and_rejected,
};
use super::v2::{Fail, bad, check_url, decode, join, json_object, to_scrape_options};
use crate::ApiState;
use crate::policy::{sanitize_json, untrusted};
use crate::team::{Base, Who, with_target};
use furrowly_core::scrape::ScrapeOptions;

/// One status page: at most this many items and bytes (Global Constraints).
const PAGE_ITEMS: usize = 100;
const PAGE_BYTES: usize = 10 << 20;
/// `skip` beyond this is a mistake: a job holds at most 1,000 items.
const MAX_SKIP: u64 = 1_000_000;
const MAX_DELAY_MS: f64 = 60_000.0;
const MAX_URL_BYTES: usize = 4096;
const MAX_ECHO: usize = 200;
const MAX_TEXT: usize = 300;
const MAX_LISTED: usize = 1_000;
const NOT_FOUND: &str = "Job not found";

pub fn routes() -> Router<ApiState> {
    Router::new()
        .route("/v2/crawl", post(start_crawl))
        .route("/v2/crawl/{id}", get(crawl_status).delete(crawl_cancel))
        .route("/v2/crawl/{id}/errors", get(crawl_errors))
        .route("/v2/batch/scrape", post(start_batch))
        .route(
            "/v2/batch/scrape/{id}",
            get(batch_status).delete(batch_cancel),
        )
        .route("/v2/batch/scrape/{id}/errors", get(batch_errors))
        .route("/v2/extract", post(start_extract))
        .route("/v2/extract/{id}", get(extract_status))
}

/// Which Firecrawl job family a route serves.
#[derive(Clone, Copy)]
pub(crate) enum Which {
    Crawl,
    Batch,
}

impl Which {
    fn kind(self) -> JobKind {
        match self {
            Which::Crawl => JobKind::Crawl,
            Which::Batch => JobKind::BatchScrape,
        }
    }

    fn path(self) -> &'static str {
        match self {
            Which::Crawl => "crawl",
            Which::Batch => "batch/scrape",
        }
    }
}

fn cap(text: &str) -> String {
    text.chars().take(MAX_TEXT).collect()
}

fn not_found() -> Fail {
    Fail(StatusCode::NOT_FOUND, NOT_FOUND.into())
}

fn jobs_fail(e: JobsError) -> Fail {
    match e {
        JobsError::TooManyActive => Fail(
            StatusCode::TOO_MANY_REQUESTS,
            "too many active jobs; wait for one to finish".into(),
        ),
        JobsError::TooManyForKey => Fail(
            StatusCode::TOO_MANY_REQUESTS,
            "job limit for this key reached".into(),
        ),
        JobsError::TooManyRemote => Fail(
            StatusCode::TOO_MANY_REQUESTS,
            "job limit for remote callers reached".into(),
        ),
        JobsError::OverBudget => Fail(
            StatusCode::INSUFFICIENT_STORAGE,
            "the index or the stored job results are over their storage budget; jobs are refused"
                .into(),
        ),
        JobsError::Invalid(message) => bad(cap(&message)),
        JobsError::NotFound => not_found(),
        JobsError::Store(_) => Fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into()),
    }
}

fn internal() -> Fail {
    Fail(StatusCode::INTERNAL_SERVER_ERROR, "internal error".into())
}

fn reject(rejected: &[String]) -> Result<(), Fail> {
    if rejected.is_empty() {
        Ok(())
    } else {
        Err(bad(format!("Unsupported by Furrowly: {}", join(rejected))))
    }
}

/// A UUID in its 8-4-4-4-12 text form; anything else never reaches the store.
fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(i, b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

fn skip_param(query: Option<&str>) -> Result<u64, Fail> {
    let raw = query
        .into_iter()
        .flat_map(|q| q.split('&'))
        .find_map(|pair| pair.strip_prefix("skip="));
    match raw {
        None => Ok(0),
        Some(v) => v
            .parse::<u64>()
            .ok()
            .filter(|n| *n <= MAX_SKIP)
            .ok_or_else(|| bad("skip must be a whole number between 0 and 1000000")),
    }
}

/// Default job expiry reported before a job finishes, as Firecrawl does.
const JOB_TTL_SECS: i64 = 86_400;

fn iso(secs: i64) -> Option<String> {
    DateTime::from_timestamp(secs, 0).map(|d| d.to_rfc3339_opts(SecondsFormat::Secs, true))
}

fn link(base: &str, path: &str, id: &str) -> String {
    format!("{base}/v2/{path}/{id}")
}

/// The job `id` of `kind` that `caller` may see. Every status, cancel and errors route (v1
/// and v2) loads its job here, so an unknown id, another owner's job and a job of another
/// kind all answer the same 404.
async fn load(st: &ApiState, id: &str, kind: JobKind, caller: &Caller) -> Result<JobRow, Fail> {
    if !is_uuid(id) {
        return Err(not_found());
    }
    match st.engine.job(id, caller).await.map_err(jobs_fail)? {
        Some(row) if row.kind == kind => Ok(row),
        _ => Err(not_found()),
    }
}

// ---- request mapping ----

fn parse_url(url: &str) -> Result<Url, Fail> {
    check_url(url)?;
    canonicalize(url).map_err(|_| bad("url is not a valid http(s) URL"))
}

fn usable(entry: &str, glob: bool) -> bool {
    let base = if glob {
        entry
            .strip_suffix('*')
            .filter(|s| s.ends_with('/'))
            .unwrap_or(entry)
    } else {
        entry
    };
    entry.len() <= MAX_URL_BYTES
        && canonicalize(base).is_ok_and(|u| !has_credentials(&u) && is_crawlable(&u))
}

/// Splits `urls` into usable entries and the rest; the rest is an error unless `ignore`.
fn split_urls(
    urls: &[String],
    ignore: bool,
    glob: bool,
) -> Result<(Vec<String>, Vec<String>), Fail> {
    let (valid, invalid): (Vec<&String>, Vec<&String>) = urls.iter().partition(|u| usable(u, glob));
    if !invalid.is_empty() && !ignore {
        return Err(bad(
            "urls holds an entry that is not an allowed http(s) URL",
        ));
    }
    Ok((
        valid.into_iter().cloned().collect(),
        invalid
            .into_iter()
            .map(|u| u.chars().take(MAX_ECHO).collect())
            .collect(),
    ))
}

/// Scrape options for items of a job. Jobs keep their results, so `json` (a per-page LLM or
/// structured call) is not available; the core refuses profiles.
fn job_scrape(dto: Option<&ScrapeOptionsDto>, caller: &Caller) -> Result<ScrapeOptions, Fail> {
    let default = ScrapeOptionsDto::default();
    let dto = dto.unwrap_or(&default);
    if dto
        .formats
        .iter()
        .any(|f| matches!(f, FormatSpec::Json { .. }))
    {
        return Err(bad(
            "Unsupported by Furrowly: json format in crawl and batch jobs",
        ));
    }
    let mut opts = to_scrape_options(dto).map_err(bad)?;
    restrict_scrape(caller, &mut opts).map_err(bad)?;
    Ok(opts)
}

fn webhook(dto: Option<&WebhookDto>) -> Result<Option<WebhookTarget>, Fail> {
    let Some(dto) = dto else {
        return Ok(None);
    };
    let events = dto
        .events
        .iter()
        .flatten()
        .map(|e| match e.as_str() {
            "started" => Ok(WebhookEvent::Started),
            "page" => Ok(WebhookEvent::Page),
            "completed" => Ok(WebhookEvent::Completed),
            "failed" => Ok(WebhookEvent::Failed),
            "change" => Ok(WebhookEvent::Change),
            _ => Err(bad("webhook.events holds an unsupported event")),
        })
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Some(WebhookTarget {
        url: Url::parse(&dto.url).map_err(|_| bad("webhook.url is not a valid URL"))?,
        headers: dto.headers.clone().unwrap_or_default(),
        metadata: dto.metadata.clone().unwrap_or(Value::Null),
        events,
        remote: false,
    }))
}

fn started(
    st: &ApiState,
    base: &str,
    id: String,
    path: Option<&str>,
    invalid: Option<Vec<String>>,
) -> Result<Value, Fail> {
    st.jobs_notify.notify_one();
    serde_json::to_value(JobStartedDto {
        success: true,
        url: path.map(|p| link(base, p, &id)),
        id,
        invalid_urls: invalid,
    })
    .map_err(|_| internal())
}

async fn start_crawl(
    State(st): State<ApiState>,
    Who(caller): Who,
    Base(base): Base,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Fail> {
    let req: CrawlRequestDto = decode(json_object(body)?)?;
    let url = req.url.clone();
    let resp = match crawl_json(&st, req, &caller, &base).await {
        Ok(started) => Json(started).into_response(),
        Err(fail) => fail.into_response(),
    };
    Ok(with_target(resp, Some(&url)))
}

/// Starts a crawl from an already-decoded request (shared with the v1 mapper).
pub(crate) async fn crawl_json(
    st: &ApiState,
    req: CrawlRequestDto,
    caller: &Caller,
    base: &str,
) -> Result<Value, Fail> {
    reject(&crawl_ignored_and_rejected(&req).1)?;
    let mut spec = CrawlSpec::new(parse_url(&req.url)?);
    spec.scrape = job_scrape(req.scrape_options.as_ref(), caller)?;
    spec.include = req.include_paths;
    spec.exclude = req.exclude_paths;
    spec.regex_on_full_url = req.regex_on_full_url;
    spec.ignore_query = req.ignore_query_parameters;
    spec.entire_domain = req.crawl_entire_domain;
    spec.subdomains = req.allow_subdomains;
    if let Some(depth) = req.max_discovery_depth {
        // The core refuses anything above its maximum.
        spec.max_depth = u8::try_from(depth).unwrap_or(u8::MAX);
    }
    if let Some(limit) = req.limit {
        spec.limit = limit;
    }
    spec.sitemap = match req.sitemap.as_deref() {
        None | Some("include") => SitemapMode::Include,
        Some("skip") => SitemapMode::Skip,
        Some("only") => SitemapMode::Only,
        Some(_) => return Err(bad("sitemap must be include, skip or only")),
    };
    if let Some(delay) = req.delay {
        if !delay.is_finite() || delay < 0.0 {
            return Err(bad("delay must be a number of seconds, 0 or more"));
        }
        // Truncation is fine: whole milliseconds, clamped first.
        spec.delay_ms = (delay * 1000.0).min(MAX_DELAY_MS) as u64;
    }
    let hook = webhook(req.webhook.as_ref())?;
    let id = st
        .engine
        .start_crawl(spec, hook, caller)
        .await
        .map_err(jobs_fail)?;
    started(st, base, id, Some("crawl"), None)
}

async fn start_batch(
    State(st): State<ApiState>,
    Who(caller): Who,
    Base(base): Base,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Fail> {
    let req: BatchScrapeRequestDto = decode(json_object(body)?)?;
    reject(&batch_ignored_and_rejected(&req).1)?;
    let (valid, invalid) = split_urls(&req.urls, req.ignore_invalid_urls, false)?;
    let urls = valid
        .iter()
        .map(|u| canonicalize(u).map_err(|_| internal()))
        .collect::<Result<Vec<_>, _>>()?;
    let mut spec = BatchSpec::new(urls);
    spec.scrape = job_scrape(req.scrape_options.as_ref(), &caller)?;
    let hook = webhook(req.webhook.as_ref())?;
    let id = st
        .engine
        .start_batch(spec, hook, &caller)
        .await
        .map_err(jobs_fail)?;
    Ok(Json(started(
        &st,
        &base,
        id,
        Some("batch/scrape"),
        Some(invalid),
    )?)
    .into_response())
}

async fn start_extract(
    State(st): State<ApiState>,
    Who(caller): Who,
    Base(base): Base,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Fail> {
    let req: ExtractRequestDto = decode(json_object(body)?)?;
    reject(&extract_ignored_and_rejected(&req).1)?;
    // Only the render mode of the scrape options applies to extraction.
    let render = job_scrape(req.scrape_options.as_ref(), &caller)?.render;
    let (valid, invalid) = split_urls(&req.urls, req.ignore_invalid_urls, true)?;
    let spec = ExtractJobSpec {
        request: ExtractRequest {
            targets: ExtractTargets::Urls(valid),
            schema: req.schema,
            instructions: req.prompt,
            selectors: BTreeMap::new(),
            render,
            include_subdomains: req.include_subdomains,
            use_sitemap: !req.ignore_sitemap,
            index: true,
            use_llm: true,
        },
        show_sources: req.show_sources,
    };
    let id = st
        .engine
        .start_extract(spec, &caller)
        .await
        .map_err(jobs_fail)?;
    Ok(Json(started(&st, &base, id, None, Some(invalid))?).into_response())
}

// ---- crawl and batch status ----

fn status_word(s: JobStatus) -> &'static str {
    match s {
        JobStatus::Queued | JobStatus::Running | JobStatus::Interrupted => "scraping",
        JobStatus::Completed => "completed",
        JobStatus::Failed => "failed",
        JobStatus::Cancelled => "cancelled",
    }
}

/// The status body, v2-shaped (shared with the v1 mapper, which trims it).
pub(crate) async fn status_json(
    st: &ApiState,
    id: &str,
    which: Which,
    query: Option<&str>,
    caller: &Caller,
    base: &str,
) -> Result<Value, Fail> {
    let row = load(st, id, which.kind(), caller).await?;
    let skip = skip_param(query)?;
    let page = st
        .engine
        .job_results(&row.id, skip, PAGE_ITEMS, PAGE_BYTES, caller)
        .await
        .map_err(jobs_fail)?;
    let c = row.counts;
    let dto = JobStatusDto {
        success: true,
        status: status_word(row.status).into(),
        // Failed items are not part of the job's answer; they are listed under /errors.
        total: u64::from(c.pending + c.running + c.done + c.skipped),
        completed: u64::from(c.done),
        credits_used: u64::from(c.done),
        // Firecrawl always sends `expiresAt` (24 h after creation); the SDKs require it.
        expires_at: iso(row.expires_at.unwrap_or(row.created_at + JOB_TTL_SECS)),
        created_at: iso(row.created_at),
        completed_at: row.finished_at.and_then(iso),
        duration: row
            .finished_at
            .map(|f| u64::try_from(f - row.created_at).unwrap_or(0)),
        next: None,
        data: None,
    };
    let mut v = serde_json::to_value(&dto).map_err(|_| internal())?;
    if let Value::Object(o) = &mut v {
        // Stored documents are already Firecrawl-shaped.
        let data = page.items.into_iter().filter_map(|i| i.result).collect();
        o.insert("data".into(), Value::Array(data));
        let next = page
            .next_skip
            .map(|n| format!("{}?skip={n}", link(base, which.path(), &row.id)));
        o.insert("next".into(), next.map_or(Value::Null, Value::String));
        // Additive, and only when there is something to say: how often restarts interrupted the
        // job and why it failed, since `status` alone cannot tell the two apart.
        if row.recoveries > 0 || row.error.is_some() || row.status == JobStatus::Interrupted {
            o.insert(
                "furrowly".into(),
                json!({
                    "state": row.status.as_str(),
                    "recoveries": row.recoveries,
                    "maxRecoveries": MAX_RECOVERIES,
                    "error": row.error.as_deref().map(cap),
                }),
            );
        }
    }
    sanitize_json(&mut v);
    Ok(v)
}

async fn crawl_status(
    State(st): State<ApiState>,
    Who(caller): Who,
    Base(base): Base,
    Path(id): Path<String>,
    RawQuery(q): RawQuery,
) -> Result<Response, Fail> {
    let v = status_json(&st, &id, Which::Crawl, q.as_deref(), &caller, &base).await?;
    Ok(untrusted(Json(v)))
}

async fn batch_status(
    State(st): State<ApiState>,
    Who(caller): Who,
    Base(base): Base,
    Path(id): Path<String>,
    RawQuery(q): RawQuery,
) -> Result<Response, Fail> {
    let v = status_json(&st, &id, Which::Batch, q.as_deref(), &caller, &base).await?;
    Ok(untrusted(Json(v)))
}

pub(crate) async fn cancel(
    st: &ApiState,
    id: &str,
    which: Which,
    caller: &Caller,
) -> Result<Response, Fail> {
    let row = load(st, id, which.kind(), caller).await?;
    let cancelled = st
        .engine
        .cancel_job(&row.id, caller)
        .await
        .map_err(jobs_fail)?;
    st.jobs_notify.notify_one();
    if cancelled {
        Ok(Json(json!({"status": "cancelled"})).into_response())
    } else {
        Err(Fail(StatusCode::CONFLICT, "job already finished".into()))
    }
}

async fn crawl_cancel(
    State(st): State<ApiState>,
    Who(caller): Who,
    Path(id): Path<String>,
) -> Result<Response, Fail> {
    cancel(&st, &id, Which::Crawl, &caller).await
}

async fn batch_cancel(
    State(st): State<ApiState>,
    Who(caller): Who,
    Path(id): Path<String>,
) -> Result<Response, Fail> {
    cancel(&st, &id, Which::Batch, &caller).await
}

pub(crate) async fn errors(
    st: ApiState,
    id: String,
    which: Which,
    caller: &Caller,
) -> Result<Response, Fail> {
    let row = load(&st, &id, which.kind(), caller).await?;
    let items = st
        .engine
        .job_errors(&row.id, caller)
        .await
        .map_err(jobs_fail)?;
    let (mut failed, mut robots) = (Vec::new(), Vec::new());
    for item in items {
        match (item.status, item.error.as_deref()) {
            (ItemStatus::Skipped, Some("robots.txt")) => {
                robots.push(item.url.to_string());
            }
            // A cancelled job skips its pending items without an error.
            (ItemStatus::Skipped, None) => {}
            // `id` and `timestamp` are required by the official SDK's error model; the failure
            // time is not stored per item, so the job's last update stands in.
            (_, error) => failed.push(json!({
                "id": item.seq.to_string(),
                "url": item.url.as_str(),
                "error": cap(error.unwrap_or("failed")),
                "timestamp": iso(row.updated_at),
            })),
        }
    }
    failed.truncate(MAX_LISTED);
    robots.truncate(MAX_LISTED);
    Ok(untrusted(Json(
        json!({"errors": failed, "robotsBlocked": robots}),
    )))
}

async fn crawl_errors(
    State(st): State<ApiState>,
    Who(caller): Who,
    Path(id): Path<String>,
) -> Result<Response, Fail> {
    errors(st, id, Which::Crawl, &caller).await
}

async fn batch_errors(
    State(st): State<ApiState>,
    Who(caller): Who,
    Path(id): Path<String>,
) -> Result<Response, Fail> {
    errors(st, id, Which::Batch, &caller).await
}

// ---- extract status ----

/// Provenance by field: `{field: [{layer, url, path, grounded}]}`.
fn sources(pages: &[PageExtraction]) -> Value {
    let mut out = Map::new();
    for p in pages.iter().flat_map(|p| &p.provenance) {
        let entry = json!({
            "layer": p.layer,
            "url": p.url.as_str(),
            "path": p.path,
            "grounded": p.grounded,
        });
        if let Value::Array(list) = out
            .entry(p.field.clone())
            .or_insert_with(|| Value::Array(Vec::new()))
        {
            list.push(entry);
        }
    }
    Value::Object(out)
}

async fn extract_status(
    State(st): State<ApiState>,
    Who(caller): Who,
    Path(id): Path<String>,
) -> Result<Response, Fail> {
    let row = load(&st, &id, JobKind::Extract, &caller).await?;
    let result = st
        .engine
        .extract_job_result(&row.id, &caller)
        .await
        .map_err(jobs_fail)?
        .ok_or_else(not_found)?;
    let spec: ExtractJobSpec =
        serde_json::from_value(row.request.clone()).map_err(|_| internal())?;
    let running = matches!(
        row.status,
        JobStatus::Queued | JobStatus::Running | JobStatus::Interrupted
    );
    let dto = ExtractStatusDto {
        success: true,
        status: match row.status {
            JobStatus::Queued | JobStatus::Running | JobStatus::Interrupted => "processing",
            JobStatus::Completed => "completed",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
        }
        .into(),
        data: (!running).then(|| result.data.clone()),
        expires_at: iso(row.expires_at.unwrap_or(row.created_at + JOB_TTL_SECS)),
        sources: (!running && spec.show_sources).then(|| sources(&result.pages)),
    };
    let mut v = serde_json::to_value(&dto).map_err(|_| internal())?;
    if let Value::Object(o) = &mut v {
        let texts =
            |list: &[String]| -> Vec<String> { list.iter().take(20).map(|s| cap(s)).collect() };
        o.insert(
            "furrowly".into(),
            json!({
                "valid": result.valid,
                "errors": texts(&result.errors),
                "notices": texts(&result.notices),
                "untrusted": result.untrusted,
            }),
        );
    }
    sanitize_json(&mut v);
    let body = serde_json::to_vec(&v).map_err(|_| internal())?;
    if body.len() > PAGE_BYTES {
        return Err(Fail(
            StatusCode::INTERNAL_SERVER_ERROR,
            "result is too large to return".into(),
        ));
    }
    Ok(untrusted(Json(v)))
}
