//! The opt-in team listener (`team.bind`): TLS, team keys only, per-key scopes and rate
//! limits, a per-peer failure window, and an audit row for every index-scope call and every
//! refusal. It mounts the Firecrawl, Tavily and native tool routes; never the HTML pages, the
//! visit/index form routes, the admin routes or the browser tools.
//!
//! Guard order: see `team_guard`.

pub mod admin;
mod auth;
mod ratelimit;
mod tls;

pub use ratelimit::KeyLimiter;
pub use tls::load_tls;

use std::convert::Infallible;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{
    ConnectInfo, FromRequest, FromRequestParts, MatchedPath, Path, Request, State,
};
use axum::http::header::{HOST, RETRY_AFTER};
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Json, Response};
use axum::{RequestExt, Router};
use furrowly_core::config::TeamConfig;
use furrowly_core::engine::Engine;
use furrowly_core::team::{AuditEntry, Caller, Scope, tool_decision, tool_scope};
use furrowly_core::urlnorm::Url;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::{ApiState, Busy, Family, HttpError, error_response, family, firecrawl, guard};
use crate::{native, tavily};
use ratelimit::Admit;

/// Audit entries older than this are pruned, once a day.
const AUDIT_KEEP_SECS: i64 = 90 * 24 * 3600;
const DAY: Duration = Duration::from_secs(24 * 3600);
/// The `route` of an audit entry for a path no route matched.
const UNMATCHED: &str = "(unmatched)";
const BAD_KEY: &str = "missing or invalid API key";
/// Added to the audit row's route when the local API token was presented: the caller gets
/// the same answer as for any bad key.
const LOCAL_TOKEN_NOTE: &str = " (local API token)";
/// A Tavily body read before any key is known (for its `api_key`) is at most this long.
const PRE_AUTH_BODY_LIMIT: usize = 16 * 1024;
/// The audit log keeps the newest this many rows: trimmed daily, and on the insert path at
/// most once a minute once it holds more than [`AUDIT_TRIM_AT`].
const AUDIT_KEEP_ROWS: u64 = 200_000;
const AUDIT_TRIM_AT: u64 = 250_000;
const AUDIT_TRIM_EVERY: Duration = Duration::from_secs(60);
/// Longest the guard waits for a Tavily body read for its `api_key`, before any key is known.
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(2);
/// How often refusals the audit budget skipped are summarized in one row.
const SUMMARY_EVERY: Duration = Duration::from_secs(60);

/// State shared by one team listener's requests.
pub struct TeamCtx {
    hosts: Vec<String>,
    failures: auth::FailureWindow,
    limiter: KeyLimiter,
    audit_gate: auth::AuditGate,
    /// Requests running at once, taken only once a key is verified.
    in_flight: Arc<Semaphore>,
    /// The listener speaks TLS (links to jobs say `https`).
    https: bool,
    /// When the audit log's size was last checked on the insert path.
    last_trim: Mutex<Option<Instant>>,
}

impl TeamCtx {
    /// `local` is the bound address: its port extends `public_hosts` entries without one, and
    /// a loopback bind without `public_hosts` answers to the loopback names.
    pub fn new(public_hosts: &[String], local: SocketAddr) -> TeamCtx {
        TeamCtx {
            hosts: auth::allowed_hosts(public_hosts, local),
            failures: auth::FailureWindow::default(),
            limiter: KeyLimiter::default(),
            audit_gate: auth::AuditGate::default(),
            in_flight: Arc::new(Semaphore::new(crate::MAX_IN_FLIGHT)),
            https: false,
            last_trim: Mutex::new(None),
        }
    }

    /// True at most once per [`AUDIT_TRIM_EVERY`]: time to check the audit log's size.
    fn trim_due(&self, now: Instant) -> bool {
        let mut last = self
            .last_trim
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let due = last.is_none_or(|t| now.saturating_duration_since(t) >= AUDIT_TRIM_EVERY);
        if due {
            *last = Some(now);
        }
        due
    }

    /// Marks the listener as serving TLS.
    pub fn with_tls(mut self, tls: bool) -> TeamCtx {
        self.https = tls;
        self
    }
}

/// The origin clients reach the team listener by, from the Host header the guard validated:
/// the base of the job links it hands out (never the loopback port of the local listener).
#[derive(Clone)]
struct PublicBase(String);

