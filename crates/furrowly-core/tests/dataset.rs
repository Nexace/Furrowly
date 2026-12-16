//! Dataset jobs against a wiremock site: list pages, entity pages, caps, the LLM switch and a
//! restart. The search provider is a fake SearXNG.

use std::sync::Arc;
use std::time::Duration;

use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::dataset::{DatasetSpec, DatasetView};
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::jobs::runner::JobRunner;
use furrowly_core::jobs::{JobRow, JobStatus, JobsError};
use furrowly_core::schedule::ManualClock;
use furrowly_core::structured::Layer;
use furrowly_core::team::{Caller, Scope};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TEXT: &str = "A company page with enough words to be a real document for the extractor.";

fn html(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.into_bytes(), "text/html; charset=utf-8")
}

async fn serve(site: &MockServer, p: &str, body: String) {
    Mock::given(method("GET"))
        .and(path(p))
        .respond_with(html(body))
        .mount(site)
        .await;
}

/// A header table of `n` companies, each name linking to its page `/co/{i}`.
fn table_page(n: usize) -> String {
    table_from(0, n)
}

/// Like [`table_page`] for companies `start..start + n`.
fn table_from(start: usize, n: usize) -> String {
    let rows: String = (start..start + n)
        .map(|i| format!("<tr><td><a href=\"/co/{i}\">Company {i}</a></td><td>City {i}</td></tr>"))
        .collect();
    format!(
        "<html><head><title>Companies</title></head><body><h1>Companies</h1>\
         <table><tr><th>Name</th><th>City</th></tr>{rows}</table></body></html>"
    )
}

/// One company as JSON-LD; no city, so a schema with `city` leaves it missing.
fn entity_page(i: usize) -> String {
    let ld = json!({"@context":"https://schema.org","@type":"Organization",
        "name": format!("Company {i}"), "url": format!("https://company{i}.example")});
    format!(
        "<html><head><title>Company {i}</title>\
         <script type=\"application/ld+json\">{ld}</script></head>\
         <body><article><h1>Company {i}</h1><p>{TEXT}</p></article></body></html>"
    )
}

/// Every `/co/{i}` answers with its entity page, after `delay`.
async fn serve_entities(site: &MockServer, delay: Duration) {
    struct Entity(Duration);
    impl wiremock::Respond for Entity {
        fn respond(&self, r: &wiremock::Request) -> ResponseTemplate {
            let i: usize = r.url.path().trim_start_matches("/co/").parse().unwrap_or(0);
            html(entity_page(i)).set_delay(self.0)
        }
    }
    Mock::given(method("GET"))
        .and(path_regex(r"^/co/\d+$"))
        .respond_with(Entity(delay))
        .mount(site)
        .await;
}

fn config(dir: &TempDir, delay_ms: u64) -> Config {
    let mut c = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    c.providers.clear();
    c.crawl.per_host_delay_ms = delay_ms;
    c
}

async fn engine_with(dir: &TempDir, c: Config) -> Arc<Engine> {
    engine_with_options(dir, c, EngineOptions::default()).await
}

async fn engine_with_options(dir: &TempDir, c: Config, base: EngineOptions) -> Arc<Engine> {
    let options = EngineOptions {
        limits: FetchLimits {
            allow_private: true,
            timeout: Duration::from_secs(5),
            ..FetchLimits::default()
        },
        ..base
    };
    Arc::new(
        Engine::open_with_options(c, options)
            .await
            .unwrap()
            .with_secrets_file(dir.path().join("credentials.toml")),
    )
}

struct Running {
    stop: CancellationToken,
    runner: JobRunner,
}

impl Running {
    fn start(engine: &Arc<Engine>) -> Running {
        let notify = Arc::new(Notify::new());
        let stop = CancellationToken::new();
        let runner = JobRunner::start(Arc::clone(engine), Arc::clone(&notify), stop.clone())
            .expect("runner");
        notify.notify_one();
        Running { stop, runner }
    }

    async fn shutdown(self) {
        self.stop.cancel();
        self.runner.join().await;
    }
}

