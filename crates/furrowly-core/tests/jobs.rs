//! Job runner tests: batch, crawl and extract jobs against a wiremock site, a temp data dir and
//! in-process parsing. Restart tests build a second engine on the same data dir.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::jobs::runner::{JobRunner, RunnerOptions, StepHook};
use furrowly_core::jobs::webhook::WebhookTarget;
use furrowly_core::jobs::{
    BatchSpec, CrawlSpec, ExtractJobSpec, ItemStatus, JobRow, JobStatus, JobsError,
};
use furrowly_core::map::SitemapMode;
use furrowly_core::schedule::{Clock, ManualClock};
use furrowly_core::scrape::{RenderMode, ScrapeOptions};
use furrowly_core::structured::extract::{ExtractRequest, ExtractTargets};
use furrowly_core::team::{Caller, Scope};
use furrowly_core::urlnorm::Url;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const TEXT: &str = "Ownership is the central idea of Rust. Every value has a single owner, and \
the value is dropped when its owner goes out of scope. Borrowing lets other code read the value \
safely without taking it over, which is checked at compile time by the borrow checker.";

fn page(title: &str, links: &[&str]) -> String {
    let anchors: String = links
        .iter()
        .map(|l| format!("<a href=\"{l}\">link {l}</a> "))
        .collect();
    format!(
        "<html><head><title>{title}</title></head><body><article><h1>{title}</h1>\
         <p>{TEXT}</p><p>{TEXT} {anchors}</p></article></body></html>"
    )
}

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
    let limits = FetchLimits {
        allow_private: true,
        timeout: Duration::from_secs(5),
        ..FetchLimits::default()
    };
    let options = EngineOptions {
        limits,
        ..EngineOptions::default()
    };
    Arc::new(
        Engine::open_with_options(c, options)
            .await
            .unwrap()
            .with_secrets_file(dir.path().join("credentials.toml")),
    )
}

async fn engine(delay_ms: u64) -> (Arc<Engine>, TempDir) {
    let dir = TempDir::new().unwrap();
    let e = engine_with(&dir, config(&dir, delay_ms)).await;
    (e, dir)
}

fn url(site: &MockServer, p: &str) -> Url {
    Url::parse(&format!("{}{p}", site.uri())).unwrap()
}

struct Running {
    notify: Arc<Notify>,
    stop: CancellationToken,
    runner: JobRunner,
}

impl Running {
    fn start(engine: &Arc<Engine>) -> Running {
        Self::start_with(engine, RunnerOptions::default())
    }

    fn start_with(engine: &Arc<Engine>, options: RunnerOptions) -> Running {
        Self::start_stoppable(engine, options, CancellationToken::new())
    }

    fn start_stoppable(
        engine: &Arc<Engine>,
        options: RunnerOptions,
        stop: CancellationToken,
    ) -> Running {
        let notify = Arc::new(Notify::new());
        let runner = JobRunner::start_with(
            Arc::clone(engine),
            Arc::clone(&notify),
            stop.clone(),
            options,
        )
        .unwrap();
        Running {
            notify,
            stop,
            runner,
        }
    }

    /// Like `start`, for a lock a just-killed runtime may still be releasing.
    async fn start_when_free(engine: &Arc<Engine>) -> Running {
        for _ in 0..100 {
            let notify = Arc::new(Notify::new());
            let stop = CancellationToken::new();
            if let Ok(runner) =
                JobRunner::start(Arc::clone(engine), Arc::clone(&notify), stop.clone())
            {
                return Running {
                    notify,
                    stop,
                    runner,
                };
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("the job runner lock was never released");
    }

    async fn shutdown(self) {
        self.stop.cancel();
        self.runner.join().await;
    }
}

fn finished(row: &JobRow) -> bool {
    matches!(
        row.status,
        JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled
    )
}

async fn wait_for(engine: &Engine, id: &str, ok: impl Fn(&JobRow) -> bool) -> JobRow {
    for _ in 0..600 {
        if let Some(row) = engine.job(id, &Caller::local()).await.unwrap()
            && ok(&row)
        {
            return row;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("job {id} did not reach the expected state");
}

async fn hits(site: &MockServer, p: &str) -> usize {
    site.received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == p)
        .count()
}

async fn done_urls(engine: &Engine, id: &str) -> Vec<String> {
    let page = engine
        .job_results(id, 0, 1000, 1 << 30, &Caller::local())
        .await
        .unwrap();
    let mut urls: Vec<String> = page.items.iter().map(|i| i.url.path().to_owned()).collect();
    urls.sort();
    urls
}

fn crawl(seed: Url) -> CrawlSpec {
    let mut spec = CrawlSpec::new(seed);
    spec.sitemap = SitemapMode::Skip;
    spec
}

fn batch(urls: Vec<Url>) -> BatchSpec {
    BatchSpec::new(urls)
}

#[tokio::test]
async fn batch_scrape_completes_with_results() {
    let site = MockServer::start().await;
    for p in ["/a", "/b", "/c"] {
        serve(&site, p, page(&format!("Page {p}"), &[])).await;
    }
    let (engine, _dir) = engine(0).await;
    let urls = ["/a", "/b", "/c"].map(|p| url(&site, p)).to_vec();
    let id = engine
        .start_batch(batch(urls), None, &Caller::local())
        .await
        .unwrap();
    let running = Running::start(&engine);
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.counts.done, 3);
    let page = engine
        .job_results(&id, 0, 10, 1 << 20, &Caller::local())
        .await
        .unwrap();
    assert_eq!(page.items.len(), 3);
    let doc = page.items[0].result.as_ref().unwrap();
    assert!(doc["markdown"].as_str().unwrap().contains("borrow checker"));
    assert_eq!(doc["metadata"]["title"], "Page /a");
    assert_eq!(doc["metadata"]["statusCode"], 200);
    assert!(doc.get("html").is_none(), "only requested formats");
    assert!(row.expires_at.is_some());
    running.shutdown().await;
}

#[tokio::test]
async fn crawl_follows_include_exclude_and_depth() {
    let site = MockServer::start().await;
    serve(
        &site,
        "/docs/",
        page(
            "Start",
            &[
                "/docs/a",
                "/docs/old",
                "/blog/post",
                "http://other.example.com/docs/x",
            ],
        ),
    )
    .await;
    serve(&site, "/docs/a", page("A", &["/docs/b", "/docs/old/deep"])).await;
    serve(&site, "/docs/b", page("B", &["/docs/c"])).await;
    serve(&site, "/docs/c", page("C", &["/docs/d"])).await;
    for p in ["/docs/old", "/blog/post", "/docs/d", "/docs/old/deep"] {
        serve(&site, p, page("Other", &[])).await;
    }
    let (engine, _dir) = engine(0).await;
    let mut spec = crawl(url(&site, "/docs/"));
    spec.include = vec!["^/docs/".into()];
    spec.exclude = vec!["^/docs/old".into()];
    spec.max_depth = 2;
    let id = engine
        .start_crawl(spec, None, &Caller::local())
        .await
        .unwrap();
    let running = Running::start(&engine);
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(
        done_urls(&engine, &id).await,
        ["/docs/", "/docs/a", "/docs/b"]
    );
    for p in ["/docs/old", "/docs/old/deep", "/blog/post", "/docs/c"] {
        assert_eq!(hits(&site, p).await, 0, "{p} must not be fetched");
    }
    running.shutdown().await;
}

#[tokio::test]
async fn crawl_respects_limit_and_robots() {
    let site = MockServer::start().await;
    serve_robots(&site, "User-agent: *\nDisallow: /private\n").await;
    let links = ["/p1", "/p2", "/p3", "/p4", "/private/x"];
    serve(&site, "/", page("Home", &links)).await;
    for p in ["/p1", "/p2", "/p3", "/p4", "/private/x"] {
        serve(&site, p, page(p, &[])).await;
    }
    let (engine, _dir) = engine(0).await;
    let running = Running::start(&engine);

    let mut limited = crawl(url(&site, "/"));
    limited.limit = 3;
    let id = engine
        .start_crawl(limited, None, &Caller::local())
        .await
        .unwrap();
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.max_items, 3);
    let total = row.counts.done + row.counts.failed + row.counts.skipped;
    assert_eq!(total, 3, "the limit bounds every item");

    let full = crawl(url(&site, "/"));
    let id = engine
        .start_crawl(full, None, &Caller::local())
        .await
        .unwrap();
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    let errors = engine.job_errors(&id, &Caller::local()).await.unwrap();
    assert_eq!(errors.len(), 1);
    assert_eq!(errors[0].status, ItemStatus::Skipped);
    assert_eq!(errors[0].error.as_deref(), Some("robots.txt"));
    assert_eq!(
        hits(&site, "/private/x").await,
        0,
        "robots-denied: no fetch"
    );
    running.shutdown().await;
}

async fn serve_robots(site: &MockServer, body: &str) {
    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/plain"),
        )
        .mount(site)
        .await;
}

