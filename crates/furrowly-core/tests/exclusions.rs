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
    for input in ["", " ", "http://", "user@example.com"] {
        assert!(store.add_excluded_domain(input, 1).is_err(), "{input:?}");
    }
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
    use furrowly_core::engine::{Engine, Mode};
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
            .search("unicorn", Mode::Local, 10)
            .await
            .unwrap()
            .results
            .len(),
        3
    );
    engine.add_excluded_domain("allowed.example").await.unwrap();
    let results = engine
        .search("unicorn", Mode::Local, 10)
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
            .search("unicorn", Mode::Local, 10)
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
    let opts = FetchOptions {
        crawl_prefs: Some(Arc::new(store.load_prefs(true).unwrap())),
        ..FetchOptions::default()
    };
    let fetcher = Fetcher::new(FetchLimits {
        allow_private: true,
        ..FetchLimits::default()
    })
    .unwrap();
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