/// Where links to this request's jobs point: the team listener's public origin, or the
/// loopback API for the local user.
pub(crate) struct Base(pub String);

impl FromRequestParts<ApiState> for Base {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, st: &ApiState) -> Result<Self, Infallible> {
        Ok(Base(match parts.extensions.get::<PublicBase>() {
            Some(PublicBase(base)) => base.clone(),
            None => format!("http://127.0.0.1:{}", st.port),
        }))
    }
}

/// The request's caller: the team guard's `Caller`, or the local user on loopback. Only the
/// team listener puts a peer address on requests, so a request with one but no `Caller`
/// (a guard path that forgot it) is refused, never served as the local user.
pub struct Who(pub Caller);

impl<S: Send + Sync> FromRequestParts<S> for Who {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Response> {
        match parts.extensions.get::<Caller>() {
            Some(caller) => Ok(Who(caller.clone())),
            None if parts.extensions.get::<ConnectInfo<SocketAddr>>().is_some() => {
                Err(error_response(
                    family(parts.uri.path()),
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "no caller",
                ))
            }
            None => Ok(Who(Caller::local())),
        }
    }
}

/// The host of the request's top-level `url`, put on the response by a handler that parsed
/// one, for the audit log.
#[derive(Clone)]
struct TargetHost(String);

/// `resp` carrying the host of `url` (when it parses) for the audit log.
pub(crate) fn with_target(mut resp: Response, url: Option<&str>) -> Response {
    let host = url
        .and_then(|u| Url::parse(u).ok())
        .and_then(|u| u.host_str().map(str::to_owned));
    if let Some(host) = host {
        resp.extensions_mut().insert(TargetHost(host));
    }
    resp
}

/// Firecrawl v2/v1, Tavily and the native tool routes behind the team guard. Methods a route
/// does not serve answer 404, as unmounted paths do.
pub fn team_router(state: ApiState, team: Arc<TeamCtx>) -> Router {
    let routes = firecrawl::v2::routes()
        .merge(firecrawl::jobs::routes())
        .merge(firecrawl::v1::routes())
        .merge(tavily::routes::routes())
        .merge(native::routes());
    let guarded = from_fn_with_state(
        Guard {
            st: state.clone(),
            team,
        },
        team_guard,
    );
    // The in-flight cap is the guard's, after authentication; `outer` only bounds the total.
    crate::assemble(state, routes, tls::MAX_CONNECTIONS, |r| {
        r.method_not_allowed_fallback(crate::not_found)
            .layer(guarded)
    })
}

#[derive(Clone, Copy)]
enum Need {
    Scope(Scope),
    /// Decided per tool by `call_tool_as`.
    Tool,
}

/// The scope a team route needs, by matched template; `None` for a template this table does
/// not know, which is answered as not found. Unmatched paths still need a key (then 404).
fn route_need(template: Option<&str>) -> Option<Need> {
    use Scope::{Index, Search};
    Some(match template {
        None | Some("/api/v1/tools") => Need::Scope(Search),
        Some("/api/v1/tools/{name}") => Need::Tool,
        Some("/v2/scrape" | "/v2/map" | "/v1/scrape" | "/v1/map" | "/search" | "/extract") => {
            Need::Scope(Search)
        }
        Some(
            "/v2/crawl"
            | "/v2/crawl/{id}"
            | "/v2/crawl/{id}/errors"
            | "/v2/batch/scrape"
            | "/v2/batch/scrape/{id}"
            | "/v2/batch/scrape/{id}/errors"
            | "/v2/extract"
            | "/v2/extract/{id}"
            | "/v1/crawl"
            | "/v1/crawl/{id}"
            | "/v1/crawl/{id}/errors",
        ) => Need::Scope(Index),
        Some(_) => return None,
    })
}

/// Standard methods by name; anything else is recorded as `OTHER`.
fn method_name(m: &Method) -> String {
    let s = m.as_str();
    if matches!(
        s,
        "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "HEAD" | "OPTIONS"
    ) {
        s.to_owned()
    } else {
        "OTHER".to_owned()
    }
}

fn too_many(fam: Family, retry_after: u64, msg: &str) -> Response {
    let mut resp = error_response(fam, StatusCode::TOO_MANY_REQUESTS, msg);
    resp.headers_mut()
        .insert(RETRY_AFTER, HeaderValue::from(retry_after.max(1)));
    resp
}

#[derive(Clone)]
struct Guard {
    st: ApiState,
    team: Arc<TeamCtx>,
}

