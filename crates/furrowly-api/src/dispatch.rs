//! The API v1 method table: parses params into the protocol types, calls the engine and maps
//! results and errors.
//!
//! Page titles, snippets and markdown are untrusted text that passes through as data and is
//! never interpreted here. No error text comes from `Display` or `Debug` of an internal error:
//! it is `EngineError::public_message()` or a fixed string. API keys never reach a result.

use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::engine::{DomainStats, Engine, EngineError, IndexOutcome as CoreOutcome, Mode};
use furrowly_core::feedback::Vote as CoreVote;
use furrowly_core::frontier::QueuedUrl;
use furrowly_core::governor::ProcessSampler;
use furrowly_core::merge::{Origin, SearchResult};
use furrowly_core::render::markdown_to_safe_html;
use furrowly_core::settings::{BUDGET_OPTIONS, SettingsPatch};
use furrowly_core::store::{ClearScope, DocRecord};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::task::JoinHandle;

use crate::proto::{
    ApiMode, ClearParams, ClearResultDto, DOMAINS_LIMIT_MAX, DomainDto, DomainsParams, Empty,
    FeedbackParams, HISTORY_LIMIT_MAX, HistoryEntryDto, HistoryParams, HttpStatusDto, IndexOutcome,
    IndexOutcomeDto, IndexStatusDto, OriginDto, PageDto, PageFormat, PageParams, PageSource,
    PinDto, ProviderDto, QUEUE_LIMIT_MAX, QueueItemDto, QueueParams, QueueState, ResourcesDto,
    RpcError, SEARCH_LIMIT_MAX, SearchParams, SearchResponseDto, SearchResultDto, SettingsDto,
    SettingsPatchDto, TokenDto, UrlParams, Vote, code, method,
};
use crate::session::Handler;
use crate::transport::Activity;

/// Largest page markdown sent in one response; a longer page is cut and flagged `truncated`.
pub const MAX_PAGE_MARKDOWN: usize = 2 * 1024 * 1024;
/// The most a `page.get` result may take as JSON text (markdown plus html, escapes counted),
/// well under the 8 MiB response frame so a hostile page cannot turn into `-32603`.
const PAGE_JSON_BUDGET: usize = 7 * 1024 * 1024;
/// Pins listed by `pins.list`.
const PINS_LIMIT: usize = 200;
/// Longest error or skip text relayed from the engine or from the HTTP listener.
const MAX_TEXT: usize = 200;
/// Capabilities this core advertises; each only when its method table is present.
const CAPABILITIES: [&str; 3] = ["pins", "crawl_queue", "resources_live"];

/// What the core's HTTP listener is doing, reported by `resources.get`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpStatus {
    pub listening: bool,
    pub port: u16,
    pub error: Option<String>,
}

/// The API token behind `http.token` and `http.rotate_token`. The implementation owns where
/// the token lives and keeps the HTTP listener's copy in step; it must never log a token.
pub trait TokenProvider: Send + Sync + 'static {
    fn get(&self) -> String;
    /// Replaces the token and returns the new one.
    fn rotate(&self) -> io::Result<String>;
}

/// Everything the method table needs from the running core.
#[derive(Clone)]
pub struct ServerContext {
    pub engine: Arc<Engine>,
    pub data_dir: PathBuf,
    pub http_status: Arc<RwLock<HttpStatus>>,
    pub token: Arc<dyn TokenProvider>,
    pub activity: Arc<Activity>,
    pub sampler: Arc<Mutex<ProcessSampler>>,
    /// `http_enabled` as last saved: `settings.update` sends a change here and the core starts
    /// or stops its HTTP listener and job runner to match.
    pub http_enabled: Arc<tokio::sync::watch::Sender<bool>>,
}

struct Inner {
    ctx: ServerContext,
    caps: Vec<&'static str>,
}

/// Answers every API method for one core; shared by all connections.
pub struct Dispatcher {
    inner: Arc<Inner>,
}

impl Dispatcher {
    pub fn new(ctx: ServerContext) -> Self {
        Dispatcher {
            inner: Arc::new(Inner {
                ctx,
                caps: CAPABILITIES.to_vec(),
            }),
        }
    }

    /// Advertises and serves only these capabilities, for a core built without some of them;
    /// a method that needs another answers `-32004`.
    #[must_use]
    pub fn with_capabilities(self, caps: Vec<&'static str>) -> Self {
        Dispatcher {
            inner: Arc::new(Inner {
                ctx: self.inner.ctx.clone(),
                caps,
            }),
        }
    }
}

