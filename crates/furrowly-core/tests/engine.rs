use std::time::Duration;

use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::engine::{Engine, IndexOutcome, Mode, NO_PROVIDER_NOTICE, SearchRequest};
use furrowly_core::feedback::Vote;
use furrowly_core::fetch::FetchLimits;
use furrowly_core::merge::Origin;
use furrowly_core::settings::{ProviderPatch, SettingsPatch};
use furrowly_core::store::ClearScope;
use furrowly_testkit::{RUST_RESULTS, searxng_response};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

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

/// An engine whose only live provider is a SearXNG stand-in on `live`.
async fn engine_with(live: &MockServer, tweak: impl FnOnce(&mut Config)) -> (Engine, TempDir) {
    let dir = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        providers: vec![ProviderConfig::Searxng {
            base_url: live.uri(),
        }],
        ..Config::default()
    };
    tweak(&mut config);
    let engine = Engine::open_with(config, limits()).await.unwrap();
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

async fn idle_live() -> MockServer {
    MockServer::start().await
}

#[tokio::test]
async fn fetch_page_indexes_by_default() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let live = idle_live().await;
    let (engine, _dir) = engine_with(&live, |_| {}).await;

    let out = engine.fetch_page(&url, true).await.unwrap();
    assert_eq!(out.indexed, IndexOutcome::Indexed);
    assert!(out.markdown.contains("borrow checker"));

    let found = engine
        .search(SearchRequest::new("borrow checker", Mode::Local, 5))
        .await
        .unwrap();
    assert_eq!(found.results.len(), 1);
    assert_eq!(found.results[0].origin, Origin::Local);
    assert_eq!(engine.status().await.unwrap().documents, 1);
}

#[tokio::test]
async fn fetch_page_index_false_does_not_store() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let live = idle_live().await;
    let (engine, _dir) = engine_with(&live, |_| {}).await;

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
    let live = idle_live().await;
    let (engine, _dir) = engine_with(&live, |_| {}).await;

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
    let live = idle_live().await;
    let (engine, _dir) = engine_with(&live, |_| {}).await;

    // An empty page is a failure (extraction_failed), not a success, and nothing is stored.
    let err = engine.fetch_page(&url, true).await.unwrap_err();
    assert!(matches!(
        err,
        furrowly_core::engine::EngineError::Unusable(furrowly_core::quality::Unusable::Empty)
    ));
    assert_eq!(engine.status().await.unwrap().documents, 0);
}

#[tokio::test]
async fn hybrid_search_merges_live_and_local() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let live = idle_live().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(searxng_response(RUST_RESULTS))
        .expect(1)
        .mount(&live)
        .await;
    let (engine, _dir) = engine_with(&live, |_| {}).await;
    engine.index_url(&url).await.unwrap();

    let found = engine
        .search(SearchRequest::new("rust ownership", Mode::Hybrid, 10))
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
    let live = idle_live().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&live)
        .await;
    let (engine, _dir) = engine_with(&live, |_| {}).await;
    engine.index_url(&url).await.unwrap();

    let found = engine
        .search(SearchRequest::new("borrow checker", Mode::Hybrid, 10))
        .await
        .unwrap();
    assert_eq!(found.results.len(), 1);
    assert_eq!(found.results[0].origin, Origin::Local);
    assert!(
        found.notices.iter().any(|n| n.contains("SearXNG")),
        "{:?}",
        found.notices
    );
}

#[tokio::test]
async fn no_provider_live_and_hybrid_answer_locally_with_one_notice() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let live = idle_live().await;
    let (engine, _dir) = engine_with(&live, |c| c.providers.clear()).await;
    engine.index_url(&url).await.unwrap();

    for mode in [Mode::Live, Mode::Hybrid] {
        let found = engine
            .search(SearchRequest::new("borrow checker", mode, 10))
            .await
            .unwrap();
        assert_eq!(found.results.len(), 1, "{mode:?}");
        assert_eq!(found.results[0].origin, Origin::Local);
        assert_eq!(
            found.notices,
            vec![NO_PROVIDER_NOTICE.to_owned()],
            "{mode:?}"
        );
        assert!(!found.offline);
    }
    assert_eq!(
        NO_PROVIDER_NOTICE,
        "No search provider configured; showing local results. Configure one under \
         [[providers]] in furrowly.toml (searxng, tavily or brave), or use --mode local."
    );
    let found = engine
        .search(SearchRequest::new("borrow checker", Mode::Local, 10))
        .await
        .unwrap();
    assert!(found.notices.is_empty(), "{:?}", found.notices);
}

