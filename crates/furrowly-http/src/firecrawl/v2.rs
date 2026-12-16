//! Firecrawl v2 `POST /v2/scrape` and `POST /v2/map`. Request bodies are hostile: every error
//! is a short fixed or `public_message` text in the Firecrawl error shape, never a path.

use std::collections::BTreeMap;
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::State;
use axum::extract::rejection::BytesRejection;
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::post;
use furrowly_core::browser::discover::NOT_FOUND_MESSAGE;
use furrowly_core::browser::{BrowserError, PageAction, Target, WaitFor};
use furrowly_core::engine::{Engine, EngineError, public_text_for};
use furrowly_core::fetch::FetchError;
use furrowly_core::map::{MAP_MAX_LIMIT, MapOptions, SitemapMode};
use furrowly_core::research::sanitize;
use furrowly_core::scrape::{Formats, RenderMode, ScrapeOptions, ScrapeOutput, ScreenshotOpts};
use furrowly_core::status::DEADLINE_NOTICE;
use furrowly_core::structured::extract::{ExtractRequest, ExtractTargets};
use furrowly_core::structured::jschema::ExtractSchema;
use furrowly_core::team::{Caller, restrict_scrape};
use serde::de::DeserializeOwned;
use serde_json::Value;
use tokio::time::{Instant, timeout_at};

use super::dto::{
    ActionSpec, DocumentDto, FormatSpec, MapLinkDto, MapRequestDto, MapResponseDto, MetadataDto,
    ScrapeOptionsDto, ScrapeRequestDto, ScrapeResponseDto, ignored_and_rejected,
    map_ignored_and_rejected,
};
use crate::team::Who;
use crate::{ApiState, Family, error_response};

const MAX_URL_BYTES: usize = 4096;
const MAX_ACTIONS: usize = 50;
const MAX_WAIT_MS: u64 = 30_000;
const MAX_ERROR_ECHO: usize = 160;
/// The 408 body when `timeout` passes before the page itself arrives.
const SCRAPE_TIMED_OUT: &str = "Scrape timed out (budget_exhausted)";

pub fn routes() -> Router<ApiState> {
    Router::new()
        .route("/v2/scrape", post(scrape))
        .route("/v2/map", post(map))
}

/// A Firecrawl-shaped error: status plus public text.
pub(crate) struct Fail(pub StatusCode, pub String);

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        error_response(Family::Firecrawl, self.0, &self.1)
    }
}

pub(crate) fn bad(msg: impl Into<String>) -> Fail {
    Fail(StatusCode::BAD_REQUEST, msg.into())
}

/// 400 for caller mistakes, 502 for fetch failures, 500 otherwise; text is always public,
/// and for a `remote` (team key) caller never names the exclusion list.
pub(crate) fn engine_fail(e: &EngineError, remote: bool) -> Fail {
    // Callers only see the public text; the operator log (stderr) keeps the real cause.
    if matches!(e, EngineError::Browser(_)) {
        eprintln!("furrowly: browser request failed: {e}");
    }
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
        // Every browser session is taken: the caller may retry. Other limits (actions, page
        // loads, screenshot size) are not transient.
        EngineError::Browser(BrowserError::LimitReached("browser sessions" | "sessions")) => {
            StatusCode::SERVICE_UNAVAILABLE
        }
        // A page that arrived but cannot be used (shell, wall, empty) is the upstream's.
        EngineError::Fetch(_) | EngineError::Unusable(_) => StatusCode::BAD_GATEWAY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    Fail(status, e.public_message_for(remote))
}

pub(crate) fn json_object(body: Result<Bytes, BytesRejection>) -> Result<Value, Fail> {
    let bytes = body.map_err(|r| Fail(r.status(), "request body rejected".into()))?;
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(v) if v.is_object() => Ok(v),
        Ok(_) => Err(bad("request body must be a JSON object")),
        Err(_) => Err(bad("request body is not valid JSON")),
    }
}

pub(crate) fn decode<T: DeserializeOwned>(v: Value) -> Result<T, Fail> {
    serde_json::from_value(v).map_err(|e| {
        let text: String = e.to_string().chars().take(MAX_ERROR_ECHO).collect();
        bad(format!("invalid request: {text}"))
    })
}

pub(crate) fn check_url(url: &str) -> Result<(), Fail> {
    if url.trim().is_empty() {
        Err(bad("url is required"))
    } else if url.len() > MAX_URL_BYTES {
        Err(bad("url is too long"))
    } else {
        Ok(())
    }
}

