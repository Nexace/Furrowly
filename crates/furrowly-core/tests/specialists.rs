//! Engine routing to specialist sources: category and explicit selection, notices, modes,
//! redirects. Wiremock servers stand in for each API through `[specialists].bases`.

use std::time::Duration;

use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::engine::{Engine, EngineOptions, Mode, NO_PROVIDER_NOTICE, SearchRequest};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::filters::{Category, SearchFilters};
use furrowly_core::provider::specialist::SourceName;
use furrowly_core::tools::{ToolError, call_tool};
use furrowly_core::worker::Isolation;
use furrowly_testkit::{RUST_RESULTS, mount_searxng};
use serde_json::json;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ARXIV: &str = include_str!("fixtures/specialists/arxiv.atom");
const OPENALEX: &str = include_str!("fixtures/specialists/openalex.json");
const HACKERNEWS: &str = include_str!("fixtures/specialists/hackernews.json");

const ARXIV_URL: &str = "https://arxiv.org/abs/2401.01234v2";
const OPENALEX_URL: &str = "https://doi.org/10.1000/rust.1";
const HN_URL: &str = "https://blog.example.com/rust-2026";

async fn mock(path_: &str, status: u16, body: &str, content_type: &str) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path(path_))
        .respond_with(ResponseTemplate::new(status).set_body_raw(body, content_type))
        .mount(&server)
        .await;
    server
}

async fn arxiv() -> MockServer {
    mock("/api/query", 200, ARXIV, "application/atom+xml").await
}

async fn openalex() -> MockServer {
    mock("/works", 200, OPENALEX, "application/json").await
}

async fn hackernews() -> MockServer {
    mock("/api/v1/search", 200, HACKERNEWS, "application/json").await
}

async fn engine(tweak: impl FnOnce(&mut Config)) -> (Engine, TempDir) {
    let dir = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        providers: Vec::new(),
        ..Config::default()
    };
    tweak(&mut config);
    let engine = Engine::open_with_options(
        config,
        EngineOptions {
            limits: FetchLimits {
                allow_private: true,
                timeout: Duration::from_secs(5),
                ..FetchLimits::default()
            },
            isolation: Isolation::InProcess,
            ..EngineOptions::default()
        },
    )
    .await
    .unwrap()
    // Never read the real credentials file.
    .with_secrets_file(dir.path().join("none.toml"));
    (engine, dir)
}

fn bases(c: &mut Config, list: &[(&str, &MockServer)]) {
    for (name, server) in list {
        c.specialists.bases.insert((*name).to_owned(), server.uri());
    }
}

fn category(c: Category) -> SearchFilters {
    SearchFilters {
        category: Some(c),
        ..SearchFilters::default()
    }
}

fn urls(found: &furrowly_core::engine::SearchResponse) -> Vec<String> {
    found.results.iter().map(|r| r.url.to_string()).collect()
}

async fn hits(server: &MockServer) -> usize {
    server.received_requests().await.unwrap().len()
}

#[tokio::test]
async fn papers_category_queries_arxiv_and_openalex() {
    let (a, o) = (arxiv().await, openalex().await);
    // No provider at all: the specialists still answer, with no NO_PROVIDER notice.
    let (engine, _dir) = engine(|c| bases(c, &[("arxiv", &a), ("openalex", &o)])).await;

    let found = engine
        .search(
            SearchRequest::new("rust ownership", Mode::Hybrid, 10)
                .with_filters(&category(Category::Papers)),
        )
        .await
        .unwrap();

    assert_eq!((hits(&a).await, hits(&o).await), (1, 1));
    let urls = urls(&found);
    assert!(urls.contains(&ARXIV_URL.to_owned()), "{urls:?}");
    assert!(urls.contains(&OPENALEX_URL.to_owned()), "{urls:?}");
    assert!(!found.notices.iter().any(|n| n == NO_PROVIDER_NOTICE));
    assert!(!found.offline);
}

#[tokio::test]
async fn live_mode_with_no_provider_answers_from_specialists_only() {
    let h = hackernews().await;
    let (engine, _dir) = engine(|c| bases(c, &[("hackernews", &h)])).await;

    let found = engine
        .search(SearchRequest::new("rust", Mode::Live, 10).with_filters(&category(Category::News)))
        .await
        .unwrap();

    assert!(urls(&found).contains(&HN_URL.to_owned()));
    assert!(found.notices.is_empty(), "{:?}", found.notices);
}

