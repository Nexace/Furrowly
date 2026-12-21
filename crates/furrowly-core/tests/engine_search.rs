//! Engine search: block rules, personalized ranking, offline mode, coverage and discovery.
//! A wiremock SearXNG provider and local sites, in-process workers and a `ManualClock`.

use std::sync::Arc;
use std::time::Duration;

use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::engine::{Engine, EngineOptions, Mode, PassageSearchRequest, SearchRequest};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::merge::Origin;
use furrowly_core::prefs::RuleAction;
use furrowly_core::provider::searxng::REDIRECT_REFUSED;
use furrowly_core::schedule::{ManualClock, priority};
use furrowly_core::store::DocSource;
use furrowly_core::urlnorm::Url;
use furrowly_core::worker::Isolation;
use furrowly_testkit::{RUST_RESULTS, mount_searxng};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const OFFLINE_NOTICE: &str = "Offline: showing cached results only.";
const NOW: i64 = 1_700_000_000;
const DAY: i64 = 86_400;

struct Env {
    engine: Engine,
    dir: TempDir,
    clock: Arc<ManualClock>,
}

impl Env {
    /// `live_base` is the SearXNG provider's base URL (wiremock or a closed port).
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
        let clock = Arc::new(ManualClock::new(NOW));
        let engine = Engine::open_with_options(
            config,
            EngineOptions {
                limits: FetchLimits {
                    allow_private: true,
                    timeout: Duration::from_secs(5),
                    ..FetchLimits::default()
                },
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

/// A SearXNG mock that answers every query with the same ten results.
async fn live() -> MockServer {
    let server = MockServer::start().await;
    mount_searxng(&server, RUST_RESULTS).await;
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
    let live = live().await;
    let env = Env::new(&live.uri(), |_| {}).await;
    env.index(&url).await;
    let local_url = Url::parse(&url).unwrap().as_str().to_owned();

    // Baseline: both the live Wikipedia result and the local page are visible.
    let before = env
        .engine
        .search(SearchRequest::new("rust ownership", Mode::Hybrid, 10))
        .await
        .unwrap();
    assert!(urls(&before).iter().any(|u| u.contains("en.wikipedia.org")));
    assert!(urls(&before).contains(&local_url));
    assert!(
        !env.engine
            .search_passages(PassageSearchRequest::new("borrow checker", 1000, 5))
            .await
            .unwrap()
            .hits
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
        .search(SearchRequest::new("rust ownership", Mode::Hybrid, 3))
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
            .search(SearchRequest::new("rust ownership", Mode::Local, 10))
            .await
            .unwrap()
            .results
            .is_empty()
    );
    assert!(
        env.engine
            .search_passages(PassageSearchRequest::new("borrow checker", 1000, 5))
            .await
            .unwrap()
            .hits
            .is_empty()
    );
    assert_eq!(access_count(&env, &local_url), touched);
}

#[tokio::test]
async fn boost_moves_result_up() {
    let live = live().await;
    let env = Env::new(&live.uri(), |_| {}).await;
    let baseline = env
        .engine
        .search(SearchRequest::new("rust", Mode::Live, 10))
        .await
        .unwrap();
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
    let boosted = urls(
        &env.engine
            .search(SearchRequest::new("rust", Mode::Live, 10))
            .await
            .unwrap(),
    );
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

    let found = env
        .engine
        .search(SearchRequest::new("okapi", Mode::Hybrid, 10))
        .await
        .unwrap();
    assert!(found.offline);
    assert!(found.notices.iter().any(|n| n == OFFLINE_NOTICE));
    assert_eq!(found.results.len(), 1);
    assert_eq!(found.results[0].origin, Origin::Local);
    assert!(found.coverage.local_matches > 0);

    // Local-only searches never touch the network, so they are not "offline".
    let local = env
        .engine
        .search(SearchRequest::new("okapi", Mode::Local, 10))
        .await
        .unwrap();
    assert!(!local.offline);
    assert!(!local.notices.iter().any(|n| n == OFFLINE_NOTICE));
}

#[tokio::test]
async fn a_non_network_failure_is_not_offline() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    let env = Env::new(&server.uri(), |_| {}).await;
    let found = env
        .engine
        .search(SearchRequest::new("okapi", Mode::Hybrid, 10))
        .await
        .unwrap();
    assert!(!found.offline);
    assert!(!found.notices.iter().any(|n| n == OFFLINE_NOTICE));
}

/// A SearXNG that redirects off its configured origin is a configuration problem: the user
/// sees why (fixed text, no URL), and the search does not claim to be offline.
#[tokio::test]
async fn a_refused_searxng_redirect_is_named_and_not_offline() {
    let target = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&target)
        .await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", format!("{}/search", target.uri()).as_str()),
        )
        .mount(&server)
        .await;
    let env = Env::new(&server.uri(), |_| {}).await;
    let found = env
        .engine
        .search(SearchRequest::new("okapi", Mode::Hybrid, 10))
        .await
        .unwrap();

