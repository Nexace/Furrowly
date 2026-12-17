use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes, to_bytes};
use axum::http::{Request, Response, StatusCode};
use axum::routing::{get, post};
use furrowly_core::config::Config;
use furrowly_core::engine::Engine;
use furrowly_core::fetch::FetchLimits;
use furrowly_http::{ApiState, Family, HttpError, bind, family, router, router_with, serve};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

const PORT: u16 = 47615;
const HOST: &str = "127.0.0.1:47615";
const TOK: &str = "tok_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmn";
const WRONG: &str = "tok_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmX";

async fn state_on(port: u16) -> (ApiState, TempDir) {
    let dir = TempDir::new().unwrap();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    let engine = Engine::open_with(config, FetchLimits::default())
        .await
        .unwrap();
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

fn test_routes() -> Router<ApiState> {
    Router::new()
        .route("/test", get(|| async { "ok" }))
        .route("/api/v1/tools/x", post(echo))
        .route("/search", post(echo))
        .route("/read", post(echo))
        .route("/feedback", post(echo))
        .route("/v2/scrape", post(echo))
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(200)).await;
                "late"
            }),
        )
}

async fn app() -> (Router, TempDir) {
    let (st, dir) = state_on(PORT).await;
    (router_with(st, test_routes()), dir)
}

fn req(method: &str, path: &str) -> axum::http::request::Builder {
    Request::builder()
        .method(method)
        .uri(path)
        .header("host", HOST)
}

fn authed(method: &str, path: &str) -> axum::http::request::Builder {
    req(method, path).header("authorization", format!("Bearer {TOK}"))
}

async fn send(app: &Router, r: Request<Body>) -> Response<Body> {
    app.clone().oneshot(r).await.unwrap()
}

async fn status(app: &Router, r: Request<Body>) -> StatusCode {
    send(app, r).await.status()
}

async fn json(resp: Response<Body>) -> serde_json::Value {
    let b = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&b).unwrap()
}

fn assert_security_headers(resp: &Response<Body>) {
    let h = resp.headers();
    assert_eq!(h["content-security-policy"], furrowly_http::CSP);
    assert_eq!(h["x-content-type-options"], "nosniff");
    assert_eq!(h["cache-control"], "no-store");
    assert_eq!(h["referrer-policy"], "no-referrer");
    assert_eq!(h["x-frame-options"], "DENY");
    for name in h.keys() {
        assert!(
            !name.as_str().starts_with("access-control-"),
            "CORS header {name} present"
        );
    }
}

