//! The page session: every browser page and form route needs the `furrowly_session` cookie
//! (or the bearer token), except the public pages; `POST /login` sets the cookie.

use std::sync::{Arc, RwLock};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, Response, StatusCode};
use furrowly_core::config::Config;
use furrowly_core::engine::Engine;
use furrowly_core::fetch::FetchLimits;
use furrowly_http::guard::{FORM_ROUTES, PAGE_ROUTES, PUBLIC_PAGES, session_value};
use furrowly_http::{ApiState, router};
use tempfile::TempDir;
use tower::ServiceExt;

const PORT: u16 = 47615;
const HOST: &str = "127.0.0.1:47615";
const ORIGIN: &str = "http://127.0.0.1:47615";
const TOK: &str = "tok_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmn";
/// Refused by the fetcher without a network request.
const LOCAL_URL: &str = "http%3A%2F%2F127.0.0.1%3A1%2Fx";

struct Env {
    app: Router,
    engine: Arc<Engine>,
    token: Arc<RwLock<String>>,
    _dir: TempDir,
}

async fn env() -> Env {
    let dir = TempDir::new().unwrap();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    let engine = Arc::new(
        Engine::open_with(config, FetchLimits::default())
            .await
            .unwrap(),
    );
    let token = Arc::new(RwLock::new(TOK.to_string()));
    let state = ApiState {
        engine: engine.clone(),
        token: token.clone(),
        port: PORT,
        jobs_notify: Arc::new(tokio::sync::Notify::new()),
        hook: None,
        last_search: Default::default(),
    };
    Env {
        app: router(state),
        engine,
        token,
        _dir: dir,
    }
}

impl Env {
    async fn send(&self, r: Request<Body>) -> Response<Body> {
        self.app.clone().oneshot(r).await.unwrap()
    }

    async fn history(&self) -> Vec<String> {
        let all = self.engine.history("", 50).await.unwrap();
        all.into_iter().map(|h| h.query).collect()
    }
}

fn cookie() -> String {
    format!("furrowly_session={}", session_value(TOK))
}

/// What the I1 attacker sends: right Host and Origin, no `Sec-Fetch-Site`.
fn get(uri: &str) -> axum::http::request::Builder {
    Request::builder()
        .method("GET")
        .uri(uri)
        .header("host", HOST)
        .header("origin", ORIGIN)
}

/// A form post that passes every same-origin check.
fn post(uri: &str, body: &str) -> axum::http::request::Builder {
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("host", HOST)
        .header("origin", ORIGIN)
        .header("sec-fetch-site", "same-origin")
        .header("content-type", "application/x-www-form-urlencoded")
        .header("content-length", body.len())
}

fn body(b: axum::http::request::Builder, s: &str) -> Request<Body> {
    b.body(Body::from(s.to_owned())).unwrap()
}

fn empty(b: axum::http::request::Builder) -> Request<Body> {
    b.body(Body::empty()).unwrap()
}

async fn text(resp: Response<Body>) -> String {
    let b = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    String::from_utf8_lossy(&b).into_owned()
}

/// A query string that hits the handler's real work for each gated route.
fn gated_get(path: &str) -> String {
    match path {
        "/search" => format!("{path}?q=secret"),
        "/suggest" => format!("{path}?q=s"),
        "/read" => format!("{path}?url={LOCAL_URL}"),
        _ => path.to_owned(),
    }
}

const FORM_BODY: &str = "url=http%3A%2F%2F127.0.0.1%3A1%2Fx&vote=up";

#[test]
fn the_public_pages_are_exactly_the_static_ones() {
    assert_eq!(PUBLIC_PAGES, ["/opensearch.xml", "/static/style.css"]);
    for p in PUBLIC_PAGES {
        assert!(PAGE_ROUTES.contains(p), "{p}");
    }
    assert!(FORM_ROUTES.contains(&"/login"));
}

#[tokio::test]
async fn every_page_and_form_route_needs_a_session() {
    let e = env().await;
    let gated: Vec<_> = PAGE_ROUTES
        .iter()
        .filter(|p| !PUBLIC_PAGES.contains(p))
        .collect();
    assert!(gated.len() >= 4, "{gated:?}");
    for p in &gated {
        let uri = gated_get(p);
        let resp = e.send(empty(get(&uri))).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{uri}");
        // No Origin at all (curl) is refused the same way.
        let r = Request::builder().uri(&uri).header("host", HOST);
        assert_eq!(e.send(empty(r)).await.status(), StatusCode::UNAUTHORIZED);
    }
    for p in FORM_ROUTES.iter().filter(|p| **p != "/login") {
        let resp = e.send(body(post(p, FORM_BODY), FORM_BODY)).await;
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "POST {p}");
    }
    assert!(e.history().await.is_empty(), "no search ran");
    for p in PUBLIC_PAGES {
        assert_eq!(e.send(empty(get(p))).await.status(), StatusCode::OK, "{p}");
    }
}

