pub mod api;
pub mod firecrawl;
pub mod labels;
pub mod native;
pub mod pages;
pub mod tavily;

pub mod guard;
pub mod team;
pub mod token;

use std::convert::Infallible;
use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::{DefaultBodyLimit, FromRequestParts, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use furrowly_core::engine::Engine;
use furrowly_core::research::ResearchBudget;
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::{Service, service_fn};
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

const BODY_LIMIT: usize = 1_048_576;
pub(crate) const MAX_IN_FLIGHT: usize = 16;
/// Longer than the largest research `max_seconds`, so the route never cuts off a call the tool
/// still allows (research finishes within about `max_seconds` plus a short grace).
const TIMEOUT: Duration = Duration::from_secs(ResearchBudget::MAX_SECONDS + 30);
/// Body limit of the extension endpoints and the browser page routes.
pub const SMALL_BODY_LIMIT: usize = 16 * 1024;
/// Sent with every response.
pub const CSP: &str = "default-src 'none'; style-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'";

/// Lets an embedding process see HTTP use (`furrowly serve` keeps itself up while requests
/// run). `started` is called for every request the guard admits (a token, a same-origin form
/// post, or a user-initiated page route; never `ping`) and `finished` once its response is
/// built, or when it is dropped (timeout, cancelled connection). Refused and cross-site
/// requests are not use: a web page must not be able to keep the core alive.
pub trait RequestHook: Send + Sync {
    fn started(&self);
    fn finished(&self);
}

/// One request in flight for a [`RequestHook`]; dropping it calls `finished`.
pub(crate) struct Busy(Arc<dyn RequestHook>);

impl Busy {
    pub(crate) fn start(hook: Arc<dyn RequestHook>) -> Busy {
        hook.started();
        Busy(hook)
    }
}

impl Drop for Busy {
    fn drop(&mut self) {
        self.0.finished();
    }
}
/// Longest a shutdown waits for in-flight requests; the rest are dropped.
pub(crate) const DRAIN: Duration = Duration::from_secs(10);

/// Shared server state. Deliberately not `Debug`: it holds the API token.
#[derive(Clone)]
pub struct ApiState {
    pub engine: Arc<Engine>,
    pub token: Arc<RwLock<String>>,
    pub port: u16,
    pub jobs_notify: Arc<tokio::sync::Notify>,
    /// Activity reporting for an embedding process; `None` for `furrowly api` and tests.
    pub hook: Option<Arc<dyn RequestHook>>,
    /// The last search page shown, reused after a vote so the redirect costs no new search.
    pub last_search: Arc<std::sync::Mutex<Option<pages::CachedSearch>>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Firecrawl,
    Tavily,
    Native,
    /// Browser page routes (`guard::is_page_route`, `guard::is_form_route`): errors are plain
    /// text.
    Page,
}

pub fn family(path: &str) -> Family {
    if path.starts_with("/v1/") || path.starts_with("/v2/") {
        Family::Firecrawl
    } else if path == "/search" || path == "/extract" {
        Family::Tavily
    } else {
        Family::Native
    }
}

/// `family` for a request: a page route is `Page` whatever its path's API family.
fn family_of(method: &Method, path: &str) -> Family {
    if guard::is_page_route(method, path) || guard::is_form_route(method, path) {
        Family::Page
    } else {
        family(path)
    }
}

pub fn error_response(f: Family, status: StatusCode, msg: &str) -> Response {
    let body = match f {
        Family::Page => {
            let plain = HeaderValue::from_static("text/plain; charset=utf-8");
            return (status, [(header::CONTENT_TYPE, plain)], msg.to_owned()).into_response();
        }
        Family::Firecrawl => json!({ "success": false, "error": msg }),
        Family::Tavily => json!({ "detail": { "error": msg } }),
        Family::Native => json!({ "error": msg }),
    };
    (status, Json(body)).into_response()
}

#[derive(Debug)]
pub enum HttpError {
    PortInUse(u16),
    Io(String),
    /// The team listener could not start (bind, certificate, key file); fixed text.
    Team(String),
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HttpError::PortInUse(p) => write!(f, "port {p} on 127.0.0.1 is already in use"),
            HttpError::Io(e) => write!(f, "HTTP server I/O error: {e}"),
            HttpError::Team(e) => write!(f, "team listener: {e}"),
        }
    }
}

impl std::error::Error for HttpError {}

pub fn router(state: ApiState) -> Router {
    router_with(
        state,
        firecrawl::v2::routes()
            .merge(firecrawl::jobs::routes())
            .merge(firecrawl::v1::routes())
            .merge(tavily::routes::routes())
            .merge(native::routes())
            .merge(api::routes())
            .merge(pages::routes())
            .merge(team::admin::routes()),
    )
}