#[tokio::test]
async fn rejects_foreign_host_header() {
    let (app, _d) = app().await;
    for host in [
        "evil.example",
        "127.0.0.1:80",
        "[::1]:47615",
        "127.0.0.1",
        "localhost",
        "localhost.:47615",
        "127.0.0.1.:47615",
        "user@127.0.0.1:47615",
        "127.0.0.1:47615.evil.example",
        "127.1:47615",
        "0.0.0.0:47615",
        "127.0.0.1:047615",
        "",
    ] {
        let r = Request::builder()
            .uri("/test")
            .header("host", host)
            .header("authorization", format!("Bearer {TOK}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            status(&app, r).await,
            StatusCode::MISDIRECTED_REQUEST,
            "{host}"
        );
    }
    // Missing Host, duplicate Host, absolute-form URI naming another authority.
    let r = Request::builder().uri("/test").body(Body::empty()).unwrap();
    assert_eq!(status(&app, r).await, StatusCode::MISDIRECTED_REQUEST);
    let r = authed("GET", "/test")
        .header("host", "evil.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(status(&app, r).await, StatusCode::MISDIRECTED_REQUEST);
    let r = authed("GET", "http://evil.example/test")
        .body(Body::empty())
        .unwrap();
    assert_eq!(status(&app, r).await, StatusCode::MISDIRECTED_REQUEST);
    // Host is checked before the token and on unknown paths and ping too.
    for path in ["/test", "/nope", "/api/v1/ping"] {
        let r = Request::builder()
            .uri(path)
            .header("host", "evil.example")
            .body(Body::empty())
            .unwrap();
        let resp = send(&app, r).await;
        assert_eq!(resp.status(), StatusCode::MISDIRECTED_REQUEST, "{path}");
        assert_security_headers(&resp);
    }
}

#[tokio::test]
async fn accepts_ip_and_localhost_hosts() {
    let (app, _d) = app().await;
    for host in ["127.0.0.1:47615", "localhost:47615", "LocalHost:47615"] {
        let r = Request::builder()
            .uri("/api/v1/ping")
            .header("host", host)
            .body(Body::empty())
            .unwrap();
        let resp = send(&app, r).await;
        assert_eq!(resp.status(), StatusCode::OK, "{host}");
        let v = json(resp).await;
        assert_eq!(v["api_version"], 1);
        assert_eq!(
            v["server"],
            format!("furrowly/{}", env!("CARGO_PKG_VERSION"))
        );
    }
    let r = authed("GET", "http://localhost:47615/test")
        .body(Body::empty())
        .unwrap();
    assert_eq!(status(&app, r).await, StatusCode::OK);
}

#[tokio::test]
async fn requires_token() {
    let (app, _d) = app().await;
    let r = req("GET", "/test").body(Body::empty()).unwrap();
    assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED);
    for auth in [
        format!("Bearer {WRONG}"),
        format!("Bearer {TOK}x"),
        format!("Bearer {}", &TOK[..TOK.len() - 1]),
        format!("Basic {TOK}"),
        TOK.to_string(),
        "Bearer ".to_string(),
        "Bearer".to_string(),
    ] {
        let r = req("GET", "/test")
            .header("authorization", auth.as_str())
            .body(Body::empty())
            .unwrap();
        assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED, "{auth}");
    }
    // Two Authorization headers, even with one right, are refused.
    let r = authed("GET", "/test")
        .header("authorization", format!("Bearer {WRONG}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED);
    let r = authed("GET", "/test").body(Body::empty()).unwrap();
    assert_eq!(status(&app, r).await, StatusCode::OK);
    let r = req("GET", "/test")
        .header("authorization", format!("bearer {TOK}"))
        .body(Body::empty())
        .unwrap();
    assert_eq!(status(&app, r).await, StatusCode::OK);
    // Only GET ping is open.
    let r = req("GET", "/api/v1/ping").body(Body::empty()).unwrap();
    assert_eq!(status(&app, r).await, StatusCode::OK);
    let r = req("GET", "/nope").body(Body::empty()).unwrap();
    assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn tavily_body_api_key_accepted_only_on_tavily_routes() {
    let (app, _d) = app().await;
    let body = format!(r#"{{"query":"rust","api_key":"{TOK}"}}"#);
    let resp = send(
        &app,
        req("POST", "/search")
            .body(Body::from(body.clone()))
            .unwrap(),
    )
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    // The handler sees the body unchanged.
    let got = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    assert_eq!(got, body.as_bytes());

    for path in ["/api/v1/tools/x", "/v2/scrape"] {
        let r = req("POST", path).body(Body::from(body.clone())).unwrap();
        assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED, "{path}");
    }
    for bad in [
        format!(r#"{{"api_key":"{WRONG}"}}"#),
        r#"{"api_key":""}"#.to_string(),
        r#"{"api_key":null}"#.to_string(),
        r#"{"query":"x"}"#.to_string(),
        format!("api_key={TOK}"),
        format!(r#"["{TOK}"]"#),
    ] {
        let r = req("POST", "/search")
            .body(Body::from(bad.clone()))
            .unwrap();
        assert_eq!(status(&app, r).await, StatusCode::UNAUTHORIZED, "{bad}");
    }
}

#[tokio::test]
async fn web_origin_rejected_even_with_token() {
    let (app, _d) = app().await;
    for origin in [
        "https://evil.example",
        "null",
        "http://127.0.0.1:1",
        "https://127.0.0.1:47615",
        "http://127.0.0.1:47615.evil.example",
        "chrome-extension://",
        "chrome-extension://abc/path",
        "file://",
    ] {
        let r = authed("GET", "/test")
            .header("origin", origin)
            .body(Body::empty())
            .unwrap();
        assert_eq!(status(&app, r).await, StatusCode::FORBIDDEN, "{origin}");
    }
    let r = authed("GET", "/test")
        .header("origin", "chrome-extension://abc")
        .header("origin", "https://evil.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(status(&app, r).await, StatusCode::FORBIDDEN);
    for origin in [
        "chrome-extension://abc",
        "moz-extension://0b9c6e2e-1d4f-4b3a-9f1e-2a7c5d8e9f01",
        "http://127.0.0.1:47615",
        "http://localhost:47615",
    ] {
        let r = authed("GET", "/test")
            .header("origin", origin)
            .body(Body::empty())
            .unwrap();
        assert_eq!(status(&app, r).await, StatusCode::OK, "{origin}");
    }
    // Origin is checked before the token: a web page gets 403, not 401.
    let r = req("GET", "/test")
        .header("origin", "https://evil.example")
        .body(Body::empty())
        .unwrap();
    assert_eq!(status(&app, r).await, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn cross_site_fetch_metadata_rejected() {
    let (app, _d) = app().await;
    for site in ["cross-site", "same-site", "Cross-Site"] {
        let r = authed("GET", "/test")
            .header("sec-fetch-site", site)
            .body(Body::empty())
            .unwrap();
        assert_eq!(status(&app, r).await, StatusCode::FORBIDDEN, "{site}");
        let r = authed("GET", "/test")
            .header("sec-fetch-site", site)
            .header("origin", "http://127.0.0.1:47615")
            .body(Body::empty())
            .unwrap();
        assert_eq!(status(&app, r).await, StatusCode::FORBIDDEN, "{site}");
        let r = authed("GET", "/test")
            .header("sec-fetch-site", site)
            .header("origin", "chrome-extension://abc")
            .body(Body::empty())
            .unwrap();
        assert_eq!(status(&app, r).await, StatusCode::OK, "{site}");
    }
    for site in ["same-origin", "none"] {
        let r = authed("GET", "/test")
            .header("sec-fetch-site", site)
            .body(Body::empty())
            .unwrap();
        assert_eq!(status(&app, r).await, StatusCode::OK, "{site}");
    }
}

#[tokio::test]
async fn no_cors_headers_and_options_405() {
    let (app, _d) = app().await;
    for path in ["/test", "/nope", "/api/v1/ping", "/search"] {
        let r = authed("OPTIONS", path)
            .header("access-control-request-method", "POST")
            .body(Body::empty())
            .unwrap();
        let resp = send(&app, r).await;
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED, "{path}");
        assert_security_headers(&resp);
    }
    // Every kind of response carries the security headers and no CORS headers.
    let cases = [
        authed("GET", "/test").body(Body::empty()).unwrap(),
        req("GET", "/test").body(Body::empty()).unwrap(),
        authed("GET", "/nope").body(Body::empty()).unwrap(),
        req("GET", "/api/v1/ping").body(Body::empty()).unwrap(),
        authed("GET", "/test")
            .header("origin", "chrome-extension://abc")
            .body(Body::empty())
            .unwrap(),
        authed("GET", "/test")
            .header("origin", "https://evil.example")
            .body(Body::empty())
            .unwrap(),
    ];
    for r in cases {
        assert_security_headers(&send(&app, r).await);
    }
}

#[tokio::test]
async fn body_over_1_mib_is_413() {
    let (app, _d) = app().await;
    let big = vec![b'a'; 1_048_577];
    let r = authed("POST", "/api/v1/tools/x")
        .body(Body::from(big.clone()))
        .unwrap();
    let resp = send(&app, r).await;
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_security_headers(&resp);
    let r = authed("POST", "/api/v1/tools/x")
        .body(Body::from(vec![b'a'; 1_048_576]))
        .unwrap();
    assert_eq!(status(&app, r).await, StatusCode::OK);
    // The Tavily body-key path reads the body itself and keeps the same limit.
    let r = req("POST", "/search").body(Body::from(big)).unwrap();
    let resp = send(&app, r).await;
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let v = json(resp).await;
    assert!(v["detail"]["error"].is_string(), "{v}");
}

#[tokio::test]
async fn error_shapes_per_family() {
    let (app, _d) = app().await;
    let v = json(send(&app, req("POST", "/v2/scrape").body(Body::empty()).unwrap()).await).await;
    assert_eq!(v["success"], false);
    assert!(v["error"].is_string(), "{v}");
    let v = json(send(&app, req("POST", "/search").body(Body::empty()).unwrap()).await).await;
    assert!(v["detail"]["error"].is_string(), "{v}");
    let v = json(send(&app, req("GET", "/test").body(Body::empty()).unwrap()).await).await;
    assert!(v["error"].is_string(), "{v}");
    assert!(v.get("success").is_none(), "{v}");

    let resp = send(&app, authed("GET", "/v2/nope").body(Body::empty()).unwrap()).await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    assert_security_headers(&resp);
    let v = json(resp).await;
    assert_eq!(
        v,
        serde_json::json!({"success": false, "error": "Not supported by Furrowly: /v2/nope"})
    );
    let v = json(
        send(
            &app,
            authed("GET", "/extract/x").body(Body::empty()).unwrap(),
        )
        .await,
    )
    .await;
    assert!(v["error"].is_string(), "{v}");
    let v = json(send(&app, authed("GET", "/nope").body(Body::empty()).unwrap()).await).await;
    assert_eq!(
        v,
        serde_json::json!({"error": "Not supported by Furrowly: /nope"})
    );

    assert_eq!(family("/v1/scrape"), Family::Firecrawl);
    assert_eq!(family("/v2/crawl/abc"), Family::Firecrawl);
    assert_eq!(family("/search"), Family::Tavily);
    assert_eq!(family("/extract"), Family::Tavily);
    assert_eq!(family("/api/v1/ping"), Family::Native);
    assert_eq!(family("/v2"), Family::Native);
    assert_eq!(family("/searchx"), Family::Native);
}

/// The two form posts need a same-origin proof, not a token, and the guard asks for it before
/// any handler runs (the handlers here are bare echoes).
#[tokio::test]
async fn form_posts_are_checked_in_the_guard_without_a_token() {
    let (app, _d) = app().await;
    let session = format!(
        "furrowly_session={}",
        furrowly_http::guard::session_value(TOK)
    );
    let form = |path: &str| {
        req("POST", path)
            .header("cookie", &session)
            .header("origin", format!("http://{HOST}"))
            .header("sec-fetch-site", "same-origin")
            .header("content-type", "application/x-www-form-urlencoded")
    };
    let body = |b: axum::http::request::Builder| b.body(Body::from("url=x")).unwrap();
    for path in ["/read", "/feedback"] {
        let resp = send(&app, body(form(path))).await;
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        assert_security_headers(&resp);
        let mut no_session = body(form(path));
        no_session.headers_mut().remove("cookie");
        assert_eq!(status(&app, no_session).await, StatusCode::UNAUTHORIZED);
        assert_eq!(
            status(
                &app,
                body(form(path).header("origin", "https://evil.example"))
            )
            .await,
            StatusCode::FORBIDDEN,
            "cross-site form post {path}"
        );
        let no_origin = req("POST", path)
            .header("content-type", "application/x-www-form-urlencoded")
            .body(Body::from("url=x"))
            .unwrap();
        assert_eq!(
            status(&app, no_origin).await,
            StatusCode::FORBIDDEN,
            "{path}"
        );
        assert_eq!(
            status(&app, body(form(path).header("origin", "null"))).await,
            StatusCode::FORBIDDEN,
            "{path}"
        );
        assert_eq!(
            status(
                &app,
                body(form(path).header("sec-fetch-site", "cross-site"))
            )
            .await,
            StatusCode::FORBIDDEN,
            "{path}"
        );
        assert_eq!(
            status(
                &app,
                body(form(path).header("content-type", "application/json"))
            )
            .await,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "{path}"
        );
        let big = form(path).header("content-length", 16 * 1024 + 1);
        assert_eq!(status(&app, body(big)).await, StatusCode::PAYLOAD_TOO_LARGE);
        // A bearer does not replace the same-origin proof on these routes.
        let bearer = form(path)
            .header("authorization", format!("Bearer {TOK}"))
            .header("origin", "https://evil.example");
        assert_eq!(status(&app, body(bearer)).await, StatusCode::FORBIDDEN);
    }
    // POST /search and every other POST keep the token.
    for path in ["/search", "/v2/scrape", "/api/v1/tools/x"] {
        assert_eq!(
            status(&app, body(form(path))).await,
            StatusCode::UNAUTHORIZED,
            "{path}"
        );
    }
    // Errors on the form routes are plain text.
    let resp = send(&app, body(form("/read").header("origin", "null"))).await;
    assert!(
        resp.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/plain")
    );
}

#[tokio::test]
async fn errors_never_contain_token() {
    let (app, _d) = app().await;
    let near = format!(r#"{{"api_key":"{WRONG}"}}"#);
    let cases = vec![
        authed("GET", "/test")
            .header("host", "evil.example")
            .body(Body::empty())
            .unwrap(),
        authed("GET", "/test")
            .header("origin", "https://evil.example")
            .body(Body::empty())
            .unwrap(),
        authed("OPTIONS", "/test").body(Body::empty()).unwrap(),
        authed("GET", "/v2/nope").body(Body::empty()).unwrap(),
        authed("POST", "/api/v1/tools/x")
            .body(Body::from(vec![b'a'; 1_048_577]))
            .unwrap(),
        req("GET", "/test")
            .header("authorization", format!("Bearer {WRONG}"))
            .body(Body::empty())
            .unwrap(),
        req("POST", "/search").body(Body::from(near)).unwrap(),
        req("POST", "/search")
            .body(Body::from(vec![b'a'; 1_048_577]))
            .unwrap(),
    ];
    for r in cases {
        let resp = send(&app, r).await;
        assert!(!resp.status().is_success());
        for v in resp.headers().values() {
            assert!(!String::from_utf8_lossy(v.as_bytes()).contains(TOK));
        }
        let b = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8_lossy(&b);
        assert!(!text.contains(TOK), "{text}");
        assert!(!text.contains(&TOK[..20]), "{text}");
    }
}

#[tokio::test(start_paused = true)]
async fn slow_request_times_out_after_150_s() {
    let (app, _d) = app().await;
    let started = tokio::time::Instant::now();
    let resp = send(&app, authed("GET", "/slow").body(Body::empty()).unwrap()).await;
    assert_eq!(resp.status(), StatusCode::REQUEST_TIMEOUT);
    assert_security_headers(&resp);
    assert_eq!(started.elapsed().as_secs(), 150);
}

#[tokio::test]
async fn binds_loopback_only() {
    let l = bind(0).await.unwrap();
    let addr = l.local_addr().unwrap();
    assert_eq!(addr.ip(), std::net::Ipv4Addr::LOCALHOST);
    assert_ne!(addr.port(), 0);
}

#[tokio::test]
async fn port_in_use_reports_error_not_panic() {
    let l = bind(0).await.unwrap();
    let port = l.local_addr().unwrap().port();
    match bind(port).await {
        Err(HttpError::PortInUse(p)) => assert_eq!(p, port),
        other => panic!("expected PortInUse, got {:?}", other.map(|_| ())),
    }
    let (st, _d) = state_on(port).await;
    assert!(matches!(
        serve(st, CancellationToken::new()).await,
        Err(HttpError::PortInUse(p)) if p == port
    ));
}

#[tokio::test]
async fn token_rotation_takes_effect_immediately() {
    let (st, _d) = state_on(PORT).await;
    let token = st.token.clone();
    let app = router(st);
    let ping = |auth: String| {
        req("GET", "/nope")
            .header("authorization", auth)
            .body(Body::empty())
            .unwrap()
    };
    assert_eq!(
        status(&app, ping(format!("Bearer {TOK}"))).await,
        StatusCode::NOT_FOUND
    );
    *token.write().unwrap() = WRONG.to_string();
    assert_eq!(
        status(&app, ping(format!("Bearer {TOK}"))).await,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        status(&app, ping(format!("Bearer {WRONG}"))).await,
        StatusCode::NOT_FOUND
    );
}

#[cfg(unix)]
#[test]
fn token_file_is_0600_and_43_chars() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let path = furrowly_core::secrets::secrets_path(dir.path());
    let tok = furrowly_http::token::load_or_create_token(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    // An env override would make this test meaningless; it is unit-tested in token.rs.
    if std::env::var_os("FURROWLY_API_TOKEN").is_none() {
        assert_eq!(tok.len(), 43);
        assert!(
            tok.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        );
        let stored = furrowly_core::secrets::load_secrets(&path).unwrap();
        assert_eq!(stored.api_token.as_deref(), Some(tok.as_str()));
        assert_eq!(
            furrowly_http::token::load_or_create_token(&path).unwrap(),
            tok
        );
        let rotated = furrowly_http::token::rotate_token(&path).unwrap();
        assert_ne!(rotated, tok);
        assert_eq!(rotated.len(), 43);
        assert_eq!(
            furrowly_http::token::load_or_create_token(&path).unwrap(),
            rotated
        );
    }
}

// Real sockets: 16 slow requests fill the limit; two more at once get 503, not a queue.
async fn raw(port: u16, path: &str) -> String {
    let mut s = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let msg = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {TOK}\r\nConnection: close\r\n\r\n"
    );
    s.write_all(msg.as_bytes()).await.unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn seventeenth_and_eighteenth_requests_get_503() {
    let listener = bind(0).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (st, _d) = state_on(port).await;
    let entered = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(tokio::sync::Notify::new());
    let (e, r) = (entered.clone(), release.clone());
    let routes = test_routes().route(
        "/hold",
        get(move || {
            let (e, r) = (e.clone(), r.clone());
            async move {
                let wait = r.notified();
                e.fetch_add(1, Ordering::SeqCst);
                wait.await;
                "held"
            }
        }),
    );
    let app = router_with(st, routes);
    tokio::spawn(async move { axum::serve(listener, app).await });

    let held: Vec<_> = (0..16).map(|_| tokio::spawn(raw(port, "/hold"))).collect();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while entered.load(Ordering::SeqCst) < 16 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "requests never arrived"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let (a, b) = tokio::join!(raw(port, "/test"), raw(port, "/test"));
    for out in [a, b] {
        assert!(out.starts_with("HTTP/1.1 503"), "{out}");
        assert!(
            out.to_ascii_lowercase()
                .contains("x-content-type-options: nosniff")
        );
    }
    release.notify_waiters();
    for h in held {
        let out = h.await.unwrap();
        assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    }
    // Slots are released afterwards.
    assert!(raw(port, "/test").await.starts_with("HTTP/1.1 200"));
}

#[tokio::test]
async fn serve_answers_ping_and_stops_on_cancel() {
    let port = bind(0).await.unwrap().local_addr().unwrap().port();
    let (st, _d) = state_on(port).await;
    let stop = CancellationToken::new();
    let task = tokio::spawn(serve(st, stop.clone()));
    let mut out = String::new();
    for _ in 0..100 {
        if let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)).await {
            let msg = format!(
                "GET /api/v1/ping HTTP/1.1\r\nHost: localhost:{port}\r\nConnection: close\r\n\r\n"
            );
            s.write_all(msg.as_bytes()).await.unwrap();
            s.read_to_string(&mut out).await.unwrap();
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    assert!(out.contains(r#""api_version":1"#), "{out}");
    stop.cancel();
    assert!(task.await.unwrap().is_ok());
}

#[tokio::test]
async fn a_stalled_unauthenticated_body_does_not_hold_the_connection() {
    let port = bind(0).await.unwrap().local_addr().unwrap().port();
    let (st, _d) = state_on(port).await;
    let stop = CancellationToken::new();
    let task = tokio::spawn(serve(st, stop.clone()));
    let mut s = None;
    for _ in 0..100 {
        if let Ok(c) = TcpStream::connect(("127.0.0.1", port)).await {
            s = Some(c);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let mut s = s.expect("connect");
    // Headers promise 1,000 body bytes that never come; no Authorization header.
    let msg = format!(
        "POST /search HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n"
    );
    s.write_all(msg.as_bytes()).await.unwrap();
    let mut out = String::new();
    let read = tokio::time::timeout(Duration::from_secs(8), s.read_to_string(&mut out)).await;
    assert!(read.is_ok(), "the server kept waiting for the body");
    assert!(out.starts_with("HTTP/1.1 408"), "{out}");
    stop.cancel();
    let _ = task.await;
}
