//! Phase 4 additions: page-route guard exemption, extension endpoints, HTML headers,
//! extractors, the activity hook and serving an already-bound listener.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, Response, StatusCode};
use axum::response::Html;
use axum::routing::{get, post};
use furrowly_core::config::Config;
use furrowly_core::engine::Engine;
use furrowly_core::fetch::FetchLimits;
use furrowly_http::{
    ApiState, CSP, RequestHook, SameOrigin, UserInitiated, router, router_with, serve_listener,
};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PORT: u16 = 47615;
const HOST: &str = "127.0.0.1:47615";
const TOK: &str = "tok_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmn";

async fn state_with(port: u16, browsing: bool, allow_private: bool) -> (ApiState, TempDir) {
    let dir = TempDir::new().unwrap();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        browsing_integration: browsing,
        ..Config::default()
    };
    let limits = FetchLimits {
        allow_private,
        ..FetchLimits::default()
    };
    let engine = Engine::open_with(config, limits).await.unwrap();
    let state = ApiState {
        engine: Arc::new(engine),
        token: Arc::new(RwLock::new(TOK.to_string())),
        port,
        jobs_notify: Arc::new(tokio::sync::Notify::new()),
        hook: None,
        last_search: Default::default(),
    };
    (state, dir)
}

async fn echo(body: Bytes) -> Bytes {
    body
}

async fn page(UserInitiated(user): UserInitiated) -> String {
    format!("user={user}")
}

fn page_routes() -> Router<ApiState> {
    Router::new()
        .route("/search", get(page).post(echo))
        .route("/", get(page))
        .route("/html", get(|| async { Html("<p>hi</p>") }))
        .route("/form", post(|_: SameOrigin| async { "posted" }))
}

async fn pages() -> (Router, TempDir) {
    let (st, dir) = state_with(PORT, false, false).await;
    (router_with(st, page_routes()), dir)
}

/// A request from a browser signed in to the pages: it carries the page session cookie, which
/// opens the page routes and nothing else.
fn req(method: &str, path: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header("host", HOST)
        .header(
            "cookie",
            format!(
                "furrowly_session={}",
                furrowly_http::guard::session_value(TOK)
            ),
        )
}

fn authed(method: &str, path: &str) -> axum::http::request::Builder {
    req(method, path).header("authorization", format!("Bearer {TOK}"))
}

fn empty(b: axum::http::request::Builder) -> Request<Body> {
    b.body(Body::empty()).unwrap()
}

fn json_body(b: axum::http::request::Builder, v: serde_json::Value) -> Request<Body> {
    b.header("content-type", "application/json")
        .body(Body::from(v.to_string()))
        .unwrap()
}

async fn send(app: &Router, r: Request<Body>) -> Response<Body> {
    app.clone().oneshot(r).await.unwrap()
}

async fn text(resp: Response<Body>) -> String {
    let b = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    String::from_utf8_lossy(&b).into_owned()
}

async fn json(resp: Response<Body>) -> serde_json::Value {
    let b = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&b).unwrap()
}