impl Handler for Dispatcher {
    async fn handle(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        let inner = self.inner.clone();
        let method = method.to_owned();
        guarded(async move { call(&inner, &method, params).await }).await
    }

    fn capabilities(&self) -> Vec<String> {
        self.inner.caps.iter().map(|c| (*c).to_owned()).collect()
    }
}

/// Aborts the task when the request is dropped (timeout or closed connection).
struct AbortOnDrop(JoinHandle<Result<Value, RpcError>>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Runs `work` in its own task so a panic becomes an internal error response instead of a
/// request that never answers.
async fn guarded(
    work: impl Future<Output = Result<Value, RpcError>> + Send + 'static,
) -> Result<Value, RpcError> {
    let mut task = AbortOnDrop(tokio::spawn(work));
    match (&mut task.0).await {
        Ok(out) => out,
        Err(_) => Err(internal()),
    }
}

// Errors --------------------------------------------------------------------

fn rpc(code: i32, message: &str) -> RpcError {
    RpcError {
        code,
        message: message.to_owned(),
        data: None,
    }
}

fn internal() -> RpcError {
    rpc(code::INTERNAL, "internal error")
}

fn invalid_params() -> RpcError {
    rpc(code::INVALID_PARAMS, "Invalid params")
}

fn unavailable() -> RpcError {
    rpc(code::UNAVAILABLE, "Not available in this core")
}

/// Bad input is `-32602`, a failure reaching the web `-32007`, anything else `-32603`. The
/// message is always the public form.
fn engine_error(error: EngineError) -> RpcError {
    let kind = match &error {
        EngineError::Url(_)
        | EngineError::Refused(_)
        | EngineError::Settings(_)
        | EngineError::Domain(_)
        | EngineError::InvalidFilter(_) => code::INVALID_PARAMS,
        EngineError::Fetch(_) => code::UPSTREAM,
        _ => code::INTERNAL,
    };
    rpc(kind, &error.public_message())
}

/// Control characters out, length capped: for text that is not ours (skip reasons, bind errors).
fn clean(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(MAX_TEXT)
        .collect()
}

fn parse<T: DeserializeOwned>(params: Value) -> Result<T, RpcError> {
    serde_json::from_value(params).map_err(|_| invalid_params())
}

fn reply<T: Serialize>(value: T) -> Result<Value, RpcError> {
    serde_json::to_value(value).map_err(|_| internal())
}

fn limit(asked: u32, max: u32) -> usize {
    asked.clamp(1, max) as usize
}

// Conversions ---------------------------------------------------------------

impl From<ApiMode> for Mode {
    fn from(mode: ApiMode) -> Mode {
        match mode {
            ApiMode::Hybrid => Mode::Hybrid,
            ApiMode::Live => Mode::Live,
            ApiMode::Local => Mode::Local,
            ApiMode::Offline => Mode::Offline,
        }
    }
}

impl From<Vote> for CoreVote {
    fn from(vote: Vote) -> CoreVote {
        match vote {
            Vote::Up => CoreVote::Up,
            Vote::Down => CoreVote::Down,
        }
    }
}

impl From<CoreVote> for Vote {
    fn from(vote: CoreVote) -> Vote {
        match vote {
            CoreVote::Up => Vote::Up,
            CoreVote::Down => Vote::Down,
        }
    }
}

impl From<&SearchResult> for SearchResultDto {
    fn from(r: &SearchResult) -> Self {
        SearchResultDto {
            url: r.url.to_string(),
            title: r.title.clone(),
            snippet: r.snippet.clone(),
            origin: match r.origin {
                Origin::Live { provider } => OriginDto::Live {
                    provider: provider.to_owned(),
                },
                Origin::Local => OriginDto::Local,
                Origin::Both { provider } => OriginDto::Both {
                    provider: provider.to_owned(),
                },
            },
            fetched_at: r.fetched_at,
            vote: r.vote.map(Vote::from),
        }
    }
}

impl From<&DomainStats> for DomainDto {
    fn from(d: &DomainStats) -> Self {
        DomainDto {
            domain: d.host.clone(),
            documents: d.documents,
            bytes: d.bytes,
            last_fetched: d.last_fetched,
        }
    }
}

impl From<&DocRecord> for PinDto {
    fn from(d: &DocRecord) -> Self {
        PinDto {
            url: d.url.to_string(),
            title: d.title.clone(),
            fetched_at: d.fetched_at,
        }
    }
}

impl From<&QueuedUrl> for QueueItemDto {
    fn from(q: &QueuedUrl) -> Self {
        let state = if q.leased {
            QueueState::Running
        } else if q.attempts > 0 {
            QueueState::Failed
        } else {
            QueueState::Queued
        };
        QueueItemDto {
            url: q.url.to_string(),
            state,
            enqueued_at: q.added_at,
        }
    }
}

impl From<&HttpStatus> for HttpStatusDto {
    fn from(s: &HttpStatus) -> Self {
        HttpStatusDto {
            listening: s.listening,
            port: s.port,
            error: s.error.as_deref().map(clean),
        }
    }
}

impl SettingsDto {
    /// The settings as the API shows them. A provider reports whether its key is set, never
    /// the key; `crawl_allowlist` is the approved domains.
    pub fn from_config(config: &Config, crawl_allowlist: Vec<String>) -> Self {
        let providers = config
            .providers
            .iter()
            .map(|p| match p {
                ProviderConfig::Searxng { base_url } => ProviderDto::Searxng {
                    base_url: furrowly_core::settings::redact_url(base_url),
                },
                ProviderConfig::Brave { api_key } => ProviderDto::Brave {
                    key_set: !api_key.is_empty(),
                },
                ProviderConfig::Tavily { api_key } => ProviderDto::Tavily {
                    key_set: !api_key.is_empty(),
                },
                ProviderConfig::Marginalia { api_key, .. } => ProviderDto::Marginalia {
                    key_set: api_key.as_ref().is_some_and(|key| !key.is_empty()),
                },
            })
            .collect();
        SettingsDto {
            providers,
            storage_budget_bytes: config.storage_budget_bytes,
            budget_options: BUDGET_OPTIONS.to_vec(),
            crawl_allowlist,
            record_history: config.record_history,
            browsing_integration: config.browsing_integration,
            http_enabled: config.http_enabled,
            http_port: config.api.port,
        }
    }
}

fn outcome(outcome: &CoreOutcome) -> IndexOutcomeDto {
    match outcome {
        CoreOutcome::Indexed => IndexOutcomeDto {
            outcome: IndexOutcome::Indexed,
            reason: None,
        },
        CoreOutcome::Skipped(reason) => IndexOutcomeDto {
            outcome: IndexOutcome::Skipped,
            reason: Some(clean(reason)),
        },
        CoreOutcome::Disabled => IndexOutcomeDto {
            outcome: IndexOutcome::Disabled,
            reason: None,
        },
    }
}

/// Cuts `text` to at most `max` bytes on a character boundary; true when it cut.
fn truncate_at(text: &mut String, max: usize) -> bool {
    if text.len() <= max {
        return false;
    }
    let mut cut = max;
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    text.truncate(cut);
    true
}

/// Bytes `text` takes inside a JSON string.
fn json_len(text: &str) -> usize {
    text.chars()
        .map(|c| match c {
            '"' | '\\' | '\n' | '\r' | '\t' | '\u{8}' | '\u{c}' => 2,
            c if c < ' ' => 6,
            c => c.len_utf8(),
        })
        .sum()
}

/// Keeps `markdown` and `html` inside [`PAGE_JSON_BUDGET`]: markdown is cut further when its
/// escapes alone are too big (`truncated` is set), html is dropped when both together are.
fn fit_page(markdown: &mut String, truncated: &mut bool, html: Option<String>) -> Option<String> {
    while json_len(markdown) > PAGE_JSON_BUDGET {
        truncate_at(markdown, markdown.len() / 4 * 3);
        *truncated = true;
    }
    let room = PAGE_JSON_BUDGET - json_len(markdown);
    html.filter(|html| json_len(html) <= room)
}

/// A `documents.host` value: `host` or `host:port`, as `index.domains` lists it.
fn host_arg(domain: &str) -> Result<String, RpcError> {
    let host = domain.trim().to_ascii_lowercase();
    let fine = !host.is_empty()
        && host.len() <= 255
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']'));
    if fine {
        Ok(host)
    } else {
        Err(rpc(code::INVALID_PARAMS, "invalid domain"))
    }
}

