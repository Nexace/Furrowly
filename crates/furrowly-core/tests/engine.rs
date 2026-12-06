use std::time::Duration;

use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, IndexOutcome, Mode};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::merge::Origin;
use furrowly_core::store::ClearScope;
use furrowly_core::urlnorm::Url;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const DDG_RESULTS: &str = include_str!("fixtures/ddg/results.html");

const ARTICLE: &str = "<html><head><title>Rust ownership guide</title></head><body><article>\
<h1>Rust ownership guide</h1>\
<p>Ownership is the central idea of Rust. Every value has a single owner, and the value is \
dropped when its owner goes out of scope. Borrowing lets other code read the value safely.</p>\
<p>The borrow checker verifies these rules at compile time, so programs avoid data races \
and dangling pointers without a garbage collector running in the background.</p>\
</article></body></html>";

fn html(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/html; charset=utf-8")
}

fn limits() -> FetchLimits {
    FetchLimits {
        allow_private: true,
        timeout: Duration::from_secs(5),
        ..FetchLimits::default()
    }
}

async fn engine_with(ddg: &MockServer, tweak: impl FnOnce(&mut Config)) -> (Engine, TempDir) {
    let dir = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ddg_min_interval_secs: 0,
        ..Config::default()
    };
    tweak(&mut config);
    let base = Url::parse(&format!("{}/html/", ddg.uri())).unwrap();
    let engine = Engine::open_with(config, limits(), Some(base))
        .await
        .unwrap();
    (engine, dir)
}

async fn site_with(page_path: &str, body: &str) -> (MockServer, String) {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(page_path))
        .respond_with(html(body))
        .mount(&site)
        .await;
    let url = format!("{}{page_path}", site.uri());
    (site, url)
}

async fn idle_ddg() -> MockServer {
    MockServer::start().await
}

#[tokio::test]
async fn fetch_page_indexes_by_default() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let ddg = idle_ddg().await;
    let (engine, _dir) = engine_with(&ddg, |_| {}).await;

    let out = engine.fetch_page(&url, true).await.unwrap();
    assert_eq!(out.indexed, IndexOutcome::Indexed);
    assert!(out.markdown.contains("borrow checker"));

    let found = engine
        .search("borrow checker", Mode::Local, 5)
        .await
        .unwrap();
    assert_eq!(found.results.len(), 1);
    assert_eq!(found.results[0].origin, Origin::Local);
    assert_eq!(engine.status().await.unwrap().documents, 1);
}

#[tokio::test]
async fn fetch_page_index_false_does_not_store() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let ddg = idle_ddg().await;
    let (engine, _dir) = engine_with(&ddg, |_| {}).await;

    let out = engine.fetch_page(&url, false).await.unwrap();
    assert_eq!(out.indexed, IndexOutcome::Disabled);
    assert!(!out.markdown.is_empty());
    assert_eq!(engine.status().await.unwrap().documents, 0);
}

#[tokio::test]
async fn robots_disallow_skips_indexing_but_returns_page() {
    let (site, url) = site_with("/ownership", ARTICLE).await;
    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(b"User-agent: *\nDisallow: /".to_vec(), "text/plain"),
        )
        .mount(&site)
        .await;
    let ddg = idle_ddg().await;
    let (engine, _dir) = engine_with(&ddg, |_| {}).await;

    let out = engine.fetch_page(&url, true).await.unwrap();
    assert!(out.markdown.contains("borrow checker"));
    assert_eq!(out.indexed, IndexOutcome::Skipped("robots.txt".into()));
    assert_eq!(
        engine.index_url(&url).await.unwrap(),
        IndexOutcome::Skipped("robots.txt".into())
    );
    assert_eq!(engine.status().await.unwrap().documents, 0);
}

#[tokio::test]
async fn empty_extraction_is_skipped() {
    let shell = "<html><head><title>App</title></head><body><div id=\"root\"></div>\
<script>window.boot()</script></body></html>";
    let (_site, url) = site_with("/app", shell).await;
    let ddg = idle_ddg().await;
    let (engine, _dir) = engine_with(&ddg, |_| {}).await;

    let out = engine.fetch_page(&url, true).await.unwrap();
    assert_eq!(
        out.indexed,
        IndexOutcome::Skipped("no extractable text".into())
    );
    assert_eq!(engine.status().await.unwrap().documents, 0);
}

