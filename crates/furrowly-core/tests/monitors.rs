//! Monitor runner tests: a wiremock site, a manual clock and in-process parsing. Checks are
//! driven with `Engine::check_monitor` after moving the clock by hand.

use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::governor::{FixedPower, PowerState};
use furrowly_core::monitor::MonitorError;
use furrowly_core::monitor::runner::{CheckReport, MonitorRunner};
use furrowly_core::monitor::store::{EventKind, MonitorEvent, MonitorSpec, Owner};
use furrowly_core::schedule::ManualClock;
use furrowly_core::scrape::RenderMode;
use serde_json::Value;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const T0: i64 = 1_800_000_000;
const BASE: &str = "Ownership is the central idea of Rust. Every value has a single owner, and \
the value is dropped when its owner goes out of scope. Borrowing lets other code read the value \
safely without taking it over, which is checked at compile time by the borrow checker.";
const V2_EXTRA: &str = "<p>The second release adds a streaming parser and fixes the cache bug.</p>";

fn page(extra: &str) -> String {
    format!(
        "<html><head><title>Notes</title></head><body><article><h1>Release notes</h1>\
         <p>{BASE}</p>{extra}</article></body></html>"
    )
}

/// A page whose body and status the test changes between checks.
#[derive(Clone)]
struct Site {
    body: Arc<Mutex<String>>,
    status: Arc<AtomicU16>,
}

impl Site {
    fn set(&self, body: String) {
        *self.body.lock().unwrap() = body;
    }
}

impl Respond for Site {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        match self.status.load(Ordering::SeqCst) {
            200 => ResponseTemplate::new(200).set_body_raw(
                self.body.lock().unwrap().clone(),
                "text/html; charset=utf-8",
            ),
            status => ResponseTemplate::new(status),
        }
    }
}

async fn site(body: String) -> (MockServer, Site) {
    let server = MockServer::start().await;
    let site = Site {
        body: Arc::new(Mutex::new(body)),
        status: Arc::new(AtomicU16::new(200)),
    };
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(site.clone())
        .mount(&server)
        .await;
    (server, site)
}

struct Rig {
    engine: Arc<Engine>,
    clock: Arc<ManualClock>,
    dir: TempDir,
}

async fn engine_at(
    dir: &std::path::Path,
    clock: &Arc<ManualClock>,
    config: impl FnOnce(&mut Config),
    power: PowerState,
) -> Arc<Engine> {
    let mut c = Config {
        data_dir: dir.to_path_buf(),
        ..Config::default()
    };
    c.providers.clear();
    c.crawl.per_host_delay_ms = 0;
    config(&mut c);
    let options = EngineOptions {
        limits: FetchLimits {
            allow_private: true,
            timeout: Duration::from_secs(5),
            ..FetchLimits::default()
        },
        power: Arc::new(FixedPower(power)),
        clock: clock.clone(),
        ..EngineOptions::default()
    };
    let engine = Engine::open_with_options(c, options)
        .await
        .unwrap()
        .with_secrets_file(dir.join("credentials.toml"));
    Arc::new(engine)
}

async fn rig_with(config: impl FnOnce(&mut Config), power: PowerState) -> Rig {
    let dir = TempDir::new().unwrap();
    let clock = Arc::new(ManualClock::new(T0));
    let engine = engine_at(dir.path(), &clock, config, power).await;
    Rig { engine, clock, dir }
}

async fn rig() -> Rig {
    rig_with(|_| {}, PowerState::default()).await
}

fn spec(url: &str) -> MonitorSpec {
    MonitorSpec {
        url: Some(url.into()),
        selector: None,
        query: None,
        filters: Default::default(),
        render: RenderMode::Never,
        interval_secs: Some(900),
        min_change_chars: None,
        ignore: Vec::new(),
        // No test may raise a real desktop notification.
        notify_desktop: Some(false),
        webhook: None,
    }
}

/// Events oldest first.
async fn events(rig: &Rig, id: &str) -> Vec<MonitorEvent> {
    let mut all = rig
        .engine
        .monitor_events(Some(id), Owner::All, None, 500)
        .await
        .unwrap();
    all.reverse();
    all
}

fn kinds(events: &[MonitorEvent]) -> Vec<EventKind> {
    events.iter().map(|e| e.kind).collect()
}

/// Checks `n` times, 900 s apart, and returns the verdicts.
async fn check_n(rig: &Rig, id: &str, n: usize) -> Vec<&'static str> {
    let mut verdicts = Vec::new();
    for _ in 0..n {
        rig.clock.advance(900);
        verdicts.push(rig.engine.check_monitor(id).await.unwrap().verdict);
    }
    verdicts
}

