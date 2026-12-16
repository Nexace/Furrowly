//! Firecrawl v1 compatibility routes over HTTP: string formats, string map links, `maxDepth`
//! and the v1 status shape, all mapped onto the v2 handlers.

use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use furrowly_core::browser::proxy::EgressPolicy;
use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::jobs::runner::JobRunner;
use furrowly_http::{ApiState, router};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PORT: u16 = 47615;
const TOK: &str = "tok_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmn";
const BASE: &str = "http://127.0.0.1:47615";

const ARTICLE: &str = "<html lang=\"de\"><head><title>Ownership</title>\
<meta name=\"description\" content=\"About ownership\"></head><body><article>\
<h1>Ownership</h1><p>Ownership is the central idea of Rust. Every value has a single owner, and \
the value is dropped when its owner goes out of scope. Borrowing lets other code read the value \
safely without taking it over, which is checked at compile time.</p>\
<a href=\"/other\">Other page</a></article></body></html>";

const PRODUCT: &str = r#"<!doctype html><html><head><title>Acme Widget</title>
<script type="application/ld+json">{"@context":"https://schema.org","@type":"Product","name":"Acme Widget","offers":{"@type":"Offer","price":"19.99","priceCurrency":"USD"}}</script>
</head><body><h1>Acme Widget</h1><p>A widget.</p></body></html>"#;

fn page(title: &str, links: &[String]) -> String {
    let anchors: String = links
        .iter()
        .map(|l| format!("<a href=\"{l}\">link {l}</a> "))
        .collect();
    format!(
        "<html><head><title>{title}</title></head><body><article><h1>{title}</h1>\
         <p>Ownership is the central idea of Rust. Borrowing is checked at compile time. \
         {anchors}</p></article></body></html>"
    )
}

fn html(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.into_bytes(), "text/html; charset=utf-8")
}

struct Env {
    app: Router,
    engine: Arc<Engine>,
    site: MockServer,
    notify: Arc<Notify>,
    stop: CancellationToken,
    _dir: TempDir,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Env {
    fn url(&self, p: &str) -> String {
        format!("{}{p}", self.site.uri())
    }
}

async fn env(run: bool) -> Env {
    let site = MockServer::start().await;
    for (p, body) in [("/a", ARTICLE), ("/p", PRODUCT)] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(html(body.to_owned()))
            .mount(&site)
            .await;
    }
    let dir = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    config.crawl.per_host_delay_ms = 0;
    let addr: SocketAddr = *site.address();
    let engine = Arc::new(
        Engine::open_with_options(
            config,
            EngineOptions {
                limits: FetchLimits {
                    allow_private: true,
                    timeout: Duration::from_secs(5),
                    ..FetchLimits::default()
                },
                egress_policy: EgressPolicy {
                    allow: vec![addr],
                    ..EgressPolicy::default()
                },
                ..EngineOptions::default()
            },
        )
        .await
        .unwrap(),
    );
    let notify = Arc::new(Notify::new());
    let state = ApiState {
        engine: engine.clone(),
        token: Arc::new(RwLock::new(TOK.to_string())),
        port: PORT,
        jobs_notify: notify.clone(),
        hook: None,
        last_search: Default::default(),
    };
    let e = Env {
        app: router(state),
        engine,
        site,
        notify,
        stop: CancellationToken::new(),
        _dir: dir,
    };
    if run {
        let runner = JobRunner::start(e.engine.clone(), e.notify.clone(), e.stop.clone()).unwrap();
        drop(runner);
    }
    e
}

fn request(verb: &str, uri: &str, token: bool, body: Option<&Value>) -> Request<Body> {
    let mut b = Request::builder()
        .method(verb)
        .uri(uri)
        .header("host", format!("127.0.0.1:{PORT}"))
        .header("content-type", "application/json");
    if token {
        b = b.header("authorization", format!("Bearer {TOK}"));
    }
    b.body(Body::from(body.map(Value::to_string).unwrap_or_default()))
        .unwrap()
}

