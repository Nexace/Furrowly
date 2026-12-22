//! Scrape: fetch a page, render it in the browser when asked (or when it looks empty), shape
//! it and, unless a named profile is involved, index it.

use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::browser::discover::NOT_FOUND_MESSAGE;
use crate::browser::{ActionResult, BrowserError, PageAction, Screenshot, WaitFor};
use crate::engine::{
    Engine, EngineError, IndexOutcome, Parsed, REDIRECT_REFUSED, final_indexable,
    final_url_indexable, indexable, join_blocking,
};
use crate::extract::{Shape, ShapeError, shaped_extract};
use crate::fetch::{Body, FetchError, FetchOptions, FetchOutcome, RawPage, Validators};
use crate::observability;
use crate::office::OfficeKind;
use crate::quality::Verdict;
use crate::retry::{self, RetryPolicy};
use crate::status::{ScrapeStatus, StatusInfo, status_of_error};
use crate::store::{ContentKind, DocRecord, DocSource};
use crate::urlnorm::{Url, canonicalize};
use tokio_util::sync::CancellationToken;

/// Text shorter than this, in a page with scripts, makes `render: auto` render it.
pub const AUTO_RENDER_MIN_TEXT_CHARS: usize = 200;
/// Total bytes of screenshots and `scrape` action results kept from one page's actions.
const MAX_ACTION_OUTPUT: usize = 20 * 1024 * 1024;
/// Longest `timeout` and longest `WaitFor::Ms` a request may ask for.
pub const MAX_RENDER_TIMEOUT: Duration = Duration::from_secs(30);
const TOO_LARGE_TO_SHAPE: &str = "page too large to shape; returned the default extraction";
const THIN_NOTICE: &str = "page text is very short; render: always may help";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RenderMode {
    #[default]
    Auto,
    Never,
    Always,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ScreenshotOpts {
    pub full_page: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Formats {
    pub markdown: bool,
    pub html: bool,
    pub raw_html: bool,
    pub links: bool,
    pub screenshot: Option<ScreenshotOpts>,
}

impl Default for Formats {
    fn default() -> Self {
        Formats {
            markdown: true,
            html: false,
            raw_html: false,
            links: false,
            screenshot: None,
        }
    }
}

/// `max_age` and `timeout` travel as milliseconds, because job requests store them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ScrapeOptions {
    pub formats: Formats,
    pub shape: Shape,
    pub render: RenderMode,
    pub wait_for: Option<WaitFor>,
    #[serde(with = "ms")]
    pub timeout: Duration,
    #[serde(with = "opt_ms")]
    pub max_age: Option<Duration>,
    /// Skip the stored copy and any conditional request: always download in full.
    pub refresh: bool,
    /// Opt-in for interactive callers: when the request fails and a stored copy exists, return
    /// it marked `stale` with the failure's status. Jobs, monitors and the compat routes leave
    /// this off: for them a failed refresh is a failure.
    pub allow_stale: bool,
    pub index: bool,
    pub profile: Option<String>,
    pub actions: Vec<PageAction>,
}

impl Default for ScrapeOptions {
    fn default() -> Self {
        ScrapeOptions {
            formats: Formats::default(),
            shape: Shape::default(),
            render: RenderMode::Auto,
            wait_for: None,
            timeout: Duration::from_secs(30),
            max_age: None,
            refresh: false,
            allow_stale: false,
            index: true,
            profile: None,
            actions: Vec::new(),
        }
    }
}

impl ScrapeOptions {
    /// The options with `timeout` and every wait capped at [`MAX_RENDER_TIMEOUT`], so one job
    /// item cannot hold a browser session for hours.
    pub fn normalized(&self) -> ScrapeOptions {
        let mut o = self.clone();
        o.timeout = o.timeout.min(MAX_RENDER_TIMEOUT);
        o.wait_for = o.wait_for.map(clamp_wait);
        for a in &mut o.actions {
            if let PageAction::Wait(w) = a {
                *w = clamp_wait(w.clone());
            }
        }
        o
    }
}

/// The host of a caller-supplied URL, for the log: never the path, query or userinfo. A string
/// that does not parse is not echoed.
/// Counts and logs a scrape whose future was dropped before it ended: `budget_exhausted` when
/// its deadline had passed, `cancelled` otherwise (a caller that went away, a shutdown).
struct DroppedScrape<'a> {
    engine: &'a Engine,
    url: &'a str,
    started: Instant,
    deadline: Option<tokio::time::Instant>,
    armed: bool,
}

impl Drop for DroppedScrape<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let status = if self
            .deadline
            .is_some_and(|at| tokio::time::Instant::now() >= at)
        {
            ScrapeStatus::BudgetExhausted
        } else {
            ScrapeStatus::Cancelled
        };
        let latency = self.started.elapsed();
        let engine = self.engine;
        engine.counters.record_scrape(status, false, latency);
        let fields = engine.scrape_log_fields(self.url, status, false, latency, false);
        let dir = engine.config.data_dir.clone();
        // Best effort and off the runtime thread when there is one, like `record_async`.
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn_blocking(move || observability::record(&dir, "scrape", fields));
            }
            Err(_) => observability::record(&dir, "scrape", fields),
        }
    }
}

