use furrowly_core::store::Store;

mod common;

#[tokio::test]
async fn monitor_creation_refuses_excluded_domains_until_removed() {
    use furrowly_core::config::Config;
    use furrowly_core::engine::{Engine, EngineError};
    use furrowly_core::monitor::store::{MonitorSpec, Owner};
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    })
    .await
    .unwrap();
    let page = |url: &str| -> MonitorSpec {
        serde_json::from_value(serde_json::json!({"url": url})).unwrap()
    };
    engine
        .add_monitor(page("https://allowed.example/page"), None)
        .await
        .unwrap();
    engine
        .add_excluded_domain("excluded.example")
        .await
        .unwrap();
    for host in ["excluded.example", "sub.excluded.example"] {
        let result = engine
            .add_monitor(page(&format!("https://{host}/page")), None)
            .await;
        assert!(matches!(result, Err(EngineError::Refused(_))), "{result:?}");
    }
    assert_eq!(engine.monitors(Owner::All).await.unwrap().len(), 1);
    engine
        .remove_excluded_domain("excluded.example")
        .await
        .unwrap();
    engine
        .add_monitor(page("https://excluded.example/page"), None)
        .await
        .unwrap();
    assert_eq!(engine.monitors(Owner::All).await.unwrap().len(), 2);
}

#[test]
fn exclusions_round_trip_and_match_subdomains() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("index.db")).unwrap();
    assert_eq!(
        store.add_excluded_domain("Example.COM.", 1).unwrap(),
        "example.com"
    );
    let prefs = store.load_prefs(true).unwrap();
    assert!(prefs.is_blocked("sub.example.com"));
    assert!(!prefs.is_blocked("notexample.com"));
    assert_eq!(store.list_excluded_domains().unwrap(), vec!["example.com"]);
    assert!(store.remove_excluded_domain("EXAMPLE.com").unwrap());
    assert!(!store.load_prefs(true).unwrap().is_blocked("example.com"));
}

#[test]
fn invalid_exclusions_are_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("index.db")).unwrap();
    for input in [
        "",
        " ",
        "http://",
        "user@example.com",
        "*",
        "*.",
        "a.*.example.com",
        "foo*.example.com",
        "..example.com",
        "a..example.com",
        ".",
    ] {
        assert!(store.add_excluded_domain(input, 1).is_err(), "{input:?}");
    }
}

#[test]
fn wildcard_and_cookie_style_exclusions_cover_apex_and_subdomains() {
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("index.db")).unwrap();
    for input in [
        "*.bank.example",
        ".card.example",
        "https://*.loan.example/x",
    ] {
        store.add_excluded_domain(input, 1).unwrap();
    }
    assert_eq!(
        store.list_excluded_domains().unwrap(),
        vec!["bank.example", "card.example", "loan.example"]
    );
    let prefs = store.load_prefs(true).unwrap();
    for host in [
        "bank.example",
        "www.bank.example",
        "card.example",
        "a.b.card.example",
        "loan.example",
    ] {
        assert!(prefs.is_blocked(host), "{host}");
    }
    assert!(!prefs.is_blocked("notbank.example"));
}

#[test]
fn excluded_crawl_items_are_skipped() {
    use furrowly_core::frontier::{Candidate, EnqueueResult, FrontierCaps, SkipReason};
    use furrowly_core::store::DocSource;
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("index.db")).unwrap();
    store.add_excluded_domain("example.com", 1).unwrap();
    let prefs = store.load_prefs(true).unwrap();
    let item = Candidate {
        url: "https://sub.example.com/page".parse().unwrap(),
        priority: 1,
        source: DocSource::Bookmark,
        depth: 0,
        not_before: 0,
        title_hint: None,
    };
    assert_eq!(
        store
            .enqueue(&item, &prefs, &FrontierCaps::default(), 1)
            .unwrap(),
        EnqueueResult::Skipped(SkipReason::Blocked)
    );
}