#[tokio::test]
async fn crawl_uses_sitemap_urls() {
    let site = MockServer::start().await;
    let sitemap = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><urlset \
         xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\"><url><loc>{0}/s1</loc></url>\
         <url><loc>{0}/s2</loc></url><url><loc>http://elsewhere.example.com/s3</loc></url></urlset>",
        site.uri()
    );
    Mock::given(method("GET"))
        .and(path("/sitemap.xml"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sitemap.into_bytes(), "application/xml"),
        )
        .mount(&site)
        .await;
    for p in ["/", "/s1", "/s2"] {
        serve(&site, p, page(p, &[])).await;
    }
    let (engine, _dir) = engine(0).await;
    let running = Running::start(&engine);
    let mut with_seed = crawl(url(&site, "/"));
    with_seed.sitemap = SitemapMode::Include;
    let a = engine
        .start_crawl(with_seed, None, &Caller::local())
        .await
        .unwrap();
    let mut only = crawl(url(&site, "/"));
    only.sitemap = SitemapMode::Only;
    let b = engine
        .start_crawl(only, None, &Caller::local())
        .await
        .unwrap();
    running.notify.notify_one();
    wait_for(&engine, &a, finished).await;
    wait_for(&engine, &b, finished).await;
    assert_eq!(done_urls(&engine, &a).await, ["/", "/s1", "/s2"]);
    assert_eq!(done_urls(&engine, &b).await, ["/s1", "/s2"]);
    running.shutdown().await;
}

/// Ten pages, each answering after 100 ms so shutdown lands mid-item.
async fn slow_site(n: usize) -> (MockServer, Vec<Url>) {
    let site = MockServer::start().await;
    let mut urls = Vec::new();
    for i in 0..n {
        let p = format!("/s{i}");
        Mock::given(method("GET"))
            .and(path(p.as_str()))
            .respond_with(html(page(&p, &[])).set_delay(Duration::from_millis(100)))
            .mount(&site)
            .await;
        urls.push(url(&site, &p));
    }
    (site, urls)
}