pub(crate) fn untrusted(r: impl IntoResponse) -> Response {
    let mut r = r.into_response();
    r.headers_mut()
        .insert("x-furrowly-content", HeaderValue::from_static("untrusted"));
    r
}

/// [`sanitize`] on every string in `v` (stored job documents, LLM extraction output): page
/// text must not carry control, bidi or invisible characters to an agent.
pub(crate) fn sanitize_json(v: &mut Value) {
    match v {
        Value::String(s) => *s = sanitize(s),
        Value::Array(a) => a.iter_mut().for_each(sanitize_json),
        Value::Object(o) => o.values_mut().for_each(sanitize_json),
        _ => {}
    }
}

pub(crate) fn join(names: &[String]) -> String {
    names.join(", ")
}

/// Firecrawl scrape options → engine options. `json` has no engine format: the caller runs
/// `extract_page` for it.
pub(crate) fn to_scrape_options(d: &ScrapeOptionsDto) -> Result<ScrapeOptions, String> {
    let mut formats = Formats {
        markdown: d.formats.is_empty(),
        ..Formats::default()
    };
    for spec in &d.formats {
        match spec {
            FormatSpec::Markdown => formats.markdown = true,
            FormatSpec::Html => formats.html = true,
            FormatSpec::RawHtml => formats.raw_html = true,
            FormatSpec::Links => formats.links = true,
            FormatSpec::Screenshot { full_page } => {
                formats.screenshot = Some(ScreenshotOpts {
                    full_page: *full_page,
                });
            }
            FormatSpec::Json { .. } => {}
            FormatSpec::Other(name) => return Err(format!("Unsupported by Furrowly: {name}")),
        }
    }
    if d.actions.len() > MAX_ACTIONS {
        return Err(format!("at most {MAX_ACTIONS} actions are supported"));
    }
    let actions = d
        .actions
        .iter()
        .map(to_action)
        .collect::<Result<Vec<_>, _>>()?;
    let wait = d.wait_for.min(MAX_WAIT_MS);
    Ok(ScrapeOptions {
        formats,
        shape: furrowly_core::extract::Shape {
            only_main_content: d.only_main_content,
            include_tags: d.include_tags.clone(),
            exclude_tags: d.exclude_tags.clone(),
            remove_base64_images: d.remove_base64_images,
        },
        render: if d.wait_for > 0 {
            RenderMode::Always
        } else {
            RenderMode::Auto
        },
        wait_for: (wait > 0).then_some(WaitFor::Ms(wait)),
        // The engine caps renders at 30 s on top of this.
        timeout: Duration::from_millis(d.timeout.clamp(1_000, 120_000)),
        // 0 means "never serve from the index".
        max_age: (d.max_age > 0).then(|| Duration::from_millis(d.max_age)),
        // maxAge 0 asks for a fresh page.
        refresh: d.max_age == 0,
        allow_stale: false,
        index: d.store_in_cache,
        profile: d.profile.as_ref().and_then(|p| p.name.clone()),
        actions,
    })
}

fn to_action(a: &ActionSpec) -> Result<PageAction, String> {
    Ok(match a {
        ActionSpec::Wait {
            milliseconds: Some(ms),
            ..
        } => PageAction::Wait(WaitFor::Ms((*ms).min(MAX_WAIT_MS))),
        ActionSpec::Wait {
            selector: Some(s), ..
        } => PageAction::Wait(WaitFor::Selector(s.clone())),
        ActionSpec::Wait { .. } => return Err("wait action needs milliseconds or selector".into()),
        ActionSpec::Click { selector } => PageAction::Click(Target::Selector(selector.clone())),
        // The engine types into the focused element.
        ActionSpec::Write { text } => PageAction::Write(text.clone()),
        ActionSpec::Press { key } => PageAction::Press(key.clone()),
        ActionSpec::Scroll {
            direction,
            selector,
        } => PageAction::Scroll {
            down: direction.as_deref() != Some("up"),
            target: selector.clone().map(Target::Selector),
        },
        ActionSpec::Screenshot { full_page } => PageAction::Screenshot {
            full_page: *full_page,
        },
        ActionSpec::Scrape => PageAction::Scrape,
        ActionSpec::Other(name) => return Err(format!("Unsupported by Furrowly: {name}")),
    })
}