    assert!(!found.offline, "{:?}", found.notices);
    assert!(!found.notices.iter().any(|n| n == OFFLINE_NOTICE));
    let notice = found
        .notices
        .iter()
        .find(|n| n.starts_with("SearXNG: "))
        .expect("a SearXNG notice");
    assert_eq!(notice, &format!("SearXNG: {REDIRECT_REFUSED}"));
    assert!(!notice.contains("network error"), "{notice}");
    let degraded = found
        .notices
        .iter()
        .find(|n| n.contains("degraded"))
        .expect("a degraded notice");
    assert!(degraded.contains("SearXNG: unavailable"), "{degraded}");
    for n in &found.notices {
        assert!(!n.contains("127.0.0.1"), "no URL leaks: {n}");
        assert!(!n.contains("okapi"), "no query leaks: {n}");
    }
    assert!(target.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn all_providers_down_returns_local_results_with_a_degraded_notice() {
    let (_site, url) = site(&article("Okapi field guide", "The okapi lives in forests.")).await;
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    let env = Env::new(&server.uri(), |_| {}).await;
    env.index(&url).await;

    let found = env
        .engine
        .search(SearchRequest::new("okapi", Mode::Hybrid, 10))
        .await
        .unwrap();

    assert!(found.degraded, "{:?}", found.notices);
    assert_eq!(
        found.results.len(),
        1,
        "the local hit, and no fabricated web hit"
    );
    assert_eq!(found.results[0].origin, Origin::Local);
    let notice = found
        .notices
        .iter()
        .find(|n| n.contains("degraded"))
        .expect("a degraded notice");
    assert!(notice.contains("SearXNG: outage"), "{notice}");
    assert!(
        notice.contains("2023-11-14"),
        "freshness is named: {notice}"
    );
    assert!(
        !notice.contains(server.uri().as_str()),
        "no provider URL leaks: {notice}"
    );
}

#[tokio::test]
async fn an_auth_failed_provider_latches_and_is_named_in_the_degraded_notice() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    let env = Env::new(&server.uri(), |_| {}).await;

    for _ in 0..2 {
        let found = env
            .engine
            .search(SearchRequest::new("okapi", Mode::Hybrid, 10))
            .await
            .unwrap();
        let notice = found
            .notices
            .iter()
            .find(|n| n.contains("degraded"))
            .expect("a degraded notice");
        assert!(notice.contains("SearXNG: auth_failed"), "{notice}");
    }
    let sent = server.received_requests().await.unwrap().len();
    assert_eq!(sent, 1, "an auth failure is never retried");
}

#[tokio::test]
async fn coverage_counts_and_ages() {
    let live = live().await;
    let env = Env::new(&live.uri(), |_| {}).await;
    let (_a, url_a) = site(&article("Okapi one", "The okapi first page.")).await;
    let (_b, url_b) = site(&article("Okapi two", "The okapi second page.")).await;
    let (_c, url_c) = site(&article("Unrelated", "Nothing about that animal here.")).await;
    env.index(&url_a).await;
    env.clock.advance(3 * DAY);
    env.index(&url_b).await;
    env.index(&url_c).await;
    // Page A was fetched 8 days ago (weekly refresh: stale); page B 5 days ago.
    env.clock.advance(5 * DAY);

    let found = env
        .engine
        .search(SearchRequest::new("okapi", Mode::Local, 10))
        .await
        .unwrap();
    assert_eq!(found.results.len(), 2);
    let c = &found.coverage;
    assert_eq!(c.local_matches, 2);
    assert_eq!(c.index_documents, 3);
    assert_eq!(c.oldest_fetched_at, Some(NOW));
    assert_eq!(c.newest_fetched_at, Some(NOW + 3 * DAY));
    assert_eq!(c.stale_results, 1);

    // No local hit: no ages, nothing stale, but the index size is still reported.
    let none = env
        .engine
        .search(SearchRequest::new("zzzzqq", Mode::Local, 10))
        .await
        .unwrap();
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
    let live = live().await;
    let env = Env::new(&live.uri(), |c| c.crawl.discover_from_search = true).await;
    let found = env
        .engine
        .search(SearchRequest::new("rust", Mode::Hybrid, 10))
        .await
        .unwrap();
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
    env.engine
        .search(SearchRequest::new("rust", Mode::Local, 10))
        .await
        .unwrap();
    assert_eq!(queued(&env).await.len(), before);
}

/// A `search`-scope team key may not steer the crawler: its searches enqueue nothing.
#[tokio::test]
async fn remote_search_key_does_not_discover() {
    use furrowly_core::team::{Caller, Scope};
    use furrowly_core::tools::{call_tool, call_tool_as};
    let live = live().await;
    let env = Env::new(&live.uri(), |c| c.crawl.discover_from_search = true).await;
    let remote = Caller {
        key_id: Some("abcdefgh".to_owned()),
        scope: Scope::Search,
        remote: true,
    };
    let args = serde_json::json!({"query": "rust"});
    call_tool_as(&env.engine, "web_search", args.clone(), &remote)
        .await
        .unwrap();
    let research = serde_json::json!({"query": "rust", "max_seconds": 5});
    let _ = call_tool_as(&env.engine, "research", research, &remote).await;
    env.engine
        .search(SearchRequest::new("rust", Mode::Live, 10).untracked())
        .await
        .unwrap();
    assert!(queued(&env).await.is_empty());
    let index_key = Caller {
        scope: Scope::Index,
        ..remote
    };
    call_tool_as(&env.engine, "web_search", args.clone(), &index_key)
        .await
        .unwrap();
    assert_eq!(queued(&env).await.len(), 3, "an index key still discovers");
    call_tool(&env.engine, "web_search", args).await.unwrap();
}

#[tokio::test]
async fn discover_off_by_default() {
    let live = live().await;
    let env = Env::new(&live.uri(), |_| {}).await;
    env.engine
        .search(SearchRequest::new("rust", Mode::Hybrid, 10))
        .await
        .unwrap();
    assert!(queued(&env).await.is_empty());
}

#[tokio::test]
async fn discovery_respects_block_rules() {
    let live = live().await;
    let env = Env::new(&live.uri(), |c| c.crawl.discover_from_search = true).await;
    env.engine
        .set_rule("rust-lang.org", RuleAction::Block)
        .await
        .unwrap();
    env.engine
        .search(SearchRequest::new("rust", Mode::Live, 10))
        .await
        .unwrap();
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
        let live = live().await;
        let env = Env::new(&live.uri(), |c| c.ranking.personalize = personalize).await;
        let (_site, url) = site(&article("Okapi guide", "The okapi lives in forests.")).await;
        env.index(&url).await;
        let url = Url::parse(&url).unwrap().as_str().to_owned();
        // Upserts stamp last_accessed; rewind so the touch is provable.
        env.db()
            .execute("UPDATE documents SET last_accessed = 0", [])
            .unwrap();

        let found = env
            .engine
            .search(SearchRequest::new("okapi", Mode::Local, 10))
            .await
            .unwrap();
        assert_eq!(found.results.len(), 1);
        env.engine
            .search_passages(PassageSearchRequest::new("okapi", 1000, 5))
            .await
            .unwrap();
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

#[tokio::test]
async fn untracked_search_neither_touches_nor_discovers() {
    let live = live().await;
    let env = Env::new(&live.uri(), |c| c.crawl.discover_from_search = true).await;
    let (_site, url) = site(&article("Okapi guide", "The okapi lives in forests.")).await;
    env.index(&url).await;
    let url = Url::parse(&url).unwrap().as_str().to_owned();
    let stamps = |env: &Env| -> (i64, i64) {
        env.db()
            .query_row(
                "SELECT access_count, last_accessed FROM documents WHERE url = ?1",
                [&url],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    };
    env.db()
        .execute(
            "UPDATE documents SET last_accessed = 0, access_count = 0",
            [],
        )
        .unwrap();
    let before = queued(&env).await.len();

    for mode in [Mode::Hybrid, Mode::Local, Mode::Live] {
        let found = env
            .engine
            .search(SearchRequest::new("okapi", mode, 10).untracked())
            .await
            .unwrap();
        assert!(!found.results.is_empty(), "{mode:?}");
        assert!(!found.degraded, "{mode:?}");
    }
    assert_eq!(stamps(&env), (0, 0), "an untracked search is no access");
    assert_eq!(queued(&env).await.len(), before, "nothing is discovered");

    // The tracked search does both, so the check above proves something.
    env.engine
        .search(SearchRequest::new("okapi", Mode::Hybrid, 10))
        .await
        .unwrap();
    let (count, accessed) = stamps(&env);
    assert_eq!(count, 1);
    assert!(accessed > 0);
    assert!(queued(&env).await.len() > before);
}

#[tokio::test]
async fn degraded_follows_provider_health() {
    let good = live().await;
    let broken = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&broken)
        .await;
    let healthy = Env::new(&good.uri(), |_| {}).await;
    let found = healthy
        .engine
        .search(SearchRequest::new("rust", Mode::Hybrid, 10).untracked())
        .await
        .unwrap();
    assert!(!found.degraded && !found.results.is_empty());

    let down = Env::new(&broken.uri(), |_| {}).await;
    let found = down
        .engine
        .search(SearchRequest::new("rust", Mode::Hybrid, 10).untracked())
        .await
        .unwrap();
    assert!(found.degraded, "every provider failed");

    // The primary fails and the fallback answers: results, but not a healthy search.
    let fallback = Env::new(&broken.uri(), |c| {
        c.providers.push(ProviderConfig::Searxng {
            base_url: good.uri(),
        })
    })
    .await;
    let found = fallback
        .engine
        .search(SearchRequest::new("rust", Mode::Hybrid, 10).untracked())
        .await
        .unwrap();
    assert!(found.degraded && !found.results.is_empty());

    // The primary answers with nothing and the fallback has results: normal, not degraded.
    let empty = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})))
        .mount(&empty)
        .await;
    let rare = Env::new(&empty.uri(), |c| {
        c.providers.push(ProviderConfig::Searxng {
            base_url: good.uri(),
        })
    })
    .await;
    let found = rare
        .engine
        .search(SearchRequest::new("rust", Mode::Hybrid, 10).untracked())
        .await
        .unwrap();
    assert!(!found.degraded && !found.results.is_empty());

    // No provider configured on purpose is not a failure.
    let none = Env::new(&good.uri(), |c| c.providers.clear()).await;
    let found = none
        .engine
        .search(SearchRequest::new("rust", Mode::Hybrid, 10).untracked())
        .await
        .unwrap();
    assert!(!found.degraded);
}