#[tokio::test]
async fn job_resumes_after_restart_without_duplicates() {
    let (site, urls) = slow_site(10).await;
    let dir = TempDir::new().unwrap();
    let a = engine_with(&dir, config(&dir, 200)).await;
    let id = a
        .start_batch(batch(urls), None, &Caller::local())
        .await
        .unwrap();
    let first = Running::start(&a);
    first.notify.notify_one();
    wait_for(&a, &id, |r| r.counts.done >= 3 && r.counts.running >= 1).await;
    first.shutdown().await;
    let mid = a.job(&id, &Caller::local()).await.unwrap().unwrap();
    assert!(mid.counts.done < 10, "the first runner stopped early");
    // A requested stop pauses the job itself (R19): its leases are back in the queue and no
    // recovery is counted.
    assert_eq!(mid.status, JobStatus::Interrupted);
    assert_eq!((mid.counts.running, mid.recoveries), (0, 0));
    assert!(mid.counts.pending >= 1, "work remains after the stop");
    let done_before = a
        .job_results(&id, 0, 100, 1 << 20, &Caller::local())
        .await
        .unwrap()
        .items;
    let hits_before = hits(&site, done_before[0].url.path()).await;
    drop(a);

    let db_path = config(&dir, 200).db_path();
    let mut store = furrowly_core::store::Store::open(&db_path).unwrap();
    assert_eq!(store.recover_jobs().unwrap(), 0, "nothing was left running");
    let recovered = store.job(&id).unwrap().unwrap();
    assert_eq!(recovered.status, JobStatus::Interrupted);
    assert_eq!(recovered.counts.running, 0);
    assert_eq!(recovered.counts.pending, mid.counts.pending);
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let recoveries: i64 = conn
        .query_row("SELECT recoveries FROM jobs WHERE id=?1", [&id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(recoveries, 0);
    let pending_url: String = conn
        .query_row(
            "SELECT url FROM job_items WHERE job_id=?1 AND status='pending' ORDER BY seq LIMIT 1",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    drop(conn);
    drop(store);

    let b = engine_with(&dir, config(&dir, 200)).await;
    let second = Running::start(&b);
    let row = wait_for(&b, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.counts.done, 10);
    let done = done_urls(&b, &id).await;
    let mut unique = done.clone();
    unique.dedup();
    assert_eq!(unique.len(), 10);
    let done_after = b
        .job_results(&id, 0, 100, 1 << 20, &Caller::local())
        .await
        .unwrap()
        .items;
    for item in &done_before {
        assert_eq!(
            done_after
                .iter()
                .find(|other| other.seq == item.seq)
                .unwrap()
                .result,
            item.result
        );
    }
    assert_eq!(hits(&site, done_before[0].url.path()).await, hits_before);
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let recoveries: i64 = conn
        .query_row("SELECT recoveries FROM jobs WHERE id=?1", [&id], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(recoveries, 0);
    let documents: i64 = conn
        .query_row(
            "SELECT count(*) FROM documents WHERE url=?1",
            [&pending_url],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(documents, 1);
    for i in 0..10 {
        assert!(hits(&site, &format!("/s{i}")).await <= 2, "/s{i}");
    }
    second.shutdown().await;
}

fn target(hook: &MockServer) -> WebhookTarget {
    WebhookTarget {
        url: Url::parse(&format!("{}/hook", hook.uri())).unwrap(),
        headers: Default::default(),
        metadata: json!({"run": 1}),
        events: Vec::new(),
        remote: false,
    }
}

fn hooked(dir: &TempDir, hook: &MockServer, delay_ms: u64) -> Config {
    let mut c = config(dir, delay_ms);
    c.api.webhook_allow_local = vec![hook.uri()];
    c
}

/// Answers 200, or 500 for page events other than the first two while `blocked`; logs every request with its status.
struct Gated {
    blocked: Arc<AtomicBool>,
    log: Arc<Mutex<Vec<(Value, u16)>>>,
}

impl Respond for Gated {
    fn respond(&self, r: &Request) -> ResponseTemplate {
        let body: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
        let source = body["data"][0]["metadata"]["sourceURL"]
            .as_str()
            .unwrap_or("");
        let refuse = self.blocked.load(Ordering::SeqCst)
            && body["type"] == "batch_scrape.page"
            && !source.ends_with("/s0")
            && !source.ends_with("/s1");
        let status = if refuse { 500 } else { 200 };
        self.log.lock().unwrap().push((body, status));
        ResponseTemplate::new(status)
    }
}

fn acked(log: &Mutex<Vec<(Value, u16)>>, kind: &str) -> Vec<String> {
    log.lock()
        .unwrap()
        .iter()
        .filter(|(b, status)| *status == 200 && b["type"] == kind)
        .map(|(b, _)| {
            b["data"][0]["metadata"]["sourceURL"]
                .as_str()
                .unwrap_or("")
                .to_owned()
        })
        .collect()
}

/// The first runner lives in its own runtime that is killed with events still queued, like a
/// process crash; the target refuses page events meanwhile, so some are never acknowledged.
#[tokio::test]
async fn webhook_events_not_resent_after_restart() {
    let (_site, urls) = slow_site(6).await;
    let blocked = Arc::new(AtomicBool::new(false));
    let log = Arc::new(Mutex::new(Vec::new()));
    blocked.store(true, Ordering::SeqCst);
    let hook = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(Gated {
            blocked: Arc::clone(&blocked),
            log: Arc::clone(&log),
        })
        .mount(&hook)
        .await;
    let dir = Arc::new(TempDir::new().unwrap());
    let config_a = hooked(&dir, &hook, 100);
    let tgt = target(&hook);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (dir_a, log_a) = (Arc::clone(&dir), Arc::clone(&log));
    let id = rt
        .spawn(async move {
            let a = engine_with(&dir_a, config_a).await;
            let id = a
                .start_batch(batch(urls), Some(tgt), &Caller::local())
                .await
                .unwrap();
            let first = Running::start(&a);
            first.notify.notify_one();
            for _ in 0..500 {
                let refused = log_a.lock().unwrap().iter().any(|(_, s)| *s == 500);
                if refused && acked(&log_a, "batch_scrape.page").len() == 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            id
        })
        .await
        .unwrap();
    rt.shutdown_background();
    let before = acked(&log, "batch_scrape.page");
    assert!(
        before.len() == 2,
        "stopped with events undelivered: {before:?}"
    );
    assert!(log.lock().unwrap().iter().any(|(_, s)| *s == 500));
    blocked.store(false, Ordering::SeqCst);

    let b = engine_with(&dir, hooked(&dir, &hook, 100)).await;
    let second = Running::start_when_free(&b).await;
    let row = wait_for(&b, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    for _ in 0..200 {
        if !acked(&log, "batch_scrape.completed").is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(acked(&log, "batch_scrape.started").len(), 1);
    assert_eq!(acked(&log, "batch_scrape.completed").len(), 1);
    let pages = acked(&log, "batch_scrape.page");
    let mut sorted = pages.clone();
    sorted.sort();
    assert_eq!(pages, sorted, "item order");
    sorted.dedup();
    assert_eq!(pages.len(), 6, "each page acknowledged: {pages:?}");
    assert_eq!(sorted.len(), 6, "none acknowledged twice");
    assert_eq!(
        pages[..before.len()],
        before[..],
        "delivered ones kept their place"
    );
    second.shutdown().await;
}

/// The job finishes while its target still refuses the first event, and the process dies with
/// the closing event queued behind it. The next start sends what the target never saw, once.
#[tokio::test]
async fn closing_webhook_event_replayed_after_a_crash() {
    let site = MockServer::start().await;
    serve(&site, "/a", page("A", &[])).await;
    let blocked = Arc::new(AtomicBool::new(true));
    let log = Arc::new(Mutex::new(Vec::new()));
    let hook = MockServer::start().await;
    let (gate, hook_log) = (Arc::clone(&blocked), Arc::clone(&log));
    Mock::given(method("POST"))
        .respond_with(move |r: &Request| {
            let body: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
            let status = if gate.load(Ordering::SeqCst) {
                500
            } else {
                200
            };
            hook_log.lock().unwrap().push((body, status));
            ResponseTemplate::new(status)
        })
        .mount(&hook)
        .await;
    let dir = Arc::new(TempDir::new().unwrap());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let (dir_a, config_a, tgt, a_url) = (
        Arc::clone(&dir),
        hooked(&dir, &hook, 0),
        target(&hook),
        url(&site, "/a"),
    );
    let id = rt
        .spawn(async move {
            let a = engine_with(&dir_a, config_a).await;
            let id = a
                .start_batch(batch(vec![a_url]), Some(tgt), &Caller::local())
                .await
                .unwrap();
            let first = Running::start(&a);
            first.notify.notify_one();
            wait_for(&a, &id, finished).await;
            id
        })
        .await
        .unwrap();
    rt.shutdown_background();
    assert!(log.lock().unwrap().iter().all(|(_, s)| *s == 500));
    blocked.store(false, Ordering::SeqCst);

    for _ in 0..2 {
        let b = engine_with(&dir, hooked(&dir, &hook, 0)).await;
        let running = Running::start_when_free(&b).await;
        for _ in 0..200 {
            if !acked(&log, "batch_scrape.completed").is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        // Wait for the delivered number to be stored before the next start.
        let row = wait_for(&b, &id, |r| r.webhook_seq == 2).await;
        assert_eq!(row.status, JobStatus::Completed);
        running.shutdown().await;
    }
    assert_eq!(acked(&log, "batch_scrape.completed").len(), 1);
    assert_eq!(acked(&log, "batch_scrape.page").len(), 1);
}

#[tokio::test]
async fn cancel_stops_new_items() {
    let (site, urls) = slow_site(8).await;
    let (engine, _dir) = engine(300).await;
    let id = engine
        .start_batch(batch(urls), None, &Caller::local())
        .await
        .unwrap();
    let running = Running::start(&engine);
    running.notify.notify_one();
    wait_for(&engine, &id, |r| r.counts.done >= 1).await;
    assert!(engine.cancel_job(&id, &Caller::local()).await.unwrap());
    let at_cancel = site.received_requests().await.unwrap().len();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let row = engine.job(&id, &Caller::local()).await.unwrap().unwrap();
    assert_eq!(row.status, JobStatus::Cancelled, "never marked done");
    assert!(row.counts.done < 8);
    assert_eq!(row.counts.running, 0);
    assert_eq!(row.counts.pending, 0);
    let after = site.received_requests().await.unwrap().len();
    assert!(after <= at_cancel + 1, "no new items after cancel");
    assert!(
        !engine.cancel_job(&id, &Caller::local()).await.unwrap(),
        "already finished"
    );
    running.shutdown().await;
}

#[tokio::test]
async fn second_runner_refused() {
    let (engine, _dir) = engine(0).await;
    let first = Running::start(&engine);
    let err = JobRunner::start(
        Arc::clone(&engine),
        Arc::new(Notify::new()),
        CancellationToken::new(),
    )
    .err()
    .unwrap();
    assert!(matches!(&err, JobsError::Invalid(m) if m == "job runner already running"));
    first.shutdown().await;
    let again = Running::start(&engine);
    again.shutdown().await;
}

#[tokio::test]
async fn too_many_active_jobs_rejected() {
    let site = MockServer::start().await;
    serve(&site, "/a", page("A", &[])).await;
    let (engine, _dir) = engine(0).await;
    for _ in 0..20 {
        engine
            .start_batch(batch(vec![url(&site, "/a")]), None, &Caller::local())
            .await
            .unwrap();
    }
    let err = engine
        .start_batch(batch(vec![url(&site, "/a")]), None, &Caller::local())
        .await
        .unwrap_err();
    assert!(matches!(err, JobsError::TooManyActive));
    let err = engine
        .start_crawl(crawl(url(&site, "/a")), None, &Caller::local())
        .await
        .unwrap_err();
    assert!(matches!(err, JobsError::TooManyActive));
}

#[tokio::test]
async fn over_budget_refuses_jobs() {
    let site = MockServer::start().await;
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir, 0);
    c.storage_budget_bytes = 1;
    let engine = engine_with(&dir, c).await;
    let err = engine
        .start_batch(batch(vec![url(&site, "/a")]), None, &Caller::local())
        .await
        .unwrap_err();
    assert!(matches!(err, JobsError::OverBudget));
}

/// A finished job row that claims `bytes` of stored results.
fn fake_finished_job(dir: &TempDir, id: &str, bytes: u64) {
    rusqlite::Connection::open(dir.path().join("furrowly.db"))
        .unwrap()
        .execute(
            "INSERT INTO jobs (id, kind, status, request, max_items, result_bytes, created_at,
             updated_at, finished_at, expires_at)
             VALUES (?1, 'batch_scrape', 'completed', '{}', 1, ?2, 1, 1, 1, 9999999999)",
            rusqlite::params![id, bytes as i64],
        )
        .unwrap();
}

/// The smallest budget: stored job results are capped at the 50 MB floor.
async fn small_budget_engine() -> (Arc<Engine>, TempDir) {
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir, 0);
    c.storage_budget_bytes = 50_000_000;
    let e = engine_with(&dir, c).await;
    (e, dir)
}

#[tokio::test]
async fn stored_job_results_at_the_cap_refuse_new_jobs() {
    let site = MockServer::start().await;
    let (engine, dir) = small_budget_engine().await;
    fake_finished_job(&dir, "big", 50_000_000);
    let err = engine
        .start_batch(batch(vec![url(&site, "/a")]), None, &Caller::local())
        .await
        .unwrap_err();
    assert!(matches!(err, JobsError::OverBudget));
}

#[tokio::test]
async fn running_job_stops_adding_results_at_the_total_cap() {
    let site = MockServer::start().await;
    serve(&site, "/a", page("A", &[])).await;
    let (engine, dir) = small_budget_engine().await;
    let id = engine
        .start_batch(batch(vec![url(&site, "/a")]), None, &Caller::local())
        .await
        .unwrap();
    // Just under the cap: no page fits beside what other jobs already hold.
    fake_finished_job(&dir, "other", 49_999_900);
    let running = Running::start(&engine);
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.counts.done, 0);
    assert_eq!(row.counts.skipped, 1);
    assert_eq!(row.error.as_deref(), Some("result size cap reached"));
    running.shutdown().await;
}

#[tokio::test]
async fn expire_jobs_drops_finished_jobs_past_retention() {
    let (engine, dir) = engine(0).await;
    fake_finished_job(&dir, "old", 10);
    rusqlite::Connection::open(dir.path().join("furrowly.db"))
        .unwrap()
        .execute("UPDATE jobs SET expires_at = 1 WHERE id = 'old'", [])
        .unwrap();
    assert_eq!(engine.expire_jobs().await.unwrap(), 1);
    assert!(engine.job("old", &Caller::local()).await.unwrap().is_none());
}

#[tokio::test]
async fn browser_busy_items_are_retried_before_they_fail() {
    let site = MockServer::start().await;
    serve(&site, "/a", page("A", &[])).await;
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir, 0);
    // A browser that "exists" but never has a free session: no process is ever started.
    c.browser.executable = Some(std::env::current_exe().unwrap());
    c.browser.max_sessions = 0;
    let engine = engine_with(&dir, c).await;
    let mut spec = batch(vec![url(&site, "/a")]);
    spec.scrape.render = RenderMode::Always;
    let id = engine
        .start_batch(spec, None, &Caller::local())
        .await
        .unwrap();
    let tries = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&tries);
    let options = RunnerOptions::with_item_hook(Arc::new(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    }))
    .busy_backoff(Duration::from_millis(5));
    let running = Running::start_with(&engine, options);
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.status, JobStatus::Failed);
    assert_eq!(row.counts.failed, 1);
    // Twenty tries, not one: a busy browser is not a permanent failure.
    assert_eq!(tries.load(Ordering::SeqCst), 20);
    let errors = engine.job_errors(&id, &Caller::local()).await.unwrap();
    assert_eq!(errors[0].error.as_deref(), Some("browser busy"));
    running.shutdown().await;
}

#[tokio::test]
async fn browser_busy_extract_items_are_retried_before_they_fail() {
    let site = MockServer::start().await;
    serve(&site, "/a", page("A", &[])).await;
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir, 0);
    // A browser that "exists" but never has a free session: no process is ever started.
    c.browser.executable = Some(std::env::current_exe().unwrap());
    c.browser.max_sessions = 0;
    let engine = engine_with(&dir, c).await;
    let request = ExtractRequest {
        targets: ExtractTargets::Urls(vec![url(&site, "/a").to_string()]),
        schema: Some(json!({"type": "object", "properties": {"name": {"type": "string"}}})),
        instructions: None,
        selectors: Default::default(),
        render: RenderMode::Always,
        include_subdomains: false,
        use_sitemap: true,
        index: true,
        use_llm: true,
    };
    let id = engine
        .start_extract(
            ExtractJobSpec {
                request,
                show_sources: false,
            },
            &Caller::local(),
        )
        .await
        .unwrap();
    let tries = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&tries);
    let options = RunnerOptions::with_item_hook(Arc::new(move |_| {
        counter.fetch_add(1, Ordering::SeqCst);
    }))
    .busy_backoff(Duration::from_millis(5));
    let running = Running::start_with(&engine, options);
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.status, JobStatus::Failed);
    assert_eq!(tries.load(Ordering::SeqCst), 20);
    let errors = engine.job_errors(&id, &Caller::local()).await.unwrap();
    assert_eq!(errors[0].error.as_deref(), Some("browser busy"));
    running.shutdown().await;
}

