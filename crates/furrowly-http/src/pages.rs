//! Browser pages: search, reader, feedback, OpenSearch and the stylesheet. No JavaScript.
//!
//! Everything that came from the web (titles, snippets, URLs, Markdown, provider names) is
//! untrusted. Templates escape every value; the reader body is the only `|safe` value and it
//! comes from `markdown_to_safe_html_with`. Only http, https and mailto hrefs are ever
//! emitted, and never one that points back at this server (`points_here`).
//!
//! A `GET /search` or `GET /read` acts only when `UserInitiated` is true (typed, bookmarked or
//! reached from these pages); from another site it shows a confirmation and does nothing.
//! `POST /read` and `POST /feedback` are form posts that the guard lets through on a
//! same-origin proof and the page session (`guard::is_form_route`), so they carry no token.
//! Every page but the public ones needs the session cookie that `POST /login` sets from the
//! API token; without it the guard shows the sign-in page (`sign_in`).
//!
//! Errors shown to the user are `EngineError::public_message` or fixed text.

use askama::Template;
use axum::Router;
use axum::body::Bytes;
use axum::extract::rejection::BytesRejection;
use axum::extract::{DefaultBodyLimit, State};
use axum::http::{HeaderValue, StatusCode, Uri, header};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use furrowly_core::engine::{EngineError, IndexOutcome, Mode};
use furrowly_core::feedback::Vote;
use furrowly_core::fetch::FetchError;
use furrowly_core::merge::SearchResult;
use furrowly_core::render::markdown_to_safe_html_with;
use furrowly_core::schedule::{Clock, SystemClock};
use furrowly_core::urlnorm::Url;
use serde_json::json;

use crate::{
    ApiState, Family, SMALL_BODY_LIMIT, SameOrigin, UserInitiated, current_token, error_response,
};
use crate::{guard, labels};

const MAX_QUERY_CHARS: usize = 512;
const MAX_URL_CHARS: usize = 2048;
const RESULT_LIMIT: usize = 20;
const SUGGESTIONS: usize = 8;
const TITLE_CHARS: usize = 200;
const SNIPPET_CHARS: usize = 400;
const SHOWN_URL_CHARS: usize = 120;
/// How much of an address the confirmation and not-cached pages show: the user decides on it.
const CONFIRM_URL_CHARS: usize = 512;
const NOTICE_CHARS: usize = 300;

const STYLE: &str = include_str!("../static/style.css");

/// The last search page shown, reused after a vote so the redirect costs no new search.
#[derive(Clone)]
pub struct CachedSearch {
    pub q: String,
    pub mode: Mode,
    pub page: usize,
    pub results: Vec<SearchResult>,
    pub has_next: bool,
    pub notices: Vec<String>,
}

/// The routes of this module; mounted in `router()` next to the API routes, so they sit behind
/// the guard. Never merge them onto a finished router.
pub fn routes() -> Router<ApiState> {
    Router::new()
        .route("/", get(home))
        .route("/search", get(search))
        .route("/read", get(read_page).post(read_fetch))
        .route("/feedback", post(feedback))
        .route("/login", post(login))
        .route("/opensearch.xml", get(opensearch))
        .route("/suggest", get(suggest))
        .route("/static/style.css", get(style))
        .layer(DefaultBodyLimit::max(SMALL_BODY_LIMIT))
}

// ---- templates ---------------------------------------------------------------------------

struct ModeLink {
    label: &'static str,
    href: String,
    current: bool,
}

struct ResultView {
    title: String,
    /// Set only for an http, https or mailto URL of sane length.
    href: Option<String>,
    shown_url: String,
    snippet: String,
    provenance: String,
    badge: &'static str,
    badge_class: &'static str,
    read_href: Option<String>,
    /// The URL the vote form sends: http or https only.
    vote_url: Option<String>,
    up_on: bool,
    down_on: bool,
    /// `up`, or `clear` when the result is already voted up (the button toggles).
    up_value: &'static str,
    down_value: &'static str,
}