// Methods -------------------------------------------------------------------

fn required_capability(name: &str) -> Option<&'static str> {
    match name {
        method::PINS_LIST | method::PINS_ADD | method::PINS_REMOVE => Some("pins"),
        method::CRAWL_QUEUE => Some("crawl_queue"),
        _ => None,
    }
}

async fn call(inner: &Inner, name: &str, params: Value) -> Result<Value, RpcError> {
    if let Some(needed) = required_capability(name)
        && !inner.caps.contains(&needed)
    {
        return Err(unavailable());
    }
    let ctx = &inner.ctx;
    let engine: &Engine = &ctx.engine;
    match name {
        method::SEARCH => reply(search(engine, parse(params)?).await?),
        method::PAGE_GET => reply(page_get(engine, parse(params)?).await?),
        method::INDEX_ADD => {
            let p: UrlParams = parse(params)?;
            let done = engine.index_url(&p.url).await.map_err(engine_error)?;
            reply(outcome(&done))
        }
        method::INDEX_STATUS => {
            let s = engine.status().await.map_err(engine_error)?;
            reply(index_status_dto(&s))
        }
        method::INDEX_DOMAINS => {
            let p: DomainsParams = parse(params)?;
            let rows = engine
                .domains(limit(p.limit, DOMAINS_LIMIT_MAX), p.offset as usize)
                .await
                .map_err(engine_error)?;
            reply(rows.iter().map(DomainDto::from).collect::<Vec<_>>())
        }
        method::INDEX_CLEAR => {
            let scope = match parse(params)? {
                ClearParams::All => ClearScope::All,
                ClearParams::Domain { domain } => ClearScope::Domain(host_arg(&domain)?),
            };
            let removed = engine.clear_cache(scope).await.map_err(engine_error)?;
            reply(ClearResultDto {
                removed_documents: removed,
            })
        }
        method::FEEDBACK_SET => {
            let p: FeedbackParams = parse(params)?;
            engine
                .set_vote(&p.query, &p.url, p.vote.map(CoreVote::from))
                .await
                .map_err(engine_error)?;
            reply(Empty {})
        }
        method::FEEDBACK_RESET => {
            engine.reset_feedback().await.map_err(engine_error)?;
            reply(Empty {})
        }
        method::HISTORY_LIST => {
            let p: HistoryParams = parse(params)?;
            let rows = engine
                .history(&p.prefix, limit(p.limit, HISTORY_LIMIT_MAX))
                .await
                .map_err(engine_error)?;
            reply(
                rows.into_iter()
                    .map(|h| HistoryEntryDto {
                        mode: serde_json::from_value(Value::String(h.mode))
                            .unwrap_or(ApiMode::Hybrid),
                        query: h.query,
                        at: h.at,
                    })
                    .collect::<Vec<_>>(),
            )
        }
        method::HISTORY_CLEAR => {
            engine.clear_history().await.map_err(engine_error)?;
            reply(Empty {})
        }
        method::SETTINGS_GET => reply(settings(engine, &engine.settings()).await?),
        method::SETTINGS_UPDATE => {
            let patch: SettingsPatchDto = parse(params)?;
            let patch: SettingsPatch =
                parse(serde_json::to_value(patch).map_err(|_| invalid_params())?)?;
            // The returned config holds API keys: it is turned into the DTO and dropped here.
            let updated = engine.update_settings(&patch).await.map_err(engine_error)?;
            ctx.http_enabled.send_if_modified(|on| {
                let changed = *on != updated.http_enabled;
                *on = updated.http_enabled;
                changed
            });
            reply(settings(engine, &updated).await?)
        }
        method::HTTP_TOKEN => reply(TokenDto {
            token: ctx.token.get(),
        }),
        method::HTTP_ROTATE_TOKEN => {
            let provider = ctx.token.clone();
            let rotated = tokio::task::spawn_blocking(move || provider.rotate())
                .await
                .map_err(|_| internal())?
                .map_err(|_| rpc(code::INTERNAL, "could not rotate the token"))?;
            reply(TokenDto { token: rotated })
        }
        method::RESOURCES_GET => reply(resources(inner).await?),
        method::PINS_LIST => {
            let pinned = engine.pinned(PINS_LIMIT).await.map_err(engine_error)?;
            reply(pinned.iter().map(PinDto::from).collect::<Vec<_>>())
        }
        method::PINS_ADD => {
            let p: UrlParams = parse(params)?;
            if engine.pin(&p.url, true).await.map_err(engine_error)? {
                reply(Empty {})
            } else {
                Err(rpc(
                    code::NOT_FOUND,
                    "the page could not be indexed and pinned",
                ))
            }
        }
        method::PINS_REMOVE => {
            let p: UrlParams = parse(params)?;
            // Unpinning a page the index does not hold is already done.
            engine.pin(&p.url, false).await.map_err(engine_error)?;
            reply(Empty {})
        }
        method::CRAWL_QUEUE => {
            let p: QueueParams = parse(params)?;
            let queue = engine
                .crawl_queue(limit(p.limit, QUEUE_LIMIT_MAX))
                .await
                .map_err(engine_error)?;
            reply(queue.iter().map(QueueItemDto::from).collect::<Vec<_>>())
        }
        _ => Err(rpc(code::METHOD_NOT_FOUND, "Method not found")),
    }
}

