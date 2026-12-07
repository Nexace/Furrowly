//! Phase 6 acceptance tests over HTTP, with `reqwest` as the client and a wiremock site.
//!
//! Spawned (the real `furrowly api` binary, an isolated data dir, and the debug-only
//! `FURROWLY_TEST_ALLOW_PRIVATE` hook so a debug build may fetch the loopback wiremock site):
//! `firecrawl_crawl_survives_restart`, `extract_json_ld_over_http`,
//! `web_origin_cannot_use_the_api`.
//!
//! In-process (`furrowly_http::serve` on a free port with an `Engine` built with a test egress
//! policy that allows the wiremock site): `firecrawl_scrape_spa_over_http`,
//! `browser_ssrf_end_to_end`, `tavily_search_then_extract`. The browser's egress proxy uses the
//! production policy in the real binary, which blocks loopback, so a browser test against a
//! loopback site cannot go through it; the search test needs the engine's provider override.
//!
//! Browser tests skip without an installed Chromium-family browser, unless
//! `FURROWLY_REQUIRE_BROWSER=1` (CI), where they fail.

use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use furrowly_core::browser::discover::discover;
use furrowly_core::browser::proxy::EgressPolicy;
use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::urlnorm::Url;
use furrowly_http::ApiState;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{any, method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOK: &str = "tok_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmn";

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn fixture(name: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../furrowly-core/tests/fixtures/browser")
        .join(name);
    std::fs::read_to_string(p).unwrap()
}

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

async fn serve_page(site: &MockServer, p: &str, template: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(p))
        .respond_with(template)
        .mount(site)
        .await;
}

fn require_browser() -> bool {
    if discover(None).is_some() {
        return true;
    }
    assert!(
        std::env::var("FURROWLY_REQUIRE_BROWSER").as_deref() != Ok("1"),
        "no browser found and FURROWLY_REQUIRE_BROWSER=1"
    );
    eprintln!("skipped: no browser");
    false
}

// --- spawned binary ---------------------------------------------------------------------

fn isolate(command: &mut Command, dir: &TempDir) {
    command
        .env("FURROWLY_DATA_DIR", dir.path())
        .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
        .env("HOME", dir.path().join("home"))
        .env("USERPROFILE", dir.path().join("home"))
        // Debug builds only: lets the binary fetch the wiremock site on loopback.
        .env("FURROWLY_TEST_ALLOW_PRIVATE", "1")
        .env_remove("FURROWLY_API_TOKEN")
        .env_remove("FURROWLY_LLM_API_KEY")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("APPDATA")
        .env_remove("LOCALAPPDATA");
}

