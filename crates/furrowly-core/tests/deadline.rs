//! End-to-end `deadline_ms` on the multi-step MCP tools (`research`, `web_search`,
//! `search_passages`): a slow provider or page never holds the call past the deadline plus a
//! small slack, and the cut is reported with a `budget_exhausted` notice, never dropped.

use std::sync::Arc;
use std::time::{Duration, Instant};

use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::schedule::ManualClock;
use furrowly_core::tools::call_tool;
use furrowly_core::worker::Isolation;
use furrowly_testkit::{mount_searxng, numbered_hits};
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// What the deadline may be overrun by: the post-deadline grace plus scheduling.
const SLACK: Duration = Duration::from_millis(1_000);
const DEADLINE: Duration = Duration::from_millis(500);
const SLOW: Duration = Duration::from_secs(3);

async fn engine(live: &MockServer, dir: &TempDir) -> Engine {
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        providers: vec![ProviderConfig::Searxng {
            base_url: live.uri(),
        }],
        ..Config::default()
    };
    Engine::open_with_options(
        config,
        EngineOptions {
            limits: FetchLimits {
                allow_private: true,
                timeout: Duration::from_secs(30),
                ..FetchLimits::default()
            },
            isolation: Isolation::InProcess,
            clock: Arc::new(ManualClock::new(1_700_000_000)),
            ..EngineOptions::default()
        },
    )
    .await
    .unwrap()
}

fn page(word: &str) -> String {
    format!(
        "<html><head><title>About {word}</title></head><body><article><h1>{word}</h1>\
         <p>The {word} is a well known subject and {word} facts are listed here, in enough \
         words for extraction to keep it as the main content of the page.</p></article></body></html>"
    )
}

fn notices(v: &Value) -> Vec<String> {
    v["notices"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|n| n.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

fn has_deadline_notice(v: &Value) -> bool {
    notices(v).iter().any(|n| n.contains("budget_exhausted"))
}

#[tokio::test]
async fn research_deadline_cuts_slow_fetches_and_says_so() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/slow"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(page("otter").into_bytes(), "text/html")
                .set_delay(SLOW),
        )
        .mount(&site)
        .await;
    let live = MockServer::start().await;
    mount_searxng(&live, &numbered_hits(&[format!("{}/slow", site.uri())])).await;
    let dir = TempDir::new().unwrap();
    let engine = engine(&live, &dir).await;

    let started = Instant::now();
    let out = call_tool(
        &engine,
        "research",
        json!({"query": "otter", "deadline_ms": DEADLINE.as_millis() as u64}),
    )
    .await
    .unwrap();
    let elapsed = started.elapsed();
    assert!(elapsed < DEADLINE + SLACK, "{elapsed:?}");
    let s = &out.structured;
    assert!(has_deadline_notice(s), "{s}");
    assert!(s["limits_hit"].as_array().unwrap().contains(&json!("time")));
    assert_eq!(s["sources"][0]["status"], "timed_out");
}

#[tokio::test]
async fn web_search_deadline_returns_a_notice_not_a_hang() {
    let live = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_delay(SLOW))
        .mount(&live)
        .await;
    let dir = TempDir::new().unwrap();
    let engine = engine(&live, &dir).await;

    let started = Instant::now();
    let out = call_tool(
        &engine,
        "web_search",
        json!({"query": "otter", "mode": "live", "deadline_ms": DEADLINE.as_millis() as u64}),
    )
    .await
    .unwrap();
    let elapsed = started.elapsed();
    assert!(elapsed < DEADLINE + SLACK, "{elapsed:?}");
    assert!(has_deadline_notice(&out.structured), "{}", out.structured);
    assert_eq!(out.structured["results"], json!([]));
}

#[tokio::test]
async fn search_passages_accepts_a_deadline() {
    let live = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    let engine = engine(&live, &dir).await;
    let out = call_tool(
        &engine,
        "search_passages",
        json!({"query": "otter", "deadline_ms": 2_000}),
    )
    .await
    .unwrap();
    assert_eq!(out.structured["passages"], json!([]));
    assert!(!has_deadline_notice(&out.structured));
}