impl Guard {
    async fn audit(&self, mut entry: AuditEntry, status: StatusCode) {
        entry.status = status.as_u16();
        if self.st.engine.audit(entry).await.is_err() {
            eprintln!("furrowly: could not write a team audit entry");
        }
        if self.team.trim_due(Instant::now())
            && self
                .st
                .engine
                .cap_audit(AUDIT_TRIM_AT, AUDIT_KEEP_ROWS)
                .await
                .is_err()
        {
            eprintln!("furrowly: could not trim the team audit log");
        }
    }

    /// An audit row for a request without a verified key, within the global budget.
    async fn audit_unauthenticated(&self, entry: AuditEntry, status: StatusCode) {
        if self.team.audit_gate.admit(Instant::now()) {
            self.audit(entry, status).await;
        }
    }

    /// A refusal before a key was accepted: counted in the peer's failure window and audited
    /// while the window allows (a blocked peer's refusals are not written).
    async fn refused(&self, entry: AuditEntry, resp: Response) -> Response {
        if self.team.failures.fail(entry.peer, Instant::now()) {
            self.audit_unauthenticated(entry, resp.status()).await;
        }
        resp
    }

    /// A request whose key failed: 429 while the peer is blocked (one audit row per block),
    /// else 401, counted in the peer's failure window.
    async fn auth_failed(&self, entry: AuditEntry, fam: Family, msg: &str) -> Response {
        if let Some((left, first)) = self.team.failures.blocked(entry.peer, Instant::now()) {
            let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
            let resp = too_many(fam, secs, "too many failed sign-ins; try again later");
            if first {
                self.audit_unauthenticated(entry, resp.status()).await;
            }
            return resp;
        }
        self.refused(entry, error_response(fam, StatusCode::UNAUTHORIZED, msg))
            .await
    }
}

/// Whether a request body asks for the language model: `include_answer: "advanced"`, or a
/// Firecrawl scrape whose formats include `json` (v1 also `extract`).
fn costly_body(template: Option<&str>, v: &Value) -> bool {
    let named = |x: Option<&str>, names: &[&str]| {
        x.is_some_and(|x| names.iter().any(|n| x.eq_ignore_ascii_case(n)))
    };
    match template {
        Some("/v2/scrape" | "/v1/scrape") => v
            .get("formats")
            .and_then(Value::as_array)
            .is_some_and(|formats| {
                formats.iter().any(|f| {
                    let name = f.as_str().or_else(|| f.get("type").and_then(Value::as_str));
                    named(name, &["json", "extract"])
                })
            }),
        _ => named(
            v.get("include_answer").and_then(Value::as_str),
            &["advanced"],
        ),
    }
}

/// Reads `req`'s body within `limit`, else the outer body limit (as the loopback guard
/// does), and puts it back for the handler. The error is the status and text to answer with.
async fn read_body(req: &mut Request, limit: Option<usize>) -> Result<Bytes, (StatusCode, String)> {
    let (parts, body) = std::mem::take(req).into_parts();
    let read = match limit {
        Some(limit) => axum::body::to_bytes(body, limit).await.map_err(|_| {
            let msg = "request body too large".to_owned();
            (StatusCode::PAYLOAD_TOO_LARGE, msg)
        }),
        None => Bytes::from_request(Request::from_parts(parts.clone(), body), &())
            .await
            .map_err(|rej| (rej.status(), rej.body_text())),
    };
    let bytes = read?;
    *req = Request::from_parts(parts, Body::from(bytes.clone()));
    Ok(bytes)
}

