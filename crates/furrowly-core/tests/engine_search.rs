//! Engine search: block rules, personalized ranking, offline mode, coverage and discovery.
//! Wiremock DuckDuckGo and local sites, in-process workers and a `ManualClock`.

use std::sync::Arc;
use std::time::Duration;

use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineOptions, Mode};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::merge::Origin;
use furrowly_core::prefs::RuleAction;
use furrowly_core::schedule::{ManualClock, priority};
use furrowly_core::store::DocSource;
use furrowly_core::urlnorm::Url;
use furrowly_core::worker::Isolation;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const DDG_RESULTS: &str = include_str!("fixtures/ddg/results.html");
const OFFLINE_NOTICE: &str = "Offline: showing cached results only.";
const NOW: i64 = 1_700_000_000;
const DAY: i64 = 86_400;

struct Env {
    engine: Engine,
    dir: TempDir,
    clock: Arc<ManualClock>,
}

impl Env {
    /// `ddg_base` replaces the DuckDuckGo endpoint (wiremock or a closed port).
    async fn new(ddg_base: &str, tweak: impl FnOnce(&mut Config)) -> Env {
        let dir = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: dir.path().to_path_buf(),
            ddg_min_interval_secs: 0,
            ..Config::default()
        };
        tweak(&mut config);
        let clock = Arc::new(ManualClock::new(NOW));
        let engine = Engine::open_with_options(
            config,
            EngineOptions {
                limits: FetchLimits {
                    allow_private: true,
                    timeout: Duration::from_secs(5),
                    ..FetchLimits::default()
                },
                provider_base_override: Some(Url::parse(&format!("{ddg_base}/html/")).unwrap()),
                isolation: Isolation::InProcess,
                clock: clock.clone(),
                ..EngineOptions::default()
            },
        )
        .await
        .unwrap();
        Env { engine, dir, clock }
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.path().join("furrowly.db")).unwrap()
    }

    async fn index(&self, url: &str) {
        self.engine.index_url(url).await.unwrap();
    }
}

/// A DuckDuckGo mock that answers every query with the fixture's ten results.
async fn ddg() -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/html/"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(DDG_RESULTS.as_bytes().to_vec(), "text/html; charset=utf-8"),
        )
        .mount(&server)
        .await;
    server
}

fn article(title: &str, text: &str) -> String {
    format!(
        "<html><head><title>{title}</title></head><body><article><h1>{title}</h1>\
         <p>{text} This paragraph explains the topic in enough words for extraction to keep \
         it as the main content of the page, with a second sentence for good measure.</p>\
         </article></body></html>"
    )
}

/// One wiremock site serving `body` at `/page`; returns it with the page URL.
async fn site(body: &str) -> (MockServer, String) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(body.as_bytes().to_vec(), "text/html; charset=utf-8"),
        )
        .mount(&server)
        .await;
    let url = format!("{}/page", server.uri());
    (server, url)
}

fn urls(response: &furrowly_core::engine::SearchResponse) -> Vec<String> {
    response
        .results
        .iter()
        .map(|r| r.url.as_str().to_owned())
        .collect()
}

