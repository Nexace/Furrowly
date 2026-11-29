//! Scrape: fetch a page, render it in the browser when asked (or when it looks empty), shape
//! it and, unless a named profile is involved, index it.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::browser::discover::NOT_FOUND_MESSAGE;
use crate::browser::{ActionResult, BrowserError, PageAction, Screenshot, WaitFor};
use crate::engine::{
    Engine, EngineError, IndexOutcome, Parsed, REDIRECT_REFUSED, final_indexable,
    final_url_indexable, indexable, join_blocking,
};
use crate::extract::{Shape, shaped_extract};
use crate::fetch::{Body, Validators};
use crate::store::{ContentKind, DocSource};
use crate::urlnorm::{Url, canonicalize};

/// Text shorter than this, in a page with scripts, makes `render: auto` render it.
pub const AUTO_RENDER_MIN_TEXT_CHARS: usize = 200;
/// Total bytes of screenshots and `scrape` action results kept from one page's actions.
const MAX_ACTION_OUTPUT: usize = 20 * 1024 * 1024;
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
            index: true,
            profile: None,
            actions: Vec::new(),
        }
    }
}

mod ms {
    use std::time::Duration;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(d: &Duration, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Duration, D::Error> {
        Ok(Duration::from_millis(u64::deserialize(d)?))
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

impl Engine {
    /// Fetches `url` (plain, or in the browser when asked or when the page looks empty),
    /// shapes it and, unless a named profile is used, indexes it like `fetch_page`.
    pub async fn scrape(
        &self,
        url: &str,
        opts: &ScrapeOptions,
    ) -> Result<ScrapeOutput, EngineError> {
        // A named profile holds logged-in content: nothing of it is ever stored.
        let index = opts.index && opts.profile.is_none();
        let url = if index {
            indexable(url)?
        } else {
            canonicalize(url)?
        };
        if let Some(age) = opts.max_age {
            let f = &opts.formats;
            let cacheable = f.markdown
                && !(f.html || f.raw_html || f.links)
                && f.screenshot.is_none()
                && opts.shape == Shape::default()
                && opts.actions.is_empty()
                && opts.profile.is_none();
            if cacheable && let Some(hit) = self.scrape_cached(&url, age).await? {
                return Ok(hit);
            }
        }
        let forced = opts.render == RenderMode::Always
            || opts.formats.screenshot.is_some()
            || !opts.actions.is_empty()
            || opts.profile.is_some();
        if forced && opts.render == RenderMode::Never {
            return Err(EngineError::Unsupported(
                "render: never cannot take screenshots, run actions or use a profile".into(),
            ));
        }
        let needs_shape = opts.shape != Shape::default() || opts.formats.html;
        let keep_html = opts.formats.raw_html || needs_shape;
        let mut notices = Vec::new();

        let mut allowed = false;
        let mut final_ok = true;
        let mut page = if forced {
            // Nothing is fetched here: `render` runs the robots and URL gate first.
            let r = self.render(&url, opts).await?;
            self.page_from_render(r).await?
        } else {
            allowed = index && self.robots.allowed(&self.fetcher, &url).await;
            let (final_url, raw) = self.fetch_raw(&url).await?;
            final_ok = final_indexable(&raw, &final_url);
            // A redirect can land on a path or origin robots.txt forbids.
            if allowed && final_url != url && final_ok {
                allowed = self.robots.allowed(&self.fetcher, &final_url).await;
            }
            let (status, content_type) = (raw.status, raw.content_type.clone());
            let is_html = matches!(raw.body, Body::Html(_));
            let scripted = matches!(&raw.body, Body::Html(h) if has_script(h));
            let html = match &raw.body {
                Body::Html(h) if keep_html => Some(h.clone()),
                _ => None,
            };
            let parsed = self.parse(raw, &final_url).await?;
            let thin =
                is_html && parsed.extracted.text.chars().count() < AUTO_RENDER_MIN_TEXT_CHARS;
            let mut page = Page {
                final_url,
                status,
                content_type,
                parsed,
                html,
                render: None,
            };
            if thin && opts.render == RenderMode::Never {
                notices.push(THIN_NOTICE.to_owned());
            } else if thin && scripted && opts.render == RenderMode::Auto {
                match self.render(&page.final_url, opts).await {
                    Ok(r) => page = self.page_from_render(r).await?,
                    Err(EngineError::Browser(BrowserError::NotFound)) => {
                        notices.push(NOT_FOUND_MESSAGE.to_owned());
                    }
                    Err(e) => notices.push(format!("render failed: {e}")),
                }
                if page.render.is_some() {
                    // The browser may have ended on another URL than the fetch.
                    final_ok = final_url_indexable(&page.final_url);
                    allowed = index && self.robots.allowed(&self.fetcher, &page.final_url).await;
                }
            }
            page
        };
        if forced {
            final_ok = final_url_indexable(&page.final_url);
            allowed = index && self.robots.allowed(&self.fetcher, &page.final_url).await;
        }

        let fetched_at = self.clock.now();
        let indexed = if !index {
            IndexOutcome::Disabled
        } else if !final_ok {
            IndexOutcome::Skipped(REDIRECT_REFUSED.into())
        } else if !allowed {
            IndexOutcome::Skipped("robots.txt".into())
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
            .unwrap_or_else(|err| IndexOutcome::Skipped(format!("index error: {err}")))
        };

        let mut title = std::mem::take(&mut page.parsed.extracted.title);
        let mut markdown = std::mem::take(&mut page.parsed.extracted.markdown);
        let mut html = None;
        if needs_shape && let Some(source) = page.html.clone() {
            let (base, shape) = (page.final_url.clone(), opts.shape.clone());
            // Bounded by `shaped_extract`'s own size and depth caps.
            let shaped = join_blocking(move || shaped_extract(&source, &base, &shape)).await??;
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
        Ok(ScrapeOutput {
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
        })
    }

    /// The stored page when it is younger than `max_age`.
    async fn scrape_cached(
        &self,
        url: &Url,
        max_age: Duration,
    ) -> Result<Option<ScrapeOutput>, EngineError> {
        let now = self.clock.now();
        let max = i64::try_from(max_age.as_secs()).unwrap_or(i64::MAX);
        let key = url.clone();
        let hit = self
            .with_store(move |store| {
                let Some(doc) = store.doc_by_url(&key)? else {
                    return Ok(None);
                };
                if now.saturating_sub(doc.fetched_at) > max {
                    return Ok(None);
                }
                let markdown = store.markdown(doc.id)?;
                store.touch(doc.id)?;
                Ok(Some((doc, markdown)))
            })
            .await?;
        Ok(hit.map(|(doc, markdown)| ScrapeOutput {
            url: url.clone(),
            final_url: url.clone(),
            status: 200,
            content_type: match doc.content_kind {
                ContentKind::Html => "text/html",
                ContentKind::Pdf => "application/pdf",
                ContentKind::Text => "text/plain",
            }
            .to_owned(),
            title: doc.title,
            description: None,
            language: None,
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
            notices: Vec::new(),
        }))
    }

    /// Parses rendered HTML through the worker pool, like fetched HTML.
    async fn page_from_render(&self, r: Rendered) -> Result<Page, EngineError> {
        let parsed = self
            .parse_body(
                Body::Html(r.html.clone()),
                Validators::default(),
                &r.final_url,
            )
            .await?;
        Ok(Page {
            final_url: r.final_url.clone(),
            status: r.status.unwrap_or(200),
            content_type: "text/html".to_owned(),
            parsed,
            html: Some(r.html.clone()),
            render: Some(r),
        })
    }

    /// Opens the page in the browser. robots.txt and the URL rules are checked first (the
    /// browser's own requests are proxied by the egress policy), and again for the URL the
    /// browser ends on; a page robots forbids is never returned.
    async fn render(&self, url: &Url, opts: &ScrapeOptions) -> Result<Rendered, EngineError> {
        if !final_url_indexable(url) {
            return Err(EngineError::Refused("the URL cannot be rendered".into()));
        }
        if !self.robots.allowed(&self.fetcher, url).await {
            return Err(EngineError::Refused(
                "robots.txt disallows rendering this URL".into(),
            ));
        }
        let page = self.browser().open_page(opts.profile.as_deref()).await?;
        let nav = page.navigate(url, opts.timeout).await?;
        let final_url = canonicalize(nav.final_url.as_str())?;
        if final_url != *url
            && !(final_url_indexable(&final_url)
                && self.robots.allowed(&self.fetcher, &final_url).await)
        {
            return Err(EngineError::Refused(
                "the page redirected to a URL that cannot be rendered".into(),
            ));
        }
        if let Some(w) = &opts.wait_for {
            page.wait(w, opts.timeout).await?;
        }
        let (mut screenshots, mut scrapes) = (Vec::new(), Vec::new());
        let mut notices = Vec::new();
        let mut kept = 0usize;
        if !opts.actions.is_empty() {
            for result in self.browser().run_actions(&page, &opts.actions).await? {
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
        let html = page.html().await?;
        if let Some(shot) = opts.formats.screenshot {
            screenshots.push(page.screenshot(shot.full_page).await?);
        }
        notices.extend(page.take_notices());
        page.close().await;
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