#[derive(Template)]
#[template(path = "search.html")]
struct SearchPage {
    q: String,
    mode: &'static str,
    page: usize,
    prev_href: Option<String>,
    next_href: Option<String>,
    modes: Vec<ModeLink>,
    results: Vec<ResultView>,
    notices: Vec<String>,
    error: Option<String>,
    searched: bool,
}

impl SearchPage {
    /// The form alone (home page and empty query).
    fn form(q: &str, mode: Mode) -> SearchPage {
        let modes = if q.is_empty() {
            Vec::new()
        } else {
            labels::MODES
                .iter()
                .map(|&m| ModeLink {
                    label: labels::mode_label(m),
                    href: search_href(q, m),
                    current: m == mode,
                })
                .collect()
        };
        SearchPage {
            q: q.to_owned(),
            mode: labels::mode_param(mode),
            page: 1,
            prev_href: None,
            next_href: None,
            modes,
            results: Vec::new(),
            notices: Vec::new(),
            error: None,
            searched: false,
        }
    }

    fn failed(q: &str, mode: Mode, message: impl Into<String>) -> SearchPage {
        SearchPage {
            error: Some(message.into()),
            ..SearchPage::form(q, mode)
        }
    }
}

#[derive(Template)]
#[template(path = "confirm.html")]
struct ConfirmPage {
    lead: &'static str,
    subject: String,
    href: String,
    button: &'static str,
}

#[derive(Template)]
#[template(path = "not_cached.html")]
struct NotCachedPage {
    url: String,
    shown_url: String,
    message: Option<String>,
}

#[derive(Template)]
#[template(path = "read.html")]
struct ReadPage {
    title: String,
    href: Option<String>,
    shown_url: String,
    fetched: String,
    /// Output of `markdown_to_safe_html`: the one value the templates do not escape.
    body: String,
}

#[derive(Template)]
#[template(path = "signin.html")]
struct SignInPage {
    error: Option<&'static str>,
    next: String,
}

#[derive(Template)]
#[template(path = "opensearch.xml")]
struct OpenSearch {
    port: u16,
}

// ---- small helpers -----------------------------------------------------------------------

fn html<T: Template>(status: StatusCode, page: &T) -> Response {
    match page.render() {
        Ok(body) => (status, Html(body)).into_response(),
        Err(_) => error_response(
            Family::Page,
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal error",
        ),
    }
}

fn typed(content_type: &'static str, body: String) -> Response {
    (
        [(header::CONTENT_TYPE, HeaderValue::from_static(content_type))],
        body,
    )
        .into_response()
}

fn plain(status: StatusCode, msg: &str) -> Response {
    error_response(Family::Page, status, msg)
}

/// At most `max` characters, control characters as spaces, `…` when cut.
fn clip(text: &str, max: usize) -> String {
    let mut out: String = text
        .chars()
        .take(max)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if text.chars().nth(max).is_some() {
        out.push('…');
    }
    out
}

/// Like [`clip`], but cuts at the last word boundary within `max` characters when possible.
fn clip_words(text: &str, max: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if cleaned.chars().count() <= max {
        return cleaned;
    }
    let prefix: String = cleaned.chars().take(max).collect();
    let trimmed = if let Some((idx, _)) = prefix
        .char_indices()
        .rev()
        .find(|&(_, c)| c.is_whitespace())
    {
        if idx > 0 {
            prefix[..idx].trim_end()
        } else {
            prefix.trim_end()
        }
    } else {
        prefix.trim_end()
    };
    let mut out = trimmed.to_owned();
    out.push('…');
    out
}