async fn count_requests(server: &MockServer) -> usize {
    server.received_requests().await.unwrap().len()
}

#[tokio::test]
async fn baseline_then_change_event_and_webhook() {
    let (server, site) = site(page("")).await;
    let hook = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&hook)
        .await;
    let r = rig_with(
        |c| c.api.webhook_allow_local = vec![hook.uri()],
        PowerState::default(),
    )
    .await;
    let mut s = spec(&format!("{}/page", server.uri()));
    s.webhook =
        serde_json::from_value(serde_json::json!({ "url": format!("{}/hook", hook.uri()) })).ok();
    assert!(s.webhook.is_some());
    let m = r.engine.add_monitor(s, None).await.unwrap();

    let verdicts = check_n(&r, &m.id, 5).await;
    assert_eq!(
        verdicts,
        ["baseline", "warmup", "warmup", "warmup", "no_change"]
    );
    site.set(page(V2_EXTRA));
    r.clock.advance(900);
    let report = r.engine.check_monitor(&m.id).await.unwrap();
    assert_eq!(report.verdict, "change");
    assert!(report.event_id.is_some());

    let ev = events(&r, &m.id).await;
    assert_eq!(kinds(&ev), [EventKind::Baseline, EventKind::Change]);
    assert!(
        ev[1]
            .summary
            .starts_with("1 lines added, 0 removed on 127.0.0.1"),
        "{}",
        ev[1].summary
    );
    assert!(ev[1].diff.as_deref().unwrap().contains("streaming parser"));
    let posts: Vec<_> = hook
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|q| q.url.path() == "/hook")
        .collect();
    assert_eq!(posts.len(), 1);
    let body: Value = serde_json::from_slice(&posts[0].body).unwrap();
    assert_eq!(body["type"], "monitor.change");
}

#[tokio::test]
async fn flip_flop_page_mutes_after_flapping_event() {
    let (server, site) = site(page("")).await;
    let r = rig().await;
    let m = r
        .engine
        .add_monitor(spec(&format!("{}/page", server.uri())), None)
        .await
        .unwrap();
    check_n(&r, &m.id, 4).await;
    for i in 0..4 {
        site.set(page(if i % 2 == 0 { V2_EXTRA } else { "" }));
        check_n(&r, &m.id, 1).await;
    }
    let ev = events(&r, &m.id).await;
    let flaps = ev.iter().filter(|e| e.kind == EventKind::Flapping).count();
    assert_eq!(flaps, 1, "{:?}", kinds(&ev));
    assert_eq!(ev.last().unwrap().kind, EventKind::Flapping);
    let mon = &r.engine.monitors(Owner::All).await.unwrap()[0];
    assert_eq!(mon.muted_until, Some(r.clock_now() + 86_400));
    assert!(mon.next_check_at >= r.clock_now() + 86_400);
}

#[tokio::test]
async fn selector_scopes_the_watch() {
    let body = |price: &str, stock: &str| {
        format!(
            "<html><head><title>Shop</title></head><body><main><div id=\"price\"><p>{price}</p></div>\
             <p id=\"stock\">{stock}</p></main></body></html>"
        )
    };
    let (server, site) = site(body(
        "Price: ten dollars and fifty cents",
        "Stock: plenty of units available",
    ))
    .await;
    let r = rig().await;
    let mut s = spec(&format!("{}/page", server.uri()));
    s.selector = Some("#price".into());
    let m = r.engine.add_monitor(s, None).await.unwrap();
    check_n(&r, &m.id, 4).await;

    site.set(body(
        "Price: ten dollars and fifty cents",
        "Stock: only a handful of units are left now",
    ));
    assert_eq!(check_n(&r, &m.id, 1).await, ["no_change"]);
    site.set(body(
        "Price: twelve dollars and ninety cents",
        "Stock: only a handful of units are left now",
    ));
    assert_eq!(check_n(&r, &m.id, 1).await, ["change"]);
    assert_eq!(
        kinds(&events(&r, &m.id).await),
        [EventKind::Baseline, EventKind::Change]
    );
}

#[tokio::test]
async fn selector_matching_nothing_is_an_error() {
    let (server, _site) = site(page("")).await;
    let r = rig().await;
    let mut s = spec(&format!("{}/page", server.uri()));
    s.selector = Some("#absent".into());
    let m = r.engine.add_monitor(s, None).await.unwrap();
    let report = r.engine.check_monitor(&m.id).await.unwrap();
    assert_eq!(report.verdict, "error");
    assert_eq!(
        report.reason.as_deref(),
        Some("extract: selector matched nothing")
    );
}

