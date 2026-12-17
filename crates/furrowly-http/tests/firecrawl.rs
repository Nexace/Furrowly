use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, Response, StatusCode};
use furrowly_core::browser::proxy::EgressPolicy;
use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_http::{ApiState, router};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PORT: u16 = 47615;
const TOK: &str = "tok_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmn";

const ARTICLE: &str = "<html lang=\"de\"><head><title>Ownership</title>\
<meta name=\"description\" content=\"About ownership\"></head><body><article>\
<h1>Ownership</h1><p>Ownership is the central idea of Rust. Every value has a single owner, and \
the value is dropped when its owner goes out of scope. Borrowing lets other code read the value \
safely without taking it over, which is checked at compile time.</p><p>The borrow checker \
verifies these rules, so programs avoid data races and dangling pointers without a garbage \
collector running in the background of the program.</p>\
<a href=\"/other\">Other page</a></article></body></html>";

const PRODUCT: &str = r#"<!doctype html><html><head><title>Acme Widget</title>
<script type="application/ld+json">{"@context":"https://schema.org","@type":"Product","name":"Acme Widget","offers":{"@type":"Offer","price":"19.99","priceCurrency":"USD"}}</script>
</head><body><h1>Acme Widget</h1><p>A widget.</p></body></html>"#;

/// Bidi overrides and isolates, zero-width, Unicode tags, C0 controls: everything
/// `research::sanitize` strips.
const HOSTILE_CHARS: [char; 8] = [
    '\u{202E}',
    '\u{2066}',
    '\u{200B}',
    '\u{FEFF}',
    '\u{E0041}',
    '\u{7}',
    '\u{1B}',
    '\u{2028}',
];

fn hostile_page() -> String {
    let h: String = HOSTILE_CHARS.iter().collect();
    format!(
        "<html lang=\"en{h}\"><head><title>Ti{h}tle</title>\
<meta name=\"description\" content=\"De{h}scription\"></head><body><article>\
<h1>Hostile{h} page</h1><p>Ownership is the central idea of Rust.{h} Every value has a single \
owner, and the value is dropped when its owner goes out of scope. Borrowing lets other code read \
the value safely without taking it over, which is checked at compile time.</p><p>The borrow \
checker verifies these rules, so programs avoid data races and dangling pointers{h} without a \
garbage collector running in the background of the program.</p>\
<a href=\"/a\" title=\"Li{h}nk\">Li{h}nk</a></article></body></html>"
    )
}

/// Panics if any string (or key) in `v` holds a character `research::sanitize` strips.
fn assert_clean(v: &Value) {
    match v {
        Value::String(s) => assert!(
            !s.chars().any(|c| HOSTILE_CHARS.contains(&c)),
            "unsanitized text: {s:?}"
        ),
        Value::Array(a) => a.iter().for_each(assert_clean),
        Value::Object(o) => o.iter().for_each(|(k, v)| {
            assert_clean(&Value::String(k.clone()));
            assert_clean(v);
        }),
        _ => {}
    }
}

struct Env {
    app: Router,
    engine: Arc<Engine>,
    site: MockServer,
    _dir: TempDir,
}

async fn env_with(tweak: impl FnOnce(&mut Config)) -> Env {
    let site = MockServer::start().await;
    let hostile = hostile_page();
    for (p, body) in [("/a", ARTICLE), ("/p", PRODUCT), ("/h", hostile.as_str())] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(body.as_bytes().to_vec(), "text/html; charset=utf-8"),
            )
            .mount(&site)
            .await;
    }
    let dir = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    tweak(&mut config);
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
    let state = ApiState {
        engine: engine.clone(),
        token: Arc::new(RwLock::new(TOK.to_string())),
        port: PORT,
        jobs_notify: Arc::new(tokio::sync::Notify::new()),
        hook: None,
        last_search: Default::default(),
    };
    Env {
        app: router(state),
        engine,
        site,
        _dir: dir,
    }
}

async fn env() -> Env {
    env_with(|_| {}).await
}