#[tokio::test]
async fn hybrid_search_merges_live_and_local() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let ddg = idle_ddg().await;
    Mock::given(method("GET"))
        .and(path("/html/"))
        .respond_with(html(DDG_RESULTS))
        .expect(1)
        .mount(&ddg)
        .await;
    let (engine, _dir) = engine_with(&ddg, |_| {}).await;
    engine.index_url(&url).await.unwrap();

    let found = engine
        .search("rust ownership", Mode::Hybrid, 10)
        .await
        .unwrap();
    assert!(found.notices.is_empty(), "{:?}", found.notices);
    assert!(found.results.iter().any(|r| r.origin == Origin::Local));
    assert!(
        found
            .results
            .iter()
            .any(|r| matches!(r.origin, Origin::Live { .. }))
    );
}

#[tokio::test]
async fn search_falls_back_to_local_when_live_blocked() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let ddg = idle_ddg().await;
    Mock::given(method("GET"))
        .and(path("/html/"))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&ddg)
        .await;
    let (engine, _dir) = engine_with(&ddg, |_| {}).await;
    engine.index_url(&url).await.unwrap();

    let found = engine
        .search("borrow checker", Mode::Hybrid, 10)
        .await
        .unwrap();
    assert_eq!(found.results.len(), 1);
    assert_eq!(found.results[0].origin, Origin::Local);
    assert!(
        found.notices.iter().any(|n| n.contains("DuckDuckGo")),
        "{:?}",
        found.notices
    );
}

#[tokio::test]
async fn local_mode_makes_no_network_call() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let ddg = idle_ddg().await;
    Mock::given(method("GET"))
        .respond_with(html(DDG_RESULTS))
        .expect(0)
        .mount(&ddg)
        .await;
    let (engine, _dir) = engine_with(&ddg, |_| {}).await;
    engine.index_url(&url).await.unwrap();

    let found = engine
        .search("borrow checker", Mode::Local, 10)
        .await
        .unwrap();
    assert_eq!(found.results.len(), 1);
    assert!(found.notices.is_empty());
}

#[tokio::test]
async fn offline_mode_makes_no_network_call() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let ddg = idle_ddg().await;
    Mock::given(method("GET"))
        .respond_with(html(DDG_RESULTS))
        .expect(0)
        .mount(&ddg)
        .await;
    let (engine, _dir) = engine_with(&ddg, |_| {}).await;
    engine.index_url(&url).await.unwrap();

    let found = engine
        .search("borrow checker", Mode::Offline, 10)
        .await
        .unwrap();
    assert_eq!(found.results.len(), 1);
    assert!(found.notices.is_empty());
    assert!(!found.offline);
}

#[tokio::test]
async fn cached_page_by_canonical_url() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let ddg = idle_ddg().await;
    let (engine, _dir) = engine_with(&ddg, |_| {}).await;
    engine.index_url(&url).await.unwrap();

    let page = engine
        .cached_page(&format!("{url}?utm_source=y"))
        .await
        .unwrap()
        .expect("the indexed page is cached");
    assert_eq!(page.title, "Rust ownership guide");
    assert!(page.markdown.contains("borrow checker"));
    assert_eq!(page.indexed, IndexOutcome::Indexed);
    let stored = engine.inspect(&url).await.unwrap().unwrap().doc;
    assert_eq!(page.fetched_at, stored.fetched_at);
    assert_eq!(page.url, stored.url);
}