#[tokio::test]
async fn nothing_selected_keeps_the_no_provider_notice() {
    let (engine, _dir) = engine(|_| {}).await;
    for f in [SearchFilters::default(), category(Category::General)] {
        let found = engine
            .search(SearchRequest::new("rust", Mode::Live, 10).with_filters(&f))
            .await
            .unwrap();
        assert_eq!(found.notices, vec![NO_PROVIDER_NOTICE.to_owned()]);
    }
}

#[tokio::test]
async fn explicit_sources_override_category() {
    let (a, o, h) = (arxiv().await, openalex().await, hackernews().await);
    let (engine, _dir) =
        engine(|c| bases(c, &[("arxiv", &a), ("openalex", &o), ("hackernews", &h)])).await;
    let f = SearchFilters {
        category: Some(Category::Papers),
        sources: vec![SourceName::Hackernews],
        ..SearchFilters::default()
    };

    let found = engine
        .search(SearchRequest::new("rust", Mode::Live, 10).with_filters(&f))
        .await
        .unwrap();

    assert_eq!((hits(&a).await, hits(&o).await, hits(&h).await), (0, 0, 1));
    assert_eq!(urls(&found).len(), 2);
    assert!(urls(&found).contains(&HN_URL.to_owned()));
}

#[tokio::test]
async fn specialist_failure_is_a_notice() {
    let a = arxiv().await;
    let o = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "3"))
        .mount(&o)
        .await;
    let (engine, _dir) = engine(|c| bases(c, &[("arxiv", &a), ("openalex", &o)])).await;

    let found = engine
        .search(
            SearchRequest::new("rust", Mode::Live, 10).with_filters(&category(Category::Papers)),
        )
        .await
        .unwrap();

    assert!(urls(&found).contains(&ARXIV_URL.to_owned()));
    assert_eq!(
        found.notices,
        vec!["openalex: rate limited, retry after 3s".to_owned()]
    );
}

#[tokio::test]
async fn local_and_offline_modes_never_call_specialists() {
    let (a, o) = (arxiv().await, openalex().await);
    let (engine, _dir) = engine(|c| bases(c, &[("arxiv", &a), ("openalex", &o)])).await;
    for mode in [Mode::Local, Mode::Offline] {
        let found = engine
            .search(SearchRequest::new("rust", mode, 10).with_filters(&category(Category::Papers)))
            .await
            .unwrap();
        assert!(found.results.is_empty(), "{mode:?}");
    }
    assert_eq!((hits(&a).await, hits(&o).await), (0, 0));
}

#[tokio::test]
async fn disabled_source_skipped_with_notice() {
    let (a, o) = (arxiv().await, openalex().await);
    let (engine, _dir) = engine(|c| {
        bases(c, &[("arxiv", &a), ("openalex", &o)]);
        c.specialists.openalex = false;
    })
    .await;

    let found = engine
        .search(
            SearchRequest::new("rust", Mode::Live, 10).with_filters(&category(Category::Papers)),
        )
        .await
        .unwrap();

    assert_eq!((hits(&a).await, hits(&o).await), (1, 0));
    assert_eq!(
        found.notices,
        vec!["openalex: disabled in [specialists]".to_owned()]
    );
}

#[tokio::test]
async fn specialists_disabled_as_a_whole() {
    let a = arxiv().await;
    let (engine, _dir) = engine(|c| {
        bases(c, &[("arxiv", &a)]);
        c.specialists.enabled = false;
    })
    .await;

    let found = engine
        .search(
            SearchRequest::new("rust", Mode::Live, 10).with_filters(&category(Category::Papers)),
        )
        .await
        .unwrap();

    assert_eq!(hits(&a).await, 0);
    assert!(found.results.is_empty());
    assert!(
        found
            .notices
            .contains(&"arxiv: disabled in [specialists]".to_owned()),
        "{:?}",
        found.notices
    );
}