#[tokio::test]
async fn paused_on_battery_skips_without_fetch() {
    let (server, _site) = site(page("")).await;
    let r = rig_with(
        |c| c.resources.pause_on_battery = true,
        PowerState {
            on_battery: true,
            ..PowerState::default()
        },
    )
    .await;
    let m = r
        .engine
        .add_monitor(spec(&format!("{}/page", server.uri())), None)
        .await
        .unwrap();
    let report = r.engine.check_monitor(&m.id).await.unwrap();
    assert_eq!(report.verdict, "skipped");
    assert!(report.reason.unwrap().contains("battery"));
    assert_eq!(count_requests(&server).await, 0);
    let mon = &r.engine.monitors(Owner::All).await.unwrap()[0];
    assert_eq!(mon.next_check_at, r.clock_now() + 900);
    assert_eq!(mon.checks, 0);
}

#[tokio::test]
async fn used_up_bandwidth_allowance_skips_without_fetch() {
    let (server, _site) = site(page("")).await;
    // Under the 64 KiB minimum a fetch needs, so the day's allowance is gone from the start.
    let r = rig_with(
        |c| c.resources.daily_bandwidth_bytes = 1_000,
        PowerState::default(),
    )
    .await;
    let m = r
        .engine
        .add_monitor(spec(&format!("{}/page", server.uri())), None)
        .await
        .unwrap();
    let report = r.engine.check_monitor(&m.id).await.unwrap();
    assert_eq!(report.verdict, "skipped");
    assert_eq!(count_requests(&server).await, 0);
}

#[tokio::test]
async fn third_failure_emits_error_then_recovered() {
    let (server, site) = site(page("")).await;
    let r = rig().await;
    let m = r
        .engine
        .add_monitor(spec(&format!("{}/page", server.uri())), None)
        .await
        .unwrap();
    assert_eq!(check_n(&r, &m.id, 5).await[4], "no_change");
    site.status.store(500, Ordering::SeqCst);
    for n in 1..=3 {
        r.clock.advance(3_600);
        let report = r.engine.check_monitor(&m.id).await.unwrap();
        assert_eq!(report.verdict, "error");
        assert_eq!(report.event_id.is_some(), n == 3, "failure {n}");
        let mon = &r.engine.monitors(Owner::All).await.unwrap()[0];
        assert_eq!(mon.fail_count, n);
        // max(interval 900, min(url_failure_backoff, 3600)): hours, not a day.
        assert_eq!(mon.next_check_at, r.clock_now() + 3_600);
        assert!(mon.last_error.as_deref().unwrap().contains("500"));
    }
    site.status.store(200, Ordering::SeqCst);
    r.clock.advance(3_600);
    let report = r.engine.check_monitor(&m.id).await.unwrap();
    assert_eq!(report.verdict, "no_change");
    assert_eq!(
        kinds(&events(&r, &m.id).await),
        [EventKind::Baseline, EventKind::Error, EventKind::Recovered]
    );
    let mon = &r.engine.monitors(Owner::All).await.unwrap()[0];
    assert_eq!((mon.fail_count, mon.last_error.clone()), (0, None));
}

#[tokio::test]
async fn warm_up_checks_run_at_the_short_interval() {
    let (server, _site) = site(page("")).await;
    let r = rig().await;
    let mut s = spec(&format!("{}/page", server.uri()));
    s.interval_secs = Some(86_400);
    let m = r.engine.add_monitor(s, None).await.unwrap();
    for _ in 0..3 {
        r.clock.advance(900);
        r.engine.check_monitor(&m.id).await.unwrap();
        let mon = &r.engine.monitors(Owner::All).await.unwrap()[0];
        assert_eq!(mon.next_check_at, r.clock_now() + 900);
    }
    r.clock.advance(900);
    r.engine.check_monitor(&m.id).await.unwrap();
    let mon = &r.engine.monitors(Owner::All).await.unwrap()[0];
    let wait = mon.next_check_at - r.clock_now();
    assert!(
        (77_760..=95_040).contains(&wait),
        "jittered day, got {wait}"
    );
}

