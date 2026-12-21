//! Filtered engine search: domains, dates, language, category and unapplied-filter notices.
//! Wiremock SearXNG providers, wiremock sites, a temp data dir.

use std::time::Duration;

use chrono::NaiveDate;
use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::crawler::RunMode;
use furrowly_core::engine::{Engine, EngineError, Mode, SearchRequest, SearchResponse};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::filters::{Category, FilterError, SearchFilters};
use furrowly_testkit::{RUST_RESULTS, mount_searxng};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

struct Env {
    engine: Engine,
    dir: TempDir,
}

impl Env {
    /// `live_base` is the SearXNG provider's base URL.
    async fn new(live_base: &str, tweak: impl FnOnce(&mut Config)) -> Env {
        let dir = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: dir.path().to_path_buf(),
            providers: vec![ProviderConfig::Searxng {
                base_url: live_base.to_owned(),
            }],
            ..Config::default()
        };
        tweak(&mut config);
        let limits = FetchLimits {
            allow_private: true,
            timeout: Duration::from_secs(5),
            ..FetchLimits::default()
        };
        let engine = Engine::open_with(config, limits).await.unwrap();
        Env { engine, dir }
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.path().join("furrowly.db")).unwrap()
    }
}

/// A SearXNG mock answering every search with the same ten "rust" results.
async fn live() -> MockServer {
    let server = MockServer::start().await;
    mount_searxng(&server, RUST_RESULTS).await;
    server
}