fn post(path: &str, token: bool, body: &str) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri(path)
        .header("host", format!("127.0.0.1:{PORT}"))
        .header("content-type", "application/json");
    if token {
        b = b.header("authorization", format!("Bearer {TOK}"));
    }
    b.body(Body::from(body.to_owned())).unwrap()
}

async fn call(app: &Router, path: &str, body: Value) -> (StatusCode, Response<Body>) {
    let resp = app
        .clone()
        .oneshot(post(path, true, &body.to_string()))
        .await
        .unwrap();
    (resp.status(), resp)
}

async fn body_json(resp: Response<Body>) -> Value {
    let b = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&b).unwrap()
}

async fn ok(env: &Env, path: &str, body: Value) -> Value {
    let (status, resp) = call(&env.app, path, body).await;
    assert_eq!(status, StatusCode::OK);
    body_json(resp).await
}

#[tokio::test]
async fn unknown_browser_profile_is_a_400_and_creates_nothing() {
    let env = env().await;
    let (status, resp) = call(
        &env.app,
        "/v2/scrape",
        json!({"url": format!("{}/a", env.site.uri()), "profile": {"name": "made-by-api"}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let v = body_json(resp).await;
    assert_eq!(v["success"], false);
    assert!(
        v["error"].as_str().unwrap().contains("does not exist"),
        "{v}"
    );
    assert!(!env._dir.path().join("browser/profiles").exists());
}

#[tokio::test]
async fn busy_browser_is_a_503_not_a_500() {
    let env = env_with(|c| {
        // A browser that "exists" but never has a free session.
        c.browser.executable = Some(std::env::current_exe().unwrap());
        c.browser.max_sessions = 0;
    })
    .await;
    let (status, resp) = call(
        &env.app,
        "/v2/scrape",
        json!({"url": format!("{}/a", env.site.uri()), "formats": ["screenshot"]}),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body_json(resp).await["success"], false);
}

#[tokio::test]
async fn scrape_markdown_default() {
    let e = env().await;
    let url = format!("{}/a", e.site.uri());
    let v = ok(&e, "/v2/scrape", json!({"url": url})).await;
    assert_eq!(v["success"], true);
    assert!(
        v["data"]["markdown"]
            .as_str()
            .unwrap()
            .contains("central idea of Rust")
    );
    assert_eq!(v["data"]["metadata"]["sourceURL"], url);
    assert_eq!(v["data"]["metadata"]["statusCode"], 200);
    assert_eq!(v["data"]["metadata"]["title"], "Ownership");
    assert_eq!(v["data"]["metadata"]["language"], "de");
    assert!(v["data"].get("html").is_none());
}

#[tokio::test]
async fn scrape_multiple_formats() {
    let e = env().await;
    let url = format!("{}/a", e.site.uri());
    let v = ok(
        &e,
        "/v2/scrape",
        json!({"url": url, "formats": ["markdown", "html", "rawHtml", "links"]}),
    )
    .await;
    let d = &v["data"];
    assert!(d["html"].as_str().unwrap().contains("Ownership"));
    assert!(
        d["rawHtml"]
            .as_str()
            .unwrap()
            .contains("<title>Ownership</title>")
    );
    let links = d["links"].as_array().unwrap();
    assert!(
        links
            .iter()
            .any(|l| l.as_str().unwrap().ends_with("/other"))
    );
}

#[tokio::test]
async fn ignored_fields_listed_in_warning() {
    let e = env().await;
    let url = format!("{}/a", e.site.uri());
    let v = ok(
        &e,
        "/v2/scrape",
        json!({"url": url, "proxy": "stealth", "blockAds": true, "location": {"country": "US"},
               "futureFlag": 1}),
    )
    .await;
    let w = v["data"]["warning"].as_str().unwrap();
    assert!(w.starts_with("Ignored by Furrowly: "), "{w}");
    for f in ["proxy", "blockAds", "location", "futureFlag"] {
        assert!(w.contains(f), "{w}");
    }
}

#[tokio::test]
async fn meaning_changing_fields_rejected() {
    let e = env().await;
    let url = format!("{}/a", e.site.uri());
    let (s, r) = call(
        &e.app,
        "/v2/scrape",
        json!({"url": url, "skipTlsVerification": true}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    let v = body_json(r).await;
    assert_eq!(v["success"], false);
    assert_eq!(v["error"], "Unsupported by Furrowly: skipTlsVerification");
    let (s, r) = call(
        &e.app,
        "/v2/scrape",
        json!({"url": url, "formats": ["summary"]}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert!(
        body_json(r).await["error"]
            .as_str()
            .unwrap()
            .contains("summary")
    );
    let (s, _) = call(
        &e.app,
        "/v2/scrape",
        json!({"url": url, "actions": [{"type": "executeJavascript", "script": "1"}]}),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn json_format_with_schema() {
    let e = env().await;
    let url = format!("{}/p", e.site.uri());
    let schema = json!({"type": "object", "properties": {"price": {"type": "number"}}});
    let v = ok(
        &e,
        "/v2/scrape",
        json!({"url": url, "formats": [{"type": "json", "schema": schema}]}),
    )
    .await;
    assert_eq!(v["data"]["json"]["price"], 19.99);
    assert!(v["data"].get("markdown").is_none());
}

#[tokio::test]
async fn json_format_with_store_in_cache_false_does_not_index() {
    let e = env().await;
    let url = format!("{}/p", e.site.uri());
    let schema = json!({"type": "object", "properties": {"price": {"type": "number"}}});
    let body = json!({"url": url, "formats": [{"type": "json", "schema": schema}]});
    let mut no_store = body.clone();
    no_store["storeInCache"] = json!(false);
    let v = ok(&e, "/v2/scrape", no_store).await;
    assert_eq!(v["data"]["json"]["price"], 19.99);
    assert_eq!(e.engine.status().await.unwrap().documents, 0);
    // The control: the default stores the page.
    ok(&e, "/v2/scrape", body).await;
    assert_eq!(e.engine.status().await.unwrap().documents, 1);
}

#[tokio::test]
async fn store_in_cache_false_does_not_index() {
    let e = env().await;
    let url = format!("{}/a", e.site.uri());
    ok(&e, "/v2/scrape", json!({"url": url, "storeInCache": false})).await;
    assert_eq!(e.engine.status().await.unwrap().documents, 0);
    ok(&e, "/v2/scrape", json!({"url": url, "maxAge": 0})).await;
    assert_eq!(e.engine.status().await.unwrap().documents, 1);
}

#[tokio::test]
async fn map_returns_link_objects() {
    let e = env().await;
    let v = ok(&e, "/v2/map", json!({"url": format!("{}/a", e.site.uri())})).await;
    assert_eq!(v["success"], true);
    let links = v["links"].as_array().unwrap();
    assert!(!links.is_empty());
    assert!(links[0]["url"].as_str().unwrap().starts_with("http://"));
    assert!(links.iter().all(|l| l.get("url").is_some()));
    let t = ok(
        &e,
        "/v2/map",
        json!({"url": format!("{}/a", e.site.uri()), "limit": 1}),
    )
    .await;
    assert_eq!(t["links"].as_array().unwrap().len(), 1);
}

// Not on Windows: the walked link points at 0.0.0.0, which Windows refuses to connect to.
#[cfg(not(windows))]
#[tokio::test]
async fn map_routes_hide_hosts_from_the_exclusion_list() {
    let e = env().await;
    let hidden_site = MockServer::builder()
        .listener(std::net::TcpListener::bind("0.0.0.0:0").unwrap())
        .start()
        .await;
    let hidden_port = hidden_site.address().port();
    let hidden = format!("http://0.0.0.0:{hidden_port}/s");
    let body = format!(
        "<html><head><title>Map</title></head><body><article><h1>Map</h1>\
         <p>Ownership is the central idea of Rust. Borrowing is checked at compile time.</p>\
         <a href=\"{hidden}\">hidden</a></article></body></html>"
    );
    Mock::given(method("GET"))
        .and(path("/map"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(body.into_bytes(), "text/html; charset=utf-8"),
        )
        .mount(&e.site)
        .await;
    let seed = format!("{}/map", e.site.uri());
    let requests = [
        ("/v2/map", json!({"url": seed, "sitemap": "skip"})),
        ("/v1/map", json!({"url": seed, "ignoreSitemap": true})),
    ];
    // Control: before the exclusion the walked link is in the map.
    for (path, body) in &requests {
        let v = ok(&e, path, body.clone()).await;
        assert!(v.to_string().contains(&hidden), "{path}: {v}");
    }
    e.engine.add_excluded_domain("0.0.0.0").await.unwrap();
    for (path, body) in &requests {
        let v = ok(&e, path, body.clone()).await;
        let raw = v.to_string();
        assert!(!raw.contains(&hidden), "{path}: {raw}");
        assert!(!raw.contains("0.0.0.0"), "{path}: {raw}");
        assert!(raw.contains(&seed), "{path}: {raw}");
    }
}

#[tokio::test]
async fn page_text_is_sanitized() {
    let e = env().await;
    let url = format!("{}/h", e.site.uri());
    let formats = json!(["markdown", "html", "rawHtml", "links"]);
    for p in ["/v2/scrape", "/v1/scrape"] {
        let v = ok(&e, p, json!({"url": url, "formats": formats})).await;
        let d = &v["data"];
        assert!(
            d["metadata"]["title"].as_str().unwrap().starts_with("Ti"),
            "{p}"
        );
        assert!(d["metadata"]["description"].is_string(), "{p}");
        assert!(
            d["markdown"].as_str().unwrap().contains("central idea"),
            "{p}"
        );
        assert!(d["rawHtml"].as_str().unwrap().contains("<title>Ti"), "{p}");
        assert_clean(&v);
    }
    let v = ok(&e, "/v2/map", json!({"url": url})).await;
    assert!(!v["links"].as_array().unwrap().is_empty());
    assert_clean(&v);
}

#[tokio::test]
async fn untrusted_header_on_responses() {
    let e = env().await;
    let url = format!("{}/a", e.site.uri());
    for (p, body) in [
        ("/v2/scrape", json!({"url": url})),
        ("/v2/map", json!({"url": url})),
    ] {
        let (s, r) = call(&e.app, p, body).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(r.headers()["x-furrowly-content"], "untrusted");
    }
}

#[tokio::test]
async fn bad_url_is_400_firecrawl_shape() {
    let e = env().await;
    for body in [
        json!({"url": "not a url"}),
        json!({"url": ""}),
        json!({"url": "ftp://example.com/x"}),
        json!({}),
        json!({"url": 5}),
    ] {
        let (s, r) = call(&e.app, "/v2/scrape", body).await;
        assert_eq!(s, StatusCode::BAD_REQUEST);
        let v = body_json(r).await;
        assert_eq!(v["success"], false);
        assert!(
            v["error"]
                .as_str()
                .is_some_and(|m| !m.is_empty() && m.len() < 400)
        );
    }
    let (s, _) = call(&e.app, "/v2/map", json!({"url": "nope"})).await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn hostile_bodies_get_firecrawl_errors() {
    let e = env().await;
    let junk = "{".repeat(2000);
    for body in [
        junk.clone(),
        "[]".into(),
        format!("{{\"url\": \"{}\"", "a".repeat(500)),
    ] {
        let resp = e
            .app
            .clone()
            .oneshot(post("/v2/scrape", true, &body))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let v = body_json(resp).await;
        assert_eq!(v["success"], false);
        assert!(v["error"].as_str().unwrap().len() < 200);
    }
    let big = format!("{{\"url\": \"{}\"}}", "a".repeat(1_048_577));
    let resp = e
        .app
        .clone()
        .oneshot(post("/v2/scrape", true, &big))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body_json(resp).await["success"], false);
}

#[tokio::test]
async fn request_without_token_is_401() {
    let e = env().await;
    for p in ["/v2/scrape", "/v2/map"] {
        let resp = e.app.clone().oneshot(post(p, false, "{}")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }
}

async fn render_error(exe: &str) -> (StatusCode, String) {
    let exe = exe.to_owned();
    let e = env_with(move |c| c.browser.executable = Some(exe.into())).await;
    let url = format!("{}/a", e.site.uri());
    let (s, r) = call(&e.app, "/v2/scrape", json!({"url": url, "waitFor": 100})).await;
    (s, body_json(r).await["error"].as_str().unwrap().to_owned())
}

#[tokio::test]
async fn browser_failure_message_is_generic() {
    let (s, msg) = render_error("/definitely/not/a/browser").await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(msg, furrowly_core::browser::discover::NOT_FOUND_MESSAGE);
}

#[cfg(unix)]
#[tokio::test]
async fn browser_launch_failure_hides_path_and_os_text() {
    let (s, msg) = render_error("/bin/false").await;
    assert_eq!(s, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(!msg.contains("/bin/false"), "{msg}");
}

/// R28 golden (I3): a login wall is an unusable page, answered 502 with the fixed verdict
/// text on both scrape routes, never 200 with the wall's text (docs/contracts/firecrawl.md).
#[tokio::test]
async fn a_login_wall_is_a_502_with_the_documented_body() {
    let e = env().await;
    let wall = "<html><head><title>Sign in</title></head><body><form>Please sign in \
                to continue. <input type=\"password\" name=\"p\"></form></body></html>";
    Mock::given(method("GET"))
        .and(path("/login"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(wall.as_bytes().to_vec(), "text/html; charset=utf-8"),
        )
        .mount(&e.site)
        .await;
    let url = format!("{}/login", e.site.uri());
    for route in ["/v1/scrape", "/v2/scrape"] {
        let (status, resp) = call(&e.app, route, json!({"url": url})).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{route}");
        assert_eq!(
            body_json(resp).await,
            json!({"success": false, "error": "the page is a login wall"}),
            "{route}"
        );
    }
}

#[tokio::test]
async fn timeout_is_end_to_end_for_a_slow_page() {
    let e = env().await;
    Mock::given(method("GET"))
        .and(path("/slow"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(ARTICLE.as_bytes().to_vec(), "text/html; charset=utf-8")
                .set_delay(Duration::from_secs(3)),
        )
        .mount(&e.site)
        .await;
    let url = format!("{}/slow", e.site.uri());
    for route in ["/v2/scrape", "/v1/scrape"] {
        let started = std::time::Instant::now();
        let (status, resp) = call(&e.app, route, json!({"url": url, "timeout": 1000})).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(2_000),
            "{route}: {elapsed:?}"
        );
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT, "{route}");
        let v = body_json(resp).await;
        assert_eq!(v["success"], false);
        assert!(
            v["error"].as_str().unwrap().contains("budget_exhausted"),
            "{route}: {v}"
        );
    }
    // M4: both timed-out scrapes are counted as budget_exhausted (H8), not lost.
    let counters = e.engine.counters_snapshot();
    assert_eq!(counters.budget_exhausted, 2, "{counters:?}");
    assert_eq!(
        counters.scrape_outcomes["budget_exhausted"], 2,
        "{counters:?}"
    );
}

#[tokio::test]
async fn timeout_covers_json_extraction_and_keeps_the_scraped_page() {
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(
                    json!({"choices": [{"message": {"content": "{\"summary\":\"x\"}"}}]}),
                )
                .set_delay(Duration::from_secs(3)),
        )
        .mount(&llm)
        .await;
    let llm_uri = llm.uri();
    let e = env_with(move |c| {
        c.llm.base_url = Some(format!("{llm_uri}/v1").parse().unwrap());
        c.llm.model = Some("test-model".into());
        c.llm.timeout_secs = 30;
    })
    .await;
    let url = format!("{}/a", e.site.uri());
    let schema = json!({"type": "object", "properties": {"summary": {"type": "string"}}});
    let started = std::time::Instant::now();
    let v = ok(
        &e,
        "/v2/scrape",
        json!({
            "url": url,
            "timeout": 1000,
            "formats": ["markdown", {"type": "json", "schema": schema, "prompt": "Summarize"}]
        }),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_millis(2_000), "{elapsed:?}");
    assert!(
        v["data"]["markdown"]
            .as_str()
            .unwrap()
            .contains("Ownership"),
        "{v}"
    );
    assert!(v["data"].get("json").is_none_or(Value::is_null), "{v}");
    assert!(
        v["data"]["warning"]
            .as_str()
            .unwrap_or_default()
            .contains("budget_exhausted"),
        "{v}"
    );
}
