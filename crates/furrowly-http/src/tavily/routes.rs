//! Tavily-compatible `POST /search` and `POST /extract`.
//!
//! Request bodies are hostile: every error is a short fixed or `public_message` text in the
//! Tavily shape, and page text only ever travels inside JSON fields.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::extract::rejection::BytesRejection;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use chrono::{DateTime, SecondsFormat};
use furrowly_core::browser::BrowserError;
use furrowly_core::chunk::chunk;
use furrowly_core::engine::{
    Engine, EngineError, Mode, PassageSearchRequest, RERANK_MISSING, SearchRequest, public_notice,
};
use furrowly_core::extract::strip_markdown;
use furrowly_core::fetch::FetchError;
use furrowly_core::filters::FilterError;
use furrowly_core::research::sanitize;
use furrowly_core::scrape::{RenderMode, ScrapeOptions, ScrapeOutput};
use furrowly_core::status::{DEADLINE_NOTICE, ScrapeStatus, within};
use furrowly_core::team::restrict_scrape;
use furrowly_core::urlnorm::Url;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::task::{JoinError, JoinSet};

use super::dto::{
    TavilyExtractDto, TavilyExtractResponse, TavilyExtracted, TavilyFailed, TavilyResult,
    TavilySearchDto, TavilySearchResponse, answer_depth, extract_ignored, search_ignored,
    to_filters,
};
use crate::firecrawl::v2::untrusted;
use crate::team::Who;
use crate::{ApiState, Family, error_response};

const MAX_RESULTS: u32 = 20;
const MAX_CHUNKS_PER_SOURCE: u32 = 5;
const MAX_URLS: usize = 20;
const MAX_TIMEOUT_SECS: f64 = 60.0;
const RAW_CONCURRENCY: usize = 4;
const MAX_ECHO: usize = 200;
const MAX_QUERY_CHARS: usize = 512;
const MAX_QUERY_TERMS: usize = 64;
const MAX_IGNORED_HEADER: usize = 512;

pub fn routes() -> Router<ApiState> {
    Router::new()
        .route("/search", post(search))
        .route("/extract", post(extract))
}

/// A Tavily-shaped error: `{"detail":{"error":…}}`, or a 422 `{"detail":[…]}` list.
enum Error {
    Simple(StatusCode, String),
    Validation(Vec<Value>),
}

impl Error {
    fn bad(msg: impl Into<String>) -> Self {
        Self::Simple(StatusCode::BAD_REQUEST, msg.into())
    }

    fn body(msg: impl Into<String>) -> Self {
        Self::Validation(vec![json!({"loc": ["body"], "msg": msg.into()})])
    }

    fn invalid(field: &str, msg: impl Into<String>) -> Self {
        Self::Validation(vec![json!({"loc": ["body", field], "msg": msg.into()})])
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        match self {
            Error::Simple(status, msg) => error_response(Family::Tavily, status, &msg),
            Error::Validation(detail) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(json!({ "detail": detail })),
            )
                .into_response(),
        }
    }
}