#[tokio::test]
async fn excluded_domain_is_never_returned_and_removal_reallows() {
    use furrowly_core::config::Config;
    use furrowly_core::engine::{Engine, Mode, SearchRequest};
    let dir = tempfile::tempdir().unwrap();
    {
        let mut store = Store::open(&dir.path().join("furrowly.db")).unwrap();
        for host in [
            "allowed.example",
            "sub.allowed.example",
            "notallowed.example",
        ] {
            store
                .upsert(&common::doc(
                    &format!("https://{host}/page"),
                    "unicorn bread",
                ))
                .unwrap();
        }
    }
    let engine = Engine::open(Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    })
    .await
    .unwrap();
    assert_eq!(
        engine
            .search(SearchRequest::new("unicorn", Mode::Local, 10))
            .await
            .unwrap()
            .results
            .len(),
        3
    );
    engine.add_excluded_domain("allowed.example").await.unwrap();
    let results = engine
        .search(SearchRequest::new("unicorn", Mode::Local, 10))
        .await
        .unwrap()
        .results;
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].url.host_str(), Some("notallowed.example"));
    assert!(
        engine
            .remove_excluded_domain("allowed.example")
            .await
            .unwrap()
    );
    assert_eq!(
        engine
            .search(SearchRequest::new("unicorn", Mode::Local, 10))
            .await
            .unwrap()
            .results
            .len(),
        3
    );
}

#[tokio::test]
async fn excluded_domain_is_never_fetched_or_indexed() {
    use furrowly_core::config::Config;
    use furrowly_core::engine::{Engine, IndexOutcome};
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    })
    .await
    .unwrap();
    engine.add_excluded_domain("blocked.example").await.unwrap();
    assert!(
        matches!(engine.index_url("https://blocked.example/page").await.unwrap(),
        IndexOutcome::Skipped(reason) if reason == "excluded domain")
    );
}

#[tokio::test]
async fn redirect_to_excluded_is_refused_before_request() {
    use furrowly_core::fetch::{FetchError, FetchLimits, FetchOptions, Fetcher};
    use std::sync::Arc;
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    let server = MockServer::start().await;
    Mock::given(path("/start"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("Location", format!("{}/final", server.uri())),
        )
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let mut store = Store::open(&dir.path().join("index.db")).unwrap();
    store.add_excluded_domain("127.0.0.1", 1).unwrap();
    let prefs = store.load_prefs(true).unwrap();
    let fetcher = Fetcher::new(FetchLimits {
        allow_private: true,
        ..FetchLimits::default()
    })
    .unwrap();
    fetcher.set_exclusions(prefs.excluded.clone());
    let opts = FetchOptions {
        crawl_prefs: Some(Arc::new(prefs)),
        ..FetchOptions::default()
    };
    let start = format!("http://localhost:{}/start", server.address().port())
        .parse()
        .unwrap();
    assert!(matches!(
        fetcher.fetch_with(&start, &opts).await,
        Err(FetchError::Blocked(_))
    ));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.path(), "/start");
}