#[tokio::test]
async fn search_request_toggles_discovery_and_tracking_independently() {
    let live = live().await;
    let env = Env::new(&live.uri(), |c| c.crawl.discover_from_search = true).await;
    let (_site, url) = site(&article("Okapi guide", "The okapi lives in forests.")).await;
    env.index(&url).await;
    let url = Url::parse(&url).unwrap().as_str().to_owned();
    let stamps = |env: &Env| -> (i64, i64) {
        env.db()
            .query_row(
                "SELECT access_count, last_accessed FROM documents WHERE url = ?1",
                [&url],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    };
    env.db()
        .execute(
            "UPDATE documents SET last_accessed = 0, access_count = 0",
            [],
        )
        .unwrap();

    // Discovery off, tracking on: local access is recorded, live results are not queued.
    env.engine
        .search(
            SearchRequest::new("okapi", Mode::Hybrid, 10)
                .with_discovery(false)
                .with_tracking(true),
        )
        .await
        .unwrap();
    assert!(queued(&env).await.is_empty());
    let (count, accessed) = stamps(&env);
    assert_eq!(count, 1);
    assert!(accessed > 0);

    // Untracked passage search leaves access signals alone.
    env.engine
        .search_passages(PassageSearchRequest::new("okapi", 1000, 5).untracked())
        .await
        .unwrap();
    assert_eq!(stamps(&env), (1, accessed));

    // Discovery on, tracking off: live results are queued, local access is not bumped.
    env.engine
        .search(
            SearchRequest::new("okapi", Mode::Hybrid, 10)
                .with_discovery(true)
                .with_tracking(false),
        )
        .await
        .unwrap();
    assert!(!queued(&env).await.is_empty());
    assert_eq!(stamps(&env), (1, accessed));
}