#[tokio::test]
async fn second_runner_refused_by_lock() {
    let r = rig().await;
    let stop = CancellationToken::new();
    let first = MonitorRunner::start(r.engine.clone(), stop.clone()).unwrap();
    let second = MonitorRunner::start(r.engine.clone(), stop.clone());
    let err = second.err().expect("the lock is held");
    assert!(matches!(err, MonitorError::AlreadyRunning), "{err}");
    stop.cancel();
    first.join().await;
    // The lock goes with the runner.
    let again = MonitorRunner::start(r.engine.clone(), CancellationToken::new()).unwrap();
    drop(again);
}

#[tokio::test]
async fn webhook_to_private_ip_refused_at_add() {
    let r = rig().await;
    let mut s = spec("https://example.com/");
    s.webhook = serde_json::from_value(serde_json::json!({ "url": "http://127.0.0.1:9/x" })).ok();
    assert!(r.engine.add_monitor(s, None).await.is_err());
    assert!(r.engine.monitors(Owner::All).await.unwrap().is_empty());
}

#[tokio::test]
async fn search_monitor_new_result_alerts() {
    let search = MockServer::start().await;
    let hits = |urls: &[&str]| {
        urls.iter()
            .map(|u| (u.to_string(), format!("Title {u}"), "Snippet".to_string()))
            .collect::<Vec<_>>()
    };
    furrowly_testkit::mount_searxng(
        &search,
        &hits(&["https://a.test/1", "https://a.test/2", "https://a.test/3"]),
    )
    .await;
    let r = rig_with(
        |c| {
            c.providers = vec![ProviderConfig::Searxng {
                base_url: search.uri(),
            }]
        },
        PowerState::default(),
    )
    .await;
    let m = r
        .engine
        .add_monitor(
            MonitorSpec {
                url: None,
                query: Some("rust ownership".into()),
                ..spec("https://unused.test/")
            },
            None,
        )
        .await
        .unwrap();
    let verdicts = check_n(&r, &m.id, 5).await;
    assert_eq!(
        verdicts,
        ["baseline", "warmup", "warmup", "warmup", "no_change"]
    );

    search.reset().await;
    furrowly_testkit::mount_searxng(
        &search,
        &hits(&[
            "https://a.test/1",
            "https://a.test/2",
            "https://a.test/3",
            "https://a.test/new",
        ]),
    )
    .await;
    assert_eq!(check_n(&r, &m.id, 1).await, ["change"]);
    let ev = events(&r, &m.id).await;
    assert_eq!(kinds(&ev), [EventKind::Baseline, EventKind::Change]);
    assert_eq!(ev[1].summary, "1 new results for \"rust ownership\"");
    assert!(
        ev[1]
            .diff
            .as_deref()
            .unwrap()
            .contains("https://a.test/new")
    );
}

#[tokio::test]
async fn runner_checks_new_monitors() {
    let (server, _site) = site(page("")).await;
    let r = rig().await;
    let stop = CancellationToken::new();
    let runner = MonitorRunner::start(r.engine.clone(), stop.clone()).unwrap();
    let active = runner.active();
    let m = r
        .engine
        .add_monitor(spec(&format!("{}/page", server.uri())), None)
        .await
        .unwrap();
    let start = Instant::now();
    loop {
        if kinds(&events(&r, &m.id).await) == [EventKind::Baseline] {
            break;
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "no baseline from the runner"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(active.load(Ordering::SeqCst));
    stop.cancel();
    runner.join().await;
}

/// A page with a rotating ad slot, an "Updated" stamp and a cache-busted link: all noise.
fn noisy_page(i: usize, edit: bool) -> String {
    let ads = [
        "Buy the amazing widget now and save big on every order!!",
        "Visit our sponsor for the best deals ever offered online!!",
        "Try the new service with a free month and no obligations!!",
    ];
    let extra = if edit {
        "<p>The maintainers announced a second release with a streaming parser.</p>"
    } else {
        ""
    };
    format!(
        "<html><head><title>Notes</title></head><body><article><h1>Release notes</h1>\
         <p>{BASE}</p>{extra}<p>Updated 2026-12-{:02} 1{}:15</p>\
         <p>Read the <a href=\"/guide.html?v={}\">install guide</a> before you start.</p>\
         <p>{}</p></article></body></html>",
        1 + i % 28,
        i % 10,
        1_000 + i,
        ads[i % 3]
    )
}

#[tokio::test]
async fn rotating_ad_page_stays_quiet_and_a_real_edit_alerts_once() {
    let (server, site) = site(noisy_page(0, false)).await;
    let r = rig().await;
    let m = r
        .engine
        .add_monitor(spec(&format!("{}/page", server.uri())), None)
        .await
        .unwrap();
    let mut verdicts = Vec::new();
    for i in 0..12 {
        site.set(noisy_page(i, false));
        verdicts.extend(check_n(&r, &m.id, 1).await);
    }
    assert_eq!(
        verdicts[..5],
        ["baseline", "warmup", "warmup", "warmup", "no_change"]
    );
    assert!(
        verdicts[4..].iter().all(|v| *v == "no_change"),
        "{verdicts:?}"
    );
    assert_eq!(kinds(&events(&r, &m.id).await), [EventKind::Baseline]);

    let mut after = Vec::new();
    for i in 12..20 {
        site.set(noisy_page(i, true));
        after.extend(check_n(&r, &m.id, 1).await);
    }
    assert_eq!(after[0], "change", "{after:?}");
    assert!(after[1..].iter().all(|v| *v == "no_change"), "{after:?}");
    let ev = events(&r, &m.id).await;
    assert_eq!(
        kinds(&ev),
        [EventKind::Baseline, EventKind::Change],
        "{ev:?}"
    );
    assert!(!ev[1].summary.contains("reverted"));
    assert_eq!(
        r.engine.monitors(Owner::All).await.unwrap()[0].muted_until,
        None
    );
}

#[tokio::test]
async fn a_monitor_is_never_checked_twice_at_once() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(400))
                .set_body_raw(page(""), "text/html; charset=utf-8"),
        )
        .mount(&server)
        .await;
    let r = rig().await;
    let m = r
        .engine
        .add_monitor(spec(&format!("{}/page", server.uri())), None)
        .await
        .unwrap();
    let (a, b) = tokio::join!(r.engine.check_monitor(&m.id), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        r.engine.check_monitor(&m.id).await
    });
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.verdict, "baseline");
    assert_eq!(b.verdict, "skipped");
    assert_eq!(b.reason.as_deref(), Some("already checking"));
    assert_eq!(count_requests(&server).await, 1);
    // The slot is free again once the first check is done.
    assert_ne!(
        r.engine.check_monitor(&m.id).await.unwrap().verdict,
        "skipped"
    );
}