#[tokio::test]
async fn get_search_without_token_passes_the_guard() {
    let (app, _d) = pages().await;
    for path in ["/search", "/search?q=x", "/"] {
        let resp = send(&app, empty(req("GET", path))).await;
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        assert_eq!(text(resp).await, "user=true");
    }
    // A token does not hurt.
    let resp = send(&app, empty(authed("GET", "/search?q=x"))).await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn post_search_still_needs_the_token() {
    let (app, _d) = pages().await;
    let resp = send(&app, empty(req("POST", "/search"))).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(json(resp).await["detail"]["error"].is_string());
    let resp = send(&app, empty(authed("POST", "/search"))).await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn page_routes_are_get_only() {
    let (app, _d) = pages().await;
    assert_eq!(
        send(&app, empty(req("HEAD", "/search"))).await.status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        send(&app, empty(req("OPTIONS", "/search"))).await.status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    assert_eq!(
        send(&app, empty(req("GET", "/html"))).await.status(),
        StatusCode::UNAUTHORIZED,
        "only the listed paths are page routes"
    );
    assert_eq!(
        send(&app, empty(req("GET", "/search/"))).await.status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn page_route_keeps_host_and_origin_checks() {
    let (app, _d) = pages().await;
    let resp = send(
        &app,
        empty(req("GET", "/search").header("host", "evil.example")),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::MISDIRECTED_REQUEST);
    assert!(
        resp.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/plain")
    );
    let resp = send(
        &app,
        empty(req("GET", "/search").header("origin", "https://evil.example")),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert!(!text(resp).await.starts_with('{'), "plain text, not JSON");
    let resp = send(
        &app,
        empty(req("GET", "/search").header("origin", "http://127.0.0.1:47615")),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
}

#[tokio::test]
async fn unmounted_page_route_is_a_plain_404() {
    let (app, _d) = pages().await;
    let resp = send(&app, empty(req("GET", "/read"))).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert!(!text(resp).await.starts_with('{'));
}

#[tokio::test]
async fn user_initiated_extractor() {
    let (app, _d) = pages().await;
    for (site, want) in [
        (None, true),
        (Some("none"), true),
        (Some("same-origin"), true),
        (Some("cross-site"), false),
        (Some("same-site"), false),
        (Some("weird"), false),
    ] {
        let mut r = req("GET", "/search?q=x");
        if let Some(site) = site {
            r = r.header("sec-fetch-site", site);
        }
        let resp = send(&app, empty(r)).await;
        assert_eq!(resp.status(), StatusCode::OK, "{site:?}");
        assert_eq!(text(resp).await, format!("user={want}"), "{site:?}");
    }
}

#[tokio::test]
async fn same_origin_extractor() {
    let (app, _d) = pages().await;
    let form = |origin: Option<&str>, host: &str| {
        let mut r = Request::builder()
            .method("POST")
            .uri("/form")
            .header("host", host)
            .header("authorization", format!("Bearer {TOK}"));
        if let Some(o) = origin {
            r = r.header("origin", o);
        }
        empty(r)
    };
    let ok = send(&app, form(Some("http://127.0.0.1:47615"), HOST)).await;
    assert_eq!(ok.status(), StatusCode::OK);
    let ok = send(
        &app,
        form(Some("http://localhost:47615"), "localhost:47615"),
    )
    .await;
    assert_eq!(ok.status(), StatusCode::OK);
    for (origin, host) in [
        (None, HOST),
        (Some("http://localhost:47615"), HOST),
        (Some("https://127.0.0.1:47615"), HOST),
        (Some("chrome-extension://abc"), HOST),
    ] {
        let resp = send(&app, form(origin, host)).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{origin:?} {host}");
    }
}

#[tokio::test]
async fn cross_site_navigation_reaches_the_page_handler() {
    let (app, _d) = pages().await;
    let resp = send(
        &app,
        empty(req("GET", "/search?q=x").header("sec-fetch-site", "cross-site")),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(text(resp).await, "user=false");
}

#[tokio::test]
async fn api_routes_keep_the_token() {
    let (st, _d) = state_with(PORT, true, false).await;
    let app = router(st);
    assert_eq!(
        send(&app, empty(req("GET", "/api/v1/tools")))
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let visit = json_body(
        req("POST", "/api/v1/visit"),
        serde_json::json!({"url": "https://a.example/"}),
    );
    assert_eq!(send(&app, visit).await.status(), StatusCode::UNAUTHORIZED);
    let index = json_body(
        req("POST", "/api/v1/index"),
        serde_json::json!({"url": "https://a.example/"}),
    );
    assert_eq!(send(&app, index).await.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn api_accepts_extension_origins() {
    let (st, _d) = state_with(PORT, false, false).await;
    let app = router(st);
    for origin in ["chrome-extension://abc", "moz-extension://x-1"] {
        let r = authed("GET", "/api/v1/tools")
            .header("origin", origin)
            .header("sec-fetch-site", "cross-site");
        assert_eq!(
            send(&app, empty(r)).await.status(),
            StatusCode::OK,
            "{origin}"
        );
    }
    let r = authed("GET", "/api/v1/tools").header("origin", "https://evil.example");
    assert_eq!(send(&app, empty(r)).await.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn visit_refused_when_browsing_integration_off() {
    let (st, _d) = state_with(PORT, false, false).await;
    let app = router(st);
    let r = json_body(
        authed("POST", "/api/v1/visit"),
        serde_json::json!({"url": "https://a.example/"}),
    );
    let resp = send(&app, r).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        json(resp).await,
        serde_json::json!({"error": "browsing integration is off"})
    );
}

#[tokio::test]
async fn visit_refused_for_excluded_domain() {
    let (st, _d) = state_with(PORT, true, false).await;
    st.engine
        .add_excluded_domain("excluded.example")
        .await
        .unwrap();
    let app = router(st);
    let r = json_body(
        authed("POST", "/api/v1/visit"),
        serde_json::json!({"url": "https://sub.excluded.example/page"}),
    );
    let resp = send(&app, r).await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        json(resp).await,
        serde_json::json!({"error": "excluded domain"})
    );
    let r = json_body(
        authed("POST", "/api/v1/visit"),
        serde_json::json!({"url": "https://allowed.example/page"}),
    );
    assert_eq!(send(&app, r).await.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn visit_ignores_non_http_urls() {
    let (st, _d) = state_with(PORT, true, false).await;
    let app = router(st);
    for url in [
        "file:///x",
        "javascript:alert(1)",
        "ftp://a.example/",
        "not a url",
    ] {
        let r = json_body(
            authed("POST", "/api/v1/visit"),
            serde_json::json!({"url": url}),
        );
        assert_eq!(
            send(&app, r).await.status(),
            StatusCode::BAD_REQUEST,
            "{url}"
        );
    }
    let r = authed("POST", "/api/v1/visit")
        .body(Body::from("nope"))
        .unwrap();
    assert_eq!(send(&app, r).await.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn visit_indexes_in_the_background() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/p"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            b"<html><head><title>Visited</title></head><body><p>A visited page with words.</p></body></html>"
                .to_vec(),
            "text/html",
        ))
        .mount(&site)
        .await;
    let (st, _d) = state_with(PORT, true, true).await;
    let engine = st.engine.clone();
    let app = router(st);
    let r = json_body(
        authed("POST", "/api/v1/visit"),
        serde_json::json!({"url": format!("{}/p", site.uri())}),
    );
    assert_eq!(send(&app, r).await.status(), StatusCode::ACCEPTED);
    let end = tokio::time::Instant::now() + Duration::from_secs(10);
    while engine.status().await.unwrap().documents == 0 {
        assert!(
            tokio::time::Instant::now() < end,
            "the visit was never indexed"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn index_returns_the_outcome() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/p"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            b"<html><head><title>T</title></head><body><p>Some indexed words here.</p></body></html>"
                .to_vec(),
            "text/html",
        ))
        .mount(&site)
        .await;
    let (st, _d) = state_with(PORT, false, true).await;
    let app = router(st);
    let r = json_body(
        authed("POST", "/api/v1/index"),
        serde_json::json!({"url": format!("{}/p", site.uri())}),
    );
    let resp = send(&app, r).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(json(resp).await, serde_json::json!({"outcome": "indexed"}));
}

#[tokio::test]
async fn index_refuses_private_addresses() {
    let (st, _d) = state_with(PORT, true, false).await;
    let app = router(st);
    for url in [
        "http://127.0.0.1:9/x",
        "http://10.0.0.1/",
        "http://[::1]:9/",
    ] {
        let r = json_body(
            authed("POST", "/api/v1/index"),
            serde_json::json!({"url": url}),
        );
        let resp = send(&app, r).await;
        assert!(
            resp.status() == StatusCode::BAD_REQUEST || json(resp).await["outcome"] == "skipped",
            "{url}"
        );
    }
}

#[tokio::test]
async fn body_over_16k_rejected() {
    let (st, _d) = state_with(PORT, true, false).await;
    let app = router_with(st, page_routes().merge(furrowly_http::api::routes()));
    for path in ["/api/v1/index", "/api/v1/visit"] {
        let r = authed("POST", path)
            .header("content-type", "application/json")
            .body(Body::from(vec![b' '; 16 * 1024 + 1]))
            .unwrap();
        assert_eq!(
            send(&app, r).await.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "{path}"
        );
    }
    let r = req("GET", "/search")
        .header("content-length", 16 * 1024 + 1)
        .body(Body::from(vec![b'a'; 16 * 1024 + 1]))
        .unwrap();
    assert_eq!(send(&app, r).await.status(), StatusCode::PAYLOAD_TOO_LARGE);
    // The Phase 6 families keep 1 MiB.
    let r = authed("POST", "/search")
        .body(Body::from(vec![b'a'; 100 * 1024]))
        .unwrap();
    assert_eq!(send(&app, r).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn security_headers_present() {
    let (app, _d) = pages().await;
    let resp = send(&app, empty(authed("GET", "/html"))).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let h = resp.headers();
    assert_eq!(
        h["content-security-policy"],
        "default-src 'none'; style-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'"
    );
    assert_eq!(h["content-security-policy"], CSP);
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert_eq!(h["referrer-policy"], "no-referrer");
    assert_eq!(h["cache-control"], "no-store");
    assert_eq!(h["x-frame-options"], "DENY");
    // Not only HTML: JSON, XML and plain-text errors carry the CSP too.
    for r in [
        empty(req("GET", "/api/v1/tools")),
        empty(authed("GET", "/api/v1/ping")),
        empty(req("GET", "/read")),
    ] {
        let resp = send(&app, r).await;
        assert_eq!(resp.headers()["content-security-policy"], CSP);
        assert_eq!(resp.headers()["x-content-type-options"], "nosniff");
    }
}

/// Cache and settings management stays on the local IPC: no tool, so no HTTP route, does it.
#[tokio::test]
async fn management_actions_are_not_served() {
    const MANAGEMENT: [&str; 6] = ["settings", "clear", "reset", "rotate", "token", "history"];
    let names: Vec<String> = furrowly_core::tools::tool_specs()
        .into_iter()
        .map(|spec| spec.name.to_string())
        .collect();
    assert!(!names.is_empty());
    for name in &names {
        assert!(
            !MANAGEMENT.iter().any(|word| name.contains(word)),
            "management tool exposed: {name}"
        );
    }
    let (st, _d) = state_with(PORT, true, false).await;
    let app = router(st);
    let listed = json(send(&app, empty(authed("GET", "/api/v1/tools"))).await).await;
    let listed: Vec<&str> = listed
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert_eq!(listed, names.iter().map(String::as_str).collect::<Vec<_>>());
    for name in [
        "settings_update",
        "index_clear",
        "feedback_reset",
        "history_clear",
        "token_rotate",
        "http_rotate_token",
    ] {
        let r = json_body(
            authed("POST", &format!("/api/v1/tools/{name}")),
            serde_json::json!({}),
        );
        assert_eq!(
            send(&app, r).await.status(),
            StatusCode::NOT_FOUND,
            "{name}"
        );
    }
}

#[derive(Default)]
struct Counter {
    started: AtomicUsize,
    finished: AtomicUsize,
}

impl RequestHook for Counter {
    fn started(&self) {
        self.started.fetch_add(1, Ordering::SeqCst);
    }
    fn finished(&self) {
        self.finished.fetch_add(1, Ordering::SeqCst);
    }
}

#[tokio::test]
async fn hook_sees_only_requests_the_guard_admits() {
    let (mut st, _d) = state_with(PORT, false, false).await;
    let counter = Arc::new(Counter::default());
    st.hook = Some(counter.clone());
    let app = router_with(st, page_routes());
    send(&app, empty(req("GET", "/search"))).await; // a typed page URL counts
    send(&app, empty(authed("GET", "/api/v1/tools"))).await; // a token counts
    // None of these may keep the core alive: no token, a cross-site fetch or navigation,
    // a foreign Origin, a foreign Host, the unauthenticated ping.
    send(&app, empty(req("GET", "/api/v1/tools"))).await;
    send(
        &app,
        empty(req("GET", "/").header("sec-fetch-site", "cross-site")),
    )
    .await;
    send(
        &app,
        empty(req("GET", "/search").header("origin", "https://evil.example")),
    )
    .await;
    send(&app, empty(req("GET", "/api/v1/ping"))).await;
    send(
        &app,
        empty(req("GET", "/search").header("host", "evil.example")),
    )
    .await;
    // Nor a page request without the session (it gets the sign-in page).
    let signed_out = Request::builder().uri("/search").header("host", HOST);
    send(&app, empty(signed_out)).await;
    assert_eq!(counter.started.load(Ordering::SeqCst), 2);
    assert_eq!(counter.finished.load(Ordering::SeqCst), 2);
}

async fn raw_get(port: u16, path: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let r = format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n");
    s.write_all(r.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    out
}

#[tokio::test]
async fn serves_an_inherited_listener() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (st, _d) = state_with(port, false, false).await;
    let stop = CancellationToken::new();
    let task = tokio::spawn(serve_listener(st, listener, stop.clone()));
    let reply = raw_get(port, "/api/v1/ping").await;
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    stop.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn refuses_a_listener_off_loopback_or_port() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let (st, _d) = state_with(1, false, false).await;
    assert!(
        serve_listener(st, listener, CancellationToken::new())
            .await
            .is_err()
    );
    let wildcard = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let port = wildcard.local_addr().unwrap().port();
    let (st, _d) = state_with(port, false, false).await;
    assert!(
        serve_listener(st, wildcard, CancellationToken::new())
            .await
            .is_err(),
        "0.0.0.0 refused"
    );
    if let Ok(v6) = std::net::TcpListener::bind("[::1]:0") {
        let port = v6.local_addr().unwrap().port();
        let (st, _d) = state_with(port, false, false).await;
        assert!(
            serve_listener(st, v6, CancellationToken::new())
                .await
                .is_err()
        );
    }
}

#[tokio::test(start_paused = true)]
async fn hook_finishes_on_timeout_and_on_drop() {
    let (mut st, _d) = state_with(PORT, false, false).await;
    let counter = Arc::new(Counter::default());
    st.hook = Some(counter.clone());
    let slow = Router::new().route(
        "/slow",
        get(|| async {
            tokio::time::sleep(Duration::from_secs(200)).await;
            "late"
        }),
    );
    let app = router_with(st, slow);
    let resp = send(&app, empty(authed("GET", "/slow"))).await;
    assert_eq!(resp.status(), StatusCode::REQUEST_TIMEOUT);
    assert_eq!(counter.finished.load(Ordering::SeqCst), 1, "timed out");
    let dropped = tokio::time::timeout(
        Duration::from_secs(1),
        send(&app, empty(authed("GET", "/slow"))),
    )
    .await;
    assert!(dropped.is_err());
    assert_eq!(counter.started.load(Ordering::SeqCst), 2);
    assert_eq!(
        counter.finished.load(Ordering::SeqCst),
        2,
        "dropped mid-request"
    );
}

/// A site whose `/p…` pages answer after 10 s.
async fn slow_site() -> MockServer {
    let site = MockServer::start().await;
    // robots.txt matches nothing: an immediate 404 (allowed).
    Mock::given(method("GET"))
        .and(path_regex("^/p"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_secs(10))
                .set_body_raw(
                    b"<html><head><title>S</title></head><body><p>Slow.</p></body></html>".to_vec(),
                    "text/html",
                ),
        )
        .mount(&site)
        .await;
    site
}

async fn page_hits(site: &MockServer) -> usize {
    site.received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.url.path().starts_with("/p"))
        .count()
}

fn visit_req(url: String) -> Request<Body> {
    json_body(
        authed("POST", "/api/v1/visit"),
        serde_json::json!({"url": url}),
    )
}

#[tokio::test]
async fn visits_are_bounded() {
    let site = slow_site().await;
    let (st, _d) = state_with(PORT, true, true).await;
    let app = router(st);
    let mut codes = Vec::new();
    for i in 0..10 {
        codes.push(
            send(&app, visit_req(format!("{}/p{i}", site.uri())))
                .await
                .status(),
        );
    }
    let accepted = codes.iter().filter(|c| **c == StatusCode::ACCEPTED).count();
    let refused = codes
        .iter()
        .filter(|c| **c == StatusCode::TOO_MANY_REQUESTS)
        .count();
    assert_eq!((accepted, refused), (4, 6), "{codes:?}");
    let resp = send(&app, visit_req(format!("{}/p99", site.uri()))).await;
    assert_eq!(
        json(resp).await,
        serde_json::json!({"error": "too many pending visits"})
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while page_hits(&site).await < 4 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        page_hits(&site).await,
        4,
        "exactly the 4 accepted visits fetch"
    );
}

#[tokio::test]
async fn a_pending_visit_is_coalesced() {
    let site = slow_site().await;
    let (st, _d) = state_with(PORT, true, true).await;
    let app = router(st);
    for _ in 0..6 {
        let resp = send(&app, visit_req(format!("{}/p1", site.uri()))).await;
        assert_eq!(resp.status(), StatusCode::ACCEPTED, "no 429 for one URL");
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while page_hits(&site).await < 1 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(page_hits(&site).await, 1, "fetched once");
}

#[tokio::test]
async fn shutdown_cancels_pending_visits() {
    let site = slow_site().await;
    let (mut st, _d) = state_with(PORT, true, true).await;
    let counter = Arc::new(Counter::default());
    st.hook = Some(counter.clone());
    let app = router(st);
    let resp = send(&app, visit_req(format!("{}/p1", site.uri()))).await;
    assert_eq!(resp.status(), StatusCode::ACCEPTED);
    // The request is done; the visit task still counts as busy.
    assert_eq!(counter.started.load(Ordering::SeqCst), 2);
    assert_eq!(counter.finished.load(Ordering::SeqCst), 1);
    drop(app); // what the server does once it has shut down
    let end = tokio::time::Instant::now() + Duration::from_secs(3);
    while counter.finished.load(Ordering::SeqCst) < 2 {
        assert!(
            tokio::time::Instant::now() < end,
            "the visit was not cancelled"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}