fn access_count(env: &Env, url: &str) -> i64 {
    env.db()
        .query_row(
            "SELECT access_count FROM documents WHERE url = ?1",
            [url],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn blocked_domain_hidden_from_live_and_local() {
    let (_site, url) = site(&article(
        "Rust ownership guide",
        "Ownership and the borrow checker explained.",
    ))
    .await;
    let ddg = ddg().await;
    let env = Env::new(&ddg.uri(), |_| {}).await;
    env.index(&url).await;
    let local_url = Url::parse(&url).unwrap().as_str().to_owned();

    // Baseline: both the live Wikipedia result and the local page are visible.
    let before = env
        .engine
        .search("rust ownership", Mode::Hybrid, 10)
        .await
        .unwrap();
    assert!(urls(&before).iter().any(|u| u.contains("en.wikipedia.org")));
    assert!(urls(&before).contains(&local_url));
    assert!(
        !env.engine
            .search_passages("borrow checker", 1000, 5)
            .await
            .unwrap()
            .is_empty()
    );
    let touched = access_count(&env, &local_url);

    env.engine
        .set_rule("en.wikipedia.org", RuleAction::Block)
        .await
        .unwrap();
    env.engine
        .set_rule("127.0.0.1", RuleAction::Block)
        .await
        .unwrap();

    let after = env
        .engine
        .search("rust ownership", Mode::Hybrid, 3)
        .await
        .unwrap();
    assert!(
        urls(&after)
            .iter()
            .all(|u| !u.contains("en.wikipedia.org") && u != &local_url),
        "{:?}",
        urls(&after)
    );
    // Blocking must not shrink the page: enough unblocked live results remain.
    assert_eq!(after.results.len(), 3);
    // Every path hides the blocked host, and blocked docs are not touched.
    assert!(
        env.engine
            .search("rust ownership", Mode::Local, 10)
            .await
            .unwrap()
            .results
            .is_empty()
    );
    assert!(
        env.engine
            .search_passages("borrow checker", 1000, 5)
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(access_count(&env, &local_url), touched);
}

#[tokio::test]
async fn boost_moves_result_up() {
    let ddg = ddg().await;
    let env = Env::new(&ddg.uri(), |_| {}).await;
    let baseline = env.engine.search("rust", Mode::Live, 10).await.unwrap();
    let base = urls(&baseline);
    assert!(base[0].contains("rust-lang.org"), "{base:?}");
    let wiki = base
        .iter()
        .position(|u| u.contains("en.wikipedia.org"))
        .unwrap();
    assert!(wiki > 0);

    env.engine
        .set_rule("en.wikipedia.org", RuleAction::Boost)
        .await
        .unwrap();
    let boosted = urls(&env.engine.search("rust", Mode::Live, 10).await.unwrap());
    let moved = boosted
        .iter()
        .position(|u| u.contains("en.wikipedia.org"))
        .unwrap();
    assert!(moved < wiki, "{boosted:?} vs {base:?}");
    assert_ne!(boosted, base);
}

#[tokio::test]
async fn offline_sets_flag_notice_and_coverage() {
    let (_site, url) = site(&article("Okapi field guide", "The okapi lives in forests.")).await;
    // A port nothing listens on: connecting fails with a network error.
    let closed = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let env = Env::new(&format!("http://127.0.0.1:{closed}"), |_| {}).await;
    env.index(&url).await;

    let found = env.engine.search("okapi", Mode::Hybrid, 10).await.unwrap();
    assert!(found.offline);
    assert!(found.notices.iter().any(|n| n == OFFLINE_NOTICE));
    assert_eq!(found.results.len(), 1);
    assert_eq!(found.results[0].origin, Origin::Local);
    assert!(found.coverage.local_matches > 0);

    // Local-only searches never touch the network, so they are not "offline".
    let local = env.engine.search("okapi", Mode::Local, 10).await.unwrap();
    assert!(!local.offline);
    assert!(!local.notices.iter().any(|n| n == OFFLINE_NOTICE));
}

#[tokio::test]
async fn a_non_network_failure_is_not_offline() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/html/"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    let env = Env::new(&server.uri(), |_| {}).await;
    let found = env.engine.search("okapi", Mode::Hybrid, 10).await.unwrap();
    assert!(!found.offline);
    assert!(!found.notices.iter().any(|n| n == OFFLINE_NOTICE));
}

#[tokio::test]
async fn coverage_counts_and_ages() {
    let ddg = ddg().await;
    let env = Env::new(&ddg.uri(), |_| {}).await;
    let (_a, url_a) = site(&article("Okapi one", "The okapi first page.")).await;
    let (_b, url_b) = site(&article("Okapi two", "The okapi second page.")).await;
    let (_c, url_c) = site(&article("Unrelated", "Nothing about that animal here.")).await;
    env.index(&url_a).await;
    env.clock.advance(3 * DAY);
    env.index(&url_b).await;
    env.index(&url_c).await;
    // Page A was fetched 8 days ago (weekly refresh: stale); page B 5 days ago.
    env.clock.advance(5 * DAY);

    let found = env.engine.search("okapi", Mode::Local, 10).await.unwrap();
    assert_eq!(found.results.len(), 2);
    let c = &found.coverage;
    assert_eq!(c.local_matches, 2);
    assert_eq!(c.index_documents, 3);
    assert_eq!(c.oldest_fetched_at, Some(NOW));
    assert_eq!(c.newest_fetched_at, Some(NOW + 3 * DAY));
    assert_eq!(c.stale_results, 1);

    // No local hit: no ages, nothing stale, but the index size is still reported.
    let none = env.engine.search("zzzzqq", Mode::Local, 10).await.unwrap();
    assert_eq!(none.coverage.local_matches, 0);
    assert_eq!(none.coverage.index_documents, 3);
    assert_eq!(none.coverage.newest_fetched_at, None);
    assert_eq!(none.coverage.oldest_fetched_at, None);
    assert_eq!(none.coverage.stale_results, 0);
}

async fn queued(env: &Env) -> Vec<furrowly_core::frontier::QueuedUrl> {
    env.engine.crawl_queue(50).await.unwrap()
}

#[tokio::test]
async fn discover_from_search_enqueues_top3_when_enabled() {
    let ddg = ddg().await;
    let env = Env::new(&ddg.uri(), |c| c.crawl.discover_from_search = true).await;
    let found = env.engine.search("rust", Mode::Hybrid, 10).await.unwrap();
    let live = urls(&found);
    assert!(live.len() >= 3);

    let queue = queued(&env).await;
    assert_eq!(queue.len(), 3, "{queue:?}");
    for entry in &queue {
        assert_eq!(entry.priority, priority::SEARCH);
        assert_eq!(entry.source, DocSource::SearchResult);
    }
    let mut queued_urls: Vec<_> = queue.iter().map(|q| q.url.as_str().to_owned()).collect();
    queued_urls.sort();
    let mut top3 = live[..3].to_vec();
    top3.sort();
    assert_eq!(queued_urls, top3);
    // Enqueued, not fetched.
    assert_eq!(env.engine.status().await.unwrap().documents, 0);

    // Local-only searches discover nothing new.
    let before = queued(&env).await.len();
    env.engine.search("rust", Mode::Local, 10).await.unwrap();
    assert_eq!(queued(&env).await.len(), before);
}

#[tokio::test]
async fn discover_off_by_default() {
    let ddg = ddg().await;
    let env = Env::new(&ddg.uri(), |_| {}).await;
    env.engine.search("rust", Mode::Hybrid, 10).await.unwrap();
    assert!(queued(&env).await.is_empty());
}

#[tokio::test]
async fn discovery_respects_block_rules() {
    let ddg = ddg().await;
    let env = Env::new(&ddg.uri(), |c| c.crawl.discover_from_search = true).await;
    env.engine
        .set_rule("rust-lang.org", RuleAction::Block)
        .await
        .unwrap();
    env.engine.search("rust", Mode::Live, 10).await.unwrap();
    let queue = queued(&env).await;
    assert!(!queue.is_empty());
    assert!(
        queue
            .iter()
            .all(|q| !q.url.as_str().contains("rust-lang.org"))
    );
}

#[tokio::test]
async fn personalize_off_keeps_recency_but_not_access_counts() {
    for (personalize, expected) in [(true, 1), (false, 0)] {
        let ddg = ddg().await;
        let env = Env::new(&ddg.uri(), |c| c.ranking.personalize = personalize).await;
        let (_site, url) = site(&article("Okapi guide", "The okapi lives in forests.")).await;
        env.index(&url).await;
        let url = Url::parse(&url).unwrap().as_str().to_owned();
        // Upserts stamp last_accessed; rewind so the touch is provable.
        env.db()
            .execute("UPDATE documents SET last_accessed = 0", [])
            .unwrap();

        let found = env.engine.search("okapi", Mode::Local, 10).await.unwrap();
        assert_eq!(found.results.len(), 1);
        env.engine.search_passages("okapi", 1000, 5).await.unwrap();
        let (count, accessed): (i64, i64) = env
            .db()
            .query_row(
                "SELECT access_count, last_accessed FROM documents WHERE url = ?1",
                [&url],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        // Two touching calls (docs and passages) bump once each when personalizing.
        assert_eq!(count, expected * 2, "personalize={personalize}");
        assert!(accessed > 0, "last_accessed still updated for LRU");
    }
}