#[tokio::test]
async fn specialist_redirect_is_not_followed() {
    let target = MockServer::start().await;
    let a = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", format!("{}/steal", target.uri())),
        )
        .mount(&a)
        .await;
    let (engine, _dir) = engine(|c| bases(c, &[("arxiv", &a)])).await;
    let f = SearchFilters {
        sources: vec![SourceName::Arxiv],
        ..SearchFilters::default()
    };

    let found = engine
        .search(SearchRequest::new("rust", Mode::Live, 10).with_filters(&f))
        .await
        .unwrap();

    assert_eq!(hits(&target).await, 0);
    assert!(found.results.is_empty());
    assert_eq!(found.notices, vec!["arxiv: HTTP status 302".to_owned()]);
}

#[tokio::test]
async fn provider_and_specialists_run_together() {
    let searx = MockServer::start().await;
    mount_searxng(&searx, RUST_RESULTS).await;
    let h = hackernews().await;
    let (engine, _dir) = engine(|c| {
        bases(c, &[("hackernews", &h)]);
        c.providers = vec![ProviderConfig::Searxng {
            base_url: searx.uri(),
        }];
    })
    .await;

    let found = engine
        .search(SearchRequest::new("rust", Mode::Live, 20).with_filters(&category(Category::News)))
        .await
        .unwrap();

    let urls = urls(&found);
    assert!(urls.contains(&HN_URL.to_owned()), "{urls:?}");
    assert!(urls.len() > 2, "{urls:?}");
}

#[tokio::test]
async fn web_search_tool_sources_round_trip() {
    let (a, h) = (arxiv().await, hackernews().await);
    let (engine, _dir) = engine(|c| bases(c, &[("arxiv", &a), ("hackernews", &h)])).await;

    let out = call_tool(
        &engine,
        "web_search",
        json!({"query": "rust", "mode": "live", "sources": ["hackernews", "hackernews"]}),
    )
    .await
    .unwrap();

    assert_eq!((hits(&a).await, hits(&h).await), (0, 1));
    let results = out.structured["results"].as_array().unwrap();
    assert!(results.iter().any(|r| r["url"] == HN_URL));

    for bad in [
        json!(["bing"]),
        json!([
            "arxiv",
            "openalex",
            "github",
            "hackernews",
            "wikipedia",
            "stackexchange",
            "arxiv"
        ]),
    ] {
        let err = call_tool(&engine, "web_search", json!({"query": "x", "sources": bad})).await;
        assert!(matches!(err, Err(ToolError::InvalidArgs(_))), "{err:?}");
    }
}

#[test]
fn web_search_spec_lists_sources() {
    let spec = furrowly_core::tools::tool_specs()
        .into_iter()
        .find(|s| s.name == "web_search")
        .unwrap();
    let sources = &spec.input_schema["properties"]["sources"];
    assert!(sources.is_object(), "{sources}");
    assert!(spec.description.contains("sources"));
    // The six names appear as enum values somewhere in the schema.
    let schema = spec.input_schema.to_string();
    for name in [
        "arxiv",
        "openalex",
        "github",
        "hackernews",
        "wikipedia",
        "stackexchange",
    ] {
        assert!(schema.contains(&format!("\"{name}\"")), "{name}: {schema}");
    }
}