/// Records when each request arrives.
struct Stamp(Arc<Mutex<Vec<Instant>>>);

impl Respond for Stamp {
    fn respond(&self, r: &Request) -> ResponseTemplate {
        if r.url.path() != "/robots.txt" {
            self.0.lock().unwrap().push(Instant::now());
        }
        html(page("T", &[]))
    }
}

#[tokio::test]
async fn per_host_delay_between_items() {
    let site = MockServer::start().await;
    let stamps = Arc::new(Mutex::new(Vec::new()));
    Mock::given(method("GET"))
        .respond_with(Stamp(Arc::clone(&stamps)))
        .mount(&site)
        .await;
    let (engine, _dir) = engine(2000).await;
    let urls = vec![url(&site, "/x"), url(&site, "/y")];
    let id = engine
        .start_batch(batch(urls), None, &Caller::local())
        .await
        .unwrap();
    let running = Running::start(&engine);
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.counts.done, 2);
    let at = stamps.lock().unwrap().clone();
    let pages: Vec<Instant> = at.into_iter().collect();
    assert!(pages.len() >= 2);
    let gap = pages[pages.len() - 1].duration_since(pages[pages.len() - 2]);
    assert!(gap >= Duration::from_millis(1900), "gap {gap:?}");
    running.shutdown().await;
}