async fn search(engine: &Engine, p: SearchParams) -> Result<SearchResponseDto, RpcError> {
    let query = p.query.trim();
    if query.is_empty() {
        return Ok(SearchResponseDto {
            results: Vec::new(),
            notices: Vec::new(),
        });
    }
    let (mode, cap) = (Mode::from(p.mode), limit(p.limit, SEARCH_LIMIT_MAX));
    let found = engine
        .search(query, mode, cap)
        .await
        .map_err(engine_error)?;
    if p.record_history {
        // A history failure must not lose the results.
        let _ = engine.record_search(query, mode).await;
    }
    Ok(SearchResponseDto {
        results: found
            .results
            .iter()
            .take(cap)
            .map(SearchResultDto::from)
            .collect(),
        notices: found.notices,
    })
}

/// The indexed copy when there is one; else a live fetch, unless `cache_only`.
async fn page_get(engine: &Engine, p: PageParams) -> Result<PageDto, RpcError> {
    let (page, source) = match engine.cached_page(&p.url).await.map_err(engine_error)? {
        Some(page) => (page, PageSource::Cache),
        None if p.cache_only => {
            return Err(rpc(code::NOT_FOUND, "the page is not in the index"));
        }
        None => (
            engine
                .fetch_page(&p.url, p.index)
                .await
                .map_err(engine_error)?,
            PageSource::Live,
        ),
    };
    let mut markdown = page.markdown;
    let mut truncated = truncate_at(&mut markdown, MAX_PAGE_MARKDOWN);
    let html = if p.format == PageFormat::Html {
        // Rendering a page-sized document is CPU work, off the async threads.
        let (rendered, html) = tokio::task::spawn_blocking(move || {
            let html = markdown_to_safe_html(&markdown);
            (markdown, html)
        })
        .await
        .map_err(|_| internal())?;
        markdown = rendered;
        Some(html)
    } else {
        None
    };
    let html = fit_page(&mut markdown, &mut truncated, html);
    Ok(PageDto {
        url: page.url.to_string(),
        title: page.title,
        markdown,
        html,
        fetched_at: page.fetched_at,
        source,
        indexed: outcome(&page.indexed),
        truncated,
    })
}