/// `router` plus extra routes that sit behind the same guard (tests, Phase 4 mounting).
/// Routes must be mounted here, never merged onto a finished `router()`: that skips the guard.
pub fn router_with(state: ApiState, routes: Router<ApiState>) -> Router {
    let guarded = from_fn_with_state(state.clone(), guard);
    assemble(state, routes, MAX_IN_FLIGHT, |r| r.layer(guarded))
}

/// What every listener shares around its guard: `ping`, the not-found fallback, the body
/// limit and `outer` (at most `in_flight` requests, timeout, security headers). `guard` adds
/// the listener's own guard layer to the routed app.
pub(crate) fn assemble(
    state: ApiState,
    routes: Router<ApiState>,
    in_flight: usize,
    guard: impl FnOnce(Router<ApiState>) -> Router<ApiState>,
) -> Router {
    let in_flight = Arc::new(Semaphore::new(in_flight));
    guard(
        Router::new()
            .route("/api/v1/ping", get(ping))
            .merge(routes)
            .fallback(not_found),
    )
    // Outside the guard so the Tavily body-key read is limited too.
    .layer(DefaultBodyLimit::max(BODY_LIMIT))
    .layer(from_fn_with_state(in_flight, outer))
    .with_state(state)
}

async fn ping() -> Json<serde_json::Value> {
    Json(json!({
        "api_version": 1,
        "server": concat!("furrowly/", env!("CARGO_PKG_VERSION")),
    }))
}

pub(crate) async fn not_found(method: Method, uri: Uri) -> Response {
    let path = uri.path();
    let msg = format!("Not supported by Furrowly: {path}");
    error_response(family_of(&method, path), StatusCode::NOT_FOUND, &msg)
}

/// `Sec-Fetch-Site` says the user started this request (typed, bookmarked, or from this
/// server's own pages): absent, `none` or `same-origin`. A page handler that would act on a
/// cross-site navigation shows a confirmation instead when this is false.
pub struct UserInitiated(pub bool);

impl<S: Send + Sync> FromRequestParts<S> for UserInitiated {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Self, Infallible> {
        Ok(UserInitiated(guard::user_initiated(&parts.headers)))
    }
}

/// Rejects with 403 unless `Origin` is exactly `http://<Host>` for this server: the check for
/// form POSTs from Furrowly's own pages.
pub struct SameOrigin;

impl FromRequestParts<ApiState> for SameOrigin {
    type Rejection = Response;

    async fn from_request_parts(parts: &mut Parts, st: &ApiState) -> Result<Self, Response> {
        if guard::same_origin(&parts.headers, &parts.uri, st.port) {
            Ok(SameOrigin)
        } else {
            Err(error_response(
                Family::Page,
                StatusCode::FORBIDDEN,
                "cross-origin form posts are not allowed",
            ))
        }
    }
}

/// Outermost: in-flight cap (503, never queued), timeout, security headers (CSP included) on
/// every response.
async fn outer(State(in_flight): State<Arc<Semaphore>>, req: Request, next: Next) -> Response {
    let fam = family_of(req.method(), req.uri().path());
    let mut resp = match in_flight.try_acquire_owned() {
        Ok(_permit) => tokio::time::timeout(TIMEOUT, next.run(req))
            .await
            .unwrap_or_else(|_| {
                error_response(fam, StatusCode::REQUEST_TIMEOUT, "request timed out")
            }),
        Err(_) => error_response(
            fam,
            StatusCode::SERVICE_UNAVAILABLE,
            "too many requests in flight",
        ),
    };
    // The browser pages' own forms must send a real `Origin` (under `no-referrer` a browser
    // sends `Origin: null` on a form post, which the guard refuses). Their links never leak a
    // Referer to other sites under `same-origin` either. Everything else keeps `no-referrer`.
    let own_page = fam == Family::Page
        && resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|ct| ct.starts_with("text/html"));
    let h = resp.headers_mut();
    let cors: Vec<_> = h
        .keys()
        .filter(|k| k.as_str().starts_with("access-control-"))
        .cloned()
        .collect();
    for k in cors {
        h.remove(k);
    }
    for (k, v) in [
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
        (header::CACHE_CONTROL, "no-store"),
        (
            header::REFERRER_POLICY,
            if own_page {
                "same-origin"
            } else {
                "no-referrer"
            },
        ),
        (header::X_FRAME_OPTIONS, "DENY"),
        // Every response, not only HTML: XML and SVG can run script too.
        (header::CONTENT_SECURITY_POLICY, CSP),
    ] {
        h.insert(k, HeaderValue::from_static(v));
    }
    resp
}

/// The current API token (it can be rotated while the server runs).
pub(crate) fn current_token(st: &ApiState) -> String {
    st.token
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone()
}