#[tokio::test]
async fn expired_jobs_deleted() {
    let site = MockServer::start().await;
    serve(&site, "/a", page("A", &[])).await;
    let dir = TempDir::new().unwrap();
    let clock = Arc::new(ManualClock::new(1_700_000_000));
    let limits = FetchLimits {
        allow_private: true,
        timeout: Duration::from_secs(5),
        ..FetchLimits::default()
    };
    let options = EngineOptions {
        limits,
        clock: clock.clone(),
        ..EngineOptions::default()
    };
    let engine = Arc::new(
        Engine::open_with_options(config(&dir, 0), options)
            .await
            .unwrap(),
    );
    let id = engine
        .start_batch(batch(vec![url(&site, "/a")]), None, &Caller::local())
        .await
        .unwrap();
    let running = Running::start(&engine);
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.expires_at, Some(1_700_000_000 + 24 * 3600));
    clock.advance(25 * 3600);
    running.notify.notify_one();
    for _ in 0..100 {
        if engine.job(&id, &Caller::local()).await.unwrap().is_none() {
            running.shutdown().await;
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("expired job was not deleted");
}

#[tokio::test]
async fn extract_job_merges_pages() {
    let site = MockServer::start().await;
    let ld = |body: &str| {
        format!(
            "<!doctype html><html><head><title>P</title><script type=\"application/ld+json\">{body}\
             </script></head><body><h1>P</h1><p>{TEXT}</p></body></html>"
        )
    };
    serve(
        &site,
        "/one",
        ld(r#"{"@context":"https://schema.org","@type":"Product","name":"Acme Widget"}"#),
    )
    .await;
    serve(
        &site,
        "/two",
        ld(r#"{"@context":"https://schema.org","@type":"Product","name":"Other","description":"A fine widget"}"#),
    )
    .await;
    let (engine, _dir) = engine(0).await;
    let request = ExtractRequest {
        targets: ExtractTargets::Urls(vec![
            url(&site, "/one").to_string(),
            url(&site, "/two").to_string(),
        ]),
        schema: Some(json!({
            "type": "object",
            "properties": {"name": {"type": "string"}, "description": {"type": "string"}},
            "required": ["name", "description"]
        })),
        instructions: None,
        selectors: Default::default(),
        render: RenderMode::Never,
        include_subdomains: false,
        use_sitemap: true,
        index: true,
        use_llm: true,
    };
    let id = engine
        .start_extract(
            ExtractJobSpec {
                request,
                show_sources: false,
            },
            &Caller::local(),
        )
        .await
        .unwrap();
    let running = Running::start(&engine);
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.counts.done, 2);
    let merged = engine
        .extract_job_result(&id, &Caller::local())
        .await
        .unwrap()
        .unwrap();
    assert!(merged.valid, "{:?}", merged.errors);
    assert_eq!(merged.data["name"], "Acme Widget", "first page wins");
    assert_eq!(merged.data["description"], "A fine widget");
    assert_eq!(merged.pages.len(), 2);
    running.shutdown().await;
}

#[tokio::test]
async fn invalid_specs_rejected_at_creation() {
    let site = MockServer::start().await;
    let (engine, _dir) = engine(0).await;
    let seed = url(&site, "/");
    let bad = |spec: CrawlSpec| {
        let engine = Arc::clone(&engine);
        async move {
            engine
                .start_crawl(spec, None, &Caller::local())
                .await
                .unwrap_err()
        }
    };

    let mut s = crawl(seed.clone());
    s.scrape.profile = Some("work".into());
    assert!(
        matches!(bad(s).await, JobsError::Invalid(m) if m == "jobs cannot use browser profiles")
    );
    let mut s = crawl(seed.clone());
    s.include = vec!["(".into()];
    assert!(matches!(bad(s).await, JobsError::Invalid(_)));
    let mut s = crawl(seed.clone());
    s.exclude = vec![format!("{}{}", "a".repeat(300), ".*{1000}{1000}")];
    assert!(matches!(bad(s).await, JobsError::Invalid(_)));
    let mut s = crawl(seed.clone());
    s.include = vec!["a".repeat(513)];
    assert!(matches!(bad(s).await, JobsError::Invalid(_)));
    let mut s = crawl(seed.clone());
    s.include = (0..101).map(|i| format!("^/p{i}")).collect();
    assert!(matches!(bad(s).await, JobsError::Invalid(_)));
    let mut s = crawl(seed.clone());
    s.limit = 1001;
    assert!(matches!(bad(s).await, JobsError::Invalid(_)));
    let mut s = crawl(seed.clone());
    s.max_depth = 11;
    assert!(matches!(bad(s).await, JobsError::Invalid(_)));

    let many: Vec<Url> = (0..1001).map(|i| url(&site, &format!("/p{i}"))).collect();
    let err = engine
        .start_batch(batch(many), None, &Caller::local())
        .await
        .unwrap_err();
    assert!(matches!(err, JobsError::Invalid(_)));
    let mut profiled = batch(vec![seed.clone()]);
    profiled.scrape = ScrapeOptions {
        profile: Some("work".into()),
        ..ScrapeOptions::default()
    };
    let err = engine
        .start_batch(profiled, None, &Caller::local())
        .await
        .unwrap_err();
    assert!(matches!(err, JobsError::Invalid(_)));
    assert_eq!(
        engine.jobs(10, &Caller::local()).await.unwrap().len(),
        0,
        "nothing was stored"
    );
}

#[tokio::test]
async fn panic_in_item_doesnt_kill_runner() {
    let site = MockServer::start().await;
    for p in ["/ok1", "/boom", "/ok2", "/after"] {
        serve(&site, p, page(p, &[])).await;
    }
    let (engine, _dir) = engine(0).await;
    let seen = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&seen);
    let options = RunnerOptions::with_item_hook(Arc::new(move |u: &Url| {
        counter.fetch_add(1, Ordering::SeqCst);
        assert!(!u.path().contains("boom"), "item panic");
    }));
    let running = Running::start_with(&engine, options);
    let urls = ["/ok1", "/boom", "/ok2"].map(|p| url(&site, p)).to_vec();
    let id = engine
        .start_batch(batch(urls), None, &Caller::local())
        .await
        .unwrap();
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!((row.counts.done, row.counts.failed), (2, 1));
    let errors = engine.job_errors(&id, &Caller::local()).await.unwrap();
    assert_eq!(errors[0].error.as_deref(), Some("internal error"));

    let id = engine
        .start_batch(batch(vec![url(&site, "/after")]), None, &Caller::local())
        .await
        .unwrap();
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert!(seen.load(Ordering::SeqCst) >= 4);
    running.shutdown().await;
}

#[tokio::test]
async fn corrupt_row_isolated() {
    let site = MockServer::start().await;
    serve(&site, "/a", page("A", &[])).await;
    let (engine, dir) = engine(0).await;
    let wrong_shape = engine
        .start_batch(batch(vec![url(&site, "/a")]), None, &Caller::local())
        .await
        .unwrap();
    let bad_json = engine
        .start_batch(batch(vec![url(&site, "/a")]), None, &Caller::local())
        .await
        .unwrap();
    let good = engine
        .start_batch(batch(vec![url(&site, "/a")]), None, &Caller::local())
        .await
        .unwrap();
    let db = dir.path().join("furrowly.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE jobs SET request = '{\"urls\": 5}' WHERE id = ?1",
        [&wrong_shape],
    )
    .unwrap();
    conn.execute(
        "UPDATE jobs SET request = 'not json {' WHERE id = ?1",
        [&bad_json],
    )
    .unwrap();
    let running = Running::start(&engine);
    running.notify.notify_one();
    let ok = wait_for(&engine, &good, finished).await;
    assert_eq!(ok.status, JobStatus::Completed);
    let row = wait_for(&engine, &wrong_shape, finished).await;
    assert_eq!(row.status, JobStatus::Failed);
    assert_eq!(row.error.as_deref(), Some("invalid job request"));
    // The undecodable row no longer reads through the API; look at it directly.
    let mut status = String::new();
    for _ in 0..100 {
        status = conn
            .query_row("SELECT status FROM jobs WHERE id = ?1", [&bad_json], |r| {
                r.get(0)
            })
            .unwrap();
        if status == "failed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(status, "failed");
    running.shutdown().await;
}

#[tokio::test]
async fn crawl_delay_longer_than_item_timeout_still_fetches_every_item() {
    let site = MockServer::start().await;
    serve_robots(&site, "User-agent: *\nCrawl-delay: 1\n").await;
    for p in ["/a", "/b", "/c"] {
        serve(&site, p, page(p, &[])).await;
    }
    let (engine, _dir) = engine(0).await;
    let running = Running::start_with(
        &engine,
        RunnerOptions::default().item_timeout(Duration::from_millis(400)),
    );
    let urls = ["/a", "/b", "/c"].map(|p| url(&site, p)).to_vec();
    let id = engine
        .start_batch(batch(urls), None, &Caller::local())
        .await
        .unwrap();
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(
        (row.status, row.counts.done, row.counts.failed),
        (JobStatus::Completed, 3, 0),
        "waiting at the host gate is not item time"
    );
    running.shutdown().await;
}

/// A job item cut by the item timeout is a deadline drop: its scrape counts as
/// `budget_exhausted`, not a plain `cancelled` drop.
#[tokio::test]
async fn a_timed_out_job_item_scrape_is_counted_as_budget_exhausted() {
    let (_site, urls) = slow_site(1).await;
    let (a, _dir) = engine(0).await;
    let id = a
        .start_batch(batch(urls), None, &Caller::local())
        .await
        .unwrap();
    let running = Running::start_with(
        &a,
        RunnerOptions::default().item_timeout(Duration::from_millis(20)),
    );
    running.notify.notify_one();
    let row = wait_for(&a, &id, finished).await;
    running.shutdown().await;
    assert_eq!(row.status, JobStatus::Failed);
    let counters = a.counters_snapshot();
    assert_eq!(counters.budget_exhausted, 1, "{counters:?}");
    assert_eq!(counters.scrape_outcomes["cancelled"], 0, "{counters:?}");
}

#[tokio::test]
async fn same_host_starts_stay_spaced_under_slot_contention() {
    let site = MockServer::start().await;
    let starts = Arc::new(Mutex::new(Vec::new()));
    Mock::given(method("GET"))
        .respond_with(Stamp(Arc::clone(&starts)))
        .mount(&site)
        .await;
    let other = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(html(page("slow", &[])).set_delay(Duration::from_millis(800)))
        .mount(&other)
        .await;
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir, 300);
    c.crawl.concurrency = 1;
    c.api.max_running_jobs = 3;
    let engine = engine_with(&dir, c).await;
    let running = Running::start(&engine);
    // The only slot is busy with the other host when the same-host jobs arrive.
    let slow = engine
        .start_batch(batch(vec![url(&other, "/slow")]), None, &Caller::local())
        .await
        .unwrap();
    running.notify.notify_one();
    for _ in 0..200 {
        if !other.received_requests().await.unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let mut ids = Vec::new();
    for _ in 0..2 {
        let urls = ["/1", "/2", "/3"].map(|p| url(&site, p)).to_vec();
        ids.push(
            engine
                .start_batch(batch(urls), None, &Caller::local())
                .await
                .unwrap(),
        );
    }
    running.notify.notify_one();
    for id in ids.iter().chain([&slow]) {
        let row = wait_for(&engine, id, finished).await;
        assert_eq!(row.counts.failed, 0);
    }
    let mut at = starts.lock().unwrap().clone();
    at.sort();
    assert_eq!(at.len(), 6);
    for pair in at.windows(2) {
        let gap = pair[1].duration_since(pair[0]);
        assert!(gap >= Duration::from_millis(250), "starts {gap:?} apart");
    }
    running.shutdown().await;
}

/// The page's links must be stored before the page is marked done, so a crash between the two
/// steps cannot lose the subtree.
#[tokio::test]
async fn crawl_links_survive_a_crash_between_the_steps() {
    let site = MockServer::start().await;
    serve(&site, "/", page("Home", &["/a", "/b"])).await;
    serve(&site, "/a", page("A", &[])).await;
    serve(&site, "/b", page("B", &[])).await;
    let dir = TempDir::new().unwrap();
    let a = engine_with(&dir, config(&dir, 0)).await;
    let id = a
        .start_crawl(crawl(url(&site, "/")), None, &Caller::local())
        .await
        .unwrap();
    let stop = CancellationToken::new();
    let (token, fired) = (stop.clone(), Arc::new(AtomicBool::new(false)));
    let hook: StepHook = Arc::new(move |u: &Url| {
        let crash = u.path() == "/" && !fired.swap(true, Ordering::SeqCst);
        if crash {
            token.cancel();
        }
        crash
    });
    let first = Running::start_stoppable(&a, RunnerOptions::default().step_hook(hook), stop);
    first.notify.notify_one();
    first.runner.join().await;
    drop(a);

    let b = engine_with(&dir, config(&dir, 0)).await;
    let second = Running::start(&b);
    let row = wait_for(&b, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(done_urls(&b, &id).await, ["/", "/a", "/b"]);
    second.shutdown().await;
}

#[tokio::test]
async fn panic_of_a_whole_job_task_fails_that_job_cleanly() {
    let site = MockServer::start().await;
    for p in ["/p1", "/p2", "/p3", "/fine"] {
        serve(&site, p, page(p, &[])).await;
    }
    let (engine, _dir) = engine(0).await;
    let hook: StepHook = Arc::new(|u: &Url| {
        assert!(u.path() != "/p1", "job task panic");
        false
    });
    let running = Running::start_with(&engine, RunnerOptions::default().step_hook(hook));
    let urls = ["/p1", "/p2", "/p3"].map(|p| url(&site, p)).to_vec();
    let id = engine
        .start_batch(batch(urls), None, &Caller::local())
        .await
        .unwrap();
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.status, JobStatus::Failed);
    assert_eq!(row.error.as_deref(), Some("internal error"));
    assert_eq!((row.counts.running, row.counts.pending), (0, 0));
    let next = engine
        .start_batch(batch(vec![url(&site, "/fine")]), None, &Caller::local())
        .await
        .unwrap();
    running.notify.notify_one();
    let row = wait_for(&engine, &next, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    running.shutdown().await;
}

#[tokio::test]
async fn cancel_during_seeding_frees_the_runner() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/sitemap.xml"))
        .respond_with(ResponseTemplate::new(404).set_delay(Duration::from_secs(4)))
        .mount(&site)
        .await;
    serve(&site, "/", page("Home", &[])).await;
    serve(&site, "/b", page("B", &[])).await;
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir, 0);
    c.api.max_running_jobs = 1;
    let engine = engine_with(&dir, c).await;
    let running = Running::start(&engine);
    let mut spec = crawl(url(&site, "/"));
    spec.sitemap = SitemapMode::Include;
    let seeding = engine
        .start_crawl(spec, None, &Caller::local())
        .await
        .unwrap();
    running.notify.notify_one();
    wait_for(&engine, &seeding, |r| r.status == JobStatus::Running).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(engine.cancel_job(&seeding, &Caller::local()).await.unwrap());
    let started = Instant::now();
    let next = engine
        .start_batch(batch(vec![url(&site, "/b")]), None, &Caller::local())
        .await
        .unwrap();
    running.notify.notify_one();
    let row = wait_for(&engine, &next, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    running.shutdown().await;
}

#[tokio::test]
async fn sitemap_urls_respect_a_zero_depth_limit() {
    let site = MockServer::start().await;
    let sitemap = format!(
        "<?xml version=\"1.0\"?><urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\
         <url><loc>{}/s1</loc></url></urlset>",
        site.uri()
    );
    Mock::given(method("GET"))
        .and(path("/sitemap.xml"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(sitemap.into_bytes(), "application/xml"),
        )
        .mount(&site)
        .await;
    for p in ["/", "/s1"] {
        serve(&site, p, page(p, &[])).await;
    }
    let (engine, _dir) = engine(0).await;
    let running = Running::start(&engine);
    let mut spec = crawl(url(&site, "/"));
    spec.sitemap = SitemapMode::Include;
    spec.max_depth = 0;
    let id = engine
        .start_crawl(spec, None, &Caller::local())
        .await
        .unwrap();
    running.notify.notify_one();
    wait_for(&engine, &id, finished).await;
    assert_eq!(done_urls(&engine, &id).await, ["/"]);
    running.shutdown().await;
}

#[tokio::test]
async fn creation_errors_keep_their_public_text() {
    let (engine, _dir) = engine(0).await;
    let request = ExtractRequest {
        targets: ExtractTargets::Urls(vec!["not a url".into()]),
        schema: Some(json!({"type": "object", "properties": {"a": {"type": "string"}}})),
        instructions: None,
        selectors: Default::default(),
        render: RenderMode::Never,
        include_subdomains: false,
        use_sitemap: true,
        index: true,
        use_llm: true,
    };
    let err = engine
        .start_extract(
            ExtractJobSpec {
                request,
                show_sources: false,
            },
            &Caller::local(),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err, JobsError::Invalid(m) if m.starts_with("invalid URL")),
        "{err}"
    );
}

#[tokio::test]
async fn runner_activity_is_busy_while_a_job_runs() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/slow"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(Duration::from_millis(800))
                .set_body_raw(page("Slow", &[]).into_bytes(), "text/html"),
        )
        .mount(&site)
        .await;
    let (engine, _dir) = engine(0).await;
    let running = Running::start(&engine);
    let activity = running.runner.activity();
    assert!(!activity.busy(), "nothing queued");
    let id = engine
        .start_batch(batch(vec![url(&site, "/slow")]), None, &Caller::local())
        .await
        .unwrap();
    running.notify.notify_one();
    let mut seen = false;
    for _ in 0..200 {
        if activity.busy() {
            seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(seen, "a running job is activity");
    wait_for(&engine, &id, finished).await;
    for _ in 0..200 {
        if !activity.busy() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!activity.busy(), "idle again once the job is done");
    running.shutdown().await;
}

#[tokio::test]
async fn job_readers_and_cancel_follow_the_owner() {
    let (_site, urls) = slow_site(2).await;
    let (engine, _dir) = engine(0).await;
    let key = |id: &str, scope| Caller {
        key_id: Some(id.to_owned()),
        scope,
        remote: true,
    };
    let (a, b) = (key("key-a", Scope::Index), key("key-b", Scope::Index));
    let id = engine.start_batch(batch(urls), None, &a).await.unwrap();
    // The runner is not started: the job stays queued.
    let admin = key("key-b", Scope::Admin);
    for seen in [&a, &admin, &Caller::local()] {
        assert!(engine.job(&id, seen).await.unwrap().is_some());
        assert!(engine.job_errors(&id, seen).await.is_ok());
    }
    // Another key gets what an unknown id gets, from every reader and from cancel.
    assert!(engine.job(&id, &b).await.unwrap().is_none());
    assert!(engine.job("nope", &b).await.unwrap().is_none());
    assert!(matches!(
        engine.job_results(&id, 0, 10, 1 << 20, &b).await,
        Err(JobsError::NotFound)
    ));
    assert!(matches!(
        engine.job_errors(&id, &b).await,
        Err(JobsError::NotFound)
    ));
    assert!(!engine.cancel_job(&id, &b).await.unwrap());
    assert!(engine.jobs(10, &b).await.unwrap().is_empty());
    assert_eq!(engine.jobs(10, &a).await.unwrap().len(), 1);
    assert_eq!(engine.jobs(10, &Caller::local()).await.unwrap().len(), 1);
    let row = engine.job(&id, &a).await.unwrap().unwrap();
    assert_eq!(
        row.status,
        JobStatus::Queued,
        "the refused cancel changed nothing"
    );
    assert!(engine.cancel_job(&id, &a).await.unwrap());
}

/// First request 429 with `Retry-After`, then the page.
struct LimitedOnce {
    calls: AtomicUsize,
    retry_after: &'static str,
}

impl Respond for LimitedOnce {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        if self.calls.fetch_add(1, Ordering::SeqCst) == 0 {
            ResponseTemplate::new(429).insert_header("retry-after", self.retry_after)
        } else {
            html(page("Limited", &[]))
        }
    }
}

#[tokio::test]
async fn a_rate_limited_item_waits_outside_its_slot_and_then_succeeds() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/limited"))
        .respond_with(LimitedOnce {
            calls: AtomicUsize::new(0),
            retry_after: "1",
        })
        .mount(&site)
        .await;
    serve(&site, "/b", page("B", &[])).await;
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir, 0);
    c.crawl.concurrency = 2;
    let (engine, clock) = engine_with_clock(&dir, c).await;
    let id = engine
        .start_batch(
            batch(vec![url(&site, "/limited"), url(&site, "/b")]),
            None,
            &Caller::local(),
        )
        .await
        .unwrap();
    let running = Running::start(&engine);
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.counts.done, 2);
    // Both items share one host: /limited waits out its Retry-After outside its slot, so
    // /b runs while it waits. Assert that property, not the arrival order of the first two
    // concurrent requests (which flips under load): the retry comes after /b ran, and the
    // wait was taken on the manual clock.
    let order: Vec<String> = site
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.url.path().to_owned())
        .filter(|p| p != "/robots.txt")
        .collect();
    assert_eq!(
        order.iter().filter(|p| *p == "/limited").count(),
        2,
        "{order:?}"
    );
    assert_eq!(order.iter().filter(|p| *p == "/b").count(), 1, "{order:?}");
    let first_limited = order.iter().position(|p| p == "/limited").unwrap();
    let retried = order.iter().rposition(|p| p == "/limited").unwrap();
    let b = order.iter().position(|p| p == "/b").unwrap();
    assert!(first_limited < retried, "retried after the 429: {order:?}");
    assert!(
        b < retried,
        "the other item ran before the retry: {order:?}"
    );
    assert!(
        clock.now_ms() >= 1_800_000_000_000 + 1_000,
        "the wait was taken on the manual clock"
    );
    running.shutdown().await;
}