async fn settings(engine: &Engine, config: &Config) -> Result<SettingsDto, RpcError> {
    let allowlist = engine
        .approved_domains()
        .await
        .map_err(engine_error)?
        .into_iter()
        .map(|d| d.domain)
        .collect();
    Ok(SettingsDto::from_config(config, allowlist))
}

async fn resources(inner: &Inner) -> Result<ResourcesDto, RpcError> {
    let ctx = &inner.ctx;
    let status = ctx.engine.status().await.map_err(engine_error)?;
    let http = {
        let guard = ctx
            .http_status
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        HttpStatusDto::from(&*guard)
    };
    let mut dto = ResourcesDto {
        core_rss_bytes: None,
        core_cpu_percent: None,
        active_workers: None,
        crawl_queue_len: None,
        storage_bytes: status.index_bytes(),
        storage_budget_bytes: status.budget_bytes,
        documents: status.documents,
        http,
    };
    if inner.caps.contains(&"resources_live") {
        let (cpu, rss_mb) = ctx
            .sampler
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .sample();
        let crawl = ctx.engine.crawl_status().await.map_err(engine_error)?;
        dto.core_rss_bytes = Some(rss_mb.saturating_mul(1_048_576));
        dto.core_cpu_percent = Some(cpu as f32);
        dto.active_workers = Some(u32::try_from(crawl.frontier.leased).unwrap_or(u32::MAX));
        dto.crawl_queue_len = Some(crawl.frontier.queued);
    }
    Ok(dto)
}