/// Host (421) → Origin / Sec-Fetch-Site (403) → OPTIONS (405) → token (401).
/// Page routes (`guard::is_page_route`) stop after Host, Origin and the page session (the
/// cookie `POST /login` sets, or the bearer; `guard::PUBLIC_PAGES` need none), and
/// `Sec-Fetch-Site` is the handler's call through `UserInitiated`. The form posts
/// (`guard::is_form_route`) need `guard::form_post_check`, required here, never left to a
/// handler, then the page session too, except `POST /login`. A page request without a
/// session gets the sign-in page with 401.
async fn guard(State(st): State<ApiState>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_owned();
    let page = guard::is_page_route(req.method(), &path);
    let form = guard::is_form_route(req.method(), &path);
    let fam = family_of(req.method(), &path);
    if !guard::host_ok(req.headers(), req.uri(), st.port) {
        return error_response(fam, StatusCode::MISDIRECTED_REQUEST, "Host not allowed");
    }
    if form {
        if let Err((status, msg)) = guard::form_post_check(req.headers(), req.uri(), st.port) {
            return error_response(fam, status, msg);
        }
        if path != "/login" && !guard::page_session_ok(req.headers(), &current_token(&st)) {
            return pages::sign_in(StatusCode::UNAUTHORIZED, None, None);
        }
        return admitted(&st, next, req).await;
    }
    if page {
        if !guard::page_origin_ok(req.headers(), st.port) {
            return error_response(
                fam,
                StatusCode::FORBIDDEN,
                "cross-origin requests are not allowed",
            );
        }
        // GET handlers never read a body; refuse a declared big one anyway.
        let declared = req
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok()?.parse::<u64>().ok());
        if declared.is_some_and(|n| n > SMALL_BODY_LIMIT as u64) {
            return error_response(fam, StatusCode::PAYLOAD_TOO_LARGE, "request body too large");
        }
        if !guard::PUBLIC_PAGES.contains(&path.as_str())
            && !guard::page_session_ok(req.headers(), &current_token(&st))
        {
            let next = req.uri().path_and_query().map(|pq| pq.as_str());
            return pages::sign_in(StatusCode::UNAUTHORIZED, None, next);
        }
        // A cross-site navigation only gets the handler's confirmation page: not use.
        if guard::user_initiated(req.headers()) {
            return admitted(&st, next, req).await;
        }
        return next.run(req).await;
    }
    if !guard::origin_ok(req.headers(), st.port) {
        return error_response(
            fam,
            StatusCode::FORBIDDEN,
            "cross-origin requests are not allowed",
        );
    }
    if req.method() == Method::OPTIONS {
        return error_response(fam, StatusCode::METHOD_NOT_ALLOWED, "method not allowed");
    }
    if req.method() == Method::GET && path == "/api/v1/ping" {
        return next.run(req).await;
    }
    let token = current_token(&st);
    if guard::bearer(req.headers()).is_some_and(|b| guard::token_eq(b, token.as_bytes())) {
        return admitted(&st, next, req).await;
    }
    // Older tavily-python sends the key in the JSON body; Tavily routes only.
    if fam == Family::Tavily && req.method() == Method::POST {
        let (parts, body) = req.into_parts();
        // Before authentication: a client with no token must not hold one of the in-flight
        // permits by dripping the body, so the read has its own short deadline.
        let read = axum::body::to_bytes(body, PRE_AUTH_BODY_LIMIT);
        let bytes = match tokio::time::timeout(PRE_AUTH_BODY_TIMEOUT, read).await {
            Ok(Ok(b)) => b,
            Ok(Err(_)) => {
                return error_response(
                    fam,
                    StatusCode::PAYLOAD_TOO_LARGE,
                    "request body too large",
                );
            }
            Err(_) => {
                return error_response(
                    fam,
                    StatusCode::REQUEST_TIMEOUT,
                    "request body not received in time",
                );
            }
        };
        // A `Value`, not a derived struct: serde would also accept `["<key>"]` positionally.
        let ok = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|v| v.get("api_key")?.as_str().map(str::to_owned))
            .is_some_and(|k| guard::token_eq(k.as_bytes(), token.as_bytes()));
        if ok {
            return admitted(&st, next, Request::from_parts(parts, Body::from(bytes))).await;
        }
    }
    error_response(
        fam,
        StatusCode::UNAUTHORIZED,
        "missing or invalid API token",
    )
}

/// Largest body read from a caller that has not yet shown a token (the Tavily body key).
const PRE_AUTH_BODY_LIMIT: usize = 1024 * 1024;
/// Longest wait for that body.
const PRE_AUTH_BODY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Runs a request the guard admitted, counted by the [`RequestHook`] while it runs.
pub(crate) async fn admitted(st: &ApiState, next: Next, req: Request) -> Response {
    let _busy = st.hook.clone().map(Busy::start);
    next.run(req).await
}