#[tokio::test]
async fn local_mode_makes_no_network_call() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let live = idle_live().await;
    Mock::given(method("GET"))
        .respond_with(searxng_response(RUST_RESULTS))
        .expect(0)
        .mount(&live)
        .await;
    let (engine, _dir) = engine_with(&live, |_| {}).await;
    engine.index_url(&url).await.unwrap();

    let found = engine
        .search(SearchRequest::new("borrow checker", Mode::Local, 10))
        .await
        .unwrap();
    assert_eq!(found.results.len(), 1);
    assert!(found.notices.is_empty());
}

#[tokio::test]
async fn offline_mode_makes_no_network_call() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let live = idle_live().await;
    Mock::given(method("GET"))
        .respond_with(searxng_response(RUST_RESULTS))
        .expect(0)
        .mount(&live)
        .await;
    let (engine, _dir) = engine_with(&live, |_| {}).await;
    engine.index_url(&url).await.unwrap();

    let found = engine
        .search(SearchRequest::new("borrow checker", Mode::Offline, 10))
        .await
        .unwrap();
    assert_eq!(found.results.len(), 1);
    assert!(found.notices.is_empty());
    assert!(!found.offline);
}

#[tokio::test]
async fn cached_page_by_canonical_url() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let live = idle_live().await;
    let (engine, _dir) = engine_with(&live, |_| {}).await;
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
    let live = idle_live().await;
    let (engine, _dir) = engine_with(&live, |_| {}).await;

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
    let live = idle_live().await;
    let (engine, dir) = engine_with(&live, |_| {}).await;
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
    let live = idle_live().await;
    let (engine, _dir) = engine_with(&live, |_| {}).await;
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
    let live = idle_live().await;
    let (engine, _dir) = engine_with(&live, |c| c.storage_budget_bytes = 1).await;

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
    let live = idle_live().await;
    let (engine, _dir) = engine_with(&live, |_| {}).await;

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
    let live = idle_live().await;
    let (engine, _dir) = engine_with(&live, |_| {}).await;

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
    let live = idle_live().await;
    let (engine, _dir) = engine_with(&live, |_| {}).await;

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
    let live = idle_live().await;
    let (engine, _dir) = engine_with(&live, |_| {}).await;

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

#[tokio::test]
async fn record_search_respects_setting() {
    let live = idle_live().await;
    let (engine, dir) = engine_with(&live, |_| {}).await;
    let engine = engine.with_config_path(dir.path().join("config.toml"));
    engine.record_search("rust", Mode::Local).await.unwrap();
    assert_eq!(engine.history("", 10).await.unwrap().len(), 1);
    engine.clear_history().await.unwrap();

    engine
        .update_settings(&SettingsPatch {
            record_history: Some(false),
            ..SettingsPatch::default()
        })
        .await
        .unwrap();
    engine.record_search("rust", Mode::Local).await.unwrap();
    assert!(engine.history("", 10).await.unwrap().is_empty());
    assert!(!engine.settings().record_history);
}

#[tokio::test]
async fn update_settings_persists_and_rebuilds_providers() {
    let live = idle_live().await;
    let searx = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{"url": "https://example.test/x", "title": "Searx hit", "content": "c"}]
        })))
        .expect(1)
        .mount(&searx)
        .await;
    let (engine, dir) = engine_with(&live, |_| {}).await;
    let cfg_path = dir.path().join("config.toml");
    let engine = engine.with_config_path(cfg_path.clone());

    let updated = engine
        .update_settings(&SettingsPatch {
            providers: Some(vec![ProviderPatch::Searxng {
                base_url: searx.uri(),
            }]),
            ..SettingsPatch::default()
        })
        .await
        .unwrap();

    assert_eq!(updated.providers.len(), 1);
    let found = engine
        .search(SearchRequest::new("anything", Mode::Live, 5))
        .await
        .unwrap();
    assert_eq!(found.results.len(), 1);
    assert_eq!(found.results[0].title, "Searx hit");
    assert!(
        std::fs::read_to_string(&cfg_path)
            .unwrap()
            .contains("searxng")
    );
}

#[tokio::test]
async fn update_settings_budget_enforces_immediately() {
    let (_site, url) = site_with("/ownership", ARTICLE).await;
    let live = idle_live().await;
    let (engine, dir) = engine_with(&live, |c| c.storage_budget_bytes = 1_000_000_000).await;
    let engine = engine.with_config_path(dir.path().join("config.toml"));
    engine.index_url(&url).await.unwrap();

    engine
        .update_settings(&SettingsPatch {
            storage_budget_bytes: Some(50_000_000),
            ..SettingsPatch::default()
        })
        .await
        .unwrap();

    let status = engine.status().await.unwrap();
    assert_eq!(status.budget_bytes, 50_000_000);
    assert_eq!(engine.settings().storage_budget_bytes, 50_000_000);
    assert!(status.db_bytes <= status.budget_bytes);
}