pub(crate) fn to_document(
    out: &ScrapeOutput,
    formats: &[FormatSpec],
    json: Option<Value>,
    warning: Option<String>,
) -> DocumentDto {
    let has = |f: fn(&FormatSpec) -> bool| formats.iter().any(f);
    // The same mapping as a job's documents.
    let (screenshot, actions) =
        out.screenshot_and_actions(has(|f| matches!(f, FormatSpec::Screenshot { .. })));
    // Every page-derived string is sanitized; the JSON values too.
    let non_empty = |s: &str| (!s.is_empty()).then(|| sanitize(s));
    let clean = |mut v: Value| {
        sanitize_json(&mut v);
        v
    };
    DocumentDto {
        markdown: (formats.is_empty() || has(|f| matches!(f, FormatSpec::Markdown)))
            .then(|| sanitize(&out.markdown)),
        html: has(|f| matches!(f, FormatSpec::Html))
            .then(|| out.html.as_deref().map(sanitize))
            .flatten(),
        raw_html: has(|f| matches!(f, FormatSpec::RawHtml))
            .then(|| out.raw_html.as_deref().map(sanitize))
            .flatten(),
        links: has(|f| matches!(f, FormatSpec::Links))
            .then(|| out.links.iter().map(ToString::to_string).collect()),
        screenshot,
        json: json.map(clean),
        actions: actions.map(clean),
        warning,
        metadata: MetadataDto {
            title: non_empty(&out.title),
            description: out.description.as_deref().map(sanitize),
            language: out.language.as_deref().map(sanitize),
            source_url: Some(out.url.to_string()),
            url: Some(out.final_url.to_string()),
            status_code: Some(out.status),
            content_type: non_empty(&out.content_type),
            error: None,
            scrape_status: Some(out.scrape_status.as_str().to_owned()),
            retryable: Some(out.retryable),
            stale: out.stale.then_some(true),
        },
    }
}

/// Scrapes `url` with Firecrawl options for `/v1/scrape` and `/v2/scrape` (the v1 mappers),
/// with `timeout` as the end-to-end deadline. Crawl and batch jobs do not use it.
pub(crate) async fn scrape_document(
    engine: &Engine,
    url: &str,
    dto: &ScrapeOptionsDto,
    caller: &Caller,
) -> Result<DocumentDto, Fail> {
    check_url(url)?;
    let (ignored, rejected) = ignored_and_rejected(dto);
    if !rejected.is_empty() {
        return Err(bad(format!("Unsupported by Furrowly: {}", join(&rejected))));
    }
    let mut opts = to_scrape_options(dto).map_err(bad)?;
    restrict_scrape(caller, &mut opts).map_err(bad)?;
    let json_spec = dto.formats.iter().find_map(|f| match f {
        FormatSpec::Json { schema, prompt } => Some((schema, prompt)),
        _ => None,
    });
    // `extract_page` fetches the page itself (indexing only when `opts.index`), so it
    // cannot drive a browser profile.
    if json_spec.is_some() && opts.profile.is_some() {
        return Err(bad("Unsupported by Furrowly: json format with a profile"));
    }
    // `timeout` is the whole request's deadline: page and JSON extraction together. An
    // unfinished step is dropped (cancelled) when it passes.
    let deadline = Instant::now() + Duration::from_millis(dto.timeout.clamp(1_000, 120_000));
    // `scrape_until` counts a scrape the deadline drops as budget_exhausted (H8).
    let out = timeout_at(deadline, engine.scrape_until(url, &opts, Some(deadline)))
        .await
        .map_err(|_| Fail(StatusCode::REQUEST_TIMEOUT, SCRAPE_TIMED_OUT.into()))?
        .map_err(|e| engine_fail(&e, caller.remote))?;
    let mut late = false;
    let json = match json_spec {
        Some((schema, prompt)) => {
            let run = extract_json(
                engine,
                url,
                schema,
                prompt,
                (opts.render, opts.index),
                caller.remote,
            );
            match timeout_at(deadline, run).await {
                Ok(json) => Some(json?),
                // The page is kept; the caller is told the extraction ran out of time.
                Err(_) => {
                    late = true;
                    None
                }
            }
        }
        None => None,
    };
    let mut warning =
        (!ignored.is_empty()).then(|| format!("Ignored by Furrowly: {}", join(&ignored)));
    let mut warn = |text: &str| {
        warning = Some(match warning.take() {
            Some(w) => format!("{w}. {text}"),
            None => text.to_owned(),
        });
    };
    if out.notices.iter().any(|n| n == NOT_FOUND_MESSAGE) {
        warn(NOT_FOUND_MESSAGE);
    }
    if late {
        warn(&format!("json extraction skipped; {DEADLINE_NOTICE}"));
    }
    Ok(to_document(&out, &dto.formats, json, warning))
}