async fn wait_for(engine: &Engine, id: &str, ok: impl Fn(&JobRow) -> bool) -> JobRow {
    for _ in 0..1200 {
        if let Some(row) = engine.job(id, &Caller::local()).await.unwrap()
            && ok(&row)
        {
            return row;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("job {id} did not reach the expected state");
}

fn finished(row: &JobRow) -> bool {
    matches!(
        row.status,
        JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled
    )
}

fn total(row: &JobRow) -> u32 {
    let c = row.counts;
    c.pending + c.running + c.done + c.failed + c.skipped
}

async fn hits(site: &MockServer, prefix: &str) -> usize {
    site.received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path().starts_with(prefix))
        .count()
}

fn spec(extra: Value) -> DatasetSpec {
    let mut v = json!({
        "description": "companies and their cities",
        "schema": {"type":"object","properties":{
            "name":{"type":"string"},"url":{"type":"string"},"city":{"type":"string"}}},
        "key": "name"
    });
    v.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    serde_json::from_value(v).unwrap()
}

async fn run(engine: &Arc<Engine>, spec: DatasetSpec) -> (JobRow, DatasetView) {
    let id = engine.start_dataset(spec, &Caller::local()).await.unwrap();
    let running = Running::start(engine);
    let row = wait_for(engine, &id, finished).await;
    running.shutdown().await;
    let view = engine
        .dataset(&id, &Caller::local())
        .await
        .unwrap()
        .unwrap();
    (row, view)
}

#[tokio::test]
async fn list_page_then_entity_pages_build_rows() {
    let site = MockServer::start().await;
    serve(&site, "/list", table_page(5)).await;
    serve_entities(&site, Duration::ZERO).await;
    let searx = MockServer::start().await;
    let list = format!("{}/list", site.uri());
    furrowly_testkit::mount_searxng(&searx, &[(list.as_str(), "Companies", "A list")]).await;
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir, 0);
    c.providers = vec![ProviderConfig::Searxng {
        base_url: searx.uri(),
    }];
    let engine = engine_with(&dir, c).await;

    let (row, view) = run(&engine, spec(json!({"queries": ["companies list"]}))).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.error, None);
    assert_eq!(row.counts.done, 6, "the list page and its 5 entity pages");
    assert_eq!(view.stopped, None);
    let ds = &view.dataset;
    assert_eq!(ds.columns, ["name", "city", "url"]);
    assert_eq!(ds.rows.len(), 5);
    for (i, r) in ds.rows.iter().enumerate() {
        assert_eq!(r.values["name"], json!(format!("Company {i}")));
        assert_eq!(r.values["city"], json!(format!("City {i}")));
        assert_eq!(
            r.values["url"],
            json!(format!("https://company{i}.example"))
        );
        assert_eq!(r.sources["city"].url.path(), "/list");
        assert_eq!(r.sources["city"].layer, Layer::Table);
        assert_eq!(r.sources["url"].url.path(), format!("/co/{i}"));
        assert!(r.conflicts.is_empty(), "{:?}", r.conflicts);
    }
}

#[tokio::test]
async fn stops_at_max_fetches_with_reason() {
    let site = MockServer::start().await;
    serve_entities(&site, Duration::ZERO).await;
    let (dir, seeds) = (
        TempDir::new().unwrap(),
        (0..30)
            .map(|i| format!("{}/co/{i}", site.uri()))
            .collect::<Vec<_>>(),
    );
    let engine = engine_with(&dir, config(&dir, 0)).await;
    let (row, view) = run(
        &engine,
        spec(json!({"seed_urls": seeds, "max_fetches": 10})),
    )
    .await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.error.as_deref(), Some("stopped: max_fetches reached"));
    assert_eq!(total(&row), 10);
    assert_eq!(row.counts.done, 10);
    assert_eq!(hits(&site, "/co/").await, 10);
    assert_eq!(
        view.stopped.as_deref(),
        Some("stopped: max_fetches reached")
    );
    assert_eq!(view.dataset.rows.len(), 10);
}