async fn approved(engine: &Engine) -> Vec<String> {
    let domains = engine.approved_domains().await.unwrap();
    domains.into_iter().map(|d| d.domain).collect()
}

#[tokio::test]
async fn update_settings_allowlist_approves_and_removes_domains() {
    let (site, url) = site_with("/ownership", ARTICLE).await;
    let live = idle_live().await;
    let (engine, dir) = engine_with(&live, |_| {}).await;
    let engine = engine.with_config_path(dir.path().join("config.toml"));
    // Approved through the mock site's host:port, with one of its pages indexed.
    engine.index_domain(&site.uri(), None, None).await.unwrap();
    engine.index_url(&url).await.unwrap();
    assert_eq!(approved(&engine).await.len(), 1);

    // Listing only `localhost` drops the mock host's approval and approves `localhost`
    // (its https seed fails fast on the loopback interface, never leaving the machine).
    engine
        .update_settings(&SettingsPatch {
            crawl_allowlist: Some(vec!["LocalHost".to_owned()]),
            ..SettingsPatch::default()
        })
        .await
        .unwrap();

    assert_eq!(approved(&engine).await, ["localhost"]);
    assert_eq!(engine.status().await.unwrap().documents, 1);
}

#[tokio::test]
async fn update_settings_without_config_path_refuses_and_changes_nothing() {
    let live = idle_live().await;
    let (engine, _dir) = engine_with(&live, |_| {}).await;

    let err = engine
        .update_settings(&SettingsPatch {
            record_history: Some(false),
            ..SettingsPatch::default()
        })
        .await
        .unwrap_err();

    assert!(err.public_message().contains("no config file path"));
    assert!(engine.settings().record_history);
}

#[tokio::test]
async fn votes_reorder_search_results() {
    let live = idle_live().await;
    let searx = MockServer::start().await;
    let hits: Vec<_> = (0..5)
        .map(|i| serde_json::json!({"url": format!("https://example.test/{i}"), "title": format!("T{i}"), "content": "c"}))
        .collect();
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!({ "results": hits })),
        )
        .mount(&searx)
        .await;
    let (engine, dir) = engine_with(&live, |_| {}).await;
    let engine = engine.with_config_path(dir.path().join("config.toml"));
    engine
        .update_settings(&SettingsPatch {
            providers: Some(vec![ProviderPatch::Searxng {
                base_url: searx.uri(),
            }]),
            ..SettingsPatch::default()
        })
        .await
        .unwrap();

    // A tracking-parameter variant of the URL is the same page.
    engine
        .set_vote(
            "  Q ",
            "https://example.test/4?utm_source=x",
            Some(Vote::Up),
        )
        .await
        .unwrap();
    let found = engine
        .search(SearchRequest::new("q", Mode::Live, 5))
        .await
        .unwrap();
    assert_eq!(found.results[0].title, "T4");
    assert_eq!(found.results[0].vote, Some(Vote::Up));

    engine.reset_feedback().await.unwrap();
    let found = engine
        .search(SearchRequest::new("q", Mode::Live, 5))
        .await
        .unwrap();
    assert_eq!(found.results[0].title, "T0");
}

#[tokio::test]
async fn fetch_page_records_links() {
    let body = format!(
        "<html><head><title>Hub</title></head><body><article><h1>Hub</h1><p>{}</p>\
         <p>See <a href=\"https://elsewhere.test/guide\">the guide</a>.</p></article></body></html>",
        "ownership borrowing lifetimes ".repeat(30)
    );
    let (_site, url) = site_with("/hub", &body).await;
    let live = idle_live().await;
    let (engine, _dir) = engine_with(&live, |_| {}).await;

    engine.fetch_page(&url, true).await.unwrap();

    let related = engine.related(&url, 10).await.unwrap();
    assert!(related.indexed);
    assert_eq!(related.outbound.len(), 1);
    assert_eq!(
        related.outbound[0].url.as_str(),
        "https://elsewhere.test/guide"
    );
    assert_eq!(related.outbound[0].anchor, "the guide");
    let back = engine
        .related("https://elsewhere.test/guide", 10)
        .await
        .unwrap();
    assert!(!back.indexed);
    assert_eq!(back.inbound.len(), 1);
    assert_eq!(engine.rebuild_links().await.unwrap(), 1);
}