/// The team guard. Host (421) → Origin (403) → OPTIONS (405) → key (401, or 429 while the
/// peer is blocked) → per-key limits (429) → in-flight cap (503) → scope (403, here for the
/// compat routes, in `call_tool_as` for tools).
///
/// The failure window only ever throttles requests that fail authentication: a key that
/// verifies is served even from a blocked address (its own buckets still apply). Behind a
/// reverse proxy on the same host every request arrives from the proxy's address, so one
/// client's bad keys must not lock the whole team out. Keys are therefore still checked
/// while a peer is blocked; only the failures are answered 429.
///
/// The in-flight cap is taken after authentication, and a body is read before a key is
/// known only for a Tavily request without an `Authorization` header (its `api_key`), for
/// at most [`BODY_READ_TIMEOUT`]: requests without a key cannot hold the cap.
async fn team_guard(State(g): State<Guard>, mut req: Request, next: Next) -> Response {
    let fam = family(req.uri().path());
    let Some(&ConnectInfo(peer)) = req.extensions().get::<ConnectInfo<SocketAddr>>() else {
        return error_response(fam, StatusCode::INTERNAL_SERVER_ERROR, "internal error");
    };
    let template = req
        .extensions()
        .get::<MatchedPath>()
        .map(|m| m.as_str().to_owned());
    let (method, uri) = (req.method().clone(), req.uri().clone());
    let mut entry = AuditEntry {
        at: 0,
        key_id: None,
        peer: peer.ip().to_canonical(),
        method: method_name(&method),
        route: template.clone().unwrap_or_else(|| UNMATCHED.to_owned()),
        tool: None,
        target_host: None,
        status: 0,
    };
    if !auth::host_ok(&g.team.hosts, req.headers(), &uri) {
        return error_response(fam, StatusCode::MISDIRECTED_REQUEST, "Host not allowed");
    }
    if !auth::origin_ok(req.headers()) {
        let msg = "cross-origin requests are not allowed";
        return g
            .refused(entry, error_response(fam, StatusCode::FORBIDDEN, msg))
            .await;
    }
    if method == Method::OPTIONS {
        return error_response(fam, StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    }
    if method == Method::GET && template.as_deref() == Some("/api/v1/ping") {
        // No version to strangers: only that the listener is up.
        return Json(json!({"status": "ok"})).into_response();
    }
    let need = route_need(template.as_deref());
    let tool = match need {
        Some(Need::Tool) => req
            .extract_parts::<Path<String>>()
            .await
            .ok()
            .map(|Path(name)| name),
        _ => None,
    };
    // Only real tool names are recorded: the path segment is the caller's text.
    entry.tool = tool.clone().filter(|name| tool_decision(name).is_some());

    // The key: `Authorization: Bearer`, else (Tavily only, as older tavily-python sends it)
    // the body's `api_key`. Never the query string.
    let tavily_post = fam == Family::Tavily && method == Method::POST;
    let mut body = None;
    let presented = match guard::bearer(req.headers()).map(<[u8]>::to_vec) {
        Some(key) => Some(key),
        None if tavily_post => {
            let read = read_body(&mut req, Some(PRE_AUTH_BODY_LIMIT));
            match tokio::time::timeout(BODY_READ_TIMEOUT, read).await {
                Ok(Ok(bytes)) => {
                    let key = serde_json::from_slice::<Value>(&bytes)
                        .ok()
                        .and_then(|v| v.get("api_key")?.as_str().map(|k| k.as_bytes().to_vec()));
                    body = Some(bytes);
                    key
                }
                Ok(Err((status, msg))) => {
                    return g.refused(entry, error_response(fam, status, &msg)).await;
                }
                Err(_) => {
                    let msg = "request body too slow";
                    let resp = error_response(fam, StatusCode::REQUEST_TIMEOUT, msg);
                    return g.refused(entry, resp).await;
                }
            }
        }
        None => None,
    };
    let Some(presented) = presented else {
        return g.auth_failed(entry, fam, BAD_KEY).await;
    };
    let local =
        g.st.token
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
    if guard::token_eq(&presented, local.as_bytes()) {
        entry.route.push_str(LOCAL_TOKEN_NOTE);
        return g.auth_failed(entry, fam, BAD_KEY).await;
    }
    let verified = match String::from_utf8(presented) {
        Ok(key) => g.st.engine.verify_api_key(key).await,
        Err(_) => Ok(None),
    };
    let info = match verified {
        Ok(Some(info)) => info,
        Ok(None) => return g.auth_failed(entry, fam, BAD_KEY).await,
        Err(_) => {
            return error_response(fam, StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };
    entry.key_id = Some(info.id.clone());

    let Ok(flight) = Arc::clone(&g.team.in_flight).try_acquire_owned() else {
        let msg = "too many requests in flight";
        return error_response(fam, StatusCode::SERVICE_UNAVAILABLE, msg);
    };
    // Calls that fetch pages and call the language model cost the index bucket: `research`
    // and `extract`, and (decided from the body, read now that the key is known) an advanced
    // answer on Tavily `/search` or `web_search` and a Firecrawl scrape with the `json` format.
    let body_decides = method == Method::POST
        && (matches!(
            template.as_deref(),
            Some("/search" | "/v2/scrape" | "/v1/scrape")
        ) || tool.as_deref() == Some("web_search"));
    if body_decides && body.is_none() {
        let read = read_body(&mut req, None);
        match tokio::time::timeout(BODY_READ_TIMEOUT, read).await {
            Ok(Ok(bytes)) => body = Some(bytes),
            Ok(Err((status, msg))) => return error_response(fam, status, &msg),
            Err(_) => {
                let msg = "request body too slow";
                return error_response(fam, StatusCode::REQUEST_TIMEOUT, msg);
            }
        }
    }
    let costly = matches!(tool.as_deref(), Some("research" | "extract"))
        || (body_decides
            && body
                .as_deref()
                .and_then(|b| serde_json::from_slice::<Value>(b).ok())
                .is_some_and(|v| costly_body(template.as_deref(), &v)));
    let needed = match need {
        Some(Need::Scope(s)) => Some(s),
        Some(Need::Tool) => tool.as_deref().and_then(tool_scope),
        None => None,
    };
    let index_route = needed.is_some_and(|s| s >= Scope::Index);
    // Polling a job (status, errors) needs index scope but costs a search token, and only
    // its failures are audited: a poll loop must not use up the index bucket or the log.
    let poll = index_route && (method == Method::GET || method == Method::HEAD);
    let index_write = index_route && !poll;
    let slot = match g.team.limiter.admit(
        &info.id,
        info.rate_per_min,
        index_write || costly,
        Instant::now(),
    ) {
        Admit::Go(slot) => slot,
        Admit::Limited { retry_after, audit } => {
            let resp = too_many(fam, retry_after, "rate limit exceeded; slow down");
            if audit {
                g.audit(entry, resp.status()).await;
            }
            return resp;
        }
    };
    let caller = Caller {
        key_id: Some(info.id),
        scope: info.scope,
        remote: true,
    };
    let resp = match need {
        None => crate::not_found(method, uri).await,
        Some(Need::Scope(s)) if caller.scope < s => error_response(
            fam,
            StatusCode::FORBIDDEN,
            "this key's scope does not allow this route",
        ),
        // Job routes: ownership of jobs by key is checked by the handlers (Task 38) from the
        // `Caller` inserted here.
        _ => {
            if let Some(host) = req.headers().get(HOST).and_then(|h| h.to_str().ok()) {
                let scheme = if g.team.https { "https" } else { "http" };
                let base = PublicBase(format!("{scheme}://{host}"));
                req.extensions_mut().insert(base);
            }
            req.extensions_mut().insert(caller);
            crate::admitted(&g.st, next, req).await
        }
    };
    drop((slot, flight));
    let status = resp.status();
    let refused = match status.as_u16() {
        401 | 403 | 429 => true,
        404 => g
            .team
            .limiter
            .audit_404(entry.key_id.as_deref().unwrap_or_default(), Instant::now()),
        _ => false,
    };
    if index_write || refused || (poll && !status.is_success() && status != StatusCode::NOT_FOUND) {
        entry.target_host = resp.extensions().get::<TargetHost>().map(|t| t.0.clone());
        g.audit(entry, status).await;
    }
    resp
}

/// Binds `cfg.bind` and serves the team listener until `shutdown`.
pub async fn serve_team(
    state: ApiState,
    cfg: TeamConfig,
    shutdown: CancellationToken,
) -> Result<(), HttpError> {
    let Some(bind) = cfg.bind else {
        return Err(HttpError::Team("team.bind is not set".to_owned()));
    };
    let listener = TcpListener::bind(bind).await.map_err(|e| match e.kind() {
        io::ErrorKind::AddrInUse => HttpError::Team(format!("{bind} is already in use")),
        kind => HttpError::Team(format!("cannot listen on {bind}: {kind}")),
    })?;
    serve_team_on(state, cfg, listener, shutdown).await
}

/// Serves the team listener on an already-bound `listener` (its address stands in for
/// `cfg.bind`). TLS unless the address is loopback and no certificate is configured.
pub async fn serve_team_on(
    state: ApiState,
    cfg: TeamConfig,
    listener: TcpListener,
    shutdown: CancellationToken,
) -> Result<(), HttpError> {
    let local = listener
        .local_addr()
        .map_err(|e| HttpError::Io(e.kind().to_string()))?;
    let tls = tls::acceptor(cfg.tls_cert.as_deref(), cfg.tls_key.as_deref(), local.ip())?;
    let team = Arc::new(TeamCtx::new(&cfg.public_hosts, local).with_tls(tls.is_some()));
    let app = team_router(state.clone(), Arc::clone(&team));
    // Held for the listener's life, so `furrowly serve` does not idle-exit while it runs.
    let _resident = state.hook.clone().map(Busy::start);
    let prune = tokio::spawn(prune_daily(Arc::clone(&state.engine), shutdown.clone()));
    let summary = tokio::spawn(summarize_suppressed(
        Arc::clone(&state.engine),
        team,
        shutdown.clone(),
    ));
    let result = tls::serve(listener, tls, app, shutdown).await;
    prune.abort();
    summary.abort();
    result
}

/// Once a minute, one audit row counting the unauthenticated refusals the audit budget
/// skipped (status 0 marks a summary row).
async fn summarize_suppressed(engine: Arc<Engine>, team: Arc<TeamCtx>, stop: CancellationToken) {
    while stop
        .run_until_cancelled(tokio::time::sleep(SUMMARY_EVERY))
        .await
        .is_some()
    {
        let n = team.audit_gate.take_suppressed();
        if n == 0 {
            continue;
        }
        let row = AuditEntry {
            at: 0,
            key_id: None,
            peer: Ipv4Addr::UNSPECIFIED.into(),
            method: "-".to_owned(),
            route: format!("{n} refusals suppressed"),
            tool: None,
            target_host: None,
            status: 0,
        };
        if engine.audit(row).await.is_err() {
            eprintln!("furrowly: could not write a team audit entry");
        }
    }
}

async fn prune_daily(engine: Arc<Engine>, stop: CancellationToken) {
    loop {
        let pruned = engine.prune_audit(AUDIT_KEEP_SECS).await;
        let capped = engine.cap_audit(AUDIT_KEEP_ROWS, AUDIT_KEEP_ROWS).await;
        if pruned.is_err() || capped.is_err() {
            eprintln!("furrowly: could not prune the team audit log");
        }
        if stop
            .run_until_cancelled(tokio::time::sleep(DAY))
            .await
            .is_none()
        {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn who(req: axum::http::Request<()>) -> Result<Caller, StatusCode> {
        let (mut parts, ()) = req.into_parts();
        Who::from_request_parts(&mut parts, &())
            .await
            .map(|Who(c)| c)
            .map_err(|r| r.status())
    }

    #[tokio::test]
    async fn who_never_fails_open() {
        let plain = axum::http::Request::builder().uri("/x").body(()).unwrap();
        assert_eq!(
            who(plain).await,
            Ok(Caller::local()),
            "loopback: the local user"
        );
        let peer = ConnectInfo(SocketAddr::from(([10, 0, 0, 1], 9)));
        let remote = axum::http::Request::builder()
            .uri("/api/v1/tools")
            .extension(peer)
            .body(())
            .unwrap();
        assert_eq!(
            who(remote).await,
            Err(StatusCode::INTERNAL_SERVER_ERROR),
            "no caller"
        );
        let caller = Caller {
            key_id: Some("abcdefgh".into()),
            scope: Scope::Search,
            remote: true,
        };
        let keyed = axum::http::Request::builder()
            .uri("/x")
            .extension(peer)
            .extension(caller.clone())
            .body(())
            .unwrap();
        assert_eq!(who(keyed).await, Ok(caller));
    }

    #[test]
    fn route_table() {
        assert!(matches!(
            route_need(Some("/v2/crawl/{id}")),
            Some(Need::Scope(Scope::Index))
        ));
        assert!(matches!(
            route_need(Some("/v2/scrape")),
            Some(Need::Scope(Scope::Search))
        ));
        assert!(matches!(route_need(None), Some(Need::Scope(Scope::Search))));
        assert!(matches!(
            route_need(Some("/api/v1/tools/{name}")),
            Some(Need::Tool)
        ));
        for unknown in [
            "/api/v1/admin/keys",
            "/api/v1/visit",
            "/",
            "/read",
            "/api/v1/ping",
        ] {
            assert!(route_need(Some(unknown)).is_none(), "{unknown}");
        }
        assert_eq!(
            method_name(&Method::from_bytes(b"SECRETS").unwrap()),
            "OTHER"
        );
        assert_eq!(method_name(&Method::POST), "POST");
    }
}