fn log_host(raw: &str) -> String {
    url::Url::parse(raw.trim())
        .ok()
        .and_then(|u| u.host_str().map(str::to_owned))
        .unwrap_or_else(|| "<unparsed>".to_owned())
}

fn clamp_wait(w: WaitFor) -> WaitFor {
    match w {
        WaitFor::Ms(ms) => WaitFor::Ms(ms.min(MAX_RENDER_TIMEOUT.as_millis() as u64)),
        other => other,
    }
}

mod ms {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        // Only `timeout` uses this: a render never runs longer than the cap.
        Ok(Duration::from_millis(u64::deserialize(d)?).min(super::MAX_RENDER_TIMEOUT))
    }
}

mod opt_ms {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(d: &Option<Duration>, s: S) -> Result<S::Ok, S::Error> {
        d.map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
            .serialize(s)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Duration>, D::Error> {
        Ok(Option::<u64>::deserialize(d)?.map(Duration::from_millis))
    }
}

#[derive(Debug, Serialize)]
pub struct ScrapeOutput {
    pub url: Url,
    pub final_url: Url,
    pub status: u16,
    pub content_type: String,
    pub title: String,
    pub description: Option<String>,
    pub language: Option<String>,
    pub markdown: String,
    pub html: Option<String>,
    pub raw_html: Option<String>,
    pub links: Vec<Url>,
    pub screenshots: Vec<Screenshot>,
    pub action_scrapes: Vec<String>,
    pub fetched_at: i64,
    pub rendered: bool,
    pub from_cache: bool,
    pub indexed: IndexOutcome,
    pub notices: Vec<String>,
    /// How this request ended (`status` above is the page's HTTP status). A stored copy
    /// returned because a refresh failed carries the failure's status here and `stale: true`.
    pub scrape_status: ScrapeStatus,
    pub retryable: bool,
    pub retry_after_secs: Option<u64>,
    /// The copy is the last good version, returned because the refresh failed.
    pub stale: bool,
    /// Seconds since `fetched_at` when the content came from the store.
    pub age_secs: Option<i64>,
}

impl ScrapeOutput {
    /// Firecrawl's `screenshot` and `actions` for this page, shared by sync scrapes and jobs.
    /// The format's own capture comes last, after the action screenshots, so `wants_screenshot`
    /// takes the last one as the page screenshot and leaves the rest to `actions`; `actions` is
    /// `None` when no action produced anything.
    pub fn screenshot_and_actions(
        &self,
        wants_screenshot: bool,
    ) -> (Option<String>, Option<Value>) {
        let (page_shot, action_shots) = match self.screenshots.split_last() {
            Some((last, rest)) if wants_screenshot => (Some(last), rest),
            _ if wants_screenshot => (None, &[][..]),
            _ => (None, &self.screenshots[..]),
        };
        let actions = (!action_shots.is_empty() || !self.action_scrapes.is_empty()).then(|| {
            json!({
                "screenshots": action_shots.iter().map(data_url).collect::<Vec<_>>(),
                "scrapes": self.action_scrapes.iter()
                    .map(|html| json!({"url": self.final_url.as_str(), "html": html}))
                    .collect::<Vec<_>>(),
            })
        });
        (page_shot.map(data_url), actions)
    }
}

fn data_url(s: &Screenshot) -> String {
    let b64 = base64::engine::general_purpose::STANDARD.encode(&s.bytes);
    format!("data:{};base64,{b64}", s.mime)
}

/// What the browser produced for one page.
struct Rendered {
    final_url: Url,
    status: Option<u16>,
    html: String,
    screenshots: Vec<Screenshot>,
    scrapes: Vec<String>,
    notices: Vec<String>,
}

/// The page before shaping: fetched or rendered.
struct Page {
    final_url: Url,
    status: u16,
    content_type: String,
    parsed: Parsed,
    /// The HTML the markdown came from (fetched or rendered), kept only when a format or a
    /// non-default shape needs it.
    html: Option<String>,
    render: Option<Rendered>,
}

/// What a network scrape produced.
enum Live {
    Fresh(Box<ScrapeOutput>),
    /// The server answered 304 to our validators.
    NotModified,
}

/// A stored copy found before the request: the document row and why it is (not) enough.
struct Stored {
    doc: DocRecord,
    fresh: bool,
}

impl Engine {
    /// Fetches `url` (plain, or in the browser when asked or when the page looks empty),
    /// shapes it and, unless a named profile is used, indexes it like `fetch_page`.
    ///
    /// Cache-first: a stored copy within `max_age` is returned with no request; an older one
    /// is revalidated (ETag / Last-Modified) and kept on a 304; `refresh` skips both. When the
    /// request fails and a stored copy exists it is returned as `stale`, with the failure's
    /// status. A transient failure is retried within [`RetryPolicy::default`].
    pub async fn scrape(
        &self,
        url: &str,
        opts: &ScrapeOptions,
    ) -> Result<ScrapeOutput, EngineError> {
        self.scrape_with(
            url,
            opts,
            &RetryPolicy::default(),
            &CancellationToken::new(),
        )
        .await
    }