/// `db_bytes` carries the documents' storage (what the budget governs), not the whole file:
/// clients show it as "of budget", and job and aux bytes are outside the budget.
fn index_status_dto(s: &furrowly_core::store::IndexStatus) -> IndexStatusDto {
    IndexStatusDto {
        documents: s.documents,
        passages: s.passages,
        db_bytes: s.index_bytes(),
        budget_bytes: s.budget_bytes,
    }
}

#[cfg(test)]
mod tests {
    use furrowly_core::fetch::FetchError;
    use furrowly_core::store::DocSource;
    use furrowly_core::urlnorm::{Url, UrlError};

    use super::*;

    #[test]
    fn index_status_db_bytes_excludes_job_and_aux_bytes() {
        let status = furrowly_core::store::IndexStatus {
            documents: 2,
            passages: 3,
            db_bytes: 1_000,
            job_bytes: 300,
            aux_bytes: 100,
            budget_bytes: 5_000,
            model_bytes: 7,
            reranker: Default::default(),
            vectors: None,
        };
        let dto = index_status_dto(&status);
        assert_eq!(
            (dto.documents, dto.passages, dto.budget_bytes),
            (2, 3, 5_000)
        );
        assert_eq!(dto.db_bytes, 600);
    }

    #[test]
    fn limits_are_clamped_to_one_through_the_cap() {
        assert_eq!(limit(999, SEARCH_LIMIT_MAX), 50);
        assert_eq!(limit(0, SEARCH_LIMIT_MAX), 1);
        assert_eq!(limit(20, SEARCH_LIMIT_MAX), 20);
        assert_eq!(limit(u32::MAX, QUEUE_LIMIT_MAX), 200);
        assert_eq!(limit(5000, DOMAINS_LIMIT_MAX), 1000);
        assert_eq!(limit(500, HISTORY_LIMIT_MAX), 100);
    }

    #[test]
    fn truncation_stops_on_a_char_boundary() {
        // Each "é" is two bytes, so a cut at an odd byte count would split one.
        let mut text = "é".repeat(10);
        assert!(truncate_at(&mut text, 7));
        assert_eq!(text, "é".repeat(3));
        let mut short = "abc".to_owned();
        assert!(!truncate_at(&mut short, 3));
        assert_eq!(short, "abc");
        let mut emoji = "a😀".to_owned();
        assert!(truncate_at(&mut emoji, 3));
        assert_eq!(emoji, "a");
    }

    #[tokio::test]
    async fn a_panic_is_an_internal_error_not_a_hung_request() {
        let out = guarded(async { panic!("handler bug") }).await;
        let e = out.unwrap_err();
        assert_eq!(
            (e.code, e.message.as_str()),
            (code::INTERNAL, "internal error")
        );
    }

    #[test]
    fn engine_errors_map_to_public_codes_and_text() {
        let url = EngineError::Url(UrlError::Scheme("file".into()));
        let e = engine_error(url);
        assert_eq!(e.code, code::INVALID_PARAMS);
        assert!(e.message.contains("unsupported URL"));

        let e = engine_error(EngineError::Fetch(FetchError::Http(500)));
        assert_eq!(e.code, code::UPSTREAM);

        // Local paths and OS text never leave the process.
        let io = EngineError::Io(io::Error::other("/home/me/.secret/furrowly.db is locked"));
        let e = engine_error(io);
        assert_eq!(
            (e.code, e.message.as_str()),
            (code::INTERNAL, "internal error")
        );
        let e = engine_error(EngineError::Poisoned);
        assert_eq!(e.code, code::INTERNAL);
        assert_eq!(e.message, "index storage error");
    }

    #[test]
    fn queue_state_follows_lease_and_attempts() {
        let item = |leased, attempts| QueuedUrl {
            url: Url::parse("https://a.example/").unwrap(),
            source: DocSource::Explicit,
            priority: 0,
            added_at: 7,
            leased,
            attempts,
        };
        let state = |q: &QueuedUrl| QueueItemDto::from(q).state;
        assert_eq!(state(&item(true, 3)), QueueState::Running);
        assert_eq!(state(&item(false, 1)), QueueState::Failed);
        assert_eq!(state(&item(false, 0)), QueueState::Queued);
        assert_eq!(QueueItemDto::from(&item(false, 0)).enqueued_at, 7);
    }