#[tokio::test]
async fn a_forbidden_item_fails_after_one_request() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/denied"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&site)
        .await;
    let (engine, _dir) = engine(0).await;
    let id = engine
        .start_batch(batch(vec![url(&site, "/denied")]), None, &Caller::local())
        .await
        .unwrap();
    let running = Running::start(&engine);
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.counts.done, 0);
    assert_eq!(hits(&site, "/denied").await, 1);
    running.shutdown().await;
}

async fn engine_with_clock(dir: &TempDir, c: Config) -> (Arc<Engine>, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(1_800_000_000));
    let options = EngineOptions {
        limits: FetchLimits {
            allow_private: true,
            timeout: Duration::from_secs(5),
            ..FetchLimits::default()
        },
        clock: clock.clone(),
        ..EngineOptions::default()
    };
    let engine = Engine::open_with_options(c, options).await.unwrap();
    (
        Arc::new(engine.with_secrets_file(dir.path().join("credentials.toml"))),
        clock,
    )
}

#[tokio::test]
async fn waiting_retries_do_not_hold_leases_and_use_the_clock_seam() {
    let site = MockServer::start().await;
    let limited = ["/l1", "/l2", "/l3", "/l4"];
    for p in limited {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(LimitedOnce {
                calls: AtomicUsize::new(0),
                retry_after: "30",
            })
            .mount(&site)
            .await;
    }
    serve(&site, "/other", page("Other", &[])).await;
    let dir = TempDir::new().unwrap();
    let mut c = config(&dir, 0);
    c.crawl.concurrency = 4;
    let (engine, clock) = engine_with_clock(&dir, c).await;
    let mut urls: Vec<Url> = limited.iter().map(|p| url(&site, p)).collect();
    urls.push(url(&site, "/other"));
    let id = engine
        .start_batch(batch(urls), None, &Caller::local())
        .await
        .unwrap();
    let started = Instant::now();
    let running = Running::start(&engine);
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.counts.done, 5);
    // Four items waiting on a 429 never block the fifth: it ran before any retry. The waits
    // were taken on the manual clock (30 s each), not slept.
    let order: Vec<String> = site
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| r.url.path().to_owned())
        .filter(|p| p != "/robots.txt")
        .collect();
    let other = order.iter().position(|p| p == "/other").unwrap();
    let before = order[..other].iter().filter(|p| *p != "/other").count();
    assert_eq!(before, 4, "{order:?}");
    assert_eq!(order.len(), 9);
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "no real 30 s waits"
    );
    assert!(clock.now_ms() >= 1_800_000_000_000 + 30_000);
    running.shutdown().await;
}