fn webhook_to(hook: &MockServer) -> Option<furrowly_core::jobs::webhook::WebhookTarget> {
    serde_json::from_value(serde_json::json!({ "url": format!("{}/hook", hook.uri()) })).ok()
}

async fn hook() -> MockServer {
    let hook = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&hook)
        .await;
    hook
}

async fn posts(hook: &MockServer) -> Vec<Value> {
    hook.received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|q| q.url.path() == "/hook")
        .map(|q| serde_json::from_slice(&q.body).unwrap())
        .collect()
}

#[tokio::test]
async fn degraded_search_is_a_failure_not_a_check() {
    let hits = |tag: &str| {
        (1..=3)
            .map(|i| {
                (
                    format!("https://{tag}.test/{i}"),
                    format!("Title {i}"),
                    "Snippet".to_string(),
                )
            })
            .collect::<Vec<_>>()
    };
    let (primary, fallback) = (MockServer::start().await, MockServer::start().await);
    furrowly_testkit::mount_searxng(&primary, &hits("a")).await;
    furrowly_testkit::mount_searxng(&fallback, &hits("b")).await;
    let r = rig_with(
        |c| {
            c.providers = vec![
                ProviderConfig::Searxng {
                    base_url: primary.uri(),
                },
                ProviderConfig::Searxng {
                    base_url: fallback.uri(),
                },
            ]
        },
        PowerState::default(),
    )
    .await;
    let m = r
        .engine
        .add_monitor(
            MonitorSpec {
                url: None,
                query: Some("rust ownership".into()),
                ..spec("https://unused.test/")
            },
            None,
        )
        .await
        .unwrap();
    let verdicts = check_n(&r, &m.id, 5).await;
    assert_eq!(verdicts[4], "no_change");

    // The primary breaks and the fallback answers with other URLs: not a healthy search.
    primary.reset().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&primary)
        .await;
    assert_eq!(check_n(&r, &m.id, 1).await, ["error"]);
    let mon = &r.engine.monitors(Owner::All).await.unwrap()[0];
    assert_eq!(mon.fail_count, 1);

    primary.reset().await;
    furrowly_testkit::mount_searxng(&primary, &hits("a")).await;
    assert_eq!(check_n(&r, &m.id, 1).await, ["no_change"]);
    assert_eq!(kinds(&events(&r, &m.id).await), [EventKind::Baseline]);
}