/// A SearXNG mock answering every search with `results` (url, title).
async fn searxng(results: &[(&str, &str)]) -> MockServer {
    let rows: Vec<String> = results
        .iter()
        .map(|(url, title)| {
            format!(r#"{{"url":"{url}","title":"{title}","content":"{title} about ownership"}}"#)
        })
        .collect();
    let body = format!(r#"{{"results":[{}]}}"#, rows.join(","));
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
        .mount(&server)
        .await;
    server
}

fn page(head: &str, title: &str) -> String {
    format!(
        "<html><head><title>{title}</title>{head}</head><body><article><h1>{title}</h1>\
         <p>Ownership notes for {title}. This paragraph explains the topic in enough words for \
         extraction to keep it as the main content of the page, with a second sentence for \
         good measure.</p></article></body></html>"
    )
}

async fn site(pages: &[(&str, String)]) -> MockServer {
    let server = MockServer::start().await;
    for (at, body) in pages {
        Mock::given(method("GET"))
            .and(path(*at))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(body.as_bytes().to_vec(), "text/html; charset=utf-8"),
            )
            .mount(&server)
            .await;
    }
    server
}

fn urls(response: &SearchResponse) -> Vec<String> {
    response
        .results
        .iter()
        .map(|r| r.url.as_str().to_owned())
        .collect()
}

fn hosts(response: &SearchResponse) -> Vec<String> {
    response
        .results
        .iter()
        .map(|r| r.url.host_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn default_filters_match_phase1_search() {
    let site = site(&[("/page", page("", "Rust ownership guide"))]).await;
    let live = live().await;
    let env = Env::new(&live.uri(), |_| {}).await;
    env.engine
        .index_url(&format!("{}/page", site.uri()))
        .await
        .unwrap();

    let plain = env
        .engine
        .search(SearchRequest::new("rust ownership", Mode::Hybrid, 10))
        .await
        .unwrap();
    let filtered = env
        .engine
        .search(
            SearchRequest::new("rust ownership", Mode::Hybrid, 10)
                .with_filters(&SearchFilters::default()),
        )
        .await
        .unwrap();

    assert!(plain.results.len() > 3, "{:?}", urls(&plain));
    assert!(urls(&plain).iter().any(|u| u.contains("wikipedia")));
    assert!(urls(&plain).iter().any(|u| u.contains("/page")));
    assert_eq!(plain.results, filtered.results);
    assert_eq!(plain.notices, filtered.notices);
    assert!(plain.notices.is_empty(), "{:?}", plain.notices);
}

#[tokio::test]
async fn include_domain_filters_live_and_local() {
    let site = site(&[("/page", page("", "Rust ownership guide"))]).await;
    let live = live().await;
    let env = Env::new(&live.uri(), |_| {}).await;
    env.engine
        .index_url(&format!("{}/page", site.uri()))
        .await
        .unwrap();

    let wiki = SearchFilters {
        include_domains: vec!["wikipedia.org".into()],
        ..SearchFilters::default()
    };
    let found = env
        .engine
        .search(SearchRequest::new("rust ownership", Mode::Hybrid, 10).with_filters(&wiki))
        .await
        .unwrap();
    assert!(!found.results.is_empty());
    assert!(
        hosts(&found).iter().all(|h| h.ends_with("wikipedia.org")),
        "{:?}",
        hosts(&found)
    );

    // The host column carries the port of a loopback test site; give the page a real host.
    env.db()
        .execute("UPDATE documents SET host = 'docs.example.org'", [])
        .unwrap();
    for (domain, count) in [("example.org", 1), ("other.org", 0)] {
        let filters = SearchFilters {
            include_domains: vec![domain.into()],
            ..SearchFilters::default()
        };
        let found = env
            .engine
            .search(SearchRequest::new("rust ownership", Mode::Local, 10).with_filters(&filters))
            .await
            .unwrap();
        assert_eq!(found.results.len(), count, "{domain}");
    }

    let exclude = SearchFilters {
        exclude_domains: vec!["wikipedia.org".into()],
        ..SearchFilters::default()
    };
    let found = env
        .engine
        .search(SearchRequest::new("rust ownership", Mode::Hybrid, 10).with_filters(&exclude))
        .await
        .unwrap();
    assert!(!found.results.is_empty());
    assert!(hosts(&found).iter().all(|h| !h.ends_with("wikipedia.org")));
}

#[tokio::test]
async fn unapplied_filter_produces_notice() {
    let live = live().await;
    let env = Env::new(&live.uri(), |_| {}).await;
    // SearXNG takes a country only alongside a language.
    let filters = SearchFilters {
        country: Some("DE".into()),
        ..SearchFilters::default()
    };
    let found = env
        .engine
        .search(SearchRequest::new("rust", Mode::Live, 5).with_filters(&filters))
        .await
        .unwrap();
    assert!(!found.results.is_empty());
    assert_eq!(
        found.notices,
        ["searxng: country filter not supported; results may not match it"]
    );
}

#[tokio::test]
async fn local_mode_date_filter_needs_published() {
    let dated = page(
        r#"<meta property="article:published_time" content="2023-04-05T00:00:00Z">"#,
        "Dated ownership note",
    );
    let undated = page("", "Undated ownership note");
    let site = site(&[("/dated", dated), ("/undated", undated)]).await;
    let live = live().await;
    let env = Env::new(&live.uri(), |_| {}).await;
    for at in ["dated", "undated"] {
        env.engine
            .index_url(&format!("{}/{at}", site.uri()))
            .await
            .unwrap();
    }

    let unfiltered = env
        .engine
        .search(SearchRequest::new("ownership", Mode::Local, 10))
        .await
        .unwrap();
    assert_eq!(unfiltered.results.len(), 2);

    let filters = SearchFilters {
        date_from: NaiveDate::from_ymd_opt(2023, 1, 1),
        date_to: NaiveDate::from_ymd_opt(2023, 12, 31),
        ..SearchFilters::default()
    };
    let found = env
        .engine
        .search(SearchRequest::new("ownership", Mode::Local, 10).with_filters(&filters))
        .await
        .unwrap();
    assert_eq!(found.results.len(), 1);
    assert!(found.results[0].url.path().ends_with("/dated"));
    assert_eq!(found.results[0].published_at, Some(1_680_652_800));
}

#[tokio::test]
async fn papers_category_boosts_arxiv() {
    let searx = searxng(&[
        ("https://blog.example.org/post", "Blog post"),
        ("https://arxiv.org/abs/1234.5678", "Arxiv paper"),
    ])
    .await;
    let idle = MockServer::start().await;
    let base = searx.uri();
    let env = Env::new(&idle.uri(), move |c| {
        c.providers = vec![ProviderConfig::Searxng { base_url: base }];
        // This test is about the provider's own ranking boost; the papers category would
        // otherwise also query the real arXiv and OpenAlex endpoints.
        c.specialists.enabled = false;
    })
    .await;

    let plain = env
        .engine
        .search(SearchRequest::new("ownership", Mode::Live, 5))
        .await
        .unwrap();
    assert_eq!(hosts(&plain)[0], "blog.example.org");

    let filters = SearchFilters {
        category: Some(Category::Papers),
        ..SearchFilters::default()
    };
    let found = env
        .engine
        .search(SearchRequest::new("ownership", Mode::Live, 5).with_filters(&filters))
        .await
        .unwrap();
    assert_eq!(hosts(&found)[0], "arxiv.org");
    // Only the "specialist disabled" notices: nothing about the provider or the filter.
    assert!(
        found
            .notices
            .iter()
            .all(|n| n.ends_with("disabled in [specialists]")),
        "{:?}",
        found.notices
    );
}

#[tokio::test]
async fn invalid_filter_is_error() {
    let live = live().await;
    let env = Env::new(&live.uri(), |_| {}).await;
    let filters = SearchFilters {
        recency_days: Some(7),
        date_from: NaiveDate::from_ymd_opt(2023, 1, 1),
        ..SearchFilters::default()
    };
    let result = env
        .engine
        .search(SearchRequest::new("rust", Mode::Hybrid, 5).with_filters(&filters))
        .await;
    assert!(matches!(
        result,
        Err(EngineError::InvalidFilter(FilterError::RecencyAndRange))
    ));
}

const META_PAGE: &str = r#"<html lang="DE"><head><title>Meta page</title>
<meta property="article:published_time" content="2023-04-05T00:00:00Z"></head>
<body><article><h1>Meta page</h1><p>Ownership notes with metadata. This paragraph explains the
topic in enough words for extraction to keep it as the main content of the page, with a second
sentence for good measure.</p></article></body></html>"#;

#[tokio::test]
async fn index_paths_store_lang_and_published_at() {
    let site = site(&[("/page", META_PAGE.to_owned())]).await;
    let live = live().await;
    let env = Env::new(&live.uri(), |_| {}).await;
    env.engine
        .index_url(&format!("{}/page", site.uri()))
        .await
        .unwrap();
    let row: (Option<String>, Option<i64>) = env
        .db()
        .query_row("SELECT lang, published_at FROM documents", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!(row, (Some("de".to_owned()), Some(1_680_652_800)));

    // The crawler's store path records them too.
    let crawled = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(
                META_PAGE
                    .replace("Meta page", "Crawled page")
                    .replace("Ownership notes", "Crawler notes")
                    .into_bytes(),
                "text/html; charset=utf-8",
            ),
        )
        .mount(&crawled)
        .await;
    env.engine
        .index_domain(&crawled.uri(), Some(1), Some(0))
        .await
        .unwrap();
    env.engine
        .crawl(RunMode::Foreground {
            wait_for_due: false,
            max_pages: None,
        })
        .await
        .unwrap();
    let crawled_rows: i64 = env
        .db()
        .query_row(
            "SELECT count(*) FROM documents WHERE lang = 'de' AND published_at = 1680652800",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(crawled_rows, 2);
}