async fn send(
    e: &Env,
    verb: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let resp = e
        .app
        .clone()
        .oneshot(request(verb, uri, true, body.as_ref()))
        .await
        .unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, v)
}

async fn post(e: &Env, uri: &str, body: Value) -> (StatusCode, HeaderMap, Value) {
    send(e, "POST", uri, Some(body)).await
}

async fn ok(e: &Env, uri: &str, body: Value) -> (HeaderMap, Value) {
    let (s, headers, v) = post(e, uri, body).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    (headers, v)
}

fn local(link: &str) -> &str {
    link.strip_prefix(BASE)
        .expect("link built from 127.0.0.1 and the configured port")
}

async fn wait_status(e: &Env, uri: &str, want: &str) -> (HeaderMap, Value) {
    for _ in 0..400 {
        let (s, headers, v) = send(e, "GET", uri, None).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        if v["status"] == want {
            return (headers, v);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{uri} never reached {want}");
}

/// Screenshots need a Chromium-family browser; skip locally, fail in CI.
fn browser() -> bool {
    if furrowly_core::browser::discover::discover(None).is_some() {
        return true;
    }
    assert!(
        std::env::var("FURROWLY_REQUIRE_BROWSER").as_deref() != Ok("1"),
        "no browser found and FURROWLY_REQUIRE_BROWSER=1"
    );
    eprintln!("skipped: no browser");
    false
}

#[tokio::test]
async fn v1_scrape_string_formats() {
    let e = env(false).await;
    let (headers, v) = ok(
        &e,
        "/v1/scrape",
        json!({"url": e.url("/a"), "formats": ["markdown", "html", "links"]}),
    )
    .await;
    assert_eq!(headers["x-furrowly-content"], "untrusted");
    assert_eq!(v["success"], true);
    assert!(
        v["data"]["markdown"]
            .as_str()
            .unwrap()
            .contains("central idea of Rust")
    );
    assert!(v["data"]["html"].as_str().unwrap().contains("Ownership"));
    let links = v["data"]["links"].as_array().unwrap();
    assert!(links.iter().all(Value::is_string), "{links:?}");
    assert!(
        links
            .iter()
            .any(|l| l.as_str().unwrap().ends_with("/other"))
    );
}

#[tokio::test]
async fn v1_string_screenshot_fullpage() {
    if !browser() {
        return;
    }
    let e = env(false).await;
    let (headers, v) = ok(
        &e,
        "/v1/scrape",
        json!({"url": e.url("/a"), "formats": ["screenshot@fullPage"]}),
    )
    .await;
    assert_eq!(headers["x-furrowly-content"], "untrusted");
    let shot = v["data"]["screenshot"].as_str().unwrap();
    assert!(shot.starts_with("data:image/jpeg;base64,"), "{shot:.40}");
    assert!(v["data"].get("markdown").is_none());
}

#[tokio::test]
async fn v1_map_returns_strings() {
    let e = env(false).await;
    // `sitemapOnly` skips the walk, so it needs a sitemap to have anything to return.
    let sitemap = format!(
        "<urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\
         <url><loc>{}</loc></url><url><loc>{}</loc></url></urlset>",
        e.url("/a"),
        e.url("/p")
    );
    Mock::given(method("GET"))
        .and(path("/sitemap.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(sitemap, "application/xml"))
        .mount(&e.site)
        .await;
    for body in [
        json!({"url": e.url("/a"), "ignoreSitemap": true}),
        json!({"url": e.url("/a"), "sitemapOnly": true}),
    ] {
        let (headers, v) = ok(&e, "/v1/map", body).await;
        assert_eq!(headers["x-furrowly-content"], "untrusted");
        assert_eq!(v["success"], true);
        let links = v["links"].as_array().unwrap();
        assert!(!links.is_empty());
        assert!(
            links
                .iter()
                .all(|l| l.as_str().is_some_and(|s| s.starts_with("http"))),
            "{links:?}"
        );
    }
}

#[tokio::test]
async fn v1_crawl_max_depth_and_status() {
    let e = env(true).await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(html(page(
            "Seed",
            &["/p/0".into(), "/p/1".into(), "/p/2".into()],
        )))
        .mount(&e.site)
        .await;
    for i in 0..3 {
        Mock::given(method("GET"))
            .and(path(format!("/p/{i}")))
            .respond_with(html(page("Leaf", &[])))
            .mount(&e.site)
            .await;
    }
    let (s, _, started) = post(
        &e,
        "/v1/crawl",
        json!({"url": e.url("/"), "maxDepth": 0, "ignoreSitemap": true}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{started}");
    assert_eq!(started["success"], true);
    let id = started["id"].as_str().unwrap().to_owned();

    let uri = format!("/v1/crawl/{id}");
    let (headers, v) = wait_status(&e, &uri, "completed").await;
    assert_eq!(headers["x-furrowly-content"], "untrusted");
    assert_eq!(v["status"], "completed");
    // maxDepth 0 keeps the seed only.
    assert_eq!(v["total"], 1);
    assert_eq!(v["completed"], 1);
    assert_eq!(v["creditsUsed"], 1);
    let expires = v["expiresAt"].as_str().unwrap();
    assert!(expires.ends_with('Z') && expires.contains('T'), "{expires}");
    assert_eq!(v["data"].as_array().unwrap().len(), 1);
    assert!(v["data"][0]["markdown"].is_string());
    assert!(v["next"].is_null());
    for k in ["createdAt", "completedAt", "duration"] {
        assert!(v.get(k).is_none(), "v2 field {k} leaked: {v}");
    }
}

#[tokio::test]
async fn v1_crawl_errors_match_v2_shape() {
    let e = env(true).await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(html(page("Seed", &["/broken".into()])))
        .mount(&e.site)
        .await;
    Mock::given(method("GET"))
        .and(path("/broken"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&e.site)
        .await;
    let (_, _, started) = post(
        &e,
        "/v1/crawl",
        json!({"url": e.url("/"), "ignoreSitemap": true}),
    )
    .await;
    let id = started["id"].as_str().unwrap().to_owned();
    wait_status(&e, &format!("/v1/crawl/{id}"), "completed").await;
    let (s, headers, v) = send(&e, "GET", &format!("/v1/crawl/{id}/errors"), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(headers["x-furrowly-content"], "untrusted");
    assert_eq!(v["robotsBlocked"], json!([]));
    let errs = v["errors"].as_array().unwrap();
    assert_eq!(errs.len(), 1, "{v}");
    assert_eq!(errs[0]["url"], e.url("/broken"));
    assert!(
        errs[0]["id"].is_string() && errs[0]["timestamp"].is_string(),
        "{v}"
    );

    let unknown = "00000000-0000-4000-8000-000000000000";
    let (s, _, _) = send(&e, "GET", &format!("/v1/crawl/{unknown}/errors"), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn v1_crawl_delete_returns_cancelled() {
    let e = env(false).await;
    let (s, _, started) = post(
        &e,
        "/v1/crawl",
        json!({"url": e.url("/"), "maxDepth": 0, "ignoreSitemap": true}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{started}");
    let id = started["id"].as_str().unwrap();
    let (s, headers, v) = send(&e, "DELETE", &format!("/v1/crawl/{id}"), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers["x-furrowly-content"], "untrusted");
    assert_eq!(v, json!({"status": "cancelled"}));
}

#[tokio::test]
async fn v1_json_options() {
    let e = env(false).await;
    let schema = json!({"type": "object", "properties": {"price": {"type": "number"}}});
    let (headers, v) = ok(
        &e,
        "/v1/scrape",
        json!({
            "url": e.url("/p"),
            "formats": ["extract"],
            "jsonOptions": {"schema": schema, "prompt": "Extract the price"},
        }),
    )
    .await;
    assert_eq!(headers["x-furrowly-content"], "untrusted");
    assert_eq!(v["data"]["json"]["price"], 19.99);
    assert!(v["data"].get("markdown").is_none());
}

#[tokio::test]
async fn v1_meaning_changing_fields_rejected() {
    let e = env(false).await;
    let url = e.url("/a");
    for (p, body, field) in [
        (
            "/v1/scrape",
            json!({"url": url, "skipTlsVerification": true}),
            "skipTlsVerification",
        ),
        (
            "/v1/scrape",
            json!({"url": url, "formats": ["summary"]}),
            "summary",
        ),
        (
            "/v1/scrape",
            json!({"url": url, "actions": [{"type": "executeJavascript"}]}),
            "executeJavascript",
        ),
        (
            "/v1/crawl",
            json!({"url": url, "ignoreRobotsTxt": true}),
            "ignoreRobotsTxt",
        ),
        (
            "/v1/crawl",
            json!({"url": url, "scrapeOptions": {"skipTlsVerification": true}}),
            "skipTlsVerification",
        ),
    ] {
        let (s, _, v) = post(&e, p, body).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{p} {field}: {v}");
        assert_eq!(v["success"], false);
        let text = v["error"].as_str().unwrap();
        assert!(text.contains(field), "{v}");
    }
}

#[tokio::test]
async fn v1_bad_ids_are_404_without_echo() {
    let e = env(false).await;
    let long = "a".repeat(5000);
    for id in ["not-a-uuid", "%27%3B%20DROP%20TABLE%20jobs", long.as_str()] {
        let (s, _, v) = send(&e, "GET", &format!("/v1/crawl/{id}"), None).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{id}");
        assert_eq!(v["success"], false);
        let text = v["error"].as_str().unwrap();
        assert!(
            !text.contains("not-a-uuid")
                && !text.contains("DROP")
                && !text.contains("aaaa")
                && text.len() < 200,
            "{text}"
        );
    }
}

#[tokio::test]
async fn v1_every_route_needs_the_token() {
    let e = env(false).await;
    let unknown = "00000000-0000-4000-8000-000000000000";
    for (verb, p) in [
        ("POST", "/v1/scrape".to_owned()),
        ("POST", "/v1/map".to_owned()),
        ("POST", "/v1/crawl".to_owned()),
        ("GET", format!("/v1/crawl/{unknown}")),
        ("DELETE", format!("/v1/crawl/{unknown}")),
        ("GET", format!("/v1/crawl/{unknown}/errors")),
    ] {
        let resp = e
            .app
            .clone()
            .oneshot(request(
                verb,
                &p,
                false,
                Some(&json!({"url": "http://x.test/"})),
            ))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{verb} {p}");
    }
}

#[tokio::test]
async fn v1_next_link_points_at_v1() {
    let e = env(true).await;
    // A seed with 101 in-scope links pages the status response.
    let links: Vec<String> = (0..101).map(|i| format!("/p/{i}")).collect();
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(html(page("Seed", &links)))
        .mount(&e.site)
        .await;
    Mock::given(method("GET"))
        .and(wiremock::matchers::path_regex(r"^/p/\d+$"))
        .respond_with(html(page("Leaf", &[])))
        .mount(&e.site)
        .await;
    let (_, _, started) = post(
        &e,
        "/v1/crawl",
        json!({"url": e.url("/"), "maxDepth": 1, "ignoreSitemap": true, "limit": 150}),
    )
    .await;
    let id = started["id"].as_str().unwrap().to_owned();
    let uri = format!("/v1/crawl/{id}");
    let mut v = Value::Null;
    for _ in 0..400 {
        let (_, _, cur) = send(&e, "GET", &uri, None).await;
        if cur["status"] == "completed" {
            v = cur;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(v["status"], "completed", "{v}");
    assert_eq!(v["data"].as_array().unwrap().len(), 100);
    let next = v["next"].as_str().unwrap();
    assert_eq!(next, format!("{BASE}/v1/crawl/{id}?skip=100"));
    let (s, _, page2) = send(&e, "GET", local(next), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(page2["data"].as_array().unwrap().len(), 2);
    assert!(page2["next"].is_null());
}