    /// [`Engine::scrape`] that ends with [`EngineError::Cancelled`] as soon as `cancel` fires,
    /// also while it waits to retry.
    pub async fn scrape_cancellable(
        &self,
        url: &str,
        opts: &ScrapeOptions,
        cancel: &CancellationToken,
    ) -> Result<ScrapeOutput, EngineError> {
        self.scrape_with(url, opts, &RetryPolicy::default(), cancel)
            .await
    }

    /// [`Engine::scrape`] with one try and no waiting, for a worker that holds a slot: it
    /// reads the retry advice from the error ([`status_of_error`]), frees the slot and waits
    /// on its own.
    pub async fn scrape_once(
        &self,
        url: &str,
        opts: &ScrapeOptions,
    ) -> Result<ScrapeOutput, EngineError> {
        self.scrape_with(url, opts, &RetryPolicy::once(), &CancellationToken::new())
            .await
    }

    /// [`Engine::scrape`] for a caller that drops it at `deadline` (a request's end-to-end
    /// timeout). It does not stop by itself; if it is dropped at or after `deadline` it is
    /// counted and logged as `budget_exhausted` (M4). A scrape under [`crate::status::within`]
    /// gets that deadline without passing it.
    pub async fn scrape_until(
        &self,
        url: &str,
        opts: &ScrapeOptions,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<ScrapeOutput, EngineError> {
        self.scrape_by(
            url,
            opts,
            &RetryPolicy::default(),
            &CancellationToken::new(),
            deadline,
        )
        .await
    }

    pub async fn scrape_with(
        &self,
        url: &str,
        opts: &ScrapeOptions,
        retry: &RetryPolicy,
        cancel: &CancellationToken,
    ) -> Result<ScrapeOutput, EngineError> {
        self.scrape_by(url, opts, retry, cancel, None).await
    }

    async fn scrape_by(
        &self,
        url: &str,
        opts: &ScrapeOptions,
        retry: &RetryPolicy,
        cancel: &CancellationToken,
        deadline: Option<tokio::time::Instant>,
    ) -> Result<ScrapeOutput, EngineError> {
        let started = Instant::now();
        // Records the scrape if this future is dropped before it ends: the code below never
        // runs then (M4).
        let mut dropped = DroppedScrape {
            engine: self,
            url,
            started,
            deadline: deadline.or_else(crate::status::current_deadline),
            armed: true,
        };
        let result = self.scrape_inner(url, opts, retry, cancel).await;
        dropped.armed = false;
        let (status, cache_hit) = match &result {
            Ok(out) => (
                out.scrape_status,
                out.from_cache && out.scrape_status.is_success(),
            ),
            Err(error) => (status_of_error(error).status, false),
        };
        let latency = started.elapsed();
        self.counters.record_scrape(status, cache_hit, latency);
        let refused_hop =
            matches!(&result, Err(e) if e.to_string().contains(crate::engine::EXCLUDED_TEXT));
        // Off the runtime thread, like the search log line.
        observability::record_async(
            &self.config.data_dir,
            "scrape",
            self.scrape_log_fields(url, status, cache_hit, latency, refused_hop),
        )
        .await;
        result
    }

    /// The H8 log line of one scrape. Host only: the path of a page is browsing history, and
    /// the raw caller input may carry a secret in its query or userinfo.
    fn scrape_log_fields(
        &self,
        url: &str,
        status: ScrapeStatus,
        cache_hit: bool,
        latency: Duration,
        refused_hop: bool,
    ) -> Value {
        // An excluded domain is a "never record this" list: a refusal must not put the host
        // (or anything else of the URL) into the log, only a generic reason.
        // The list decides, not the error's wording: a URL to an excluded host refused for
        // another reason first (credentials, not crawlable) logs no host either. A refused
        // redirect hop to an excluded host keeps the start host out as well.
        let excluded_url = url::Url::parse(url.trim()).is_ok_and(|u| self.fetcher.is_excluded(&u));
        let host = if excluded_url || refused_hop {
            "<refused>".to_owned()
        } else {
            log_host(url)
        };
        json!({"status": status.as_str(), "cache_hit": cache_hit,
               "latency_ms": latency.as_secs_f64() * 1000.0, "host": host})
    }

    async fn scrape_inner(
        &self,
        url: &str,
        opts: &ScrapeOptions,
        retry: &RetryPolicy,
        cancel: &CancellationToken,
    ) -> Result<ScrapeOutput, EngineError> {
        let opts = &opts.normalized();
        // A named profile holds logged-in content, and caller actions change what the page
        // shows: nothing of either is ever stored under the real URL.
        let index = opts.index && opts.profile.is_none() && opts.actions.is_empty();
        let url = if index {
            indexable(url)?
        } else {
            canonicalize(url)?
        };
        if self.prefs().await?.is_excluded_url(&url) {
            return Err(EngineError::Refused(crate::engine::EXCLUDED_TEXT.into()));
        }
        let f = &opts.formats;
        let cacheable = f.markdown
            && !(f.html || f.raw_html || f.links)
            && f.screenshot.is_none()
            && opts.shape == Shape::default()
            && opts.actions.is_empty()
            && opts.profile.is_none();
        let mut stored = None;
        if cacheable {
            // `refresh` never reads the copy as an answer, but keeps it for a failed refresh.
            let max_age = opts.max_age.filter(|_| !opts.refresh);
            stored = self.stored_copy(&url, max_age).await?;
            if stored.as_ref().is_some_and(|s| s.fresh)
                && let Some(Stored { doc, .. }) = stored.take()
            {
                // A caller that may not store pages leaves the access signals alone too.
                return self.output_from_store(&url, doc, opts.index, None).await;
            }
        }
        // Only a caller that may write can restamp a document after a 304.
        let validators = stored
            .as_ref()
            .filter(|_| opts.index && !opts.refresh)
            .map(|s| Validators {
                etag: s.doc.etag.clone(),
                last_modified: s.doc.last_modified.clone(),
            })
            .filter(|v| v.etag.is_some() || v.last_modified.is_some());
        let live = self
            .scrape_live(&url, opts, index, validators, retry, cancel)
            .await;
        match live {
            Ok(Live::Fresh(out)) => Ok(*out),
            Ok(Live::NotModified) => {
                let Some(Stored { doc, .. }) = stored else {
                    return Err(FetchError::Network("unexpected 304 Not Modified".into()).into());
                };
                self.restamp(&doc).await?;
                let mut out = self.output_from_store(&url, doc, false, None).await?;
                out.scrape_status = ScrapeStatus::Unchanged;
                out.fetched_at = self.clock.now();
                out.age_secs = Some(0);
                Ok(out)
            }
            Err(error) => {
                let info = status_of_error(&error);
                let keep = matches!(
                    info.status,
                    ScrapeStatus::NetworkError
                        | ScrapeStatus::RateLimited
                        | ScrapeStatus::AccessDenied
                        | ScrapeStatus::ExtractionFailed
                        | ScrapeStatus::BudgetExhausted
                );
                match stored {
                    Some(Stored { doc, .. }) if keep && opts.allow_stale => {
                        let why = error.public_message();
                        self.output_from_store(&url, doc, false, Some((info, why)))
                            .await
                    }
                    _ => Err(error),
                }
            }
        }
    }

    /// The stored row for `url` and whether it is within `max_age`.
    async fn stored_copy(
        &self,
        url: &Url,
        max_age: Option<Duration>,
    ) -> Result<Option<Stored>, EngineError> {
        let now = self.clock.now();
        let max = max_age.map(|a| i64::try_from(a.as_secs()).unwrap_or(i64::MAX));
        let key = url.clone();
        let doc = self.with_store(move |store| store.doc_by_url(&key)).await?;
        Ok(doc.map(|doc| Stored {
            fresh: max.is_some_and(|max| now.saturating_sub(doc.fetched_at) <= max),
            doc,
        }))
    }

    /// A 304: the content stands, only its fetch time and refresh schedule move.
    async fn restamp(&self, doc: &DocRecord) -> Result<(), EngineError> {
        let (id, now) = (doc.id, self.clock.now());
        let interval = doc.refresh_interval_secs;
        self.with_store(move |s| {
            s.record_not_modified(id, now, interval, now.saturating_add(interval))
        })
        .await
    }

    /// A result built from the stored document. `touch` counts an access; `failed` is the
    /// refresh failure that made this copy the answer (it is then `stale`).
    async fn output_from_store(
        &self,
        url: &Url,
        doc: DocRecord,
        touch: bool,
        failed: Option<(StatusInfo, String)>,
    ) -> Result<ScrapeOutput, EngineError> {
        let id = doc.id;
        let (markdown, language): (String, Option<String>) = self
            .with_store(move |store| {
                let markdown = store.markdown(id)?;
                let lang = store
                    .conn()
                    .query_row("SELECT lang FROM documents WHERE id = ?1", [id], |r| {
                        r.get(0)
                    })
                    .unwrap_or(None);
                if touch {
                    store.touch(id)?;
                }
                Ok((markdown, lang))
            })
            .await?;
        let age = self.clock.now().saturating_sub(doc.fetched_at).max(0);
        let mut notices = Vec::new();
        let info = match &failed {
            Some((info, why)) => {
                notices.push(format!(
                    "refresh failed ({why}); showing the stored copy from {age} s ago"
                ));
                *info
            }
            None => StatusInfo::of(ScrapeStatus::Success),
        };
        Ok(ScrapeOutput {
            url: url.clone(),
            final_url: url.clone(),
            // A stale copy has no HTTP status of its own to report: 0, never a made-up 200.
            status: if failed.is_some() { 0 } else { 200 },
            content_type: match doc.content_kind {
                ContentKind::Html => "text/html",
                ContentKind::Pdf => "application/pdf",
                ContentKind::Text => "text/plain",
                ContentKind::Docx => OfficeKind::Docx.mime(),
                ContentKind::Xlsx => OfficeKind::Xlsx.mime(),
                ContentKind::Pptx => OfficeKind::Pptx.mime(),
            }
            .to_owned(),
            title: doc.title,
            description: None,
            language,
            markdown,
            html: None,
            raw_html: None,
            links: Vec::new(),
            screenshots: Vec::new(),
            action_scrapes: Vec::new(),
            fetched_at: doc.fetched_at,
            rendered: false,
            from_cache: true,
            indexed: IndexOutcome::Indexed,
            notices,
            scrape_status: info.status,
            retryable: info.retryable,
            retry_after_secs: info.retry_after_secs,
            stale: failed.is_some(),
            age_secs: Some(age),
        })
    }

    /// One conditional download with the bounded retries: transient failures only.
    async fn fetch_conditional(
        &self,
        url: &Url,
        validators: Validators,
        retry: &RetryPolicy,
        cancel: &CancellationToken,
    ) -> Result<Option<(Url, RawPage)>, EngineError> {
        let options = FetchOptions {
            validators,
            ..FetchOptions::default()
        };
        retry::run(
            retry,
            &*self.clock,
            cancel,
            Some(&self.counters),
            || async {
                match self.fetcher.fetch_with(url, &options).await {
                    Ok(FetchOutcome::Fetched(page)) => {
                        let final_url = canonicalize(page.final_url.as_str())?;
                        Ok(Some((final_url, page)))
                    }
                    Ok(FetchOutcome::NotModified { .. }) => Ok(None),
                    Err(FetchError::Interrupted { cause, .. }) => Err(EngineError::Fetch(*cause)),
                    Err(e) => Err(EngineError::Fetch(e)),
                }
            },
        )
        .await
    }

    /// The network half of a scrape: download or render, judge the page, shape, index.
    async fn scrape_live(
        &self,
        url: &Url,
        opts: &ScrapeOptions,
        index: bool,
        validators: Option<Validators>,
        retry: &RetryPolicy,
        cancel: &CancellationToken,
    ) -> Result<Live, EngineError> {
        let url = url.clone();
        let forced = opts.render == RenderMode::Always
            || opts.formats.screenshot.is_some()
            || !opts.actions.is_empty()
            || opts.profile.is_some();
        if cancel.is_cancelled() {
            return Err(EngineError::Cancelled);
        }
        if forced && opts.render == RenderMode::Never {
            return Err(EngineError::Unsupported(
                "render: never cannot take screenshots, run actions or use a profile".into(),
            ));
        }
        // A screenshot, actions or a profile ask for the browser's output, not for page text:
        // such a page is returned, but never stored (the verdict gates `store_page`).
        let judged =
            opts.formats.screenshot.is_none() && opts.actions.is_empty() && opts.profile.is_none();
        let needs_shape = opts.shape != Shape::default() || opts.formats.html;
        let keep_html = opts.formats.raw_html || needs_shape;
        let mut notices = Vec::new();

        let mut allowed = false;
        let mut robots_unreachable = false;
        let mut robots_reason: Option<String> = None;
        let mut final_ok = true;
        let mut page = if forced {
            // Nothing is fetched here: `render` runs the URL gate (and robots, when indexing) first.
            let r = tokio::select! {
                biased;
                () = cancel.cancelled() => return Err(EngineError::Cancelled),
                r = self.render(&url, opts, index) => r?,
            };
            self.page_from_render(r, keep_html).await?
        } else {
            if index {
                let p = self.robots.policy(&self.fetcher, &url).await;
                allowed = p.allowed;
                robots_unreachable = p.unreachable;
                robots_reason = p.reason;
            }
            let conditional = validators.is_some();
            let fetched = self
                .fetch_conditional(&url, validators.unwrap_or_default(), retry, cancel)
                .await?;
            let Some((final_url, raw)) = fetched else {
                debug_assert!(conditional);
                return Ok(Live::NotModified);
            };
            final_ok = final_indexable(&raw, &final_url);
            // A redirect can land on a path or origin robots.txt forbids.
            if allowed && final_url != url && final_ok {
                let p = self.robots.policy(&self.fetcher, &final_url).await;
                allowed = p.allowed;
                robots_unreachable = p.unreachable;
                robots_reason = p.reason;
            }
            let (status, content_type) = (raw.status, raw.content_type.clone());
            let scripted = matches!(&raw.body, Body::Html(h) if has_script(h));
            let html = match &raw.body {
                Body::Html(h) if keep_html => Some(h.clone()),
                _ => None,
            };
            let parsed = self.parse(raw, &final_url).await?;
            notices.extend(parsed.notices.iter().cloned());
            let mut page = Page {
                final_url,
                status,
                content_type,
                parsed,
                html,
                render: None,
            };
            // Escalate to the browser only for a page that looks like a script shell (or an
            // empty page that has scripts). Never for a login wall, bot check or 404: the
            // browser would only be a way around them.
            let empty_scripted = scripted
                && page.parsed.verdict == Verdict::Unusable(crate::quality::Unusable::Empty);
            let wants_render =
                matches!(page.parsed.verdict, Verdict::NeedsJs | Verdict::Sparse) || empty_scripted;
            if page.parsed.verdict.is_thin() && opts.render == RenderMode::Never {
                notices.push(THIN_NOTICE.to_owned());
            } else if wants_render && opts.render == RenderMode::Auto {
                // The fetch refuses excluded redirect hops; this covers a URL it reports that
                // the browser would load anyway.
                if self.prefs().await?.is_excluded_url(&page.final_url) {
                    return Err(EngineError::Refused(crate::engine::EXCLUDED_TEXT.into()));
                }
                let rendered = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(EngineError::Cancelled),
                    r = self.render(&page.final_url, opts, index) => r,
                };
                match rendered {
                    Ok(r) => page = self.page_from_render(r, keep_html).await?,
                    Err(EngineError::Browser(BrowserError::NotFound)) => {
                        notices.push(NOT_FOUND_MESSAGE.to_owned());
                    }
                    Err(e) => notices.push(format!("render failed: {}", e.public_message())),
                }
                if page.render.is_some() {
                    // The browser may have ended on another URL than the fetch.
                    final_ok = final_url_indexable(&page.final_url);
                    if index {
                        let p = self.robots.policy(&self.fetcher, &page.final_url).await;
                        allowed = p.allowed;
                        robots_unreachable = p.unreachable;
                        robots_reason = p.reason;
                    } else {
                        allowed = false;
                    }
                }
            }
            page
        };
        if self.prefs().await?.is_excluded_url(&page.final_url) {
            return Err(EngineError::Refused(crate::engine::EXCLUDED_TEXT.into()));
        }
        if forced {
            final_ok = final_url_indexable(&page.final_url);
            if index {
                let p = self.robots.policy(&self.fetcher, &page.final_url).await;
                allowed = p.allowed;
                robots_unreachable = p.unreachable;
                robots_reason = p.reason;
            } else {
                allowed = false;
            }
        }
        // The page is judged once, after any render: an empty page, soft 404, login wall or
        // bot check is a failure, not a result, and nothing below stores it.
        let unusable = page.parsed.verdict.unusable();
        if let Some(why) = unusable.filter(|_| judged) {
            return Err(EngineError::Unusable(why));
        }
        if let Some(why) = unusable {
            notices.push(why.message().to_owned());
        }

        // Shaping comes before indexing: a bad selector fails the request before anything is
        // stored, and a page too big to shape degrades to the default extraction.
        let mut shaped = None;
        if needs_shape && let Some(source) = page.html.take() {
            let (base, shape) = (page.final_url.clone(), opts.shape.clone());
            let (source, result) = join_blocking(move || {
                let r = shaped_extract(&source, &base, &shape);
                (source, r)
            })
            .await?;
            match result {
                Ok(page) => shaped = Some(page),
                Err(ShapeError::TooLarge) => notices.push(TOO_LARGE_TO_SHAPE.to_owned()),
                Err(e) => return Err(e.into()),
            }
            // Only `raw_html` still needs the source.
            page.html = opts.formats.raw_html.then_some(source);
        }

        let fetched_at = self.clock.now();
        let indexed = if !index {
            IndexOutcome::Disabled
        } else if !final_ok {
            IndexOutcome::Skipped(REDIRECT_REFUSED.into())
        } else if !allowed {
            let reason = if robots_unreachable {
                robots_reason.unwrap_or_else(|| "robots.txt unreachable".into())
            } else {
                "robots.txt".into()
            };
            IndexOutcome::Skipped(reason)
        } else {
            // The page arrived fine; a store failure must not lose it.
            self.store_page(
                &page.final_url,
                &page.parsed,
                fetched_at,
                DocSource::AgentFetch,
                false,
            )
            .await
            .unwrap_or_else(|err| {
                IndexOutcome::Skipped(format!("index error: {}", err.public_message()))
            })
        };

        let mut title = std::mem::take(&mut page.parsed.extracted.title);
        let mut markdown = std::mem::take(&mut page.parsed.extracted.markdown);
        let mut html = None;
        if let Some(shaped) = shaped {
            title = shaped.extracted.title;
            markdown = shaped.extracted.markdown;
            html = Some(shaped.html);
        }
        let rendered = page.render.is_some();
        let (mut screenshots, mut action_scrapes) = (Vec::new(), Vec::new());
        if let Some(r) = page.render.take() {
            notices.extend(r.notices);
            screenshots = r.screenshots;
            action_scrapes = r.scrapes;
        }
        let info = StatusInfo::of(unusable.map_or(ScrapeStatus::Success, |u| u.status()));
        Ok(Live::Fresh(Box::new(ScrapeOutput {
            url,
            final_url: page.final_url,
            status: page.status,
            content_type: page.content_type,
            title,
            description: page.parsed.description,
            language: page.parsed.lang,
            markdown,
            html: if opts.formats.html { html } else { None },
            raw_html: if opts.formats.raw_html {
                page.html
            } else {
                None
            },
            links: page.parsed.links,
            screenshots,
            action_scrapes,
            fetched_at,
            rendered,
            from_cache: false,
            indexed,
            notices,
            scrape_status: info.status,
            retryable: info.retryable,
            retry_after_secs: None,
            stale: false,
            age_secs: None,
        })))
    }

