//! Job runner tests: batch, crawl and extract jobs against a wiremock site, a temp data dir and
//! in-process parsing. Restart tests build a second engine on the same data dir.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::jobs::runner::{JobRunner, RunnerOptions};
use furrowly_core::jobs::webhook::WebhookTarget;
use furrowly_core::jobs::{
    BatchSpec, CrawlSpec, ExtractJobSpec, ItemStatus, JobRow, JobStatus, JobsError,
};
use furrowly_core::map::SitemapMode;
use furrowly_core::schedule::ManualClock;
use furrowly_core::scrape::{RenderMode, ScrapeOptions};
use furrowly_core::structured::extract::{ExtractRequest, ExtractTargets};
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
        ddg_min_interval_secs: 0,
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
        let notify = Arc::new(Notify::new());
        let stop = CancellationToken::new();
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
        if let Some(row) = engine.job(id).await.unwrap()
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
    let page = engine.job_results(id, 0, 1000, 1 << 30).await.unwrap();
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
    let id = engine.start_batch(batch(urls), None).await.unwrap();
    let running = Running::start(&engine);
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.counts.done, 3);
    let page = engine.job_results(&id, 0, 10, 1 << 20).await.unwrap();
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
    let id = engine.start_crawl(spec, None).await.unwrap();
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
    let id = engine.start_crawl(limited, None).await.unwrap();
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.max_items, 3);
    let total = row.counts.done + row.counts.failed + row.counts.skipped;
    assert_eq!(total, 3, "the limit bounds every item");

    let full = crawl(url(&site, "/"));
    let id = engine.start_crawl(full, None).await.unwrap();
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    let errors = engine.job_errors(&id).await.unwrap();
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
    let a = engine.start_crawl(with_seed, None).await.unwrap();
    let mut only = crawl(url(&site, "/"));
    only.sitemap = SitemapMode::Only;
    let b = engine.start_crawl(only, None).await.unwrap();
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
    let id = a.start_batch(batch(urls), None).await.unwrap();
    let first = Running::start(&a);
    first.notify.notify_one();
    wait_for(&a, &id, |r| r.counts.done >= 3).await;
    first.shutdown().await;
    let mid = a.job(&id).await.unwrap().unwrap();
    assert!(mid.counts.done < 10, "the first runner stopped early");
    drop(a);

    let b = engine_with(&dir, config(&dir, 200)).await;
    let second = Running::start(&b);
    let row = wait_for(&b, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.counts.done, 10);
    let done = done_urls(&b, &id).await;
    let mut unique = done.clone();
    unique.dedup();
    assert_eq!(unique.len(), 10);
    for i in 0..10 {
        assert!(hits(&site, &format!("/s{i}")).await <= 2, "/s{i}");
    }
    second.shutdown().await;
}

async fn webhook_receiver() -> MockServer {
    let hook = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&hook)
        .await;
    hook
}

async fn events(hook: &MockServer) -> Vec<Value> {
    hook.received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect()
}

fn target(hook: &MockServer) -> WebhookTarget {
    WebhookTarget {
        url: Url::parse(&format!("{}/hook", hook.uri())).unwrap(),
        headers: Default::default(),
        metadata: json!({"run": 1}),
        events: Vec::new(),
    }
}

fn hooked(dir: &TempDir, hook: &MockServer, delay_ms: u64) -> Config {
    let mut c = config(dir, delay_ms);
    c.api.webhook_allow_local = vec![hook.uri()];
    c
}

fn typed(events: &[Value], kind: &str) -> Vec<Value> {
    events
        .iter()
        .filter(|e| e["type"] == kind)
        .cloned()
        .collect()
}