#[tokio::test]
async fn stops_at_max_rows() {
    // Two list pages; the first fills max_rows, so the second (depth 0) is skipped while the
    // first one's entity pages (depth 1) still run.
    let site = MockServer::start().await;
    serve(&site, "/list-a", table_page(10)).await;
    serve(&site, "/list-b", table_from(100, 10)).await;
    serve_entities(&site, Duration::ZERO).await;
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir, 0);
    c.crawl.concurrency = 1;
    let engine = engine_with(&dir, c).await;
    let seeds = [
        format!("{}/list-a", site.uri()),
        format!("{}/list-b", site.uri()),
    ];
    let (row, view) = run(&engine, spec(json!({"seed_urls": seeds, "max_rows": 10}))).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.error.as_deref(), Some("stopped: max_rows reached"));
    assert_eq!(row.counts.done, 11, "list-a and its 10 entity pages");
    assert_eq!(row.counts.skipped, 1);
    assert_eq!(row.counts.pending + row.counts.running, 0);
    assert_eq!(hits(&site, "/list-b").await, 0, "a depth-0 page is skipped");
    assert_eq!(hits(&site, "/co/").await, 10);
    assert_eq!(view.dataset.rows.len(), 10);
    assert_eq!(view.stopped.as_deref(), Some("stopped: max_rows reached"));
}

#[tokio::test]
async fn entity_pages_enrich_rows_after_max_rows() {
    let site = MockServer::start().await;
    serve(&site, "/list", table_page(15)).await;
    serve_entities(&site, Duration::ZERO).await;
    let dir = TempDir::new().unwrap();
    let engine = engine_with(&dir, config(&dir, 0)).await;
    let list = format!("{}/list", site.uri());
    let (row, view) = run(&engine, spec(json!({"seed_urls": [list], "max_rows": 5}))).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.error.as_deref(), Some("stopped: max_rows reached"));
    assert_eq!(view.dataset.rows.len(), 5, "no row past max_rows");
    for (i, r) in view.dataset.rows.iter().enumerate() {
        assert_eq!(r.values["name"], json!(format!("Company {i}")));
        assert_eq!(
            r.values["url"],
            json!(format!("https://company{i}.example"))
        );
        assert_eq!(r.sources["url"].url.path(), format!("/co/{i}"));
    }
}

#[tokio::test]
async fn exactly_max_fetches_candidates_is_no_stop() {
    let site = MockServer::start().await;
    serve_entities(&site, Duration::ZERO).await;
    let dir = TempDir::new().unwrap();
    let engine = engine_with(&dir, config(&dir, 0)).await;
    let seeds: Vec<String> = (0..10).map(|i| format!("{}/co/{i}", site.uri())).collect();
    let (row, view) = run(
        &engine,
        spec(json!({"seed_urls": seeds, "max_fetches": 10})),
    )
    .await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.counts.done, 10);
    assert_eq!(row.error, None);
    assert_eq!(view.stopped, None);
}

#[tokio::test]
async fn list_links_follow_a_redirect_to_another_host() {
    // The seed redirects to a list on another host (another port: host keys differ); the
    // list's links are on the final host and must still be followed.
    let old = MockServer::start().await;
    let site = MockServer::start().await;
    let moved = format!("{}/list", site.uri());
    Mock::given(method("GET"))
        .and(path("/old"))
        .respond_with(ResponseTemplate::new(301).insert_header("location", moved.as_str()))
        .mount(&old)
        .await;
    serve(&site, "/list", table_page(5)).await;
    serve_entities(&site, Duration::ZERO).await;
    let dir = TempDir::new().unwrap();
    let engine = engine_with(&dir, config(&dir, 0)).await;
    let seed = format!("{}/old", old.uri());
    let (row, view) = run(&engine, spec(json!({"seed_urls": [seed]}))).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.counts.done, 6);
    assert_eq!(hits(&site, "/co/").await, 5);
    assert_eq!(view.dataset.rows.len(), 5);
    for (i, r) in view.dataset.rows.iter().enumerate() {
        assert_eq!(
            r.values["url"],
            json!(format!("https://company{i}.example"))
        );
    }
}