async fn extract_json(
    engine: &Engine,
    url: &str,
    schema: &Option<Value>,
    prompt: &Option<String>,
    (render, index): (RenderMode, bool),
    remote: bool,
) -> Result<Value, Fail> {
    let schema = schema
        .as_ref()
        .map(ExtractSchema::parse)
        .transpose()
        .map_err(|e| engine_fail(&EngineError::Extract(e.to_string()), remote))?;
    let req = ExtractRequest {
        targets: ExtractTargets::Urls(vec![url.to_owned()]),
        schema: None,
        instructions: prompt.clone(),
        selectors: BTreeMap::new(),
        render,
        include_subdomains: false,
        use_sitemap: false,
        index,
        use_llm: true,
    };
    let page = engine.extract_page(url, schema.as_ref(), &req).await;
    match page.error {
        Some(message) => Err(bad(public_text_for(remote, message))),
        None => Ok(Value::Object(page.data)),
    }
}

async fn scrape(
    State(st): State<ApiState>,
    Who(caller): Who,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Fail> {
    let req: ScrapeRequestDto = decode(json_object(body)?)?;
    let data = scrape_document(&st.engine, &req.url, &req.opts, &caller).await?;
    Ok(untrusted(Json(ScrapeResponseDto {
        success: true,
        data,
    })))
}

async fn map(
    State(st): State<ApiState>,
    Who(caller): Who,
    body: Result<Bytes, BytesRejection>,
) -> Result<Response, Fail> {
    let links = map_links(&st, json_object(body)?, &caller).await?;
    Ok(untrusted(Json(MapResponseDto {
        success: true,
        links,
    })))
}

/// Maps a site from a Firecrawl map body (shared with the v1 mapper).
pub(crate) async fn map_links(
    st: &ApiState,
    v: Value,
    caller: &Caller,
) -> Result<Vec<MapLinkDto>, Fail> {
    // Firecrawl defaults both flags to true; the DTO cannot tell absent from false.
    let absent = |k: &str| v.get(k).is_none();
    let (sub_absent, query_absent) = (absent("includeSubdomains"), absent("ignoreQueryParameters"));
    let req: MapRequestDto = decode(v)?;
    check_url(&req.url)?;
    let _ = map_ignored_and_rejected(&req);
    let sitemap = match req.sitemap.as_deref() {
        None | Some("include") => SitemapMode::Include,
        Some("skip") => SitemapMode::Skip,
        Some("only") => SitemapMode::Only,
        Some(_) => return Err(bad("sitemap must be include, skip or only")),
    };
    let opts = MapOptions {
        search: req.search.clone().filter(|s| !s.trim().is_empty()),
        limit: usize::try_from(req.limit.unwrap_or(MAP_MAX_LIMIT as u32))
            .unwrap_or(MAP_MAX_LIMIT)
            .clamp(1, MAP_MAX_LIMIT),
        sitemap,
        include_subdomains: sub_absent || req.include_subdomains,
        ignore_query: query_absent || req.ignore_query_parameters,
        ..MapOptions::default()
    };
    let run = st.engine.map_site(&req.url, &opts);
    let result = match req.timeout {
        Some(ms) => tokio::time::timeout(Duration::from_millis(ms.clamp(1_000, 120_000)), run)
            .await
            .map_err(|_| Fail(StatusCode::GATEWAY_TIMEOUT, "map timed out".into()))?,
        None => run.await,
    }
    .map_err(|e| engine_fail(&e, caller.remote))?;
    Ok(result
        .links
        .into_iter()
        .map(|l| MapLinkDto {
            url: l.url.to_string(),
            title: l.title.as_deref().map(sanitize),
            description: l.description.as_deref().map(sanitize),
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_full_browser_pool_is_503() {
        let status = |what| {
            engine_fail(
                &EngineError::Browser(BrowserError::LimitReached(what)),
                true,
            )
            .0
        };
        assert_eq!(status("browser sessions"), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(status("sessions"), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(status("actions"), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            status("screenshot larger than 5 MiB"),
            StatusCode::INTERNAL_SERVER_ERROR
        );
    }
}