/// Binds `127.0.0.1:<port>`; there is deliberately no way to pick another address.
pub async fn bind(port: u16) -> Result<TcpListener, HttpError> {
    TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::AddrInUse => HttpError::PortInUse(port),
            k => HttpError::Io(k.to_string()),
        })
}

/// Serves until `shutdown` fires, then waits at most [`DRAIN`] for in-flight requests.
pub async fn serve(state: ApiState, shutdown: CancellationToken) -> Result<(), HttpError> {
    let listener = bind(state.port)
        .await?
        .into_std()
        .map_err(|e| HttpError::Io(e.kind().to_string()))?;
    serve_listener(state, listener, shutdown).await
}

/// Serves on an already-bound listener (one `bind` made, or one a service manager handed
/// over). It must be bound to exactly `127.0.0.1:<state.port>`; anything else is refused.
pub async fn serve_listener(
    state: ApiState,
    listener: std::net::TcpListener,
    shutdown: CancellationToken,
) -> Result<(), HttpError> {
    let io = |e: std::io::Error| HttpError::Io(e.kind().to_string());
    if listener.local_addr().map_err(io)? != SocketAddr::from((Ipv4Addr::LOCALHOST, state.port)) {
        return Err(HttpError::Io(format!(
            "the listener is not 127.0.0.1:{}",
            state.port
        )));
    }
    listener.set_nonblocking(true).map_err(io)?;
    let listener = TcpListener::from_std(listener).map_err(io)?;
    serve_on(listener, router(state), shutdown, DRAIN).await
}

/// Longest wait for a whole request head on the loopback listener (and the idle time allowed
/// between requests), as on the team listener.
const HEADER_TIMEOUT: Duration = Duration::from_secs(10);

async fn serve_on(
    listener: TcpListener,
    app: Router,
    shutdown: CancellationToken,
    drain: Duration,
) -> Result<(), HttpError> {
    let mut conns = JoinSet::new();
    loop {
        while conns.try_join_next().is_some() {}
        let accepted = tokio::select! {
            biased;
            _ = shutdown.cancelled() => break,
            accepted = listener.accept() => accepted,
        };
        match accepted {
            Ok((tcp, _peer)) => {
                let (app, stop) = (app.clone(), shutdown.clone());
                conns.spawn(serve_conn(tcp, app, stop));
            }
            Err(_) => {
                // Out of descriptors and the like: do not spin.
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    // Free the port at once; open connections drain on their own sockets.
    drop(listener);
    // Requests still running past the drain are dropped with the server.
    let _ = tokio::time::timeout(drain, async { while conns.join_next().await.is_some() {} }).await;
    // Dropping the set aborts connections still open after the drain.
    Ok(())
}

async fn serve_conn(tcp: tokio::net::TcpStream, app: Router, stop: CancellationToken) {
    let app = TowerToHyperService::new(app);
    let svc = service_fn(move |req: hyper::Request<Incoming>| app.call(req));
    let mut builder = http1::Builder::new();
    builder
        .timer(TokioTimer::new())
        .header_read_timeout(HEADER_TIMEOUT);
    let conn = builder.serve_connection(TokioIo::new(tcp), svc);
    tokio::pin!(conn);
    if stop.run_until_cancelled(conn.as_mut()).await.is_none() {
        conn.as_mut().graceful_shutdown();
        let _ = conn.await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn route_timeout_outlasts_the_largest_research_budget() {
        let largest = ResearchBudget {
            max_fetches: 1,
            max_tokens: 500,
            max_seconds: u64::MAX,
        }
        .clamped()
        .max_seconds;
        assert!(TIMEOUT > Duration::from_secs(largest) + Duration::from_secs(10));
    }

    #[tokio::test]
    async fn shutdown_drain_is_bounded_for_a_request_that_never_ends() {
        let app = Router::new().route("/slow", get(std::future::pending::<&'static str>));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = CancellationToken::new();
        let server = tokio::spawn(serve_on(
            listener,
            app,
            shutdown.clone(),
            Duration::from_millis(200),
        ));
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET /slow HTTP/1.1\r\nHost: x\r\n\r\n")
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        shutdown.cancel();
        let stopped = tokio::time::timeout(Duration::from_secs(5), server).await;
        assert!(matches!(stopped, Ok(Ok(Ok(())))), "{stopped:?}");
    }

    #[tokio::test]
    async fn loopback_closes_a_stalled_request_head() {
        let app = Router::new().route("/", get(|| async { "ok" }));
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let shutdown = CancellationToken::new();
        let server = tokio::spawn(serve_on(listener, app, shutdown.clone(), DRAIN));
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(b"GET / HTT").await.unwrap();
        let mut buf = [0u8; 64];
        let closed = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                match stream.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        })
        .await;
        shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), server).await;
        assert!(
            closed.is_ok(),
            "server kept half a request head open past 15 s"
        );
    }
}
