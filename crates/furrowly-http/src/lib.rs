pub mod firecrawl;
pub mod native;
pub mod tavily;

pub mod guard;
pub mod token;

use std::fmt;
use std::future::IntoFuture;
use std::net::Ipv4Addr;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, FromRequest, Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Json, Response};
use axum::routing::get;
use furrowly_core::engine::Engine;
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

const BODY_LIMIT: usize = 1_048_576;
const MAX_IN_FLIGHT: usize = 16;
const TIMEOUT: Duration = Duration::from_secs(120);
/// Longest a shutdown waits for in-flight requests; the rest are dropped.
const DRAIN: Duration = Duration::from_secs(10);

/// Shared server state. Deliberately not `Debug`: it holds the API token.
#[derive(Clone)]
pub struct ApiState {
    pub engine: Arc<Engine>,
    pub token: Arc<RwLock<String>>,
    pub port: u16,
    pub jobs_notify: Arc<tokio::sync::Notify>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Family {
    Firecrawl,
    Tavily,
    Native,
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

pub fn error_response(f: Family, status: StatusCode, msg: &str) -> Response {
    let body = match f {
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
}

impl fmt::Display for HttpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HttpError::PortInUse(p) => write!(f, "port {p} on 127.0.0.1 is already in use"),
            HttpError::Io(e) => write!(f, "HTTP server I/O error: {e}"),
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
            .merge(native::routes()),
    )
}

/// `router` plus extra routes that sit behind the same guard (tests, Phase 4 mounting).
pub fn router_with(state: ApiState, routes: Router<ApiState>) -> Router {
    let in_flight = Arc::new(Semaphore::new(MAX_IN_FLIGHT));
    Router::new()
        .route("/api/v1/ping", get(ping))
        .merge(routes)
        .fallback(not_found)
        .layer(from_fn_with_state(state.clone(), guard))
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

async fn not_found(uri: axum::http::Uri) -> Response {
    let path = uri.path();
    let msg = format!("Not supported by Furrowly: {path}");
    error_response(family(path), StatusCode::NOT_FOUND, &msg)
}

/// Outermost: in-flight cap (503, never queued), timeout, security headers on every response.
async fn outer(State(in_flight): State<Arc<Semaphore>>, req: Request, next: Next) -> Response {
    let fam = family(req.uri().path());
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
        (header::REFERRER_POLICY, "no-referrer"),
        (header::X_FRAME_OPTIONS, "DENY"),
    ] {
        h.insert(k, HeaderValue::from_static(v));
    }
    resp
}

/// Host (421) → Origin / Sec-Fetch-Site (403) → OPTIONS (405) → token (401).
async fn guard(State(st): State<ApiState>, req: Request, next: Next) -> Response {
    let path = req.uri().path().to_owned();
    let fam = family(&path);
    if !guard::host_ok(req.headers(), req.uri(), st.port) {
        return error_response(fam, StatusCode::MISDIRECTED_REQUEST, "Host not allowed");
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
    let token = st
        .token
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if guard::bearer(req.headers()).is_some_and(|b| guard::token_eq(b, token.as_bytes())) {
        return next.run(req).await;
    }
    // Older tavily-python sends the key in the JSON body; Tavily routes only.
    if fam == Family::Tavily && req.method() == Method::POST {
        let (parts, body) = req.into_parts();
        let bytes = match Bytes::from_request(Request::from_parts(parts.clone(), body), &()).await {
            Ok(b) => b,
            Err(rej) => return error_response(fam, rej.status(), &rej.body_text()),
        };
        // A `Value`, not a derived struct: serde would also accept `["<key>"]` positionally.
        let ok = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|v| v.get("api_key")?.as_str().map(str::to_owned))
            .is_some_and(|k| guard::token_eq(k.as_bytes(), token.as_bytes()));
        if ok {
            return next
                .run(Request::from_parts(parts, Body::from(bytes)))
                .await;
        }
    }
    error_response(
        fam,
        StatusCode::UNAUTHORIZED,
        "missing or invalid API token",
    )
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
    let listener = bind(state.port).await?;
    serve_on(listener, router(state), shutdown, DRAIN).await
}

async fn serve_on(
    listener: TcpListener,
    app: Router,
    shutdown: CancellationToken,
    drain: Duration,
) -> Result<(), HttpError> {
    let mut server = std::pin::pin!(
        axum::serve(listener, app)
            .with_graceful_shutdown(shutdown.clone().cancelled_owned())
            .into_future()
    );
    let result = match shutdown.run_until_cancelled(&mut server).await {
        Some(result) => result,
        // Requests still running past the drain are dropped with the server.
        None => tokio::time::timeout(drain, server).await.unwrap_or(Ok(())),
    };
    result.map_err(|e| HttpError::Io(e.kind().to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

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
}