#[tokio::test]
async fn cancel_during_seeding_frees_the_runner() {
    let searx = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .respond_with(
            furrowly_testkit::searxng_response(&[("https://a.example/", "A", "a")])
                .set_delay(Duration::from_secs(8)),
        )
        .mount(&searx)
        .await;
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir, 0);
    c.providers = vec![ProviderConfig::Searxng {
        base_url: searx.uri(),
    }];
    let engine = engine_with(&dir, c).await;
    let id = engine
        .start_dataset(spec(json!({})), &Caller::local())
        .await
        .unwrap();
    let running = Running::start(&engine);
    let activity = running.runner.activity();
    wait_for(&engine, &id, |r| r.status == JobStatus::Running).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(engine.cancel_job(&id, &Caller::local()).await.unwrap());
    let started = std::time::Instant::now();
    while activity.busy() {
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the job task waited for the search"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let row = engine.job(&id, &Caller::local()).await.unwrap().unwrap();
    assert_eq!(row.status, JobStatus::Cancelled);
    assert_eq!(total(&row), 0);
    running.shutdown().await;
}

#[tokio::test]
async fn per_host_cap_holds() {
    let site = MockServer::start().await;
    serve(&site, "/list", table_page(80)).await;
    serve_entities(&site, Duration::ZERO).await;
    let dir = TempDir::new().unwrap();
    let engine = engine_with(&dir, config(&dir, 0)).await;
    let list = format!("{}/list", site.uri());
    let (row, view) = run(&engine, spec(json!({"seed_urls": [list]}))).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(total(&row), 50, "the list page and 49 of its 80 links");
    assert_eq!(hits(&site, "/co/").await, 49);
    assert_eq!(
        view.dataset.rows.len(),
        80,
        "every table row, 49 filled further"
    );
}

#[tokio::test]
async fn hostile_list_queues_at_most_100_links() {
    let site = MockServer::start().await;
    // An ItemList takes its links from the whole page, so all 5,000 anchors are candidates.
    let els: Vec<Value> = (0..3)
        .map(|i| {
            json!({"@type":"ListItem","position":i+1,
            "item":{"@type":"Organization","name":format!("Company {i}")}})
        })
        .collect();
    let ld = json!({"@context":"https://schema.org","@type":"ItemList","itemListElement":els});
    let mut body =
        format!("<html><head><script type=\"application/ld+json\">{ld}</script></head><body>");
    for i in 0..5_000 {
        body.push_str(&format!("<a href=\"/x/{i}\">x</a>"));
    }
    serve(&site, "/list", body).await;
    serve_entities(&site, Duration::ZERO).await;
    let dir = TempDir::new().unwrap();
    let engine = engine_with(&dir, config(&dir, 0)).await;
    let list = format!("{}/list", site.uri());
    let (row, _) = run(
        &engine,
        spec(json!({"seed_urls": [list], "max_fetches": 2000})),
    )
    .await;
    assert!(finished(&row));
    assert!(total(&row) <= 101, "{} items queued", total(&row));
    assert!(hits(&site, "/x/").await + hits(&site, "/co/").await <= 100);
}