    /// Parses rendered HTML through the worker pool, like fetched HTML. The HTML is kept
    /// only when `keep_html`, otherwise it moves into the parse job.
    async fn page_from_render(
        &self,
        mut r: Rendered,
        keep_html: bool,
    ) -> Result<Page, EngineError> {
        let html = std::mem::take(&mut r.html);
        let kept = keep_html.then(|| html.clone());
        let mut parsed = self
            .parse_body(Body::Html(html), Validators::default(), &r.final_url)
            .await?;
        // The browser ran the page's scripts, and the scripts left in its DOM no longer make it
        // a shell. But a page that still shows (almost) no text after the render is a shell
        // the render did not fix: it stays `NeedsJs`, a failure.
        match parsed.verdict {
            Verdict::Sparse => parsed.verdict = Verdict::Thin,
            Verdict::NeedsJs
                if parsed.extracted.text.chars().count() >= crate::quality::SHELL_MAX_CHARS =>
            {
                parsed.verdict = Verdict::Thin;
            }
            _ => {}
        }
        Ok(Page {
            final_url: r.final_url.clone(),
            status: r.status.unwrap_or(200),
            content_type: "text/html".to_owned(),
            parsed,
            html: kept,
            render: Some(r),
        })
    }

    /// Opens the page in the browser. The URL rules are checked first (the browser's own
    /// requests are proxied by the egress policy), and again for the URL the browser ends on.
    /// robots.txt gates indexing only: when `index` is set, a page robots forbids is neither
    /// rendered nor stored; otherwise it is rendered like any page the caller asked for. The
    /// whole browser session runs under one deadline ([`render_budget`]) and the page is closed
    /// on every exit.
    async fn render(
        &self,
        url: &Url,
        opts: &ScrapeOptions,
        index: bool,
    ) -> Result<Rendered, EngineError> {
        if non_html_extension(url) {
            return Err(EngineError::Refused(NOT_HTML.into()));
        }
        if !final_url_indexable(url) {
            return Err(EngineError::Refused("the URL cannot be rendered".into()));
        }
        if index && !self.robots.allowed(&self.fetcher, url).await {
            return Err(EngineError::Refused(
                "robots.txt disallows rendering this URL".into(),
            ));
        }
        let timeout = opts.timeout.min(MAX_RENDER_TIMEOUT);
        let page = self.browser().open_page(opts.profile.as_deref()).await?;
        let work = self.render_page(&page, url, opts, timeout, index);
        let result = tokio::time::timeout(render_budget(timeout, !opts.actions.is_empty()), work)
            .await
            .unwrap_or(Err(EngineError::Browser(BrowserError::Timeout)));
        page.close().await;
        result
    }