#[tokio::test]
async fn unknown_source_name_error_names_the_variant() {
    let (engine, _dir) = engine(|_| {}).await;
    let err = call_tool(
        &engine,
        "web_search",
        json!({"query": "x", "sources": ["bing"]}),
    )
    .await;
    match err {
        Err(ToolError::InvalidArgs(text)) => assert!(text.contains("unknown variant"), "{text}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn wikipedia_without_contact_surfaces_its_note_and_sends_nothing() {
    let w = mock("/w/api.php", 200, "{}", "application/json").await;
    let (engine, _dir) = engine(|c| bases(c, &[("wikipedia", &w)])).await;
    let f = SearchFilters {
        sources: vec![SourceName::Wikipedia],
        ..SearchFilters::default()
    };

    let found = engine
        .search(SearchRequest::new("rust", Mode::Live, 10).with_filters(&f))
        .await
        .unwrap();

    assert_eq!(hits(&w).await, 0);
    assert!(found.results.is_empty());
    assert_eq!(found.notices.len(), 1, "{:?}", found.notices);
    assert!(found.notices[0].starts_with("wikipedia: set specialists.contact"));
}

/// An address nothing listens on.
async fn closed_base() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    base
}

#[tokio::test]
async fn failing_specialist_and_failing_chain_is_offline() {
    let dead = closed_base().await;
    let (engine, _dir) = engine(|c| {
        c.specialists
            .bases
            .insert("hackernews".to_owned(), dead.clone());
        c.providers = vec![ProviderConfig::Searxng { base_url: dead }];
    })
    .await;

    let found = engine
        .search(SearchRequest::new("rust", Mode::Live, 10).with_filters(&category(Category::News)))
        .await
        .unwrap();

    assert!(found.offline, "{:?}", found.notices);
    assert!(found.notices.iter().any(|n| n.starts_with("hackernews: ")));
}

#[tokio::test]
async fn a_specialist_that_answers_keeps_a_failing_chain_online() {
    let dead = closed_base().await;
    let h = mock("/api/v1/search", 200, r#"{"hits": []}"#, "application/json").await;
    let (engine, _dir) = engine(|c| {
        bases(c, &[("hackernews", &h)]);
        c.providers = vec![ProviderConfig::Searxng { base_url: dead }];
    })
    .await;

    let found = engine
        .search(SearchRequest::new("rust", Mode::Live, 10).with_filters(&category(Category::News)))
        .await
        .unwrap();

    assert!(!found.offline, "{:?}", found.notices);
}

#[tokio::test]
async fn parked_specialist_does_not_hold_the_search() {
    let a = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "60"))
        .mount(&a)
        .await;
    let (engine, _dir) = engine(|c| bases(c, &[("arxiv", &a)])).await;
    let f = SearchFilters {
        sources: vec![SourceName::Arxiv],
        ..SearchFilters::default()
    };
    // The first call hits the limit and parks the gate for 60 s.
    engine
        .search(SearchRequest::new("rust", Mode::Live, 10).with_filters(&f))
        .await
        .unwrap();

    let started = std::time::Instant::now();
    let found = engine
        .search(SearchRequest::new("rust", Mode::Live, 10).with_filters(&f))
        .await
        .unwrap();

    assert!(
        started.elapsed() < Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    assert_eq!(hits(&a).await, 1);
    assert!(
        found.notices[0].starts_with("arxiv: rate limited, retry after "),
        "{:?}",
        found.notices
    );
}

#[tokio::test]
async fn hybrid_dedupes_a_specialist_hit_against_the_local_page() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/ownership"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                "<html><head><title>Rust ownership guide</title></head><body><article>\
             <h1>Rust ownership guide</h1><p>Ownership is the central idea of Rust. Every \
             value has a single owner, and the borrow checker verifies these rules at \
             compile time so programs avoid data races.</p></article></body></html>"
                    .as_bytes()
                    .to_vec(),
                "text/html; charset=utf-8",
            ),
        )
        .mount(&site)
        .await;
    let page = format!("{}/ownership", site.uri());
    let body = json!({"hits": [{
        "objectID": "1", "title": "Rust ownership guide", "url": page,
        "points": 5, "num_comments": 1, "created_at_i": 1767225600
    }]})
    .to_string();
    let h = mock("/api/v1/search", 200, &body, "application/json").await;
    let (engine, _dir) = engine(|c| bases(c, &[("hackernews", &h)])).await;
    engine.index_url(&page).await.unwrap();

    let found = engine
        .search(
            SearchRequest::new("borrow checker", Mode::Hybrid, 10)
                .with_filters(&category(Category::News)),
        )
        .await
        .unwrap();

    assert_eq!(hits(&h).await, 1);
    assert_eq!(urls(&found), vec![page], "{:?}", found.notices);
}

#[tokio::test]
async fn unreadable_credentials_give_one_notice_and_run_keyless() {
    let (a, o) = (arxiv().await, openalex().await);
    let (engine, dir) = engine(|c| bases(c, &[("arxiv", &a), ("openalex", &o)])).await;
    let bad = dir.path().join("bad.toml");
    std::fs::write(&bad, "openalex_api_key = [oops").unwrap();
    let engine = engine.with_secrets_file(bad);

    let found = engine
        .search(
            SearchRequest::new("rust", Mode::Live, 10).with_filters(&category(Category::Papers)),
        )
        .await
        .unwrap();

    assert_eq!(
        found.notices,
        vec!["github/openalex credentials unreadable, using no key".to_owned()]
    );
    assert!(urls(&found).contains(&ARXIV_URL.to_owned()));
    let sent = o.received_requests().await.unwrap();
    assert!(sent[0].url.query_pairs().all(|(k, _)| k != "api_key"));
}