#[tokio::test]
async fn cached_page_missing_is_none() {
    let ddg = idle_ddg().await;
    let (engine, _dir) = engine_with(&ddg, |_| {}).await;

    assert!(
        engine
            .cached_page("https://missing.test/x")
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(engine.status().await.unwrap().documents, 0);
}

#[tokio::test]
async fn cached_page_touches_document() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let ddg = idle_ddg().await;
    let (engine, dir) = engine_with(&ddg, |_| {}).await;
    engine.index_url(&url).await.unwrap();
    let conn = rusqlite::Connection::open(dir.path().join("furrowly.db")).unwrap();
    conn.execute(
        "UPDATE documents SET last_accessed = 1, access_count = 0",
        [],
    )
    .unwrap();

    engine.cached_page(&url).await.unwrap().unwrap();

    let (last_accessed, access_count): (i64, i64) = conn
        .query_row(
            "SELECT last_accessed, access_count FROM documents",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(last_accessed > 1);
    assert_eq!(access_count, 1);
}

#[tokio::test]
async fn clear_cache_domain_removes_documents_but_keeps_approval() {
    let (site, url) = site_with("/ownership", ARTICLE).await;
    let ddg = idle_ddg().await;
    let (engine, _dir) = engine_with(&ddg, |_| {}).await;
    engine.index_domain(&site.uri(), None, None).await.unwrap();
    engine.index_url(&url).await.unwrap();

    let host = format!("127.0.0.1:{}", site.address().port());
    assert_eq!(
        engine.clear_cache(ClearScope::Domain(host)).await.unwrap(),
        1
    );

    assert_eq!(engine.status().await.unwrap().documents, 0);
    assert_eq!(engine.approved_domains().await.unwrap().len(), 1);
}

#[tokio::test]
async fn budget_enforced_after_indexing() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let ddg = idle_ddg().await;
    let (engine, _dir) = engine_with(&ddg, |c| c.storage_budget_bytes = 1).await;

    engine.index_url(&url).await.unwrap();
    let status = engine.status().await.unwrap();
    assert_eq!(status.documents, 0, "eviction should have removed the page");
    assert!(status.db_bytes > status.budget_bytes);
}

#[tokio::test]
async fn robots_5xx_disallows_indexing() {
    let (site, url) = site_with("/ownership", ARTICLE).await;
    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&site)
        .await;
    let ddg = idle_ddg().await;
    let (engine, _dir) = engine_with(&ddg, |_| {}).await;

    let out = engine.fetch_page(&url, true).await.unwrap();
    assert_eq!(out.indexed, IndexOutcome::Skipped("robots.txt".into()));
}

#[tokio::test]
async fn robots_429_disallows_indexing() {
    let (site, url) = site_with("/ownership", ARTICLE).await;
    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(ResponseTemplate::new(429))
        .mount(&site)
        .await;
    let ddg = idle_ddg().await;
    let (engine, _dir) = engine_with(&ddg, |_| {}).await;

    let out = engine.fetch_page(&url, true).await.unwrap();
    assert_eq!(out.indexed, IndexOutcome::Skipped("robots.txt".into()));
}

async fn redirect_site() -> MockServer {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(b"User-agent: *\nDisallow: /private".to_vec(), "text/plain"),
        )
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/public"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/private"))
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/private"))
        .respond_with(html(ARTICLE))
        .mount(&site)
        .await;
    site
}

#[tokio::test]
async fn redirect_into_disallowed_path_is_not_indexed() {
    let site = redirect_site().await;
    let url = format!("{}/public", site.uri());
    let ddg = idle_ddg().await;
    let (engine, _dir) = engine_with(&ddg, |_| {}).await;

    let out = engine.fetch_page(&url, true).await.unwrap();
    assert!(out.markdown.contains("borrow checker"));
    assert_eq!(out.indexed, IndexOutcome::Skipped("robots.txt".into()));
    assert_eq!(
        engine.index_url(&url).await.unwrap(),
        IndexOutcome::Skipped("robots.txt".into())
    );
    assert_eq!(engine.status().await.unwrap().documents, 0);
}

#[tokio::test]
async fn same_canonical_url_is_stored_once() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let ddg = idle_ddg().await;
    let (engine, _dir) = engine_with(&ddg, |_| {}).await;

    engine
        .fetch_page(&format!("{url}?utm_source=a"), true)
        .await
        .unwrap();
    engine
        .fetch_page(&format!("{url}?utm_source=b"), true)
        .await
        .unwrap();
    assert_eq!(engine.status().await.unwrap().documents, 1);
}