#[tokio::test]
async fn two_processes_checking_at_once_commit_one_check() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(400))
                .set_body_raw(page(""), "text/html; charset=utf-8"),
        )
        .mount(&server)
        .await;
    let r = rig().await;
    // A second engine on the same data dir: its claim set is its own, like the CLI's.
    let other = engine_at(r.dir.path(), &r.clock, |_| {}, PowerState::default()).await;
    let m = r
        .engine
        .add_monitor(spec(&format!("{}/page", server.uri())), None)
        .await
        .unwrap();
    let (a, b) = tokio::join!(r.engine.check_monitor(&m.id), async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        other.check_monitor(&m.id).await
    });
    let (a, b) = (a.unwrap(), b.unwrap());
    assert_eq!(a.verdict, "baseline");
    assert_eq!(b.verdict, "skipped", "{b:?}");
    assert_eq!(b.reason.as_deref(), Some("concurrent check"));
    assert_eq!(kinds(&events(&r, &m.id).await), [EventKind::Baseline]);
    assert_eq!(r.engine.monitors(Owner::All).await.unwrap()[0].checks, 1);
}

#[tokio::test]
async fn unreadable_state_restarts_the_baseline_with_one_error_event() {
    let (server, _site) = site(page("")).await;
    let r = rig().await;
    let m = r
        .engine
        .add_monitor(spec(&format!("{}/page", server.uri())), None)
        .await
        .unwrap();
    check_n(&r, &m.id, 2).await;
    let db = rusqlite::Connection::open(r.dir.path().join("furrowly.db")).unwrap();
    db.execute("UPDATE monitors SET state = x'deadbeef'", [])
        .unwrap();

    assert_eq!(check_n(&r, &m.id, 1).await, ["baseline"]);
    let mon = &r.engine.monitors(Owner::All).await.unwrap()[0];
    assert!(mon.last_error.as_deref().unwrap().contains("state"));
    assert_eq!(check_n(&r, &m.id, 3).await, ["warmup", "warmup", "warmup"]);
    let ev = events(&r, &m.id).await;
    assert_eq!(
        kinds(&ev),
        [EventKind::Baseline, EventKind::Error, EventKind::Baseline]
    );
    let mon = &r.engine.monitors(Owner::All).await.unwrap()[0];
    assert_eq!(mon.last_error, None, "a normal check clears it");
}