#[tokio::test]
async fn no_llm_call_when_use_llm_false() {
    let site = MockServer::start().await;
    serve_entities(&site, Duration::ZERO).await;
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&llm)
        .await;
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir, 0);
    c.llm.base_url = Some(format!("{}/v1", llm.uri()).parse().unwrap());
    c.llm.model = Some("test-model".into());
    let engine = engine_with(&dir, c).await;
    let seed = format!("{}/co/1", site.uri());

    let (row, view) = run(&engine, spec(json!({"seed_urls": [seed.clone()]}))).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(view.dataset.rows.len(), 1);
    assert_eq!(view.dataset.rows[0].values["name"], json!("Company 1"));
    assert_eq!(llm.received_requests().await.unwrap().len(), 0);

    // The same page with use_llm asks the model for the missing city: the switch is real.
    let (row, _) = run(&engine, spec(json!({"seed_urls": [seed], "use_llm": true}))).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert!(!llm.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn dataset_resumes_after_restart_without_duplicates() {
    let site = MockServer::start().await;
    serve(&site, "/list", table_page(10)).await;
    serve_entities(&site, Duration::from_millis(300)).await;
    let dir = TempDir::new().unwrap();
    let a = engine_with(&dir, config(&dir, 100)).await;
    let list = format!("{}/list", site.uri());
    let id = a
        .start_dataset(spec(json!({"seed_urls": [list]})), &Caller::local())
        .await
        .unwrap();
    let first = Running::start(&a);
    wait_for(&a, &id, |r| r.counts.done >= 4 && r.counts.running >= 1).await;
    first.shutdown().await;
    let mid = a.job(&id, &Caller::local()).await.unwrap().unwrap();
    assert!(mid.counts.done < 11, "the first runner stopped early");
    drop(a);

    let b = engine_with(&dir, config(&dir, 100)).await;
    let second = Running::start(&b);
    let row = wait_for(&b, &id, finished).await;
    second.shutdown().await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(total(&row), 11, "no item was queued twice");
    assert_eq!(row.counts.done, 11);
    let view = b.dataset(&id, &Caller::local()).await.unwrap().unwrap();
    let names: Vec<&Value> = view
        .dataset
        .rows
        .iter()
        .map(|r| &r.values["name"])
        .collect();
    assert_eq!(names.len(), 10);
    for (i, r) in view.dataset.rows.iter().enumerate() {
        assert_eq!(r.values["name"], json!(format!("Company {i}")));
        assert_eq!(
            r.values["url"],
            json!(format!("https://company{i}.example"))
        );
    }
    for i in 0..10 {
        assert!(hits(&site, &format!("/co/{i}")).await <= 2, "/co/{i}");
    }
    assert!(hits(&site, "/list").await <= 1);
}

/// A dataset job's first stop reason is saved while it runs; a restart must keep it and the
/// finished job must still report it.
#[tokio::test]
async fn a_saved_stop_reason_survives_recovery_and_the_final_state() {
    let site = MockServer::start().await;
    serve_entities(&site, Duration::from_millis(300)).await;
    let seeds: Vec<String> = (0..30).map(|i| format!("{}/co/{i}", site.uri())).collect();
    let dir = TempDir::new().unwrap();
    let a = engine_with(&dir, config(&dir, 100)).await;
    let id = a
        .start_dataset(
            spec(json!({"seed_urls": seeds, "max_fetches": 10})),
            &Caller::local(),
        )
        .await
        .unwrap();
    let first = Running::start(&a);
    wait_for(&a, &id, |r| r.counts.done >= 2 && r.counts.running >= 1).await;
    first.shutdown().await;
    let mid = a.job(&id, &Caller::local()).await.unwrap().unwrap();
    assert_eq!(mid.error.as_deref(), Some("stopped: max_fetches reached"));
    // The requested stop paused the job without counting a recovery (R19).
    assert_eq!(
        (mid.status, mid.recoveries, mid.counts.running),
        (JobStatus::Interrupted, 0, 0)
    );
    drop(a);

    // Then a crash: the job is found `running` at the next start and counts one recovery.
    let db = config(&dir, 0).db_path();
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute("UPDATE jobs SET status = 'running' WHERE id = ?1", [&id])
        .unwrap();
    let mut store = furrowly_core::store::Store::open(&db).unwrap();
    assert_eq!(store.recover_jobs().unwrap(), 1);
    let recovered = store.job(&id).unwrap().unwrap();
    assert_eq!(recovered.status, JobStatus::Interrupted);
    assert_eq!(recovered.recoveries, 1);
    assert_eq!(
        recovered.error.as_deref(),
        Some("stopped: max_fetches reached"),
        "recovery keeps the saved stop reason"
    );
    drop(store);

    let b = engine_with(&dir, config(&dir, 100)).await;
    let second = Running::start(&b);
    let row = wait_for(&b, &id, finished).await;
    second.shutdown().await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.error.as_deref(), Some("stopped: max_fetches reached"));
    assert_eq!(row.counts.done, 10);
    assert_eq!(total(&row), 10);
    let view = b.dataset(&id, &Caller::local()).await.unwrap().unwrap();
    assert_eq!(
        view.stopped.as_deref(),
        Some("stopped: max_fetches reached")
    );
    assert_eq!(view.dataset.rows.len(), 10);
}