/// 400 for caller mistakes, 502 for fetch failures, 500 otherwise; text is always public,
/// and for a `remote` (team key) caller never names the exclusion list.
fn engine_error(e: &EngineError, remote: bool) -> Error {
    let status = match e {
        EngineError::Url(_)
        | EngineError::Refused(_)
        | EngineError::Unsupported(_)
        | EngineError::InvalidFilter(_)
        | EngineError::Shape(_)
        | EngineError::Extract(_)
        | EngineError::Fetch(FetchError::Blocked(_))
        | EngineError::Browser(
            BrowserError::BadProfileName
            | BrowserError::NamedProfileDevToolsRefused
            | BrowserError::UnknownProfile
            | BrowserError::Blocked(_)
            | BrowserError::Refused(_)
            | BrowserError::ProfileInUse(_),
        ) => StatusCode::BAD_REQUEST,
        EngineError::Fetch(_) => StatusCode::BAD_GATEWAY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    Error::Simple(status, e.public_message_for(remote))
}

fn filter_error(e: &FilterError) -> Error {
    let field = match e {
        FilterError::BadLanguage(_) => "language",
        FilterError::BadCountry(_) => "country",
        FilterError::BadDomain(_) | FilterError::TooManyDomains => "domains",
        FilterError::BadRange => "start_date",
        FilterError::BadRecency | FilterError::RecencyAndRange => "time_range",
    };
    Error::invalid(field, e.to_string())
}

fn decode<T: DeserializeOwned>(body: Result<Bytes, BytesRejection>) -> Result<T, Error> {
    let bytes = body.map_err(|r| Error::Simple(r.status(), "request body rejected".into()))?;
    let value = serde_json::from_slice::<Value>(&bytes)
        .map_err(|_| Error::body("request body is not valid JSON"))?;
    if !value.is_object() {
        return Err(Error::body("request body must be a JSON object"));
    }
    serde_json::from_value(value).map_err(|e| {
        let text = e.to_string();
        let missing = text
            .split_once("missing field `")
            .and_then(|(_, rest)| rest.split_once('`'))
            .map(|(field, _)| field.to_owned());
        let text: String = text.chars().take(MAX_ECHO).collect();
        match missing {
            Some(field) => Error::invalid(&field, format!("invalid request: {text}")),
            None => Error::body(format!("invalid request: {text}")),
        }
    })
}

fn validate_search(d: &TavilySearchDto) -> Result<(), Error> {
    if d.query.trim().is_empty() {
        return Err(Error::invalid("query", "query must not be empty"));
    }
    validate_query(Some(&d.query))?;
    if d.max_results > MAX_RESULTS {
        return Err(Error::invalid(
            "max_results",
            format!("max_results must be between 0 and {MAX_RESULTS}"),
        ));
    }
    if !(1..=MAX_CHUNKS_PER_SOURCE).contains(&d.chunks_per_source) {
        return Err(Error::invalid(
            "chunks_per_source",
            format!("chunks_per_source must be between 1 and {MAX_CHUNKS_PER_SOURCE}"),
        ));
    }
    Ok(())
}

/// `/search`'s `timeout` (seconds): a number is clamped to 1..=[`MAX_TIMEOUT_SECS`]; anything
/// else is ignored (named by [`search_ignored`]), so no value `/search` accepted before D2 is
/// refused now.
fn search_timeout(timeout: &Value) -> Option<f64> {
    timeout
        .as_f64()
        .filter(|t| t.is_finite())
        .map(|t| t.clamp(1.0, MAX_TIMEOUT_SECS))
}

/// `timeout` (seconds), when given, must be within 1..=[`MAX_TIMEOUT_SECS`].
fn validate_timeout(timeout: Option<f64>) -> Result<(), Error> {
    if let Some(timeout) = timeout
        && !(1.0..=MAX_TIMEOUT_SECS).contains(&timeout)
    {
        return Err(Error::invalid(
            "timeout",
            format!("timeout must be between 1 and {MAX_TIMEOUT_SECS} seconds"),
        ));
    }
    Ok(())
}

/// When a request's `timeout` (seconds, already validated) ends, counted from `started`.
fn deadline(started: Instant, timeout: Option<f64>) -> Option<tokio::time::Instant> {
    timeout.map(|t| tokio::time::Instant::from_std(started) + Duration::from_secs_f64(t))
}

fn validate_query(query: Option<&str>) -> Result<(), Error> {
    if query.is_some_and(|q| q.chars().count() > MAX_QUERY_CHARS) {
        return Err(Error::invalid(
            "query",
            format!("query must be at most {MAX_QUERY_CHARS} characters"),
        ));
    }
    Ok(())
}

fn validate_extract(d: &TavilyExtractDto) -> Result<(), Error> {
    validate_query(d.query.as_deref())?;
    if !(1..=MAX_CHUNKS_PER_SOURCE).contains(&d.chunks_per_source) {
        return Err(Error::invalid(
            "chunks_per_source",
            format!("chunks_per_source must be between 1 and {MAX_CHUNKS_PER_SOURCE}"),
        ));
    }
    if !matches!(d.extract_depth.as_str(), "basic" | "advanced") {
        return Err(Error::invalid(
            "extract_depth",
            "extract_depth must be basic or advanced",
        ));
    }
    if !matches!(d.format.as_str(), "markdown" | "text") {
        return Err(Error::invalid("format", "format must be markdown or text"));
    }
    validate_timeout(d.timeout)
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn today() -> chrono::NaiveDate {
    DateTime::from_timestamp(now_secs(), 0)
        .unwrap_or_default()
        .date_naive()
}

/// UUID v4: clients parse it, and a random source failure keeps the shape.
fn request_id() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        bytes.copy_from_slice(&nanos.to_be_bytes());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut id = String::with_capacity(36);
    for (i, byte) in bytes.iter().enumerate() {
        if matches!(i, 4 | 6 | 8 | 10) {
            id.push('-');
        }
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

fn favicon(url: &Url) -> Option<String> {
    url.host_str()
        .map(|host| format!("https://{host}/favicon.ico"))
}

/// Most bytes of the `X-Furrowly-Notices` value.
const MAX_NOTICES_HEADER: usize = 512;

/// `X-Furrowly-Notices`: why a result list may be short or empty (a provider that failed, a
/// filter it could not apply). The notices are fixed vocabulary; anything outside printable
/// ASCII is still replaced and the value capped, so no text can break or flood the header.
/// A browser notice quotes the URL a page asked for; a header is unlabelled, so it says only
/// that something was blocked. Any other URL a notice holds is redacted too.
fn with_notices(response: Response, notices: &[String]) -> Response {
    let mut public: Vec<String> = Vec::new();
    for notice in notices {
        let notice = public_notice(notice);
        if !public.contains(&notice) {
            public.push(notice);
        }
    }
    let text: String = public
        .join("; ")
        .chars()
        .map(|c| if c.is_ascii_graphic() { c } else { ' ' })
        .take(MAX_NOTICES_HEADER)
        .collect();
    let mut response = response;
    if !text.trim().is_empty()
        && let Ok(value) = HeaderValue::from_str(&text)
    {
        response.headers_mut().insert("x-furrowly-notices", value);
    }
    response
}

fn with_ignored(response: Response, names: &[String]) -> Response {
    let mut response = response;
    let text: String = names
        .join(", ")
        .chars()
        .map(|c| if c.is_ascii_graphic() { c } else { ' ' })
        .take(MAX_IGNORED_HEADER)
        .collect();
    if !text.trim().is_empty()
        && let Ok(value) = HeaderValue::from_str(&text)
    {
        response.headers_mut().insert("x-furrowly-ignored", value);
    }
    response
}

fn raw_mode(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(true) => Some(false),
        Value::String(s) if s.eq_ignore_ascii_case("text") => Some(true),
        Value::String(s)
            if s.eq_ignore_ascii_case("markdown") || s.eq_ignore_ascii_case("true") =>
        {
            Some(false)
        }
        _ => None,
    }
}

async fn search(
    State(st): State<ApiState>,
    Who(caller): Who,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Error> {
    let started = Instant::now();
    // Every page this route fetches (raw content, answer sources) stores only for a caller
    // that may write to the shared index.
    let index = caller.may_index();
    let dto: TavilySearchDto = decode(body)?;
    validate_search(&dto)?;
    let mut ignored = search_ignored(&dto);
    let filters = to_filters(&dto, today()).map_err(|e| filter_error(&e))?;
    let query = dto.query.trim().to_owned();
    // `timeout` bounds every step together; a step it cuts is dropped (cancelled), what
    // finished is returned and the notices header says so.
    let deadline = deadline(started, search_timeout(&dto.timeout));
    let mut late = false;

    let (results, mut notices) = if dto.max_results == 0 {
        (Vec::new(), Vec::new())
    } else {
        let search = if dto.exact_match {
            format!("\"{query}\"")
        } else {
            query.clone()
        };
        let found = st.engine.search(
            SearchRequest::new(&search, Mode::Hybrid, dto.max_results as usize)
                .with_filters(&filters)
                .with_discovery(index)
                .with_tracking(index),
        );
        match within(deadline, found).await {
            Some(found) => {
                let found = found.map_err(|e| engine_error(&e, caller.remote))?;
                (found.results, found.notices)
            }
            None => {
                late = true;
                (Vec::new(), Vec::new())
            }
        }
    };

    let chunks = dto.chunks_per_source as usize;
    let mut passages: HashMap<String, Vec<String>> = HashMap::new();
    let found = if results.is_empty() {
        None
    } else {
        let search = st.engine.search_passages(
            PassageSearchRequest::new(&query, results.len() * chunks * 300, results.len() * chunks)
                .with_tracking(index),
        );
        let found = within(deadline, search).await;
        late |= found.is_none();
        found
    };
    if let Some(Ok(found)) = found {
        if let Some(notice) = found.notice {
            // Said once per process: with the model missing every call would repeat it.
            static MISSING_SAID: AtomicBool = AtomicBool::new(false);
            if notice != RERANK_MISSING || !MISSING_SAID.swap(true, Ordering::Relaxed) {
                eprintln!("furrowly: {notice}");
            }
        }
        for hit in found.hits {
            passages
                .entry(hit.url.to_string())
                .or_default()
                .push(hit.text);
        }
    }

    let mut out: Vec<TavilyResult> = results
        .iter()
        .enumerate()
        .map(|(rank, r)| TavilyResult {
            title: sanitize(&r.title),
            url: r.url.to_string(),
            content: passages
                .get(r.url.as_str())
                .map(|texts| {
                    texts
                        .iter()
                        .take(chunks)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(" [...] ")
                })
                .filter(|text| !text.is_empty())
                .map_or_else(|| sanitize(&r.snippet), |text| sanitize(&text)),
            // Reciprocals of the 1-based rank: 1.0 for the best result, falling from there.
            score: 1.0 / (rank as f64 + 1.0),
            raw_content: None,
            published_date: dto
                .include_published_date
                .then(|| {
                    r.published_at
                        .and_then(|at| DateTime::from_timestamp(at, 0))
                        .map(|at| at.to_rfc3339_opts(SecondsFormat::Secs, true))
                })
                .flatten(),
            favicon: dto.include_favicon.then(|| favicon(&r.url)).flatten(),
        })
        .collect();

    if let Some(text) = raw_mode(&dto.include_raw_content) {
        let urls = results
            .iter()
            .map(|r| r.url.to_string())
            .collect::<Vec<_>>();
        late |= !fill_raw(st.engine.clone(), urls, &mut out, (text, index), deadline).await;
    }

    // Nothing reaches the LLM unless the body asked for an answer and `llm.base_url` is set.
    let mut answer = None;
    if let Some(depth) = answer_depth(&dto.include_answer) {
        // An advanced answer fetches the top pages again even when `include_raw_content`
        // already did; accepted, not deduplicated.
        let answered = within(deadline, st.engine.answer(&query, &results, depth, index)).await;
        late |= answered.is_none();
        let (found, answer_notices) = answered
            .unwrap_or_else(|| Ok((None, vec![format!("answer skipped: {DEADLINE_NOTICE}")])))
            .unwrap_or_else(|e| {
                (
                    None,
                    vec![format!(
                        "answer skipped: {}",
                        e.public_message_for(caller.remote)
                    )],
                )
            });
        notices.extend(answer_notices);
        answer = found.map(|a| sanitize(&a.text));
        if answer.is_none() {
            ignored.push("include_answer".to_owned());
            ignored.sort();
        }
    }
    if late {
        notices.push(DEADLINE_NOTICE.to_owned());
    }
    let body = TavilySearchResponse {
        query: dto.query.clone(),
        images: Vec::new(),
        results: out,
        response_time: started.elapsed().as_secs_f64(),
        request_id: request_id(),
        usage: dto.include_usage.then(|| json!({"credits": 0})),
        answer,
    };
    Ok(with_notices(
        with_ignored(untrusted(Json(body)), &ignored),
        &notices,
    ))
}

/// Fetches the top results through `scrape`, at most [`RAW_CONCURRENCY`] at a time;
/// a failed fetch leaves `raw_content` absent. Returns false when `deadline` passed first:
/// the fetches still running are cancelled and their `raw_content` stays absent.
async fn fill_raw(
    engine: Arc<Engine>,
    urls: Vec<String>,
    out: &mut [TavilyResult],
    (text, index): (bool, bool),
    deadline: Option<tokio::time::Instant>,
) -> bool {
    let opts = ScrapeOptions {
        render: RenderMode::Never,
        index,
        ..ScrapeOptions::default()
    };
    let put =
        |out: &mut [TavilyResult],
         joined: Result<(usize, Result<ScrapeOutput, EngineError>), JoinError>| {
            if let Ok((index, Ok(page))) = joined {
                out[index].raw_content = Some(sanitize(&if text {
                    strip_markdown(&page.markdown)
                } else {
                    page.markdown
                }));
            }
        };
    let mut set = JoinSet::new();
    let mut next = 0;
    while next < urls.len() || !set.is_empty() {
        while next < urls.len() && set.len() < RAW_CONCURRENCY {
            let (engine, url, opts) = (engine.clone(), urls[next].clone(), opts.clone());
            let index = next;
            set.spawn(async move { (index, engine.scrape_until(&url, &opts, deadline).await) });
            next += 1;
        }
        let Some(joined) = within(deadline, set.join_next()).await else {
            // Keep fetches already finished but not yet joined; dropping the set then
            // aborts the ones still running.
            while let Some(joined) = set.try_join_next() {
                put(out, joined);
            }
            return false;
        };
        let Some(joined) = joined else {
            break;
        };
        put(out, joined);
    }
    true
}

async fn extract(
    State(st): State<ApiState>,
    Who(caller): Who,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Error> {
    let started = Instant::now();
    let dto: TavilyExtractDto = decode(body)?;
    let urls = dto.urls.clone().into_vec();
    if urls.is_empty() || urls.len() > MAX_URLS {
        return Err(Error::bad(format!(
            "urls must contain between 1 and {MAX_URLS} URLs"
        )));
    }
    validate_extract(&dto)?;
    let ignored = extract_ignored(&dto);

    let mut opts = ScrapeOptions {
        render: if dto.extract_depth == "advanced" {
            RenderMode::Auto
        } else {
            RenderMode::Never
        },
        timeout: dto
            .timeout
            .map_or(Duration::from_secs(30), Duration::from_secs_f64),
        ..ScrapeOptions::default()
    };
    restrict_scrape(&caller, &mut opts).map_err(Error::bad)?;
    // `timeout` also bounds the whole request: URLs not done by then are reported in
    // `failed_results` as `budget_exhausted`.
    let (pages, late) = scrape_all(
        st.engine.clone(),
        urls.clone(),
        opts,
        deadline(started, dto.timeout),
    )
    .await;
    let chunks = dto.chunks_per_source as usize;
    let query = dto
        .query
        .as_deref()
        .map(str::trim)
        .filter(|q| !q.is_empty());

    let mut results = Vec::new();
    let mut failed = Vec::new();
    let mut notices: Vec<String> = Vec::new();
    for (index, page) in pages.into_iter().enumerate() {
        match page {
            Some(Ok(page)) => {
                for notice in &page.notices {
                    if !notices.contains(notice) {
                        notices.push(notice.clone());
                    }
                }
                let text = sanitize(&if dto.format == "text" {
                    strip_markdown(&page.markdown)
                } else {
                    page.markdown
                });
                let raw_content = match query {
                    Some(query) => {
                        let (text, query) = (text.clone(), query.to_owned());
                        tokio::task::spawn_blocking(move || rank_chunks(&text, &query, chunks))
                            .await
                            .map_err(|_| {
                                Error::Simple(
                                    StatusCode::INTERNAL_SERVER_ERROR,
                                    "ranking failed".to_owned(),
                                )
                            })?
                    }
                    None => text,
                };
                results.push(TavilyExtracted {
                    url: urls[index].clone(),
                    raw_content,
                    images: Vec::new(),
                    favicon: dto
                        .include_favicon
                        .then(|| favicon(&page.final_url))
                        .flatten(),
                });
            }
            Some(Err(e)) => {
                let info = furrowly_core::status::status_of_error(&e);
                failed.push(TavilyFailed {
                    url: urls[index].clone(),
                    error: e.public_message_for(caller.remote),
                    status: Some(info.status.as_str().to_owned()),
                    retryable: Some(info.retryable),
                });
            }
            None if late => failed.push(TavilyFailed {
                url: urls[index].clone(),
                error: "deadline reached before this page was fetched".to_owned(),
                status: Some(ScrapeStatus::BudgetExhausted.as_str().to_owned()),
                retryable: Some(ScrapeStatus::BudgetExhausted.retryable()),
            }),
            None => failed.push(TavilyFailed {
                url: urls[index].clone(),
                error: "internal error".to_owned(),
                status: None,
                retryable: None,
            }),
        }
    }
    if late {
        notices.push(DEADLINE_NOTICE.to_owned());
    }

    let body = TavilyExtractResponse {
        results,
        failed_results: failed,
        response_time: started.elapsed().as_secs_f64(),
        request_id: request_id(),
        usage: dto.include_usage.then(|| json!({"credits": 0})),
    };
    Ok(with_notices(
        with_ignored(untrusted(Json(body)), &ignored),
        &notices,
    ))
}

/// Scrapes every URL, at most [`RAW_CONCURRENCY`] at a time, keeping input order. When
/// `deadline` passes first, the scrapes still running are cancelled, their slots stay `None`
/// and the flag is true.
async fn scrape_all(
    engine: Arc<Engine>,
    urls: Vec<String>,
    opts: ScrapeOptions,
    deadline: Option<tokio::time::Instant>,
) -> (Vec<Option<Result<ScrapeOutput, EngineError>>>, bool) {
    let mut slots: Vec<Option<Result<ScrapeOutput, EngineError>>> =
        urls.iter().map(|_| None).collect();
    let mut set = JoinSet::new();
    let mut next = 0;
    while next < urls.len() || !set.is_empty() {
        while next < urls.len() && set.len() < RAW_CONCURRENCY {
            let (engine, url, opts) = (engine.clone(), urls[next].clone(), opts.clone());
            let index = next;
            set.spawn(async move { (index, engine.scrape_until(&url, &opts, deadline).await) });
            next += 1;
        }
        let Some(joined) = within(deadline, set.join_next()).await else {
            // Keep scrapes already finished but not yet joined; dropping the set then
            // aborts the ones still running.
            while let Some(joined) = set.try_join_next() {
                if let Ok((index, result)) = joined {
                    slots[index] = Some(result);
                }
            }
            return (slots, true);
        };
        let Some(joined) = joined else {
            break;
        };
        if let Ok((index, result)) = joined {
            slots[index] = Some(result);
        }
    }
    (slots, false)
}

/// Up to `max` passages, best query-term overlap first; ties keep page order.
fn rank_chunks(text: &str, query: &str, max: usize) -> String {
    let mut terms: Vec<String> = Vec::new();
    for term in query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|term| !term.is_empty())
        .map(str::to_lowercase)
    {
        if terms.len() >= MAX_QUERY_TERMS {
            break;
        }
        if !terms.contains(&term) {
            terms.push(term);
        }
    }
    let mut ranked: Vec<(usize, usize, String)> = chunk(text)
        .into_iter()
        .enumerate()
        .map(|(index, text)| {
            let lower = text.to_lowercase();
            let hits = terms
                .iter()
                .filter(|term| lower.contains(term.as_str()))
                .count();
            (hits, index, text)
        })
        .collect();
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    ranked.truncate(max);
    ranked
        .into_iter()
        .map(|(_, _, text)| text)
        .collect::<Vec<_>>()
        .join(" [...] ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_length_is_capped_and_ignored_header_is_sanitized() {
        assert!(validate_query(Some(&"a".repeat(MAX_QUERY_CHARS))).is_ok());
        assert!(validate_query(Some(&"a".repeat(MAX_QUERY_CHARS + 1))).is_err());
        let response = Response::default();
        let response = with_ignored(response, &["a\nb".to_owned()]);
        assert_eq!(response.headers()["x-furrowly-ignored"], "a b");
    }

    #[test]
    fn notices_header_holds_no_page_chosen_url() {
        let notices = [
            "blocked request to http://10.0.0.1/secret?k=v (private or local address)".to_owned(),
            "blocked request to http://evil.example/\u{7}x (scheme)".to_owned(),
            "searxng: rate limited".to_owned(),
            "render failed: blocked: navigation to https://evil.example/a was blocked".to_owned(),
            "\u{1b}[31m\n".repeat(400),
        ];
        let resp = with_notices(Response::default(), &notices);
        let value = resp.headers()["x-furrowly-notices"].to_str().unwrap();
        assert!(
            value.len() <= MAX_NOTICES_HEADER && value.is_ascii(),
            "{value}"
        );
        assert!(
            !value.contains("10.0.0.1") && !value.contains("evil.example"),
            "{value}"
        );
        assert_eq!(
            value
                .matches("the page made a request that was blocked")
                .count(),
            1
        );
        assert!(value.contains("searxng: rate limited"), "{value}");
    }
}