#[tokio::test]
async fn retry_after_past_the_window_fails_the_item_with_the_advice() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/slow"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "3600"))
        .mount(&site)
        .await;
    let dir = TempDir::new().unwrap();
    let (engine, _clock) = engine_with_clock(&dir, config(&dir, 0)).await;
    let id = engine
        .start_batch(batch(vec![url(&site, "/slow")]), None, &Caller::local())
        .await
        .unwrap();
    let running = Running::start(&engine);
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.counts.done, 0);
    assert_eq!(row.counts.failed, 1);
    assert_eq!(
        hits(&site, "/slow").await,
        1,
        "not retried before the advised time"
    );
    let errors = engine.job_errors(&id, &Caller::local()).await.unwrap();
    let error = errors[0].error.as_deref().unwrap_or_default();
    assert!(
        error.contains("rate_limited") && error.contains("3600"),
        "{error}"
    );
    running.shutdown().await;
}

// ---- H4 job-state recovery: a crawl killed midway ----

/// A site of `n` pages under `/p{i}`, each with its own text, behind a seed page `/` that
/// links to all of them. The pages answer after a short delay so several are in flight.
async fn many_page_site(n: usize) -> (MockServer, Url) {
    let site = MockServer::start().await;
    let links: Vec<String> = (0..n).map(|i| format!("/p{i}")).collect();
    let refs: Vec<&str> = links.iter().map(String::as_str).collect();
    serve(&site, "/", page("Index", &refs)).await;
    for i in 0..n {
        let body = format!(
            "<html><head><title>Page {i}</title></head><body><article><h1>Page {i}</h1>\
             <p>{TEXT} This is page number {i} and it says something only it says: marker{i}x.</p>\
             </article></body></html>"
        );
        Mock::given(method("GET"))
            .and(path(format!("/p{i}")))
            .respond_with(html(body).set_delay(Duration::from_millis(40)))
            .mount(&site)
            .await;
    }
    let seed = url(&site, "/");
    (site, seed)
}

/// `(url, id, content_hash, fetched_at)` of every stored document on the site, by URL.
fn stored_docs(db: &std::path::Path, site: &MockServer) -> Vec<(String, i64, String, i64)> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare(
            "SELECT url, id, content_hash, fetched_at FROM documents WHERE url LIKE ?1 ORDER BY url",
        )
        .unwrap();
    stmt.query_map([format!("{}%", site.uri())], |r| {
        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
    })
    .unwrap()
    .map(Result::unwrap)
    .collect()
}

/// Kills the first runner (as a crash would: leases stay `running`) once `after` pages have
/// reached the commit step.
fn crash_after(after: usize, stop: &CancellationToken) -> StepHook {
    let (token, seen) = (stop.clone(), Arc::new(AtomicUsize::new(0)));
    Arc::new(move |_: &Url| {
        if seen.fetch_add(1, Ordering::SeqCst) + 1 >= after {
            token.cancel();
            return true;
        }
        false
    })
}

