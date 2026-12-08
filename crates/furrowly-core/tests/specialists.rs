//! Engine routing to specialist sources: category and explicit selection, notices, modes,
//! redirects. Wiremock servers stand in for each API through `[specialists].bases`.

use std::time::Duration;

use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::engine::{Engine, EngineOptions, Mode, NO_PROVIDER_NOTICE};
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
        .search_filtered(
            "rust ownership",
            Mode::Hybrid,
            10,
            &category(Category::Papers),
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
        .search_filtered("rust", Mode::Live, 10, &category(Category::News))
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
            .search_filtered("rust", Mode::Live, 10, &f)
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
        .search_filtered("rust", Mode::Live, 10, &f)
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
        .search_filtered("rust", Mode::Live, 10, &category(Category::Papers))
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
            .search_filtered("rust", mode, 10, &category(Category::Papers))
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
        .search_filtered("rust", Mode::Live, 10, &category(Category::Papers))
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
        .search_filtered("rust", Mode::Live, 10, &category(Category::Papers))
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
        .search_filtered("rust", Mode::Live, 10, &f)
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
        .search_filtered("rust", Mode::Live, 20, &category(Category::News))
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
}