    #[test]
    fn settings_dto_reports_key_presence_only() {
        let config = Config {
            providers: vec![
                ProviderConfig::Brave {
                    api_key: "secret-brave".into(),
                },
                ProviderConfig::Tavily {
                    api_key: String::new(),
                },
            ],
            ..Config::default()
        };
        let dto = SettingsDto::from_config(&config, vec!["docs.rs".into()]);
        let json = serde_json::to_string(&dto).unwrap();
        assert!(!json.contains("secret-brave"), "{json}");
        assert_eq!(
            dto.providers,
            vec![
                ProviderDto::Brave { key_set: true },
                ProviderDto::Tavily { key_set: false },
            ]
        );
        assert_eq!(dto.http_port, config.api.port);
        assert_eq!(dto.crawl_allowlist, vec!["docs.rs".to_owned()]);
    }

    #[test]
    fn provider_urls_lose_credentials_query_and_fragment() {
        assert_eq!(
            furrowly_core::settings::redact_url(
                "https://u:p@searx.example:8443/base/?token=x#frag"
            ),
            "https://searx.example:8443/base/"
        );
        assert_eq!(
            furrowly_core::settings::redact_url("http://user@host"),
            "http://host/"
        );
        assert_eq!(furrowly_core::settings::redact_url("not a url"), "");
        let config = Config {
            providers: vec![ProviderConfig::Searxng {
                base_url: "https://u:p@host/?token=x".into(),
            }],
            ..Config::default()
        };
        let dto = SettingsDto::from_config(&config, Vec::new());
        assert_eq!(
            dto.providers,
            vec![ProviderDto::Searxng {
                base_url: "https://host/".into()
            }]
        );
        let json = serde_json::to_string(&dto).unwrap();
        assert!(!json.contains("u:p") && !json.contains("token"), "{json}");
    }

    #[test]
    fn json_len_counts_escapes() {
        assert_eq!(json_len("abc"), 3);
        assert_eq!(json_len("é"), 2);
        assert_eq!(json_len("\"\\\n\t"), 8);
        assert_eq!(json_len("\u{1}"), 6);
        let text = "a\"b\u{1}\n\u{1f600}";
        assert_eq!(
            json_len(text),
            serde_json::to_string(text).unwrap().len() - 2
        );
    }

    #[test]
    fn fit_page_drops_html_that_would_not_fit_and_cuts_escape_heavy_markdown() {
        // Ampersands render to five bytes each: 2 MiB of them is a 10 MiB document.
        let mut markdown = "&".repeat(MAX_PAGE_MARKDOWN);
        let mut truncated = false;
        let html = "&amp;".repeat(MAX_PAGE_MARKDOWN);
        assert_eq!(fit_page(&mut markdown, &mut truncated, Some(html)), None);
        assert!(!truncated, "plain markdown is kept whole");
        assert_eq!(markdown.len(), MAX_PAGE_MARKDOWN);

        // A page that fits keeps its html.
        let kept = fit_page(&mut markdown, &mut truncated, Some("<p>x</p>".into()));
        assert_eq!(kept.as_deref(), Some("<p>x</p>"));

        // Control characters take six bytes in JSON: 2 MiB of them cannot go out whole.
        let mut hostile = "\u{1}".repeat(MAX_PAGE_MARKDOWN);
        let mut truncated = false;
        fit_page(&mut hostile, &mut truncated, None);
        assert!(truncated);
        assert!(json_len(&hostile) <= PAGE_JSON_BUDGET);
        assert!(
            hostile.len() > PAGE_JSON_BUDGET / 7,
            "cut only as far as needed"
        );
    }

    #[test]
    fn host_args_are_checked() {
        assert_eq!(host_arg(" Docs.RS ").unwrap(), "docs.rs");
        assert_eq!(host_arg("127.0.0.1:8080").unwrap(), "127.0.0.1:8080");
        for bad in ["", "a b", "a/b", "http://a.com", "a.com?x"] {
            assert_eq!(
                host_arg(bad).unwrap_err().code,
                code::INVALID_PARAMS,
                "{bad}"
            );
        }
    }
}