#[tokio::test]
async fn a_crawl_killed_midway_resumes_the_remaining_pages_and_commits_none_twice() {
    const PAGES: usize = 60;
    let (site, seed) = many_page_site(PAGES).await;
    let dir = TempDir::new().unwrap();
    let db = config(&dir, 0).db_path();
    let a = engine_with(&dir, config(&dir, 0)).await;
    let mut spec = crawl(seed);
    spec.max_depth = 1;
    let id = a.start_crawl(spec, None, &Caller::local()).await.unwrap();
    let stop = CancellationToken::new();
    let first = Running::start_stoppable(
        &a,
        RunnerOptions::default().step_hook(crash_after(25, &stop)),
        stop,
    );
    first.notify.notify_one();
    first.runner.join().await;
    let mid = a.job(&id, &Caller::local()).await.unwrap().unwrap();
    drop(a);
    assert!(
        (10..PAGES as u32).contains(&mid.counts.done),
        "killed midway: {mid:?}"
    );
    assert!(mid.counts.pending > 0, "work remains: {mid:?}");

    // What the dead process had committed.
    let docs_before = stored_docs(&db, &site);
    let done_before = {
        let conn = rusqlite::Connection::open(&db).unwrap();
        let mut stmt = conn
            .prepare("SELECT url FROM job_items WHERE job_id = ?1 AND status = 'done'")
            .unwrap();
        stmt.query_map([&id], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect::<Vec<_>>()
    };
    let mut hits_before = std::collections::HashMap::new();
    for u in &done_before {
        let p = Url::parse(u).unwrap().path().to_owned();
        hits_before.insert(p.clone(), hits(&site, &p).await);
    }
    assert_eq!(done_before.len() as u32, mid.counts.done);

    // The restart marks the job interrupted and requeues the leases; nothing finished moves.
    let mut store = furrowly_core::store::Store::open(&db).unwrap();
    assert_eq!(store.recover_jobs().unwrap(), 1);
    let recovered = store.job(&id).unwrap().unwrap();
    assert_eq!(recovered.status, JobStatus::Interrupted);
    assert_eq!(recovered.recoveries, 1);
    assert_eq!(recovered.counts.done, mid.counts.done);
    assert_eq!(recovered.counts.running, 0);
    assert!(recovered.counts.pending >= mid.counts.pending);
    drop(store);

    let b = engine_with(&dir, config(&dir, 0)).await;
    let second = Running::start(&b);
    let row = wait_for(&b, &id, finished).await;
    second.shutdown().await;
    assert_eq!(row.status, JobStatus::Completed, "{row:?}");
    assert_eq!(row.counts.done as usize, PAGES + 1, "every page finished");
    assert_eq!(
        (row.counts.pending, row.counts.running, row.counts.failed),
        (0, 0, 0)
    );
    assert_eq!(row.recoveries, 1);

    // One document per URL. Pages marked done before the kill were not touched again (exact
    // id, hash and fetched_at). A page indexed but killed before its done step is legitimately
    // fetched again on resume, which rewrites `fetched_at`; it keeps its id and hash.
    let docs_after = stored_docs(&db, &site);
    assert_eq!(docs_after.len(), PAGES + 1);
    assert_eq!(
        docs_before
            .iter()
            .filter(|d| done_before.contains(&d.0))
            .count(),
        done_before.len(),
        "every page done before the kill has its document"
    );
    for before in &docs_before {
        let after = docs_after.iter().find(|d| d.0 == before.0).unwrap();
        if done_before.contains(&before.0) {
            assert_eq!(
                after, before,
                "a page done before the kill was rewritten: {}",
                before.0
            );
        } else {
            assert_eq!(
                (after.1, &after.2),
                (before.1, &before.2),
                "a re-fetched page changed id or hash: {}",
                before.0
            );
        }
    }
    for u in &done_before {
        let p = Url::parse(u).unwrap().path().to_owned();
        assert_eq!(hits(&site, &p).await, hits_before[&p], "{p} fetched again");
    }
    // A page that was leased at the kill may be fetched again, never more than once more.
    for i in 0..PAGES {
        assert!(hits(&site, &format!("/p{i}")).await <= 2, "/p{i}");
    }
    let items = b
        .job_results(&id, 0, 1000, 1 << 30, &Caller::local())
        .await
        .unwrap()
        .items;
    let mut urls: Vec<String> = items.iter().map(|i| i.url.to_string()).collect();
    urls.sort();
    urls.dedup();
    assert_eq!(urls.len(), PAGES + 1, "no URL is listed twice");
}

/// Resumed work keeps one document per canonical URL (fragment and tracking variants fold into
/// it) and never merges two distinct sources that happen to carry identical text.
#[tokio::test]
async fn a_resumed_crawl_dedups_by_canonical_url_and_keeps_distinct_sources() {
    let site = MockServer::start().await;
    serve(
        &site,
        "/",
        page(
            "Index",
            &[
                "/a",
                "/a#section",
                "/a?utm_source=news",
                "/dup1",
                "/dup2",
                "/b",
            ],
        ),
    )
    .await;
    serve(&site, "/a", page("A", &[])).await;
    serve(&site, "/b", page("B", &[])).await;
    // Two different URLs with the very same page.
    serve(&site, "/dup1", page("Twin", &[])).await;
    serve(&site, "/dup2", page("Twin", &[])).await;
    let dir = TempDir::new().unwrap();
    let db = config(&dir, 0).db_path();
    let a = engine_with(&dir, config(&dir, 0)).await;
    let mut spec = crawl(url(&site, "/"));
    spec.max_depth = 1;
    let id = a.start_crawl(spec, None, &Caller::local()).await.unwrap();
    let stop = CancellationToken::new();
    // Crash when the seed page itself is about to commit: its links are stored, nothing else is.
    let first = Running::start_stoppable(
        &a,
        RunnerOptions::default().step_hook(crash_after(1, &stop)),
        stop,
    );
    first.notify.notify_one();
    first.runner.join().await;
    drop(a);

    let b = engine_with(&dir, config(&dir, 0)).await;
    let second = Running::start(&b);
    let row = wait_for(&b, &id, finished).await;
    second.shutdown().await;
    assert_eq!(row.status, JobStatus::Completed, "{row:?}");
    // /, /a (three spellings), /dup1, /dup2, /b.
    assert_eq!(
        done_urls(&b, &id).await,
        ["/", "/a", "/b", "/dup1", "/dup2"]
    );
    assert_eq!(hits(&site, "/a").await, 1, "the spellings are one fetch");

    let docs = stored_docs(&db, &site);
    let paths: Vec<String> = docs
        .iter()
        .map(|d| Url::parse(&d.0).unwrap().path().to_owned())
        .collect();
    assert_eq!(paths, ["/", "/a", "/b", "/dup1", "/dup2"]);
    let hash = |p: &str| docs.iter().find(|d| d.0.ends_with(p)).unwrap().2.clone();
    assert_eq!(hash("/dup1"), hash("/dup2"), "same content, same hash");
    let ids: std::collections::HashSet<i64> = docs.iter().map(|d| d.1).collect();
    assert_eq!(ids.len(), 5, "two sources with one hash stay two documents");
}

/// A job whose runner dies over and over stops after the bound, says so, and says how often.
#[tokio::test]
async fn a_job_that_keeps_getting_interrupted_fails_with_a_clear_visible_state() {
    let (site, seed) = many_page_site(6).await;
    let dir = TempDir::new().unwrap();
    let db = config(&dir, 0).db_path();
    let a = engine_with(&dir, config(&dir, 0)).await;
    let id = a
        .start_crawl(crawl(seed), None, &Caller::local())
        .await
        .unwrap();
    drop(a);
    let _ = &site;
    // Three crashes, each followed by a restart that recovers the job.
    for round in 1..=3u32 {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute("UPDATE jobs SET status = 'running' WHERE id = ?1", [&id])
            .unwrap();
        drop(conn);
        let mut store = furrowly_core::store::Store::open(&db).unwrap();
        assert_eq!(store.recover_jobs().unwrap(), 1);
        let row = store.job(&id).unwrap().unwrap();
        assert_eq!(
            (row.status, row.recoveries),
            (JobStatus::Interrupted, round)
        );
    }
    // The fourth restart finds it running again.
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute("UPDATE jobs SET status = 'running' WHERE id = ?1", [&id])
        .unwrap();
    drop(conn);
    let b = engine_with(&dir, config(&dir, 0)).await;
    let runner = Running::start(&b);
    let row = wait_for(&b, &id, finished).await;
    runner.shutdown().await;
    assert_eq!(row.status, JobStatus::Failed);
    assert_eq!(row.recoveries, furrowly_core::jobs::MAX_RECOVERIES);
    assert_eq!(
        row.error.as_deref(),
        Some("interrupted: exceeded 3 recoveries")
    );
    assert_eq!(row.counts.running + row.counts.pending, 0, "{row:?}");
}

/// Quitting the app is not a crash: a job stopped cleanly any number of times pauses as
/// `interrupted`, spends no recovery, and still finishes (ruling R19).
#[tokio::test]
async fn a_job_stopped_cleanly_many_times_still_completes() {
    let (_site, urls) = slow_site(20).await;
    let dir = TempDir::new().unwrap();
    let a = engine_with(&dir, config(&dir, 200)).await;
    let id = a
        .start_batch(batch(urls), None, &Caller::local())
        .await
        .unwrap();
    for round in 1..=5u32 {
        let runner = Running::start(&a);
        runner.notify.notify_one();
        wait_for(&a, &id, |r| {
            r.counts.done >= 2 * round && r.counts.running >= 1
        })
        .await;
        runner.shutdown().await;
        let row = a.job(&id, &Caller::local()).await.unwrap().unwrap();
        assert_eq!(
            (row.status, row.recoveries, row.counts.running),
            (JobStatus::Interrupted, 0, 0),
            "round {round}: {row:?}"
        );
        assert!(row.counts.pending >= 1, "round {round}: {row:?}");
    }
    let runner = Running::start(&a);
    runner.notify.notify_one();
    let row = wait_for(&a, &id, finished).await;
    runner.shutdown().await;
    assert_eq!(row.status, JobStatus::Completed, "{row:?}");
    assert_eq!(row.counts.done, 20);
    assert_eq!(row.recoveries, 0);
    assert_eq!(row.error, None);
}

/// A job of an expired key that was running when the process died: the key-expiry sweep must
/// run before recovery and webhook replay. Recovery first would fail it ("exceeded 3
/// recoveries", which replays a `failed` event to the key's webhook); the sweep first
/// cancels it.
#[tokio::test]
async fn restart_sweeps_expired_keys_before_recovering_their_jobs() {
    let (site, urls) = slow_site(2).await;
    let dir = TempDir::new().unwrap();
    let (engine, clock) = engine_with_clock(&dir, config(&dir, 0)).await;
    // Near the real time: the store stamps some rows with it, and a far-future engine clock
    // would delete them as expired at once.
    let real = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    clock.set(real);
    let expires = real + 100;
    let key = engine
        .create_api_key("exp".into(), Scope::Index, None, Some(expires))
        .await
        .unwrap();
    let caller = Caller {
        key_id: Some(key.id.clone()),
        scope: Scope::Index,
        remote: true,
    };
    let id = engine
        .start_batch(batch(urls), None, &caller)
        .await
        .unwrap();
    let changed = rusqlite::Connection::open(dir.path().join("furrowly.db"))
        .unwrap()
        .execute(
            "UPDATE jobs SET status = 'running', recoveries = 3 WHERE id = ?1",
            [&id],
        )
        .unwrap();
    assert_eq!(changed, 1);
    clock.advance(200);
    let running = Running::start(&engine);
    running.notify.notify_one();
    tokio::time::sleep(Duration::from_secs(2)).await;
    let (status, error): (String, Option<String>) =
        rusqlite::Connection::open(dir.path().join("furrowly.db"))
            .unwrap()
            .query_row("SELECT status, error FROM jobs WHERE id = ?1", [&id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
    assert_eq!((status.as_str(), error), ("cancelled", None));
    assert_eq!(hits(&site, "/s0").await + hits(&site, "/s1").await, 0);
    running.shutdown().await;
}

/// A team key reads an item error for an excluded host: the same generic text any other
/// policy refusal gets, never the exclusion list's wording. The owner still reads the reason.
#[tokio::test]
async fn job_item_errors_do_not_reveal_exclusions_to_a_key() {
    let (_site, urls) = slow_site(1).await;
    let (engine, _dir) = engine(0).await;
    let key = Caller {
        key_id: Some("key-a".to_owned()),
        scope: Scope::Index,
        remote: true,
    };
    let id = engine.start_batch(batch(urls), None, &key).await.unwrap();
    engine.add_excluded_domain("127.0.0.1").await.unwrap();
    let running = Running::start(&engine);
    running.notify.notify_one();
    wait_for(&engine, &id, finished).await;
    let own = engine.job_errors(&id, &Caller::local()).await.unwrap();
    assert!(
        own.iter().any(|i| i
            .error
            .as_deref()
            .is_some_and(|e| e.contains("excluded domain"))),
        "{own:?}"
    );
    let seen = engine.job_errors(&id, &key).await.unwrap();
    assert!(!seen.is_empty());
    for item in &seen {
        let e = item.error.as_deref().unwrap_or_default();
        assert!(!e.contains("exclu"), "{e}");
    }
    let page = engine.job_results(&id, 0, 10, 1 << 20, &key).await.unwrap();
    assert!(
        page.items
            .iter()
            .all(|i| !i.error.as_deref().unwrap_or("").contains("exclu"))
    );
    running.shutdown().await;
}