/// `furrowly api token` in the isolated dirs: the key `furrowly api` accepts.
fn token(dir: &TempDir) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_furrowly"));
    isolate(&mut command, dir);
    let out = command.args(["api", "token"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// A config with no inter-request delay (or `delay_ms`) and one fetch at a time when slow.
fn config(dir: &TempDir, crawl: &str) -> std::path::PathBuf {
    let path = dir.path().join("furrowly.toml");
    std::fs::write(&path, format!("[crawl]\n{crawl}\n")).unwrap();
    path
}

struct Api {
    child: Child,
    port: u16,
}

impl Drop for Api {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

async fn start_api(dir: &TempDir, config: &Path) -> Api {
    let port = free_port();
    let mut command = Command::new(env!("CARGO_BIN_EXE_furrowly"));
    isolate(&mut command, dir);
    let child = command
        .arg("--config")
        .arg(config)
        .args(["api", "--port", &port.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn furrowly api");
    let api = Api { child, port };
    wait_ping(port).await;
    api
}

async fn wait_ping(port: u16) {
    let client = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let url = format!("http://127.0.0.1:{port}/api/v1/ping");
        if let Ok(r) = client.get(url).send().await
            && r.status().is_success()
        {
            return;
        }
        assert!(Instant::now() < deadline, "no ping reply on port {port}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

// --- in-process server ------------------------------------------------------------------

struct Local {
    port: u16,
    stop: CancellationToken,
    _dir: TempDir,
}

impl Drop for Local {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

/// An in-process API on a free port whose engine may fetch and render `site` on loopback.
async fn local_api(site: &MockServer, provider: Option<Url>) -> Local {
    let dir = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ddg_min_interval_secs: 0,
        ..Config::default()
    };
    config.crawl.per_host_delay_ms = 0;
    let engine = Arc::new(
        Engine::open_with_options(
            config,
            EngineOptions {
                limits: FetchLimits {
                    allow_private: true,
                    timeout: Duration::from_secs(5),
                    ..FetchLimits::default()
                },
                provider_base_override: provider,
                egress_policy: EgressPolicy {
                    allow: vec![*site.address()],
                    ..EgressPolicy::default()
                },
                ..EngineOptions::default()
            },
        )
        .await
        .unwrap(),
    );
    let port = free_port();
    let state = ApiState {
        engine,
        token: Arc::new(RwLock::new(TOK.to_owned())),
        port,
        jobs_notify: Arc::new(tokio::sync::Notify::new()),
        hook: None,
    };
    let stop = CancellationToken::new();
    tokio::spawn(furrowly_http::serve(state, stop.clone()));
    wait_ping(port).await;
    Local {
        port,
        stop,
        _dir: dir,
    }
}

// --- client -----------------------------------------------------------------------------

async fn post(port: u16, token: &str, route: &str, body: Value) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}{route}"))
        .bearer_auth(token)
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let bytes = resp.bytes().await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn get(port: u16, token: &str, route: &str) -> (u16, Value) {
    let resp = reqwest::Client::new()
        .get(format!("http://127.0.0.1:{port}{route}"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let bytes = resp.bytes().await.unwrap();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

// --- tests ------------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn firecrawl_scrape_spa_over_http() {
    if !require_browser() {
        return;
    }
    let site = MockServer::start().await;
    serve_page(&site, "/spa.html", html(fixture("spa.html"))).await;
    serve_page(
        &site,
        "/spa.js",
        ResponseTemplate::new(200)
            .set_body_raw(fixture("spa.js").into_bytes(), "application/javascript"),
    )
    .await;
    let api = local_api(&site, None).await;
    let (status, v) = post(
        api.port,
        TOK,
        "/v2/scrape",
        json!({"url": format!("{}/spa.html", site.uri())}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let markdown = v["data"]["markdown"].as_str().unwrap();
    assert!(
        markdown.contains("Rendered paragraph produced by JavaScript"),
        "{markdown}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn firecrawl_crawl_survives_restart() {
    let dir = tempfile::tempdir().unwrap();
    let site = MockServer::start().await;
    let links: Vec<String> = (0..29).map(|i| format!("/p/{i}")).collect();
    serve_page(&site, "/", html(page("Seed", &links))).await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/p/\d+$"))
        .respond_with(html(page("Leaf", &[])))
        .mount(&site)
        .await;
    // One fetch every 300 ms: about nine seconds for 30 pages, so a kill lands mid-crawl.
    let config = config(&dir, "concurrency = 1\nper_host_delay_ms = 300");
    let key = token(&dir);

    let first = start_api(&dir, &config).await;
    let (status, v) = post(
        first.port,
        &key,
        "/v2/crawl",
        json!({"url": format!("{}/", site.uri()), "limit": 30, "sitemap": "skip"}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    let id = v["id"].as_str().unwrap().to_owned();
    let uri = format!("/v2/crawl/{id}");
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let (_, v) = get(first.port, &key, &uri).await;
        let done = v["completed"].as_u64().unwrap_or(0);
        if done >= 5 {
            assert!(
                done < 30 && v["status"] == "scraping",
                "finished early: {v}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "no progress: {v}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    // SIGKILL on Unix: no chance to clean up.
    drop(first);

    let second = start_api(&dir, &config).await;
    let deadline = Instant::now() + Duration::from_secs(60);
    let done = loop {
        let (status, v) = get(second.port, &key, &uri).await;
        assert_eq!(status, 200, "{v}");
        if v["status"] == "completed" {
            break v;
        }
        assert!(Instant::now() < deadline, "never completed: {v}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_eq!(done["total"], 30, "{done}");
    assert_eq!(done["completed"], 30, "{done}");
    let mut urls: Vec<&str> = done["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["metadata"]["sourceURL"].as_str().unwrap())
        .collect();
    assert_eq!(urls.len(), 30, "{done}");
    urls.sort_unstable();
    urls.dedup();
    assert_eq!(urls.len(), 30, "duplicate pages after restart");
}

#[tokio::test(flavor = "multi_thread")]
async fn browser_ssrf_end_to_end() {
    if !require_browser() {
        return;
    }
    let a = MockServer::start().await;
    // A private target the page tries to reach; any request at all fails the test.
    let b = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_string("SECRET"))
        .expect(0)
        .mount(&b)
        .await;
    let b_addr = b.address().to_string();
    serve_page(
        &a,
        "/ssrf.html",
        html(
            fixture("ssrf.html")
                .replace("{B}", &b_addr)
                .replace("{BPORT}", &b.address().port().to_string()),
        ),
    )
    .await;
    let api = local_api(&a, None).await;
    // `waitFor` makes the render mode `always`; the page's subresources race the settle time.
    let (status, v) = post(
        api.port,
        TOK,
        "/v2/scrape",
        json!({"url": format!("{}/ssrf.html", a.uri()), "waitFor": 1500}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    assert!(
        v["data"]["markdown"].as_str().unwrap().contains("ssrf"),
        "{v}"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    let got = b.received_requests().await.unwrap();
    assert!(got.is_empty(), "private target was reached: {got:?}");
}

const ALPHA: &str = "<html><head><title>Alpha</title></head><body><article><h1>Alpha</h1>\
<p>Alpha body begins with the word octopus and explains the rust programming language in \
enough detail for extraction to keep this paragraph as the main content of the page. \
Ownership means every value has one owner, and the borrow checker verifies the rules at \
compile time. This second sentence makes the paragraph long enough to survive readability.</p>\
</article></body></html>";

#[tokio::test(flavor = "multi_thread")]
async fn tavily_search_then_extract() {
    let site = MockServer::start().await;
    serve_page(&site, "/a", html(ALPHA.to_owned())).await;
    let ddg = MockServer::start().await;
    let results = format!(
        "<html><body><div class=\"result\"><a class=\"result__a\" href=\"{}/a\">Alpha</a>\
         <a class=\"result__snippet\">Alpha snippet</a></div></body></html>",
        site.uri()
    );
    Mock::given(method("GET"))
        .respond_with(html(results))
        .mount(&ddg)
        .await;
    let provider = Url::parse(&format!("{}/html/", ddg.uri())).unwrap();
    let api = local_api(&site, Some(provider)).await;

    let (status, found) = post(api.port, TOK, "/search", json!({"query": "rust"})).await;
    assert_eq!(status, 200, "{found}");
    let url = found["results"][0]["url"].as_str().unwrap().to_owned();
    assert!(url.ends_with("/a"), "{found}");

    let (status, got) = post(api.port, TOK, "/extract", json!({"urls": [url]})).await;
    assert_eq!(status, 200, "{got}");
    let raw = got["results"][0]["raw_content"].as_str().unwrap();
    assert!(raw.contains("octopus"), "{raw}");
    assert_eq!(got["failed_results"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn extract_json_ld_over_http() {
    let dir = tempfile::tempdir().unwrap();
    let site = MockServer::start().await;
    serve_page(
        &site,
        "/p",
        html(
            r#"<!doctype html><html><head><title>Acme Widget</title>
<script type="application/ld+json">{"@context":"https://schema.org","@type":"Product","name":"Acme Widget","offers":{"@type":"Offer","price":"19.99","priceCurrency":"USD"}}</script>
</head><body><h1>Acme Widget</h1><p>A widget.</p></body></html>"#
                .to_owned(),
        ),
    )
    .await;
    let key = token(&dir);
    let api = start_api(&dir, &config(&dir, "per_host_delay_ms = 0")).await;
    let schema = json!({"type": "object", "properties": {"price": {"type": "number"}}});
    let (status, v) = post(
        api.port,
        &key,
        "/v2/scrape",
        json!({"url": format!("{}/p", site.uri()), "formats": [{"type": "json", "schema": schema}]}),
    )
    .await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["data"]["json"]["price"], 19.99, "{v}");
}

#[tokio::test(flavor = "multi_thread")]
async fn web_origin_cannot_use_the_api() {
    let dir = tempfile::tempdir().unwrap();
    let key = token(&dir);
    let api = start_api(&dir, &config(&dir, "per_host_delay_ms = 0")).await;
    let client = reqwest::Client::new();
    let url = format!("http://127.0.0.1:{}/v2/scrape", api.port);
    let evil = client
        .post(&url)
        .bearer_auth(&key)
        .header("origin", "https://evil.example")
        .header("content-type", "application/json")
        .body(r#"{"url":"https://example.com/"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(evil.status().as_u16(), 403);
    // The same key without an Origin passes the guard (the request itself fails validation).
    let plain = client
        .post(&url)
        .bearer_auth(&key)
        .header("content-type", "application/json")
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_ne!(plain.status().as_u16(), 403);
    assert_ne!(plain.status().as_u16(), 401);
}