/// Normalizes heading tags inside reader HTML so they start at `<h2>` and never skip levels
/// below the page's `<h1>`.
fn normalize_headings(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    let mut prev_level: usize = 1;
    let mut stack: Vec<usize> = Vec::new();
    let mut open_level: Option<usize> = None;

    while let Some(pos) = rest.find('<') {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + 1..];
        let is_close = after.starts_with('/');
        let tag_start = if is_close { &after[1..] } else { after };
        let bytes = tag_start.as_bytes();
        let is_heading = bytes.len() >= 2
            && (bytes[0] == b'h' || bytes[0] == b'H')
            && (b'1'..=b'6').contains(&bytes[1])
            && bytes
                .get(2)
                .is_some_and(|&b| b == b'>' || b.is_ascii_whitespace() || b == b'/');
        if is_heading {
            let level = (bytes[1] - b'0') as usize;
            let mapped = if is_close {
                open_level
                    .take()
                    .or_else(|| stack.pop())
                    .unwrap_or(level.max(2))
            } else {
                let next = if level <= 1 {
                    2
                } else {
                    level.clamp(2, (prev_level + 1).min(6))
                };
                prev_level = next;
                stack.push(next);
                open_level = Some(next);
                next
            };
            out.push('<');
            if is_close {
                out.push('/');
            }
            out.push('h');
            out.push((b'0' + mapped as u8) as char);
            rest = &tag_start[2..];
        } else {
            out.push('<');
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

/// Validates a post-login redirect target: must be a same-origin relative path.
pub(crate) fn sanitize_next(raw: Option<&str>) -> String {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return "/".to_owned();
    };
    if !s.starts_with('/') || s.starts_with("//") {
        return "/".to_owned();
    }
    if s.chars().any(|c| c == '\\' || c.is_control()) {
        return "/".to_owned();
    }
    let path = s.split(['?', '#']).next().unwrap_or(s);
    if path.contains(':') || path == "/login" {
        return "/".to_owned();
    }
    s.to_owned()
}

fn web_notice(notice: &str) -> String {
    clip(
        &notice.replace("or use --mode local.", "or select Local."),
        NOTICE_CHARS,
    )
}

fn status_of(error: &EngineError) -> StatusCode {
    match error {
        EngineError::Url(_)
        | EngineError::Refused(_)
        | EngineError::InvalidFilter(_)
        | EngineError::Fetch(FetchError::Blocked(_)) => StatusCode::BAD_REQUEST,
        EngineError::Fetch(_) => StatusCode::BAD_GATEWAY,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

/// Query or form parameters; the first value of a repeated name wins.
struct Params(Vec<(String, String)>);

impl Params {
    fn parse(raw: &[u8]) -> Params {
        Params(form_urlencoded::parse(raw).into_owned().collect())
    }

    fn of_uri(uri: &Uri) -> Params {
        Params::parse(uri.query().unwrap_or_default().as_bytes())
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

fn encoded(pairs: &[(&str, &str)]) -> String {
    let mut s = form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        s.append_pair(k, v);
    }
    s.finish()
}

fn search_href(q: &str, mode: Mode) -> String {
    format!(
        "/search?{}",
        encoded(&[("q", q), ("mode", labels::mode_param(mode))])
    )
}

fn search_page_href(q: &str, mode: Mode, page: usize) -> String {
    if page <= 1 {
        return search_href(q, mode);
    }
    let p = page.to_string();
    format!(
        "/search?{}",
        encoded(&[("q", q), ("mode", labels::mode_param(mode)), ("page", &p)])
    )
}

fn read_href(url: &str) -> String {
    format!("/read?{}", encoded(&[("url", url)]))
}

/// An absolute http or https URL of at most `MAX_URL_CHARS` characters.
fn web_url(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    (matches!(url.scheme(), "http" | "https") && raw.chars().count() <= MAX_URL_CHARS)
        .then_some(url)
}

/// An http(s) URL on this machine's loopback name and this server's own port. Untrusted pages
/// must not get a link into Furrowly's own pages (a click there would be a same-origin
/// navigation, and so look user-initiated); the address is shown as text instead.
fn points_here(url: &Url, port: u16) -> bool {
    matches!(url.scheme(), "http" | "https")
        && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
        && url.port_or_known_default() == Some(port)
}

/// The href of a link to a page of the web: only http, https or mailto, of sane length, and
/// not into this server.
fn link_for(url: &Url, port: u16) -> Option<String> {
    (matches!(url.scheme(), "http" | "https" | "mailto")
        && url.as_str().len() <= MAX_URL_CHARS
        && !points_here(url, port))
    .then(|| url.as_str().to_owned())
}

fn result_view(r: &SearchResult, now: i64, port: u16) -> ResultView {
    let shown_url = clip(r.url.as_str(), SHOWN_URL_CHARS);
    let title = match clip(r.title.trim(), TITLE_CHARS) {
        t if t.is_empty() => shown_url.clone(),
        t => t,
    };
    let href = link_for(&r.url, port);
    let web = web_url(r.url.as_str()).filter(|u| !points_here(u, port));
    let badge = labels::badge(&r.origin);
    ResultView {
        title,
        href,
        shown_url,
        snippet: clip_words(r.snippet.trim(), SNIPPET_CHARS),
        provenance: labels::provenance_detail(&r.origin, r.fetched_at, now),
        badge,
        badge_class: if badge == "Live" { "live" } else { "cached" },
        read_href: web.as_ref().map(|u| read_href(u.as_str())),
        vote_url: web.map(|u| u.as_str().to_owned()),
        up_on: r.vote == Some(Vote::Up),
        down_on: r.vote == Some(Vote::Down),
        up_value: if r.vote == Some(Vote::Up) {
            "clear"
        } else {
            "up"
        },
        down_value: if r.vote == Some(Vote::Down) {
            "clear"
        } else {
            "down"
        },
    }
}

// ---- GET pages ---------------------------------------------------------------------------

async fn home() -> Response {
    html(StatusCode::OK, &SearchPage::form("", Mode::Hybrid))
}

async fn search(
    State(st): State<ApiState>,
    UserInitiated(user): UserInitiated,
    uri: Uri,
) -> Response {
    let params = Params::of_uri(&uri);
    let mode = labels::parse_mode(params.get("mode"));
    let q = params.get("q").unwrap_or_default().trim();
    if q.chars().count() > MAX_QUERY_CHARS {
        let message = format!("The search is too long: at most {MAX_QUERY_CHARS} characters.");
        return html(
            StatusCode::BAD_REQUEST,
            &SearchPage::failed("", mode, message),
        );
    }
    if q.is_empty() {
        return html(StatusCode::OK, &SearchPage::form("", mode));
    }
    if !user {
        return html(
            StatusCode::OK,
            &ConfirmPage {
                lead: "Search Furrowly for",
                subject: q.to_owned(),
                href: search_href(q, mode),
                button: "Search",
            },
        );
    }
    let page = params
        .get("page")
        .and_then(|p| p.parse::<usize>().ok())
        .filter(|&p| p >= 1)
        .unwrap_or(1)
        .min(50);
    if params.get("voted").is_some()
        && let Some(cached) = cached_search(&st, q, mode, page)
    {
        return html(StatusCode::OK, &results_page(q, mode, &cached, st.port));
    }
    let offset = (page - 1) * RESULT_LIMIT;
    let fetch_limit = offset + RESULT_LIMIT + 1;
    let found = match st.engine.search(q, mode, fetch_limit).await {
        Ok(found) => found,
        Err(e) => {
            let page = SearchPage::failed(q, mode, e.public_message());
            return html(status_of(&e), &page);
        }
    };
    // History is a convenience: failing to save it never hides the results.
    let _ = st.engine.record_search(q, mode).await;
    let has_next = found.results.len() > offset + RESULT_LIMIT;
    let results: Vec<SearchResult> = found
        .results
        .into_iter()
        .skip(offset)
        .take(RESULT_LIMIT)
        .collect();
    let cached = CachedSearch {
        q: q.to_owned(),
        mode,
        page,
        results,
        has_next,
        notices: found.notices.iter().map(|n| web_notice(n)).collect(),
    };
    if let Ok(mut slot) = st.last_search.lock() {
        *slot = Some(cached.clone());
    }
    html(StatusCode::OK, &results_page(q, mode, &cached, st.port))
}

fn cached_search(st: &ApiState, q: &str, mode: Mode, page: usize) -> Option<CachedSearch> {
    st.last_search
        .lock()
        .ok()?
        .as_ref()
        .filter(|cached| cached.q == q && cached.mode == mode && cached.page == page)
        .cloned()
}

fn results_page(q: &str, mode: Mode, cached: &CachedSearch, port: u16) -> SearchPage {
    let now = SystemClock.now();
    let prev_href = (cached.page > 1).then(|| search_page_href(q, mode, cached.page - 1));
    let next_href = cached
        .has_next
        .then(|| search_page_href(q, mode, cached.page + 1));
    SearchPage {
        page: cached.page,
        prev_href,
        next_href,
        results: cached
            .results
            .iter()
            .map(|r| result_view(r, now, port))
            .collect(),
        notices: cached.notices.clone(),
        searched: true,
        ..SearchPage::form(q, mode)
    }
}

/// The cached copy of a page; never fetches.
async fn read_page(
    State(st): State<ApiState>,
    UserInitiated(user): UserInitiated,
    uri: Uri,
) -> Response {
    let params = Params::of_uri(&uri);
    let url = params.get("url").unwrap_or_default().trim();
    if url.is_empty() || url.chars().count() > MAX_URL_CHARS {
        let page = SearchPage::failed(
            "",
            Mode::Hybrid,
            "Give a page address of at most 2048 characters.",
        );
        return html(StatusCode::BAD_REQUEST, &page);
    }
    if !user {
        return html(
            StatusCode::OK,
            &ConfirmPage {
                lead: "Open the saved copy of",
                subject: clip(url, CONFIRM_URL_CHARS),
                href: read_href(url),
                button: "Open",
            },
        );
    }
    match st.engine.cached_page(url).await {
        Ok(Some(page)) => {
            let now = SystemClock.now();
            let (markdown, port) = (page.markdown, st.port);
            // Up to 2 MiB of Markdown: keep it off the async workers. Links back into this
            // server stay text, like the ones of the results.
            let Ok(body) = tokio::task::spawn_blocking(move || {
                normalize_headings(&markdown_to_safe_html_with(&markdown, &|link| {
                    Url::parse(link).is_ok_and(|u| !points_here(&u, port))
                }))
            })
            .await
            else {
                return plain(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "the page could not be rendered",
                );
            };
            let page = ReadPage {
                title: match clip(page.title.trim(), TITLE_CHARS) {
                    t if t.is_empty() => clip(page.url.as_str(), SHOWN_URL_CHARS),
                    t => t,
                },
                href: link_for(&page.url, st.port),
                shown_url: clip(page.url.as_str(), SHOWN_URL_CHARS),
                fetched: labels::relative_date(page.fetched_at, now),
                body,
            };
            html(StatusCode::OK, &page)
        }
        Ok(None) => html(StatusCode::OK, &not_cached(url, None)),
        Err(e) => {
            let page = SearchPage::failed("", Mode::Hybrid, e.public_message());
            html(status_of(&e), &page)
        }
    }
}

fn not_cached(url: &str, message: Option<String>) -> NotCachedPage {
    NotCachedPage {
        url: url.to_owned(),
        shown_url: clip(url, CONFIRM_URL_CHARS),
        message,
    }
}

async fn opensearch(State(st): State<ApiState>) -> Response {
    match (OpenSearch { port: st.port }).render() {
        Ok(xml) => typed("application/opensearchdescription+xml", xml),
        Err(_) => plain(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    }
}

/// OpenSearch suggestions from the user's own search history; no search, no network.
async fn suggest(State(st): State<ApiState>, uri: Uri) -> Response {
    let params = Params::of_uri(&uri);
    let q = params.get("q").unwrap_or_default();
    if q.chars().count() > MAX_QUERY_CHARS {
        return plain(StatusCode::BAD_REQUEST, "query too long");
    }
    let names: Vec<String> = if q.trim().is_empty() {
        Vec::new()
    } else {
        match st.engine.history(q, SUGGESTIONS).await {
            Ok(entries) => entries.into_iter().map(|e| e.query).collect(),
            Err(e) => return plain(status_of(&e), &e.public_message()),
        }
    };
    typed(
        "application/x-suggestions+json",
        json!([q, names]).to_string(),
    )
}

async fn style() -> Response {
    typed("text/css; charset=utf-8", STYLE.to_owned())
}

// ---- form posts (same-origin proof is checked by the guard) -------------------------------

/// The decoded form of a request, or the status and fixed text to refuse it with.
fn form(body: Result<Bytes, BytesRejection>) -> Result<Params, (StatusCode, &'static str)> {
    match body {
        Ok(bytes) => Ok(Params::parse(&bytes)),
        Err(r) if r.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            Err((r.status(), "request body too large"))
        }
        Err(r) => Err((r.status(), "request body rejected")),
    }
}

/// Fetches a page the user asked to read, indexes it and shows the cached copy.
async fn read_fetch(
    State(st): State<ApiState>,
    _: SameOrigin,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let params = match form(body) {
        Ok(p) => p,
        Err((status, msg)) => return plain(status, msg),
    };
    let url = params.get("url").unwrap_or_default().trim();
    if url.is_empty() || url.chars().count() > MAX_URL_CHARS {
        return plain(StatusCode::BAD_REQUEST, "url is missing or too long");
    }
    match st.engine.fetch_page(url, true).await {
        Ok(out) if out.indexed == IndexOutcome::Indexed => {
            Redirect::to(&read_href(out.url.as_str())).into_response()
        }
        Ok(out) => {
            let why = match &out.indexed {
                IndexOutcome::Skipped(reason) => clip(reason, 200),
                _ => "indexing is turned off".to_owned(),
            };
            let message = format!("The page was fetched but not saved to your index: {why}.");
            html(StatusCode::OK, &not_cached(url, Some(message)))
        }
        // The page body stays the not-cached one; the status says it failed, as for GET /read.
        Err(e) => html(status_of(&e), &not_cached(url, Some(e.public_message()))),
    }
}

/// The sign-in page the guard shows a page request without a session.
pub(crate) fn sign_in(
    status: StatusCode,
    error: Option<&'static str>,
    next: Option<&str>,
) -> Response {
    html(
        status,
        &SignInPage {
            error,
            next: sanitize_next(next),
        },
    )
}

/// Signs this browser in: the API token from the sign-in form sets the session cookie, then
/// redirects to the validated `next` path (or `/`). A form post, so the token never sits in a
/// URL or the history.
async fn login(
    State(st): State<ApiState>,
    _: SameOrigin,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let params = match form(body) {
        Ok(p) => p,
        Err((status, msg)) => return plain(status, msg),
    };
    let next = sanitize_next(params.get("next"));
    let token = current_token(&st);
    let given = params.get("token").unwrap_or_default().trim();
    if !guard::token_eq(given.as_bytes(), token.as_bytes()) {
        let error = "That is not the current API token. Copy it again and paste it here.";
        return sign_in(StatusCode::UNAUTHORIZED, Some(error), Some(&next));
    }
    match HeaderValue::from_str(&guard::session_cookie(&token)) {
        Ok(cookie) => ([(header::SET_COOKIE, cookie)], Redirect::to(&next)).into_response(),
        Err(_) => plain(StatusCode::INTERNAL_SERVER_ERROR, "internal error"),
    }
}

/// Saves a thumbs up, thumbs down or clear for one result of one query.
async fn feedback(
    State(st): State<ApiState>,
    _: SameOrigin,
    body: Result<Bytes, BytesRejection>,
) -> Response {
    let params = match form(body) {
        Ok(p) => p,
        Err((status, msg)) => return plain(status, msg),
    };
    let q = params.get("q").unwrap_or_default().trim();
    let url = params.get("url").unwrap_or_default().trim();
    if q.is_empty() || q.chars().count() > MAX_QUERY_CHARS {
        return plain(StatusCode::BAD_REQUEST, "q is missing or too long");
    }
    let Some(url) = web_url(url) else {
        return plain(
            StatusCode::BAD_REQUEST,
            "url must be an http or https address",
        );
    };
    let vote = match params.get("vote") {
        Some("up") => Some(Vote::Up),
        Some("down") => Some(Vote::Down),
        Some("clear") => None,
        _ => return plain(StatusCode::BAD_REQUEST, "vote must be up, down or clear"),
    };
    if let Err(e) = st.engine.set_vote(q, url.as_str(), vote).await {
        return plain(status_of(&e), &e.public_message());
    }
    let mode = labels::parse_mode(params.get("mode"));
    let cached = match st.last_search.lock() {
        Ok(mut slot) => {
            let Some(cached) = slot
                .as_mut()
                .filter(|cached| cached.q == q && cached.mode == mode)
            else {
                return vote_redirect(q, mode, false);
            };
            if let Some(result) = cached
                .results
                .iter_mut()
                .find(|r| r.url.as_str() == url.as_str())
            {
                result.vote = vote;
            }
            true
        }
        Err(_) => false,
    };
    vote_redirect(q, mode, cached)
}

/// Back to the search results: the cached page after a vote, else a fresh search.
fn vote_redirect(q: &str, mode: Mode, cached: bool) -> Response {
    let location = if cached {
        format!(
            "/search?{}",
            encoded(&[("q", q), ("mode", labels::mode_param(mode)), ("voted", "1"),])
        )
    } else if mode != Mode::Hybrid {
        search_href(q, mode)
    } else {
        format!("/search?{}", encoded(&[("q", q)]))
    };
    Redirect::to(&location).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use furrowly_core::merge::Origin;

    const PORT: u16 = 47615;

    fn result(url: &str) -> SearchResult {
        SearchResult {
            url: Url::parse(url).unwrap(),
            title: "T".into(),
            snippet: "S".into(),
            origin: Origin::Live {
                provider: "searxng",
            },
            fetched_at: None,
            published_at: None,
            vote: None,
        }
    }

    #[test]
    fn only_web_urls_become_links() {
        for ok in [
            "https://a.example/x?y=1&z=2",
            "http://a.example/",
            "mailto:a@b.example",
        ] {
            let v = result_view(&result(ok), 0, PORT);
            assert_eq!(
                v.href.as_deref(),
                Some(Url::parse(ok).unwrap().as_str()),
                "{ok}"
            );
        }
        for bad in [
            "javascript:alert(1)",
            "JaVaScRiPt:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:x",
            "file:///etc/passwd",
            "ftp://a.example/",
            "blob:https://a.example/uuid",
            "view-source:https://a.example/",
        ] {
            let v = result_view(&result(bad), 0, PORT);
            assert_eq!(v.href, None, "{bad}");
            assert_eq!(v.read_href, None, "{bad}");
            assert_eq!(v.vote_url, None, "{bad}");
        }
        let long = format!("https://a.example/{}", "x".repeat(MAX_URL_CHARS));
        assert_eq!(result_view(&result(&long), 0, PORT).href, None);
    }

    #[test]
    fn links_into_this_server_are_text() {
        for own in [
            "http://127.0.0.1:47615/search?q=x",
            "https://127.0.0.1:47615/",
            "http://localhost:47615/read?url=y",
            "http://LOCALHOST:47615/",
            "http://[::1]:47615/",
            "http://2130706433:47615/",
        ] {
            let v = result_view(&result(own), 0, PORT);
            assert_eq!(
                (&v.href, &v.read_href, &v.vote_url),
                (&None, &None, &None),
                "{own}"
            );
            assert!(!v.shown_url.is_empty(), "the address is still shown");
        }
        for other in [
            "http://127.0.0.1:47616/",
            "http://localhost:80/",
            "http://localhost/",
            "http://127.0.0.1.example:47615/",
            "http://example.com:47615/",
        ] {
            assert!(
                result_view(&result(other), 0, PORT).href.is_some(),
                "{other}"
            );
        }
    }

    #[test]
    fn mailto_is_a_link_but_not_readable() {
        let v = result_view(&result("mailto:a@b.example"), 0, PORT);
        assert!(v.href.is_some());
        assert_eq!((v.read_href, v.vote_url), (None, None));
    }

    #[test]
    fn text_is_clipped_and_cleaned() {
        let mut r = result("https://a.example/");
        r.title = String::new();
        r.snippet = format!("{}\n\u{7}end", "ab".repeat(300));
        let v = result_view(&r, 0, PORT);
        assert_eq!(
            v.title, "https://a.example/",
            "empty title falls back to the URL"
        );
        assert_eq!(v.snippet.chars().count(), SNIPPET_CHARS + 1);
        assert!(v.snippet.ends_with('…'));
        assert_eq!(clip("a\nb\u{0}c", 10), "a b c");
        assert_eq!(clip("héllo", 2), "hé…");
        assert_eq!(clip("héllo", 5), "héllo");
    }

    #[test]
    fn vote_buttons_toggle() {
        let mut r = result("https://a.example/");
        let v = result_view(&r, 0, PORT);
        assert_eq!(
            (v.up_value, v.down_value, v.up_on, v.down_on),
            ("up", "down", false, false)
        );
        r.vote = Some(Vote::Up);
        let v = result_view(&r, 0, PORT);
        assert_eq!(
            (v.up_value, v.down_value, v.up_on, v.down_on),
            ("clear", "down", true, false)
        );
        r.vote = Some(Vote::Down);
        let v = result_view(&r, 0, PORT);
        assert_eq!(
            (v.up_value, v.down_value, v.up_on, v.down_on),
            ("up", "clear", false, true)
        );
    }

    #[test]
    fn word_clip_headings_next_and_notice() {
        assert_eq!(clip_words("hello world again", 12), "hello world…");
        assert_eq!(clip_words("short text", 20), "short text");
        assert_eq!(clip_words("abcdefghijklmnop", 5), "abcde…");

        assert_eq!(
            normalize_headings("<h3>Sub</h3><h5>Deep</h5><h4>Back</h4>"),
            "<h2>Sub</h2><h3>Deep</h3><h4>Back</h4>"
        );
        assert_eq!(normalize_headings("<h1>Title</h1>"), "<h2>Title</h2>");

        assert_eq!(sanitize_next(Some("/search?q=rust")), "/search?q=rust");
        assert_eq!(sanitize_next(Some("https://evil.example")), "/");
        assert_eq!(sanitize_next(Some("//evil.example/x")), "/");
        assert_eq!(sanitize_next(Some("/\\evil")), "/");
        assert_eq!(sanitize_next(Some("/login")), "/");
        assert_eq!(sanitize_next(None), "/");

        assert_eq!(
            web_notice("Configure one, or use --mode local."),
            "Configure one, or select Local."
        );
    }

    #[test]
    fn query_strings_round_trip() {
        let href = search_href("c++ & rust=1?", Mode::Live);
        assert_eq!(href, "/search?q=c%2B%2B+%26+rust%3D1%3F&mode=live");
        let p = Params::parse(href.split_once('?').unwrap().1.as_bytes());
        assert_eq!(p.get("q"), Some("c++ & rust=1?"));
        assert_eq!(p.get("mode"), Some("live"));
        let dup = Params::parse(b"q=first&q=second");
        assert_eq!(dup.get("q"), Some("first"));
    }

    /// The reader body is the only value a template does not escape, and no template carries
    /// script, inline style or inline event handlers.
    #[test]
    fn templates_never_unescape_or_script() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/templates");
        let mut safe = Vec::new();
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap().to_ascii_lowercase();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if text.contains("|safe") || text.contains("| safe") {
                safe.push(name.clone());
            }
            for bad in [
                "<script",
                "<style",
                "style=",
                "javascript:",
                "<iframe",
                "<object",
                "onclick=",
                "onerror=",
                "onload=",
                "onfocus=",
                "onsubmit=",
            ] {
                assert!(!text.contains(bad), "{name} contains {bad}");
            }
            assert!(!text.contains("escape = \"none\"") && !text.contains("escape=\"none\""));
        }
        assert_eq!(safe, ["read.html"]);
    }
}