#[tokio::test]
async fn runner_start_replays_unsent_events_once() {
    let (server, _site) = site(page("")).await;
    let hook = hook().await;
    let r = rig_with(
        |c| c.api.webhook_allow_local = vec![hook.uri()],
        PowerState::default(),
    )
    .await;
    let mut s = spec(&format!("{}/page", server.uri()));
    s.webhook = webhook_to(&hook);
    let m = r.engine.add_monitor(s, None).await.unwrap();
    // The process died before delivering: events with both sent flags clear.
    let db = rusqlite::Connection::open(r.dir.path().join("furrowly.db")).unwrap();
    let row = |at: i64, kind: &str, webhook_sent: i64| {
        db.execute(
            "INSERT INTO monitor_events (monitor_id, at, kind, summary, webhook_sent)
             VALUES (?1, ?2, ?3, 'stored text', ?4)",
            rusqlite::params![m.id, at, kind, webhook_sent],
        )
        .unwrap();
    };
    r.clock.advance(100_000);
    let now = r.clock_now();
    row(now - 60, "change", 0);
    row(now - 120, "error", 0);
    row(now - 90_000, "change", 0); // older than a day
    row(now - 30, "baseline", 0); // not an alert
    row(now - 40, "change", 1); // already delivered

    let stop = CancellationToken::new();
    let runner = MonitorRunner::start(r.engine.clone(), stop.clone()).unwrap();
    let start = Instant::now();
    while posts(&hook).await.len() < 2 {
        assert!(start.elapsed() < Duration::from_secs(10), "no replay");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    stop.cancel();
    runner.join().await;

    let got = posts(&hook).await;
    assert_eq!(got.len(), 2, "{got:?}");
    let mut kinds_sent: Vec<_> = got
        .iter()
        .map(|p| p["data"][0]["kind"].as_str().unwrap().to_owned())
        .collect();
    kinds_sent.sort();
    assert_eq!(kinds_sent, ["change", "error"]);
    let unsent: i64 = db
        .query_row(
            "SELECT count(*) FROM monitor_events WHERE webhook_sent = 0 AND kind IN ('change','error')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(unsent, 1, "only the day-old one is left");
}

#[tokio::test]
async fn a_muted_monitor_stores_manual_check_events_but_delivers_nothing() {
    let (server, site) = site(page("")).await;
    let hook = hook().await;
    let r = rig_with(
        |c| c.api.webhook_allow_local = vec![hook.uri()],
        PowerState::default(),
    )
    .await;
    let mut s = spec(&format!("{}/page", server.uri()));
    s.webhook = webhook_to(&hook);
    let m = r.engine.add_monitor(s, None).await.unwrap();
    check_n(&r, &m.id, 4).await;
    for i in 0..4 {
        site.set(page(if i % 2 == 0 { V2_EXTRA } else { "" }));
        check_n(&r, &m.id, 1).await;
    }
    let mon = &r.engine.monitors(Owner::All).await.unwrap()[0];
    assert!(mon.muted_until.is_some_and(|until| until > r.clock_now()));
    let delivered = posts(&hook).await.len();
    assert!(delivered >= 1);

    site.set(page(
        "<p>A third variant arrives with a sentence nobody has seen before today.</p>",
    ));
    assert_eq!(check_n(&r, &m.id, 1).await, ["change"]);
    let ev = events(&r, &m.id).await;
    assert_eq!(
        ev.last().unwrap().kind,
        EventKind::Change,
        "{:?}",
        kinds(&ev)
    );
    assert_eq!(posts(&hook).await.len(), delivered, "the mute holds");
}

#[tokio::test]
async fn a_remote_key_cannot_drive_back_to_back_checks() {
    let (server, _site) = site(page("")).await;
    let r = rig().await;
    let url = format!("{}/page", server.uri());
    let owned = r
        .engine
        .add_monitor(spec(&url), Some("key1"))
        .await
        .unwrap();
    let key = || Owner::Key("key1");
    let first = r.engine.check_monitor_for(&owned.id, key()).await.unwrap();
    assert_eq!(first.verdict, "baseline");
    let again = r.engine.check_monitor_for(&owned.id, key()).await.unwrap();
    assert_eq!(again.verdict, "skipped");
    assert_eq!(again.reason.as_deref(), Some("checked recently"));
    assert_eq!(count_requests(&server).await, 1);
    r.clock.advance(899);
    let early = r.engine.check_monitor_for(&owned.id, key()).await.unwrap();
    assert_eq!(early.reason.as_deref(), Some("checked recently"));
    r.clock.advance(1);
    let later = r.engine.check_monitor_for(&owned.id, key()).await.unwrap();
    assert_ne!(later.verdict, "skipped");
    // The local user and the operator are not limited, nor are the user's own monitors.
    let local = r.engine.add_monitor(spec(&url), None).await.unwrap();
    for _ in 0..2 {
        let report = r.engine.check_monitor(&local.id).await.unwrap();
        assert_ne!(report.verdict, "skipped");
    }
    let report = r
        .engine
        .check_monitor_for(&owned.id, Owner::All)
        .await
        .unwrap();
    assert_ne!(report.verdict, "skipped");
}

#[tokio::test]
async fn unknown_monitor_is_an_error() {
    let r = rig().await;
    assert!(r.engine.check_monitor("nope").await.is_err());
}

impl Rig {
    fn clock_now(&self) -> i64 {
        use furrowly_core::schedule::Clock;
        self.clock.now()
    }
}

#[allow(dead_code)]
fn _types(_: CheckReport) {}

/// A check killed mid-fetch commits nothing; after a restart the monitor is still due and its
/// next check commits exactly once.
#[tokio::test]
async fn a_check_killed_mid_fetch_is_redone_after_a_restart_and_commits_once() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(1_500))
                .set_body_raw(page(""), "text/html; charset=utf-8"),
        )
        .mount(&server)
        .await;
    let r = rig().await;
    let m = r
        .engine
        .add_monitor(spec(&format!("{}/page", server.uri())), None)
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let runner = MonitorRunner::start(r.engine.clone(), stop.clone()).unwrap();
    let start = Instant::now();
    while count_requests(&server).await == 0 {
        assert!(start.elapsed() < Duration::from_secs(10), "no check began");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Killed with the fetch in flight: the runner aborts its checks and goes away.
    stop.cancel();
    runner.join().await;
    let mon = &r.engine.monitors(Owner::All).await.unwrap()[0];
    assert_eq!(
        (mon.checks, mon.fail_count),
        (0, 0),
        "nothing was committed"
    );
    assert!(mon.enabled && mon.last_error.is_none());
    assert!(events(&r, &m.id).await.is_empty());

    let dir = r.dir.path().to_path_buf();
    let clock = r.clock.clone();
    drop(r.engine);
    let engine = engine_at(&dir, &clock, |_| {}, PowerState::default()).await;
    let r = Rig {
        engine,
        clock,
        dir: r.dir,
    };
    let stop = CancellationToken::new();
    let runner = MonitorRunner::start(r.engine.clone(), stop.clone()).unwrap();
    let start = Instant::now();
    while kinds(&events(&r, &m.id).await) != [EventKind::Baseline] {
        assert!(
            start.elapsed() < Duration::from_secs(15),
            "the monitor was not checked after the restart"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    stop.cancel();
    runner.join().await;
    let mon = &r.engine.monitors(Owner::All).await.unwrap()[0];
    assert_eq!(mon.checks, 1, "one committed check, not two");
    assert_eq!(kinds(&events(&r, &m.id).await), [EventKind::Baseline]);
}

/// The failure count is stored, so a restart neither forgets earlier failures nor repeats the
/// error event: the third failure in a row reports once, whichever process records it.
#[tokio::test]
async fn failures_in_a_row_are_counted_across_a_restart() {
    let (server, site) = site(page("")).await;
    let r = rig().await;
    let m = r
        .engine
        .add_monitor(spec(&format!("{}/page", server.uri())), None)
        .await
        .unwrap();
    check_n(&r, &m.id, 1).await;
    site.status.store(503, Ordering::SeqCst);
    assert_eq!(check_n(&r, &m.id, 2).await, ["error", "error"]);
    assert_eq!(
        r.engine.monitors(Owner::All).await.unwrap()[0].fail_count,
        2
    );

    let (dir, clock) = (r.dir.path().to_path_buf(), r.clock.clone());
    drop(r.engine);
    let engine = engine_at(&dir, &clock, |_| {}, PowerState::default()).await;
    let r = Rig {
        engine,
        clock,
        dir: r.dir,
    };
    let mon = &r.engine.monitors(Owner::All).await.unwrap()[0];
    assert_eq!(mon.fail_count, 2, "explicit failure state survives");
    assert!(mon.last_error.is_some());
    assert_eq!(check_n(&r, &m.id, 1).await, ["error"]);
    let errors = events(&r, &m.id)
        .await
        .iter()
        .filter(|e| e.kind == EventKind::Error)
        .count();
    assert_eq!(errors, 1, "one error event for the third failure");
    assert_eq!(
        r.engine.monitors(Owner::All).await.unwrap()[0].fail_count,
        3
    );
}

/// A team key's monitor whose host the owner later excludes fails with the generic policy
/// text everywhere the key can read it (last error, check reason, the error event and so its
/// webhook summary). The owner's own monitor keeps the specific reason.
#[tokio::test]
async fn a_keys_monitor_errors_do_not_reveal_exclusions() {
    let (server, _site) = site(page("")).await;
    let r = rig().await;
    let url = format!("{}/page", server.uri());
    let owned = r
        .engine
        .add_monitor(spec(&url), Some("key1"))
        .await
        .unwrap();
    let own = r.engine.add_monitor(spec(&url), None).await.unwrap();
    r.engine.add_excluded_domain("127.0.0.1").await.unwrap();
    let mut reasons = Vec::new();
    for _ in 0..3 {
        r.clock.advance(3_600);
        for id in [&owned.id, &own.id] {
            let report = r.engine.check_monitor(id).await.unwrap();
            assert_eq!(report.verdict, "error");
            reasons.push((id.clone(), report.reason.unwrap_or_default()));
        }
    }
    let monitors = r.engine.monitors(Owner::All).await.unwrap();
    let last_error = |id: &str| {
        monitors
            .iter()
            .find(|m| m.id == id)
            .and_then(|m| m.last_error.clone())
            .unwrap_or_default()
    };
    let summary = |events: Vec<MonitorEvent>| {
        events
            .into_iter()
            .find(|e| e.kind == EventKind::Error)
            .map(|e| e.summary)
            .unwrap_or_default()
    };
    let owned_texts = [last_error(&owned.id), summary(events(&r, &owned.id).await)];
    for text in owned_texts.iter().chain(
        reasons
            .iter()
            .filter(|(id, _)| *id == owned.id)
            .map(|(_, t)| t),
    ) {
        assert!(!text.is_empty());
        assert!(!text.contains("exclu"), "{text}");
        assert!(text.contains("refused by this server's policy"), "{text}");
    }
    let own_texts = [last_error(&own.id), summary(events(&r, &own.id).await)];
    for text in own_texts.iter().chain(
        reasons
            .iter()
            .filter(|(id, _)| *id == own.id)
            .map(|(_, t)| t),
    ) {
        assert!(text.contains("excluded domain"), "{text}");
    }
}