#[tokio::test]
async fn deadline_out_of_range_is_clamped_not_refused() {
    let live = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    let engine = engine(&live, &dir).await;
    for ms in [0_u64, 10_000_000] {
        let out = call_tool(
            &engine,
            "search_passages",
            json!({"query": "otter", "deadline_ms": ms}),
        )
        .await
        .unwrap();
        // Empty store: done well within even the 100 ms floor, so no cut.
        assert!(
            !has_deadline_notice(&out.structured),
            "{ms}: {}",
            out.structured
        );
    }
}

#[tokio::test]
async fn zero_deadline_is_raised_to_the_100ms_floor() {
    let live = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_delay(SLOW))
        .mount(&live)
        .await;
    let dir = TempDir::new().unwrap();
    let engine = engine(&live, &dir).await;

    let started = Instant::now();
    let out = call_tool(
        &engine,
        "web_search",
        json!({"query": "otter", "mode": "live", "deadline_ms": 0}),
    )
    .await
    .unwrap();
    let elapsed = started.elapsed();
    // Clamped to 100 ms: neither cut at once nor left to run for the slow provider.
    assert!(elapsed >= Duration::from_millis(90), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(100) + SLACK, "{elapsed:?}");
    assert!(has_deadline_notice(&out.structured), "{}", out.structured);
}

#[test]
fn multi_step_tools_advertise_deadline_ms() {
    let specs = furrowly_core::tools::tool_specs();
    for name in ["research", "web_search", "search_passages"] {
        let spec = specs.iter().find(|s| s.name == name).unwrap();
        assert!(
            spec.input_schema["properties"]["deadline_ms"].is_object(),
            "{name}: {}",
            spec.input_schema
        );
    }
}

/// Polls the H8 log for a scrape line with `status` (the drop guard writes it off-thread).
async fn logged_scrape(dir: &TempDir, status: &str) -> bool {
    let needle = format!("\"status\":\"{status}\"");
    for _ in 0..50 {
        let log =
            std::fs::read_to_string(dir.path().join("logs/furrowly.jsonl")).unwrap_or_default();
        if log
            .lines()
            .any(|l| l.contains("\"scrape\"") && l.contains(&needle))
        {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// M4: a scrape that a caller's deadline drops is still counted and logged, as
/// `budget_exhausted`, whether the deadline is passed in or set by `status::within`; a scrape
/// dropped with no deadline (a caller that went away) is counted as `cancelled`.
#[tokio::test]
async fn a_scrape_dropped_by_its_deadline_is_counted_as_budget_exhausted() {
    use furrowly_core::scrape::ScrapeOptions;
    use furrowly_core::status::within;
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/slow"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(page("otter").into_bytes(), "text/html")
                .set_delay(SLOW),
        )
        .mount(&site)
        .await;
    let dir = TempDir::new().unwrap();
    let engine = engine(&site, &dir).await;
    let url = format!("{}/slow", site.uri());
    let opts = ScrapeOptions::default();

    let deadline = tokio::time::Instant::now() + DEADLINE;
    let cut = tokio::time::timeout_at(deadline, engine.scrape_until(&url, &opts, Some(deadline)));
    assert!(cut.await.is_err(), "the page is slower than the deadline");
    let counters = engine.counters_snapshot();
    assert_eq!(counters.budget_exhausted, 1, "{counters:?}");
    assert_eq!(counters.scrape_outcomes["budget_exhausted"], 1);
    assert!(logged_scrape(&dir, "budget_exhausted").await, "logged");

    // The deadline of `within` reaches a plain `scrape` inside it.
    let deadline = tokio::time::Instant::now() + DEADLINE;
    assert!(
        within(Some(deadline), engine.scrape(&url, &opts))
            .await
            .is_none()
    );
    assert_eq!(engine.counters_snapshot().budget_exhausted, 2);

    // Dropped with no deadline: cancelled, not budget_exhausted.
    let gone = tokio::time::timeout(DEADLINE, engine.scrape(&url, &opts)).await;
    assert!(gone.is_err());
    let counters = engine.counters_snapshot();
    assert_eq!(counters.budget_exhausted, 2, "{counters:?}");
    assert_eq!(counters.scrape_outcomes["cancelled"], 1, "{counters:?}");
    assert!(logged_scrape(&dir, "cancelled").await, "logged");
}