#[tokio::test]
async fn webhook_events_not_resent_after_restart() {
    let (site, urls) = slow_site(6).await;
    let hook = webhook_receiver().await;
    let dir = TempDir::new().unwrap();
    let a = engine_with(&dir, hooked(&dir, &hook, 400)).await;
    let id = a
        .start_batch(batch(urls), Some(target(&hook)))
        .await
        .unwrap();
    let first = Running::start(&a);
    first.notify.notify_one();
    // Stop right after a page event was delivered, so nothing is queued or in flight.
    let mut stopped = false;
    for _ in 0..400 {
        let done = a.job(&id).await.unwrap().unwrap().counts.done as usize;
        let delivered = typed(&events(&hook).await, "batch_scrape.page").len();
        if done >= 2 && delivered == done {
            stopped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(stopped);
    first.shutdown().await;
    drop(a);

    let b = engine_with(&dir, hooked(&dir, &hook, 400)).await;
    let second = Running::start(&b);
    let row = wait_for(&b, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    for _ in 0..200 {
        if !typed(&events(&hook).await, "batch_scrape.completed").is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let all = events(&hook).await;
    assert_eq!(typed(&all, "batch_scrape.started").len(), 1);
    assert_eq!(typed(&all, "batch_scrape.completed").len(), 1);
    let pages = typed(&all, "batch_scrape.page");
    assert_eq!(pages.len(), 6, "each item exactly once");
    let mut sources: Vec<&str> = pages
        .iter()
        .map(|p| p["data"][0]["metadata"]["sourceURL"].as_str().unwrap())
        .collect();
    sources.sort();
    sources.dedup();
    assert_eq!(sources.len(), 6);
    assert!(all.iter().all(|e| e["id"] == id.as_str()));
    assert!(all.iter().all(|e| e["metadata"] == json!({"run": 1})));
    // Page events arrive in item order.
    let order: Vec<&str> = pages
        .iter()
        .map(|p| p["data"][0]["metadata"]["sourceURL"].as_str().unwrap())
        .collect();
    let mut sorted = order.clone();
    sorted.sort();
    assert_eq!(order, sorted);
    drop(site);
    second.shutdown().await;
}

#[tokio::test]
async fn cancel_stops_new_items() {
    let (site, urls) = slow_site(8).await;
    let (engine, _dir) = engine(300).await;
    let id = engine.start_batch(batch(urls), None).await.unwrap();
    let running = Running::start(&engine);
    running.notify.notify_one();
    wait_for(&engine, &id, |r| r.counts.done >= 1).await;
    assert!(engine.cancel_job(&id).await.unwrap());
    let at_cancel = site.received_requests().await.unwrap().len();
    tokio::time::sleep(Duration::from_millis(1200)).await;
    let row = engine.job(&id).await.unwrap().unwrap();
    assert_eq!(row.status, JobStatus::Cancelled, "never marked done");
    assert!(row.counts.done < 8);
    assert_eq!(row.counts.running, 0);
    assert_eq!(row.counts.pending, 0);
    let after = site.received_requests().await.unwrap().len();
    assert!(after <= at_cancel + 1, "no new items after cancel");
    assert!(!engine.cancel_job(&id).await.unwrap(), "already finished");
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
            .start_batch(batch(vec![url(&site, "/a")]), None)
            .await
            .unwrap();
    }
    let err = engine
        .start_batch(batch(vec![url(&site, "/a")]), None)
        .await
        .unwrap_err();
    assert!(matches!(err, JobsError::TooManyActive));
    let err = engine
        .start_crawl(crawl(url(&site, "/a")), None)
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
        .start_batch(batch(vec![url(&site, "/a")]), None)
        .await
        .unwrap_err();
    assert!(matches!(err, JobsError::OverBudget));
}

/// Records when each request arrives.
struct Stamp(Arc<Mutex<Vec<Instant>>>);

impl Respond for Stamp {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        self.0.lock().unwrap().push(Instant::now());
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
    let id = engine.start_batch(batch(urls), None).await.unwrap();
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
        .start_batch(batch(vec![url(&site, "/a")]), None)
        .await
        .unwrap();
    let running = Running::start(&engine);
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.expires_at, Some(1_700_000_000 + 24 * 3600));
    clock.advance(25 * 3600);
    running.notify.notify_one();
    for _ in 0..100 {
        if engine.job(&id).await.unwrap().is_none() {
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
    };
    let id = engine
        .start_extract(ExtractJobSpec { request })
        .await
        .unwrap();
    let running = Running::start(&engine);
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!(row.counts.done, 2);
    let merged = engine.extract_job_result(&id).await.unwrap().unwrap();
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
        async move { engine.start_crawl(spec, None).await.unwrap_err() }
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
    let err = engine.start_batch(batch(many), None).await.unwrap_err();
    assert!(matches!(err, JobsError::Invalid(_)));
    let mut profiled = batch(vec![seed.clone()]);
    profiled.scrape = ScrapeOptions {
        profile: Some("work".into()),
        ..ScrapeOptions::default()
    };
    let err = engine.start_batch(profiled, None).await.unwrap_err();
    assert!(matches!(err, JobsError::Invalid(_)));
    assert_eq!(
        engine.jobs(10).await.unwrap().len(),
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
    let id = engine.start_batch(batch(urls), None).await.unwrap();
    running.notify.notify_one();
    let row = wait_for(&engine, &id, finished).await;
    assert_eq!(row.status, JobStatus::Completed);
    assert_eq!((row.counts.done, row.counts.failed), (2, 1));
    let errors = engine.job_errors(&id).await.unwrap();
    assert_eq!(errors[0].error.as_deref(), Some("internal error"));

    let id = engine
        .start_batch(batch(vec![url(&site, "/after")]), None)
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
        .start_batch(batch(vec![url(&site, "/a")]), None)
        .await
        .unwrap();
    let bad_json = engine
        .start_batch(batch(vec![url(&site, "/a")]), None)
        .await
        .unwrap();
    let good = engine
        .start_batch(batch(vec![url(&site, "/a")]), None)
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