#[tokio::test]
async fn start_dataset_refuses_bad_specs_and_the_active_cap() {
    let dir = TempDir::new().unwrap();
    let engine = engine_with(&dir, config(&dir, 0)).await;
    let err = engine
        .start_dataset(spec(json!({"max_fetches": 50_000})), &Caller::local())
        .await
        .unwrap_err();
    assert_eq!(err.to_string(), "max_fetches must be at most 2000");
    let key = Caller {
        key_id: Some("team-key".to_owned()),
        scope: Scope::Index,
        remote: true,
    };
    for _ in 0..5 {
        engine.start_dataset(spec(json!({})), &key).await.unwrap();
    }
    // A key's own cap is 5, whatever the data dir's.
    let err = engine.start_dataset(spec(json!({})), &key).await;
    assert!(matches!(err, Err(JobsError::TooManyForKey)), "{err:?}");
    for _ in 0..15 {
        engine
            .start_dataset(spec(json!({})), &Caller::local())
            .await
            .unwrap();
    }
    let err = engine
        .start_dataset(spec(json!({})), &Caller::local())
        .await;
    assert!(matches!(err, Err(JobsError::TooManyActive)), "{err:?}");
    let jobs = engine.jobs(50, &Caller::local()).await.unwrap();
    let owned = |j: &&JobRow| j.owner.as_deref() == Some("team-key");
    assert_eq!(jobs.iter().filter(owned).count(), 5);
    assert_eq!(
        engine.jobs(50, &key).await.unwrap().len(),
        5,
        "a key lists its own"
    );
    assert_eq!(jobs[0].request["max_fetches"], json!(200));
}

#[tokio::test]
async fn max_seconds_counts_from_the_first_run() {
    let site = MockServer::start().await;
    serve(&site, "/list", table_page(6)).await;
    serve_entities(&site, Duration::from_millis(300)).await;
    let dir = TempDir::new().unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000));
    let open = |clock: &Arc<ManualClock>| {
        let options = EngineOptions {
            clock: Arc::clone(clock) as _,
            ..EngineOptions::default()
        };
        engine_with_options(&dir, config(&dir, 100), options)
    };
    let a = open(&clock).await;
    let list = format!("{}/list", site.uri());
    let id = a
        .start_dataset(
            spec(json!({"seed_urls": [list], "max_seconds": 60})),
            &Caller::local(),
        )
        .await
        .unwrap();
    // Queued for ten minutes before any runner picks it up: that time does not count.
    clock.advance(600);
    let first = Running::start(&a);
    wait_for(&a, &id, |r| r.counts.done >= 2 && r.counts.running >= 1).await;
    first.shutdown().await;
    let mid = a.job(&id, &Caller::local()).await.unwrap().unwrap();
    assert!(!finished(&mid));
    assert_eq!(mid.error, None);
    drop(a);

    // A restart keeps the first run's start: 61 s after it the job stops.
    clock.advance(61);
    let b = open(&clock).await;
    let second = Running::start(&b);
    let row = wait_for(&b, &id, finished).await;
    second.shutdown().await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.error.as_deref(), Some("stopped: max_seconds reached"));
    assert!(row.counts.done < 7, "pending pages were skipped");
}

/// A job that stops (here `max_seconds`) while an item waits to retry must still finish: the
/// waiting item is skipped, not left `running`.
#[tokio::test]
async fn a_stop_while_an_item_waits_for_a_retry_finishes_the_job() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/list"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "120"))
        .mount(&site)
        .await;
    let dir = TempDir::new().unwrap();
    let clock = Arc::new(ManualClock::new(1_000_000));
    let options = EngineOptions {
        clock: Arc::clone(&clock) as _,
        ..EngineOptions::default()
    };
    let engine = engine_with_options(&dir, config(&dir, 0), options).await;
    let id = engine
        .start_dataset(
            spec(json!({"seed_urls": [format!("{}/list", site.uri())], "max_seconds": 60})),
            &Caller::local(),
        )
        .await
        .unwrap();
    let running = Running::start(&engine);
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.error.as_deref(), Some("stopped: max_seconds reached"));
    assert_eq!(row.counts.running, 0);
    running.shutdown().await;
}