    async fn render_page(
        &self,
        page: &crate::browser::PageHandle,
        url: &Url,
        opts: &ScrapeOptions,
        timeout: Duration,
        index: bool,
    ) -> Result<Rendered, EngineError> {
        let nav = page.navigate(url, timeout).await?;
        if crate::urlpolicy::has_credentials(&nav.final_url) {
            return Err(EngineError::Refused("the URL carries credentials".into()));
        }
        let final_url = canonicalize(nav.final_url.as_str())?;
        if self.prefs().await?.is_excluded_url(&final_url) {
            return Err(EngineError::Refused(crate::engine::EXCLUDED_TEXT.into()));
        }
        if final_url != *url
            && !(final_url_indexable(&final_url)
                && (!index || self.robots.allowed(&self.fetcher, &final_url).await))
        {
            return Err(EngineError::Refused(
                "the page redirected to a URL that cannot be rendered".into(),
            ));
        }
        // shortcut: a script that fails to run leaves the check out, never fails the render.
        if let Ok(kind) = page.eval_isolated("document.contentType").await
            && let Some(kind) = kind.as_str()
            && !(kind.starts_with("text/html") || kind.starts_with("application/xhtml"))
        {
            return Err(EngineError::Refused(NOT_HTML.into()));
        }
        if let Some(w) = &opts.wait_for {
            page.wait(w, timeout).await?;
        }
        let (mut screenshots, mut scrapes) = (Vec::new(), Vec::new());
        let mut notices = Vec::new();
        let mut kept = 0usize;
        if !opts.actions.is_empty() {
            for result in self.browser().run_actions(page, &opts.actions).await? {
                match result {
                    ActionResult::Screenshot(s) => {
                        keep(&mut screenshots, s.bytes.len(), s, &mut kept, &mut notices);
                    }
                    ActionResult::Scrape(h) => {
                        keep(&mut scrapes, h.len(), h, &mut kept, &mut notices);
                    }
                    ActionResult::Done => {}
                }
            }
        }
        // A wait or an action may have navigated (JS redirect, link click): validate the URL
        // the captured page actually came from, not only the one navigation started on.
        let final_url = if opts.wait_for.is_some() || !opts.actions.is_empty() {
            let current = page
                .current_url()
                .await?
                .unwrap_or_else(|| final_url.clone());
            if crate::urlpolicy::has_credentials(&current) {
                return Err(EngineError::Refused("the URL carries credentials".into()));
            }
            let current = canonicalize(current.as_str())?;
            if self.prefs().await?.is_excluded_url(&current) {
                return Err(EngineError::Refused(crate::engine::EXCLUDED_TEXT.into()));
            }
            if !final_url_indexable(&current)
                || (index && !self.robots.allowed(&self.fetcher, &current).await)
            {
                return Err(EngineError::Refused(
                    "the page navigated to a URL that cannot be rendered".into(),
                ));
            }
            current
        } else {
            final_url
        };
        let html = page.html().await?;
        if let Some(shot) = opts.formats.screenshot {
            screenshots.push(page.screenshot(shot.full_page).await?);
        }
        notices.extend(page.take_notices());
        Ok(Rendered {
            final_url,
            status: nav.status,
            html,
            screenshots,
            scrapes,
            notices,
        })
    }
}

const NOT_HTML: &str = "not an HTML page";
/// Session wall-clock the browser allows for actions (Task 22's limit).
const ACTIONS_WALL: Duration = Duration::from_secs(600);
/// Room for `html()` and a screenshot, each bounded by the browser's own 15 s.
const RENDER_SLACK: Duration = Duration::from_secs(30);

/// Deadline for a whole render: a navigation and a wait, the final capture and, when there are
/// actions, their own wall-clock limit.
fn render_budget(timeout: Duration, has_actions: bool) -> Duration {
    let actions = if has_actions {
        ACTIONS_WALL
    } else {
        Duration::ZERO
    };
    timeout.min(MAX_RENDER_TIMEOUT) * 2 + RENDER_SLACK + actions
}

/// Whether the URL path ends in an extension of a file that is not a web page.
fn non_html_extension(url: &Url) -> bool {
    const NON_HTML: [&str; 11] = [
        "pdf", "zip", "gz", "png", "jpg", "jpeg", "gif", "webp", "mp4", "mp3", "exe",
    ];
    let name = url.path().rsplit('/').next().unwrap_or("");
    name.rsplit_once('.').is_some_and(|(_, ext)| {
        let ext = ext.to_ascii_lowercase();
        ext == "dmg" || NON_HTML.contains(&ext.as_str())
    })
}

/// Keeps `item` while the page's action output stays under `MAX_ACTION_OUTPUT`.
fn keep<T>(out: &mut Vec<T>, size: usize, item: T, kept: &mut usize, notices: &mut Vec<String>) {
    if kept.saturating_add(size) > MAX_ACTION_OUTPUT {
        let note = "action output limit reached; later results dropped";
        if !notices.iter().any(|n| n == note) {
            notices.push(note.to_owned());
        }
        return;
    }
    *kept += size;
    out.push(item);
}

/// Whether the HTML contains a `<script` tag (ASCII case-insensitive).
fn has_script(html: &str) -> bool {
    html.as_bytes()
        .windows(7)
        .any(|w| w.eq_ignore_ascii_case(b"<script"))
}

/// A scrape result with `screenshots` captures and `scrapes` action scrapes (tests).
#[cfg(test)]
pub(crate) fn test_output(screenshots: usize, scrapes: usize) -> ScrapeOutput {
    let url = Url::parse("http://a.test/p").unwrap();
    ScrapeOutput {
        url: url.clone(),
        final_url: url,
        status: 200,
        content_type: "text/html".into(),
        title: String::new(),
        description: None,
        language: None,
        markdown: String::new(),
        html: None,
        raw_html: None,
        links: Vec::new(),
        screenshots: (0..screenshots)
            .map(|n| Screenshot {
                mime: "image/jpeg",
                bytes: vec![n as u8],
            })
            .collect(),
        action_scrapes: vec!["<p>x</p>".into(); scrapes],
        fetched_at: 0,
        rendered: true,
        from_cache: false,
        indexed: IndexOutcome::Disabled,
        notices: Vec::new(),
        scrape_status: ScrapeStatus::Success,
        retryable: false,
        retry_after_secs: None,
        stale: false,
        age_secs: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_gets_a_host_and_never_a_path_or_secret() {
        assert_eq!(
            log_host("HTTPS://Example.org/a/b?api_key=SECRET#x"),
            "example.org"
        );
        assert_eq!(log_host("https://u:SECRET@h.test/p"), "h.test");
        assert_eq!(log_host("not a url SECRET"), "<unparsed>");
    }

    #[test]
    fn page_screenshot_is_the_last_and_actions_keep_the_rest() {
        let out = test_output(3, 1);
        let (shot, actions) = out.screenshot_and_actions(true);
        // The capture of the `screenshot` format comes after the two action screenshots.
        assert_eq!(shot.as_deref(), Some("data:image/jpeg;base64,Ag=="));
        let actions = actions.unwrap();
        assert_eq!(
            actions["screenshots"],
            json!(["data:image/jpeg;base64,AA==", "data:image/jpeg;base64,AQ=="])
        );
        assert_eq!(
            actions["scrapes"],
            json!([{"url": "http://a.test/p", "html": "<p>x</p>"}])
        );

        let (shot, actions) = out.screenshot_and_actions(false);
        assert!(shot.is_none());
        assert_eq!(actions.unwrap()["screenshots"].as_array().unwrap().len(), 3);
        assert_eq!(test_output(0, 0).screenshot_and_actions(true), (None, None));
    }

    #[test]
    fn render_budget_is_bounded() {
        let huge = Duration::from_secs(3600);
        assert_eq!(render_budget(huge, false), Duration::from_secs(90));
        assert_eq!(render_budget(huge, true), Duration::from_secs(690));
        assert!(render_budget(Duration::from_millis(100), false) < Duration::from_secs(31));
    }

    #[test]
    fn non_html_extensions() {
        let u = |s: &str| Url::parse(s).unwrap();
        assert!(non_html_extension(&u("http://a.test/x/report.PDF?y=1")));
        assert!(non_html_extension(&u("http://a.test/app.dmg")));
        assert!(!non_html_extension(&u("http://a.test/page.html")));
        assert!(!non_html_extension(&u("http://a.test/dir.pdf/")));
    }
}
