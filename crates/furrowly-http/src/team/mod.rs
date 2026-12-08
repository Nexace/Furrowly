//! The opt-in team listener (`team.bind`): TLS, team keys only, per-key scopes and rate
//! limits, a per-peer failure window, and an audit row for every index-scope call and every
//! refusal. It mounts the Firecrawl, Tavily and native tool routes; never the HTML pages, the
//! visit/index form routes, the admin routes or the browser tools.
//!
//! Guard order: Host (421) → Origin (403) → OPTIONS (405) → failure window (429) → key
//! (401) → per-key limits (429) → scope (403, here for compat routes, in `call_tool_as` for
//! tools).

pub mod admin;
mod auth;
mod ratelimit;
mod tls;

pub use ratelimit::KeyLimiter;
pub use tls::load_tls;

use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes};
use axum::extract::{
    ConnectInfo, FromRequest, FromRequestParts, MatchedPath, Path, Request, State,
};
use axum::http::header::RETRY_AFTER;
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, StatusCode};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::Response;
use axum::{RequestExt, Router};
use furrowly_core::config::TeamConfig;
use furrowly_core::engine::Engine;
use furrowly_core::team::{AuditEntry, Caller, Scope, tool_decision, tool_scope};
use furrowly_core::urlnorm::Url;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::{ApiState, Busy, Family, HttpError, error_response, family, firecrawl, guard};
use crate::{native, tavily};
use ratelimit::Admit;

/// Audit entries older than this are pruned, once a day.
const AUDIT_KEEP_SECS: i64 = 90 * 24 * 3600;
const DAY: Duration = Duration::from_secs(24 * 3600);
/// The `route` of an audit entry for a path no route matched.
const UNMATCHED: &str = "(unmatched)";
pub const LOCAL_TOKEN_REFUSED: &str = "use a team key (furrowly team key add)";
const BAD_KEY: &str = "missing or invalid API key";
/// Longest the guard waits for a Tavily body (read for its `api_key`).
const BODY_READ_TIMEOUT: Duration = Duration::from_secs(10);

/// State shared by one team listener's requests.
pub struct TeamCtx {
    hosts: Vec<String>,
    failures: auth::FailureWindow,
    limiter: KeyLimiter,
}

impl TeamCtx {
    /// `local` is the bound address: its port extends `public_hosts` entries without one, and
    /// a loopback bind without `public_hosts` answers to the loopback names.
    pub fn new(public_hosts: &[String], local: SocketAddr) -> TeamCtx {
        TeamCtx {
            hosts: auth::allowed_hosts(public_hosts, local),
            failures: auth::FailureWindow::default(),
            limiter: KeyLimiter::default(),
        }
    }
}

/// The request's caller: the team guard's `Caller`, or the local user on loopback.
pub struct Who(pub Caller);

impl<S: Send + Sync> FromRequestParts<S> for Who {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        Ok(Who(parts
            .extensions
            .get::<Caller>()
            .cloned()
            .unwrap_or_else(Caller::local)))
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
    crate::assemble(state, routes, |r| {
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
    }

    /// A refusal before a key was accepted: counted in the peer's failure window and audited
    /// while the window allows (a blocked peer's refusals are not written).
    async fn refused(&self, entry: AuditEntry, resp: Response) -> Response {
        if self.team.failures.fail(entry.peer, Instant::now()) {
            self.audit(entry, resp.status()).await;
        }
        resp
    }
}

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
        return next.run(req).await;
    }
    if let Some((left, first)) = g.team.failures.blocked(entry.peer, Instant::now()) {
        let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
        let resp = too_many(fam, secs, "too many failed sign-ins; try again later");
        if first {
            g.audit(entry, resp.status()).await;
        }
        return resp;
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

    // The key: `Authorization: Bearer`, or the Tavily body's `api_key` (older tavily-python).
    // Never the query string.
    let mut presented = guard::bearer(req.headers()).map(<[u8]>::to_vec);
    let mut advanced = false;
    if fam == Family::Tavily && method == Method::POST {
        let (parts, body) = req.into_parts();
        // Within the outer body limit, like the loopback guard's read, and quick: a body
        // trickled in before any key is checked must not hold an in-flight slot for long.
        let read = Bytes::from_request(Request::from_parts(parts.clone(), body), &());
        let bytes = match tokio::time::timeout(BODY_READ_TIMEOUT, read).await {
            Ok(Ok(bytes)) => bytes,
            Ok(Err(rej)) => return error_response(fam, rej.status(), &rej.body_text()),
            Err(_) => {
                return error_response(fam, StatusCode::REQUEST_TIMEOUT, "request body too slow");
            }
        };
        if let Ok(v) = serde_json::from_slice::<Value>(&bytes) {
            if presented.is_none() {
                presented = v
                    .get("api_key")
                    .and_then(Value::as_str)
                    .map(|k| k.as_bytes().to_vec());
            }
            advanced = template.as_deref() == Some("/search")
                && v.get("include_answer")
                    .and_then(Value::as_str)
                    .is_some_and(|d| d.eq_ignore_ascii_case("advanced"));
        }
        req = Request::from_parts(parts, Body::from(bytes));
    }
    let unauthorized = |msg| error_response(fam, StatusCode::UNAUTHORIZED, msg);
    let Some(presented) = presented else {
        return g.refused(entry, unauthorized(BAD_KEY)).await;
    };
    let local =
        g.st.token
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
    if guard::token_eq(&presented, local.as_bytes()) {
        return g.refused(entry, unauthorized(LOCAL_TOKEN_REFUSED)).await;
    }
    let verified = match String::from_utf8(presented) {
        Ok(key) => g.st.engine.verify_api_key(key).await,
        Err(_) => Ok(None),
    };
    let info = match verified {
        Ok(Some(info)) => info,
        Ok(None) => return g.refused(entry, unauthorized(BAD_KEY)).await,
        Err(_) => {
            return error_response(fam, StatusCode::INTERNAL_SERVER_ERROR, "internal error");
        }
    };
    entry.key_id = Some(info.id.clone());

    let needed = match need {
        Some(Need::Scope(s)) => Some(s),
        Some(Need::Tool) => tool.as_deref().and_then(tool_scope),
        None => None,
    };
    let index_call = needed.is_some_and(|s| s >= Scope::Index);
    // An advanced answer fetches pages and calls the LLM: it costs the index bucket.
    let charge_index = index_call || advanced;
    let slot = match g
        .team
        .limiter
        .admit(&info.id, info.rate_per_min, charge_index, Instant::now())
    {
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
            req.extensions_mut().insert(caller);
            crate::admitted(&g.st, next, req).await
        }
    };
    drop(slot);
    let refused = matches!(resp.status().as_u16(), 401 | 403 | 404 | 429);
    if index_call || refused {
        entry.target_host = resp.extensions().get::<TargetHost>().map(|t| t.0.clone());
        g.audit(entry, resp.status()).await;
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
    let team = Arc::new(TeamCtx::new(&cfg.public_hosts, local));
    let app = team_router(state.clone(), team);
    // Held for the listener's life, so `furrowly serve` does not idle-exit while it runs.
    let _resident = state.hook.clone().map(Busy::start);
    let prune = tokio::spawn(prune_daily(Arc::clone(&state.engine), shutdown.clone()));
    let result = tls::serve(listener, tls, app, shutdown).await;
    prune.abort();
    result
}

async fn prune_daily(engine: Arc<Engine>, stop: CancellationToken) {
    loop {
        if engine.prune_audit(AUDIT_KEEP_SECS).await.is_err() {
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
