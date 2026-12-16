//! Firecrawl v2 crawl, batch scrape and extract over HTTP, with a real job runner on a wiremock
//! site and a temp data dir.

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
use furrowly_core::team::Caller;
use furrowly_http::{ApiState, router};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PORT: u16 = 47615;
const TOK: &str = "tok_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmn";
const BASE: &str = "http://127.0.0.1:47615";

const TEXT: &str = "Ownership is the central idea of Rust. Every value has a single owner, and \
the value is dropped when its owner goes out of scope. Borrowing lets other code read the value \
safely without taking it over, which is checked at compile time by the borrow checker.";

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
         <p>{TEXT}</p><p>{TEXT} {anchors}</p></article></body></html>"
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
    dir: TempDir,
}

impl Drop for Env {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

impl Env {
    fn start_runner(&self) {
        let runner =
            JobRunner::start(self.engine.clone(), self.notify.clone(), self.stop.clone()).unwrap();
        // Stopped through `stop`; the task keeps running without its handle.
        drop(runner);
    }

    fn url(&self, p: &str) -> String {
        format!("{}{p}", self.site.uri())
    }
}

async fn env(run: bool) -> Env {
    let site = MockServer::start().await;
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
        dir,
    };
    if run {
        e.start_runner();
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

async fn post(e: &Env, uri: &str, body: Value) -> (StatusCode, Value) {
    let (s, _, v) = send(e, "POST", uri, Some(body)).await;
    (s, v)
}

async fn get(e: &Env, uri: &str) -> (StatusCode, HeaderMap, Value) {
    send(e, "GET", uri, None).await
}

/// Polls until the status reaches `want` (or the test times out).
async fn wait_status(e: &Env, uri: &str, want: &str) -> Value {
    for _ in 0..400 {
        let (s, _, v) = get(e, uri).await;
        assert_eq!(s, StatusCode::OK, "{v}");
        if v["status"] == want {
            return v;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("{uri} never reached {want}");
}

fn local(link: &str) -> &str {
    link.strip_prefix(BASE)
        .expect("link built from 127.0.0.1 and the configured port")
}

#[tokio::test]
async fn crawl_start_status_and_paging() {
    let e = env(true).await;
    let links: Vec<String> = (0..149).map(|i| format!("/p/{i}")).collect();
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(html(page("Seed", &links)))
        .mount(&e.site)
        .await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/p/\d+$"))
        .respond_with(html(page("Leaf", &[])))
        .mount(&e.site)
        .await;
    let (s, v) = post(
        &e,
        "/v2/crawl",
        json!({"url": e.url("/"), "limit": 150, "sitemap": "skip"}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["success"], true);
    let id = v["id"].as_str().unwrap().to_owned();
    assert_eq!(v["url"], format!("{BASE}/v2/crawl/{id}"));

    let status_uri = format!("/v2/crawl/{id}");
    for _ in 0..600 {
        let (_, _, v) = get(&e, &status_uri).await;
        if v["status"] == "completed" {
            break;
        }
        assert_eq!(v["status"], "scraping");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let (s, headers, first) = get(&e, &status_uri).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers["x-furrowly-content"], "untrusted");
    assert_eq!(first["status"], "completed");
    assert_eq!(first["total"], 150);
    assert_eq!(first["completed"], 150);
    assert_eq!(first["creditsUsed"], 150);
    assert_eq!(first["data"].as_array().unwrap().len(), 100);
    assert!(
        first["data"][0]["markdown"]
            .as_str()
            .unwrap()
            .contains("Ownership")
    );
    assert!(first["data"][0]["metadata"]["sourceURL"].is_string());
    for k in ["createdAt", "completedAt", "expiresAt"] {
        let t = first[k].as_str().unwrap();
        assert!(t.ends_with('Z') && t.contains('T'), "{k}: {t}");
    }
    assert!(first["duration"].is_u64());
    let next = first["next"].as_str().unwrap();
    assert_eq!(next, format!("{BASE}/v2/crawl/{id}?skip=100"));

    let (_, _, second) = get(&e, local(next)).await;
    assert_eq!(second["data"].as_array().unwrap().len(), 50);
    assert!(second["next"].is_null());
}

#[tokio::test]
async fn skip_paging_boundaries() {
    let e = env(true).await;
    for p in ["/a", "/b", "/c"] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(html(page(p, &[])))
            .mount(&e.site)
            .await;
    }
    let urls: Vec<String> = ["/a", "/b", "/c"].iter().map(|p| e.url(p)).collect();
    let (s, v) = post(&e, "/v2/batch/scrape", json!({"urls": urls})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["url"],
        format!("{BASE}/v2/batch/scrape/{}", v["id"].as_str().unwrap())
    );
    assert_eq!(v["invalidURLs"], json!([]));
    let uri = format!("/v2/batch/scrape/{}", v["id"].as_str().unwrap());
    let all = wait_status(&e, &uri, "completed").await;
    assert_eq!(all["data"].as_array().unwrap().len(), 3);

    let n = |v: &Value| v["data"].as_array().unwrap().len();
    let (_, _, v) = get(&e, &format!("{uri}?skip=1")).await;
    assert_eq!(n(&v), 2);
    let (s, _, v) = get(&e, &format!("{uri}?skip=3")).await;
    assert_eq!((s, n(&v), v["next"].is_null()), (StatusCode::OK, 0, true));
    let (_, _, v) = get(&e, &format!("{uri}?skip=999999")).await;
    assert_eq!(n(&v), 0);
    for bad in [
        "abc",
        "-1",
        "",
        "18446744073709551615",
        "99999999999",
        "1.5",
    ] {
        let (s, _, v) = get(&e, &format!("{uri}?skip={bad}")).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "skip={bad}");
        assert_eq!(v["success"], false);
    }
}

#[tokio::test]
async fn crawl_ignore_robots_rejected() {
    let e = env(false).await;
    let (s, v) = post(
        &e,
        "/v2/crawl",
        json!({"url": e.url("/"), "ignoreRobotsTxt": true}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        v["error"].as_str().unwrap().contains("ignoreRobotsTxt"),
        "{v}"
    );
    // The rejected scrape options are named too.
    let (s, v) = post(
        &e,
        "/v2/crawl",
        json!({"url": e.url("/"), "scrapeOptions": {"skipTlsVerification": true}}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        v["error"].as_str().unwrap().contains("skipTlsVerification"),
        "{v}"
    );
    // `false` and ignored fields are accepted.
    let (s, v) = post(
        &e,
        "/v2/crawl",
        json!({"url": e.url("/"), "ignoreRobotsTxt": false, "allowExternalLinks": true,
               "prompt": "x", "robotsUserAgent": "y", "someFutureField": 1}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(v.get("warning").is_none());
}

#[tokio::test]
async fn job_documents_are_sanitized() {
    let e = env(true).await;
    let h = "\u{202E}\u{2066}\u{200B}\u{FEFF}\u{E0041}\u{7}\u{1B}\u{2028}";
    Mock::given(method("GET"))
        .and(path("/h"))
        .respond_with(html(page(&format!("Hos{h}tile"), &[])))
        .mount(&e.site)
        .await;
    let (s, v) = post(&e, "/v2/batch/scrape", json!({"urls": [e.url("/h")]})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let id = v["id"].as_str().unwrap();
    let done = wait_status(&e, &format!("/v2/batch/scrape/{id}"), "completed").await;
    assert!(
        done["data"][0]["metadata"]["title"]
            .as_str()
            .unwrap()
            .starts_with("Hos")
    );
    fn clean(v: &Value, h: &str) {
        match v {
            Value::String(s) => assert!(!s.chars().any(|c| h.contains(c)), "{s:?}"),
            Value::Array(a) => a.iter().for_each(|v| clean(v, h)),
            Value::Object(o) => o.values().for_each(|v| clean(v, h)),
            _ => {}
        }
    }
    clean(&done, h);
}

#[tokio::test]
async fn batch_invalid_urls_reported() {
    let e = env(true).await;
    Mock::given(method("GET"))
        .and(path("/ok"))
        .respond_with(html(page("Ok", &[])))
        .mount(&e.site)
        .await;
    let urls = json!([
        e.url("/ok"),
        "not a url",
        "ftp://example.com/x",
        "http://u:p@example.com/"
    ]);
    let (s, v) = post(&e, "/v2/batch/scrape", json!({"urls": urls})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (s, v) = post(
        &e,
        "/v2/batch/scrape",
        json!({"urls": urls, "ignoreInvalidURLs": true}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(
        v["invalidURLs"],
        json!([
            "not a url",
            "ftp://example.com/x",
            "http://u:p@example.com/"
        ])
    );
    let done = wait_status(
        &e,
        &format!("/v2/batch/scrape/{}", v["id"].as_str().unwrap()),
        "completed",
    )
    .await;
    assert_eq!(done["total"], 1);
    // Nothing valid left.
    let (s, _) = post(
        &e,
        "/v2/batch/scrape",
        json!({"urls": ["nope"], "ignoreInvalidURLs": true}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn cancel_returns_cancelled() {
    // No runner: the job stays queued, so the cancel is deterministic.
    let e = env(false).await;
    let (_, v) = post(&e, "/v2/crawl", json!({"url": e.url("/")})).await;
    let id = v["id"].as_str().unwrap().to_owned();
    let uri = format!("/v2/crawl/{id}");
    let (s, _, v) = get(&e, &uri).await;
    assert_eq!(
        (s, v["status"].as_str()),
        (StatusCode::OK, Some("scraping"))
    );
    let (s, _, v) = send(&e, "DELETE", &uri, None).await;
    assert_eq!((s, v), (StatusCode::OK, json!({"status": "cancelled"})));
    let (_, _, v) = get(&e, &uri).await;
    assert_eq!(v["status"], "cancelled");
    // A finished job cannot be cancelled again.
    let (s, _, v) = send(&e, "DELETE", &uri, None).await;
    assert_eq!(s, StatusCode::CONFLICT);
    assert_eq!(v["success"], false);

    // Batch routes cancel batches, and only batches.
    let (_, v) = post(&e, "/v2/batch/scrape", json!({"urls": [e.url("/x")]})).await;
    let bid = v["id"].as_str().unwrap().to_owned();
    let (s, _, _) = send(&e, "DELETE", &format!("/v2/crawl/{bid}"), None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _, v) = send(&e, "DELETE", &format!("/v2/batch/scrape/{bid}"), None).await;
    assert_eq!((s, v), (StatusCode::OK, json!({"status": "cancelled"})));
}

#[tokio::test]
async fn cancel_unknown_job_is_404() {
    let e = env(false).await;
    let (s, _, _) = send(
        &e,
        "DELETE",
        "/v2/crawl/00000000-0000-4000-8000-000000000000",
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    let (s, _, _) = send(&e, "DELETE", "/v2/batch/scrape/not-a-uuid", None).await;
    assert_eq!(s, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn errors_endpoint_lists_failures_and_robots() {
    let e = env(true).await;
    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("User-agent: *\nDisallow: /private\n"),
        )
        .mount(&e.site)
        .await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(html(page("Seed", &["/private/a".into(), "/open".into()])))
        .mount(&e.site)
        .await;
    Mock::given(method("GET"))
        .and(path("/open"))
        .respond_with(html(page("Open", &[])))
        .mount(&e.site)
        .await;
    let (_, v) = post(
        &e,
        "/v2/crawl",
        json!({"url": e.url("/"), "sitemap": "skip"}),
    )
    .await;
    let id = v["id"].as_str().unwrap().to_owned();
    wait_status(&e, &format!("/v2/crawl/{id}"), "completed").await;
    let (s, headers, v) = get(&e, &format!("/v2/crawl/{id}/errors")).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers["x-furrowly-content"], "untrusted");
    assert_eq!(v["errors"], json!([]));
    assert_eq!(v["robotsBlocked"], json!([e.url("/private/a")]));

    // A failed fetch lists a short public message, never a path or a raw error.
    let dead = "http://127.0.0.1:1/x";
    let (_, v) = post(
        &e,
        "/v2/batch/scrape",
        json!({"urls": [e.url("/open"), dead]}),
    )
    .await;
    let uri = format!("/v2/batch/scrape/{}", v["id"].as_str().unwrap());
    let done = wait_status(&e, &uri, "completed").await;
    assert_eq!(done["total"], 1, "failed items are not counted");
    let (_, _, v) = get(&e, &format!("{uri}/errors")).await;
    let errs = v["errors"].as_array().unwrap();
    assert_eq!(errs.len(), 1, "{v}");
    assert_eq!(errs[0]["url"], dead);
    // firecrawl-py's CrawlError model requires `id` (a string) and reads `timestamp`.
    let mut keys: Vec<&str> = errs[0]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(keys, ["error", "id", "timestamp", "url"]);
    assert!(
        errs[0]["id"]
            .as_str()
            .is_some_and(|id| id.parse::<u32>().is_ok())
    );
    let stamp = errs[0]["timestamp"].as_str().unwrap();
    assert!(
        chrono::DateTime::parse_from_rfc3339(stamp).is_ok(),
        "{stamp}"
    );
    let text = errs[0]["error"].as_str().unwrap();
    assert!(!text.is_empty() && text.len() <= 300, "{text}");
    let dir = e.dir.path().to_string_lossy().into_owned();
    for needle in [
        dir.as_str(),
        "/Users/",
        "/var/",
        "os error",
        "reqwest",
        "hyper",
    ] {
        assert!(!text.contains(needle), "{needle} in {text}");
    }
    assert_eq!(v["robotsBlocked"], json!([]));
}

#[tokio::test]
async fn extract_job_status_shape() {
    let e = env(false).await;
    Mock::given(method("GET"))
        .and(path("/p"))
        .respond_with(html(PRODUCT.to_owned()))
        .mount(&e.site)
        .await;
    let schema = json!({"type": "object", "properties": {"price": {"type": "number"}}});
    let (s, v) = post(
        &e,
        "/v2/extract",
        json!({"urls": [e.url("/p"), "nope"], "schema": schema, "showSources": true,
               "ignoreInvalidURLs": true, "enableWebSearch": true}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["success"], true);
    assert_eq!(v["invalidURLs"], json!(["nope"]));
    let uri = format!("/v2/extract/{}", v["id"].as_str().unwrap());

    // Queued, no runner yet.
    let (s, headers, v) = get(&e, &uri).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(headers["x-furrowly-content"], "untrusted");
    assert_eq!(
        (v["success"].clone(), v["status"].clone()),
        (json!(true), json!("processing"))
    );
    assert!(v.get("data").is_none());
    assert!(
        v["expiresAt"].as_str().is_some_and(|t| t.ends_with('Z')),
        "{v}"
    );

    e.start_runner();
    e.notify.notify_one();
    let mut done = Value::Null;
    for _ in 0..400 {
        let (_, _, v) = get(&e, &uri).await;
        if v["status"] == "completed" {
            done = v;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(done["status"], "completed", "{done}");
    assert_eq!(done["data"]["price"], 19.99);
    assert!(done["sources"]["price"].is_array(), "{done}");
    assert!(done["expiresAt"].is_string());
    assert_eq!(done["furrowly"]["valid"], true);
    assert_eq!(done["furrowly"]["errors"], json!([]));
    assert!(done["furrowly"]["notices"].is_array());
    assert!(done["furrowly"]["untrusted"].is_boolean());

    // Without showSources there are no sources.
    let (_, v) = post(
        &e,
        "/v2/extract",
        json!({"urls": [e.url("/p")], "schema": schema}),
    )
    .await;
    let uri = format!("/v2/extract/{}", v["id"].as_str().unwrap());
    e.notify.notify_one();
    for _ in 0..400 {
        let (_, _, v) = get(&e, &uri).await;
        if v["status"] == "completed" {
            assert!(v.get("sources").is_none());
            assert_eq!(v["data"]["price"], 19.99);
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("second extract never completed");
}

#[tokio::test]
async fn extract_needs_schema_or_llm() {
    let e = env(false).await;
    let (s, v) = post(
        &e,
        "/v2/extract",
        json!({"urls": [e.url("/p")], "prompt": "name"}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    let (s, _) = post(&e, "/v2/extract", json!({"urls": []})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn webhook_private_url_rejected_400() {
    let e = env(false).await;
    for hook in [
        json!({"url": "http://169.254.169.254/hook"}),
        json!({"url": "http://127.0.0.1:9/hook"}),
        json!({"url": "http://localhost/hook"}),
        json!({"url": "http://user:pw@example.com/hook"}),
        json!({"url": "https://example.com/hook", "headers": {"Host": "evil"}}),
        json!({"url": "https://example.com/hook", "events": ["nonsense"]}),
        json!("http://10.0.0.5/hook"),
    ] {
        for (path, body) in [
            ("/v2/crawl", json!({"url": e.url("/"), "webhook": hook})),
            (
                "/v2/batch/scrape",
                json!({"urls": [e.url("/")], "webhook": hook}),
            ),
        ] {
            let (s, v) = post(&e, path, body).await;
            assert_eq!(s, StatusCode::BAD_REQUEST, "{path} {hook}: {v}");
            let text = v["error"].as_str().unwrap();
            for secret in ["169.254", "10.0.0.5", "pw", "evil"] {
                assert!(!text.contains(secret), "{secret} echoed in {text}");
            }
        }
    }
    assert!(
        e.engine
            .jobs(10, &Caller::local())
            .await
            .unwrap()
            .is_empty()
    );
    // A public target is accepted and creating the job wakes the runner.
    let (s, v) = post(
        &e,
        "/v2/crawl",
        json!({"url": e.url("/"), "webhook": {"url": "https://example.com/hook",
               "headers": {"X-Token": "t"}, "metadata": {"a": 1}, "events": ["page", "completed"]}}),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
}

#[tokio::test]
async fn unknown_job_404() {
    let e = env(false).await;
    let unknown = "00000000-0000-4000-8000-000000000000";
    for p in [
        format!("/v2/crawl/{unknown}"),
        format!("/v2/crawl/{unknown}/errors"),
        format!("/v2/batch/scrape/{unknown}"),
        format!("/v2/batch/scrape/{unknown}/errors"),
        format!("/v2/extract/{unknown}"),
        "/v2/crawl/not-a-uuid".to_owned(),
        "/v2/crawl/%27%3B%20DROP%20TABLE%20jobs".to_owned(),
        format!("/v2/crawl/{}", "a".repeat(5000)),
    ] {
        let (s, _, v) = get(&e, &p).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{p}");
        assert_eq!(v["success"], false);
        let text = v["error"].as_str().unwrap();
        assert!(!text.contains("not-a-uuid") && !text.contains("DROP") && !text.contains(unknown));
    }
    // A crawl id is not an extract id.
    let (_, v) = post(&e, "/v2/crawl", json!({"url": e.url("/")})).await;
    let id = v["id"].as_str().unwrap();
    for p in [
        format!("/v2/batch/scrape/{id}"),
        format!("/v2/extract/{id}"),
    ] {
        let (s, _, _) = get(&e, &p).await;
        assert_eq!(s, StatusCode::NOT_FOUND, "{p}");
    }
}

#[tokio::test]
async fn every_job_route_needs_the_token() {
    let e = env(false).await;
    let unknown = "00000000-0000-4000-8000-000000000000";
    for (verb, p) in [
        ("POST", "/v2/crawl".to_owned()),
        ("POST", "/v2/batch/scrape".to_owned()),
        ("POST", "/v2/extract".to_owned()),
        ("GET", format!("/v2/crawl/{unknown}")),
        ("GET", format!("/v2/batch/scrape/{unknown}")),
        ("GET", format!("/v2/extract/{unknown}")),
        ("DELETE", format!("/v2/crawl/{unknown}")),
        ("DELETE", format!("/v2/batch/scrape/{unknown}")),
        ("GET", format!("/v2/crawl/{unknown}/errors")),
        ("GET", format!("/v2/batch/scrape/{unknown}/errors")),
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
async fn creating_a_job_wakes_the_runner() {
    let e = env(false).await;
    let woke = {
        let n = e.notify.clone();
        tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(5), n.notified())
                .await
                .is_ok()
        })
    };
    tokio::task::yield_now().await;
    let (s, v) = post(&e, "/v2/crawl", json!({"url": e.url("/")})).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(woke.await.unwrap());
    // Cancelling wakes it too.
    let woke = {
        let n = e.notify.clone();
        tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(5), n.notified())
                .await
                .is_ok()
        })
    };
    tokio::task::yield_now().await;
    send(
        &e,
        "DELETE",
        &format!("/v2/crawl/{}", v["id"].as_str().unwrap()),
        None,
    )
    .await;
    assert!(woke.await.unwrap());
}

#[tokio::test]
async fn crawl_limits_are_validated() {
    let e = env(false).await;
    for body in [
        json!({"url": e.url("/"), "limit": 5000}),
        json!({"url": e.url("/"), "limit": 0}),
        json!({"url": e.url("/"), "maxDiscoveryDepth": 99}),
        json!({"url": e.url("/"), "includePaths": ["("]}),
        json!({"url": e.url("/"), "sitemap": "weird"}),
        json!({"url": e.url("/"), "delay": -1}),
        json!({"url": "http://u:p@example.com/"}),
        json!({"url": ""}),
        json!({"url": e.url("/"), "scrapeOptions": {"formats": [{"type": "json"}]}}),
    ] {
        let (s, v) = post(&e, "/v2/crawl", body.clone()).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{body}: {v}");
    }
}

/// firecrawl-py 4.59.0 reads `success` from every crawl and batch status body and raises
/// "Unknown error occurred" when it is missing or false, so a running, a finished and a
/// cancelled job all carry it. It also needs `status`, numeric `total`, `completed` and
/// `creditsUsed`, an ISO `expiresAt`, a null or string `next` and a `data` list.
#[tokio::test]
async fn crawl_and_batch_status_carry_the_keys_the_official_sdk_reads() {
    let e = env(true).await;
    Mock::given(method("GET"))
        .and(path("/ok"))
        .respond_with(html(page("Ok", &[])))
        .mount(&e.site)
        .await;
    let (_, crawl) = post(
        &e,
        "/v2/crawl",
        json!({"url": e.url("/ok"), "limit": 1, "sitemap": "skip"}),
    )
    .await;
    let (_, batch) = post(&e, "/v2/batch/scrape", json!({"urls": [e.url("/ok")]})).await;
    for (family, started) in [("crawl", crawl), ("batch/scrape", batch)] {
        let uri = format!("/v2/{family}/{}", started["id"].as_str().unwrap());
        // The very first poll may still be running: the SDK sees this body too.
        let (_, _, first) = get(&e, &uri).await;
        assert_eq!(first["success"], true, "{family} running: {first}");
        let done = wait_status(&e, &uri, "completed").await;
        assert_eq!(done["success"], true, "{family} completed: {done}");
        assert!(
            done["total"].is_u64() && done["completed"].is_u64(),
            "{done}"
        );
        assert!(done["creditsUsed"].is_u64(), "{done}");
        assert!(done["expiresAt"].as_str().unwrap().ends_with('Z'), "{done}");
        assert!(done["next"].is_null(), "{done}");
        assert!(done["data"].is_array(), "{done}");
    }
}

#[tokio::test]
async fn cancelled_job_status_still_carries_success() {
    let e = env(false).await;
    let (_, started) = post(&e, "/v2/batch/scrape", json!({"urls": [e.url("/never")]})).await;
    let uri = format!("/v2/batch/scrape/{}", started["id"].as_str().unwrap());
    let (s, _, v) = send(&e, "DELETE", &uri, None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let (_, _, v) = get(&e, &uri).await;
    assert_eq!(v["status"], "cancelled", "{v}");
    assert_eq!(v["success"], true, "{v}");
}

/// firecrawl-py's v1 client validates `expiresAt` as a required datetime on every crawl status
/// body, so a job that has not finished (no stored expiry yet) must still carry an ISO one.
#[tokio::test]
async fn unfinished_job_status_carries_expires_at() {
    let e = env(false).await;
    for (family, body) in [
        ("crawl", json!({"url": e.url("/never"), "limit": 1})),
        ("batch/scrape", json!({"urls": [e.url("/never")]})),
    ] {
        let (_, started) = post(&e, &format!("/v2/{family}"), body).await;
        let uri = format!("/v2/{family}/{}", started["id"].as_str().unwrap());
        let v1_uri = uri.replacen("/v2/", "/v1/", 1);
        for uri in [uri, v1_uri] {
            if uri.starts_with("/v1/batch") {
                continue; // no v1 batch route
            }
            let (_, _, v) = get(&e, &uri).await;
            assert_ne!(v["status"], "completed", "{uri}: {v}");
            assert!(
                v["expiresAt"].as_str().is_some_and(|t| t.ends_with('Z')),
                "{uri} unfinished: {v}"
            );
        }
    }
}

/// An interrupted crawl reads as still running; one that ran out of recoveries reads as
/// failed and carries the reason and the count, additively under `furrowly`.
#[tokio::test]
async fn recovery_states_are_visible_in_the_status_body() {
    let e = env(false).await;
    let (_, v) = post(&e, "/v2/crawl", json!({"url": e.url("/")})).await;
    let id = v["id"].as_str().unwrap().to_owned();
    let uri = format!("/v2/crawl/{id}");
    let (_, _, v) = get(&e, &uri).await;
    assert!(v.get("furrowly").is_none(), "a plain job adds nothing: {v}");

    let mut store = furrowly_core::store::Store::open(&e.dir.path().join("furrowly.db")).unwrap();
    let crash = |store: &mut furrowly_core::store::Store| {
        store
            .set_job_status(&id, furrowly_core::jobs::JobStatus::Running, None, 1, 60)
            .unwrap();
        store.recover_jobs().unwrap();
    };
    crash(&mut store);
    let (_, _, v) = get(&e, &uri).await;
    assert_eq!(v["status"], "scraping", "{v}");
    assert_eq!(v["furrowly"]["state"], "interrupted", "{v}");
    assert_eq!(v["furrowly"]["recoveries"], 1, "{v}");
    assert_eq!(v["furrowly"]["maxRecoveries"], 3, "{v}");

    crash(&mut store);
    crash(&mut store);
    crash(&mut store);
    let (_, _, v) = get(&e, &uri).await;
    assert_eq!(v["status"], "failed", "{v}");
    assert_eq!(v["furrowly"]["state"], "failed", "{v}");
    assert_eq!(v["furrowly"]["recoveries"], 3, "{v}");
    assert_eq!(
        v["furrowly"]["error"], "interrupted: exceeded 3 recoveries",
        "{v}"
    );
    assert_eq!(v["success"], true, "the status call itself worked: {v}");
}