#[tokio::test]
async fn the_right_cookie_or_the_bearer_opens_the_pages() {
    let e = env().await;
    for p in PAGE_ROUTES {
        let uri = gated_get(p);
        let resp = e.send(empty(get(&uri).header("cookie", cookie()))).await;
        assert!(
            ![StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN].contains(&resp.status()),
            "{uri}: {}",
            resp.status()
        );
    }
    assert_eq!(e.history().await, ["secret"], "the search ran");
    for p in FORM_ROUTES.iter().filter(|p| **p != "/login") {
        let r = post(p, FORM_BODY).header("cookie", cookie());
        let status = e.send(body(r, FORM_BODY)).await.status();
        assert!(
            ![StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN].contains(&status),
            "POST {p}: {status}"
        );
    }
    let ok = e
        .send(empty(get("/suggest?q=s").header("cookie", cookie())))
        .await;
    assert_eq!(ok.status(), StatusCode::OK);
    assert_eq!(text(ok).await, r#"["s",["secret"]]"#);
    let bearer = get("/suggest?q=s").header("authorization", format!("Bearer {TOK}"));
    assert_eq!(e.send(empty(bearer)).await.status(), StatusCode::OK);
    // Another cookie of the same name (one another local port set) does not shadow it.
    let two = format!("furrowly_session=x; a=b; {}", cookie());
    let r = get("/suggest?q=s").header("cookie", two);
    assert_eq!(e.send(empty(r)).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn wrong_cookies_are_refused() {
    let e = env().await;
    let good = session_value(TOK);
    assert_ne!(good, TOK, "the cookie is not the API token");
    for c in [
        format!("furrowly_session={TOK}"),
        format!("furrowly_session={}", session_value("another token")),
        format!("furrowly_session={good}x"),
        format!("furrowly_session= {}", &good[1..]),
        format!("other_session={good}"),
        format!("xfurrowly_session={good}"),
        "furrowly_session=".to_owned(),
    ] {
        let r = get("/suggest?q=s").header("cookie", &c);
        assert_eq!(
            e.send(empty(r)).await.status(),
            StatusCode::UNAUTHORIZED,
            "{c}"
        );
    }
    let wrong = get("/suggest?q=s").header("authorization", "Bearer nope");
    assert_eq!(
        e.send(empty(wrong)).await.status(),
        StatusCode::UNAUTHORIZED
    );
}

#[tokio::test]
async fn a_session_or_token_in_the_url_is_refused() {
    let e = env().await;
    for uri in [
        format!("/suggest?q=s&furrowly_session={}", session_value(TOK)),
        format!("/?token={TOK}"),
        format!("/search?q=x&token={TOK}"),
        format!("/suggest?q=s&api_key={TOK}"),
    ] {
        let status = e.send(empty(get(&uri))).await.status();
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{uri}");
    }
}

#[tokio::test]
async fn cross_site_requests_stay_refused_with_a_session() {
    let e = env().await;
    let mut r = empty(get("/suggest?q=s").header("cookie", cookie()));
    r.headers_mut()
        .insert("origin", "https://evil.example".parse().unwrap());
    assert_eq!(e.send(r).await.status(), StatusCode::FORBIDDEN);
    // An extension has no stable id to pin, so the pages refuse every extension Origin.
    let ext = Request::builder()
        .uri("/suggest?q=s")
        .header("host", HOST)
        .header("origin", "chrome-extension://abcdefghijklmnop")
        .header("cookie", cookie());
    assert_eq!(e.send(empty(ext)).await.status(), StatusCode::FORBIDDEN);
    // A cross-site navigation with the cookie gets the confirmation and runs nothing.
    let nav = Request::builder()
        .uri("/search?q=leak")
        .header("host", HOST)
        .header("sec-fetch-site", "cross-site")
        .header("cookie", cookie());
    let resp = e.send(empty(nav)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(e.history().await.is_empty());
    // Form posts still need the same-origin proof.
    for (k, v) in [("sec-fetch-site", "cross-site"), ("origin", "null")] {
        let b = post("/read", FORM_BODY).header("cookie", cookie());
        let mut r = body(b, FORM_BODY);
        r.headers_mut().insert(k, v.parse().unwrap());
        assert_eq!(e.send(r).await.status(), StatusCode::FORBIDDEN, "{k}: {v}");
    }
}

#[tokio::test]
async fn sign_in_page_and_login_set_the_cookie() {
    let e = env().await;
    let resp = e.send(empty(get("/"))).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(
        resp.headers()["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/html")
    );
    assert_eq!(resp.headers()["referrer-policy"], "same-origin");
    assert!(!resp.headers().contains_key("set-cookie"));
    let html = text(resp).await;
    assert!(html.contains(r#"action="/login""#), "{html}");
    assert!(html.contains(r#"method="post""#), "{html}");
    assert!(
        html.contains("/opensearch.xml"),
        "Firefox can add the engine here"
    );
    assert!(!html.contains(TOK));

    let form = format!("token={TOK}");
    let resp = e.send(body(post("/login", &form), &form)).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(resp.headers()["location"], "/");
    let set: Vec<_> = resp.headers().get_all("set-cookie").iter().collect();
    assert_eq!(set.len(), 1);
    let set = set[0].to_str().unwrap();
    let mut parts = set.split(';').map(str::trim);
    assert_eq!(parts.next(), Some(cookie().as_str()));
    let attrs: Vec<_> = parts.collect();
    for want in ["HttpOnly", "SameSite=Strict", "Path=/"] {
        assert!(attrs.contains(&want), "{set}");
    }
    assert!(attrs.iter().any(|a| a.starts_with("Max-Age=")), "{set}");
    assert!(
        !attrs
            .iter()
            .any(|a| a.to_ascii_lowercase().starts_with("domain")),
        "{set}"
    );
    assert!(!set.contains(TOK));
    let r = get("/suggest?q=s").header("cookie", set.split(';').next().unwrap());
    assert_eq!(e.send(empty(r)).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn login_refuses_a_wrong_token_and_cross_site_posts() {
    let e = env().await;
    let wrong = "token=tok_wrong";
    let resp = e.send(body(post("/login", wrong), wrong)).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    assert!(!resp.headers().contains_key("set-cookie"));
    assert!(text(resp).await.contains(r#"action="/login""#));
    let form = format!("token={TOK}");
    for (k, v) in [
        ("origin", "https://evil.example"),
        ("sec-fetch-site", "cross-site"),
        ("origin", "chrome-extension://abcdefghijklmnop"),
    ] {
        let mut r = body(post("/login", &form), &form);
        r.headers_mut().insert(k, v.parse().unwrap());
        let resp = e.send(r).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "{k}: {v}");
        assert!(!resp.headers().contains_key("set-cookie"));
    }
    // A GET cannot sign in, so the token never sits in a URL.
    let resp = e.send(empty(get(&format!("/login?token={TOK}")))).await;
    assert!(!resp.headers().contains_key("set-cookie"));
    assert_ne!(resp.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn login_redirects_to_validated_next() {
    let e = env().await;
    let resp = e.send(empty(get("/search?q=rust"))).await;
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    let html = text(resp).await;
    assert!(
        html.contains(r#"name="next" value="/search?q=rust""#),
        "{html}"
    );
    let form = format!("token={TOK}&next=%2Fsearch%3Fq%3Drust");
    let resp = e.send(body(post("/login", &form), &form)).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(resp.headers()["location"], "/search?q=rust");

    let evil = format!("token={TOK}&next=https%3A%2F%2Fevil.example%2F");
    let resp = e.send(body(post("/login", &evil), &evil)).await;
    assert_eq!(resp.status(), StatusCode::SEE_OTHER);
    assert_eq!(resp.headers()["location"], "/");
}

#[tokio::test]
async fn rotating_the_token_ends_the_session() {
    let e = env().await;
    let r = get("/suggest?q=s").header("cookie", cookie());
    assert_eq!(e.send(empty(r)).await.status(), StatusCode::OK);
    *e.token.write().unwrap() = "tok_rotated_0123456789".to_owned();
    let r = get("/suggest?q=s").header("cookie", cookie());
    assert_eq!(e.send(empty(r)).await.status(), StatusCode::UNAUTHORIZED);
}