/// A server whose `/start` redirects to `localhost/final` (the same server), with the
/// `localhost` name excluded; `127.0.0.1` stays allowed.
async fn redirecting_site() -> wiremock::MockServer {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::path};
    let server = MockServer::start().await;
    let port = server.address().port();
    Mock::given(path("/start"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("Location", format!("http://localhost:{port}/final")),
        )
        .mount(&server)
        .await;
    Mock::given(path("/final"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("<html><body>secret</body></html>", "text/html"),
        )
        .mount(&server)
        .await;
    server
}

async fn assert_final_was_never_requested(server: &wiremock::MockServer) {
    let requests = server.received_requests().await.unwrap();
    assert!(
        requests.iter().any(|r| r.url.path() == "/start"),
        "the start URL was never requested: {requests:?}"
    );
    assert!(
        requests.iter().all(|r| r.url.path() != "/final"),
        "the excluded redirect target was requested"
    );
}

async fn engine_excluding(domain: &str) -> (furrowly_core::engine::Engine, tempfile::TempDir) {
    use furrowly_core::config::Config;
    use furrowly_core::engine::Engine;
    use furrowly_core::fetch::FetchLimits;
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    config.crawl.per_host_delay_ms = 0;
    let limits = FetchLimits {
        allow_private: true,
        ..FetchLimits::default()
    };
    let engine = Engine::open_with(config, limits).await.unwrap();
    engine.add_excluded_domain(domain).await.unwrap();
    (engine, dir)
}

#[tokio::test]
async fn shared_exclusions_guard_every_fetcher_client_and_removal_reallows() {
    use furrowly_core::fetch::{FetchError, FetchLimits, FetchOptions, Fetcher};
    let server = redirecting_site().await;
    let fetcher = Fetcher::new(FetchLimits {
        allow_private: true,
        ..FetchLimits::default()
    })
    .unwrap();
    fetcher.set_exclusions(vec!["localhost".into()]);
    let start: furrowly_core::urlnorm::Url =
        format!("http://127.0.0.1:{}/start", server.address().port())
            .parse()
            .unwrap();
    // No crawl_prefs here: the guard is on the clients themselves.
    assert!(matches!(
        fetcher.fetch_with(&start, &FetchOptions::default()).await,
        Err(FetchError::Blocked(_))
    ));
    assert!(matches!(
        fetcher.fetch_bytes(&start, 1 << 20).await,
        Err(FetchError::Blocked(_))
    ));
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|r| r.url.path() != "/final"),
        "the excluded redirect target was requested"
    );
    fetcher.set_exclusions(Vec::new());
    assert!(
        fetcher
            .fetch_with(&start, &FetchOptions::default())
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn index_url_never_requests_an_excluded_redirect_target() {
    let server = redirecting_site().await;
    let (engine, _dir) = engine_excluding("localhost").await;
    let url = format!("http://127.0.0.1:{}/start", server.address().port());
    assert!(engine.index_url(&url).await.is_err());
    assert_final_was_never_requested(&server).await;
}

#[tokio::test]
async fn scrape_never_requests_an_excluded_redirect_target() {
    use furrowly_core::scrape::{RenderMode, ScrapeOptions};
    let server = redirecting_site().await;
    let (engine, _dir) = engine_excluding("localhost").await;
    let url = format!("http://127.0.0.1:{}/start", server.address().port());
    let opts = ScrapeOptions {
        render: RenderMode::Never,
        ..ScrapeOptions::default()
    };
    assert!(engine.scrape(&url, &opts).await.is_err());
    assert_final_was_never_requested(&server).await;
}

#[tokio::test]
async fn map_site_refuses_an_excluded_seed_without_any_request() {
    use furrowly_core::map::MapOptions;
    let server = redirecting_site().await;
    let (engine, _dir) = engine_excluding("127.0.0.1").await;
    let seed = format!("http://127.0.0.1:{}/start", server.address().port());
    assert!(
        engine
            .map_site(&seed, &MapOptions::default())
            .await
            .is_err()
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn a_refused_excluded_scrape_writes_no_host_or_path_to_the_log() {
    use furrowly_core::config::Config;
    use furrowly_core::engine::{Engine, EngineError};
    use furrowly_core::observability::log_path;
    use furrowly_core::scrape::ScrapeOptions;
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    })
    .await
    .unwrap();
    engine
        .add_excluded_domain("secret-bank.example")
        .await
        .unwrap();
    let result = engine
        .scrape(
            "https://www.secret-bank.example/accounts/12345",
            &ScrapeOptions::default(),
        )
        .await;
    assert!(matches!(result, Err(EngineError::Refused(_))), "{result:?}");
    let log = std::fs::read_to_string(log_path(dir.path())).unwrap();
    assert!(
        log.contains("\"scrape\""),
        "the refusal is still counted: {log}"
    );
    for needle in ["secret-bank", "accounts", "12345"] {
        assert!(!log.contains(needle), "{needle} leaked into the log: {log}");
    }
}

/// A URL to an excluded host that is refused for another reason first (credentials in the
/// URL, refused before the exclusion check) still writes no host to the log: the decision is
/// the exclusion list's, not the error's wording.
#[tokio::test]
async fn an_excluded_host_refused_for_another_reason_writes_no_host_to_the_log() {
    use furrowly_core::config::Config;
    use furrowly_core::engine::Engine;
    use furrowly_core::observability::log_path;
    use furrowly_core::scrape::ScrapeOptions;
    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::open(Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    })
    .await
    .unwrap();
    engine
        .add_excluded_domain("secret-bank.example")
        .await
        .unwrap();
    let result = engine
        .scrape(
            "https://u:p@www.secret-bank.example/accounts/12345",
            &ScrapeOptions::default(),
        )
        .await;
    let error = result.unwrap_err().to_string();
    assert!(
        !error.contains("excluded domain"),
        "refused before the list: {error}"
    );
    let log = std::fs::read_to_string(log_path(dir.path())).unwrap();
    assert!(
        log.contains("\"scrape\""),
        "the refusal is still counted: {log}"
    );
    for needle in ["secret-bank", "accounts", "12345"] {
        assert!(!log.contains(needle), "{needle} leaked into the log: {log}");
    }
}
