//! Crawler integration tests: wiremock sites (one server per host), in-process workers,
//! `FixedPower` and a `ManualClock` unless a test needs real time.

use std::fs::OpenOptions;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use furrowly_core::budget::utc_day;
use furrowly_core::config::Config;
use furrowly_core::crawler::{CrawlDeps, CrawlReport, CrawlScope, Crawler, RunMode};
use furrowly_core::fetch::{FetchLimits, Fetcher};
use furrowly_core::frontier::{ApprovedDomain, Candidate, FrontierCaps};
use furrowly_core::governor::{FixedPower, PauseReason, PowerState};
use furrowly_core::prefs::RuleAction;
use furrowly_core::robots::RobotsCache;
use furrowly_core::schedule::{Clock, DAY, ManualClock, SystemClock, priority};
use furrowly_core::snapshots::list_snapshots;
use furrowly_core::store::{ContentKind, CrawlStatus, DocSource, Store};
use furrowly_core::worker::{Isolation, WorkerPool};
use tempfile::TempDir;
use url::Url;
use wiremock::matchers::{any, header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

// 2023-11-16 22:13:20 UTC.
const NOW: i64 = 1_700_000_000 + 2 * 86_400;

fn page(title: &str, text: &str, extra: &str) -> String {
    format!(
        "<html><head><title>{title}</title>{extra}</head><body><article><h1>{title}</h1>\
         <p>{text} This paragraph explains the topic in enough words for extraction to keep \
         it as the main content of the page, with a second sentence for good measure.</p>\
         </article></body></html>"
    )
}

fn html(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/html; charset=utf-8")
}

async fn serve(server: &MockServer, at: &str, response: impl Respond + 'static) {
    Mock::given(method("GET"))
        .and(path(at))
        .respond_with(response)
        .mount(server)
        .await;
}

/// Minimal PDF from object bodies (object 1 is the catalog), with a correct xref.
fn pdf(text: &str) -> Vec<u8> {
    let content = format!("BT /F1 12 Tf 72 700 Td ({text}) Tj ET");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_string(),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n{body}\nendobj\n", i + 1).bytes());
    }
    let xref = out.len();
    let size = objects.len() + 1;
    out.extend(format!("xref\n0 {size}\n0000000000 65535 f \n").bytes());
    for offset in offsets {
        out.extend(format!("{offset:010} 00000 n \n").bytes());
    }
    out.extend(
        format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").bytes(),
    );
    out
}

struct Harness {
    dir: TempDir,
    store: Arc<Mutex<Store>>,
    fetcher: Arc<Fetcher>,
    robots: Arc<RobotsCache>,
    workers: Arc<WorkerPool>,
    clock: Arc<ManualClock>,
    config: Config,
    power: PowerState,
    allow_in_process_pdf: bool,
}

impl Harness {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("index.sqlite")).unwrap();
        let config = Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        Self {
            dir,
            store: Arc::new(Mutex::new(store)),
            fetcher: Arc::new(
                Fetcher::new(FetchLimits {
                    allow_private: true,
                    timeout: Duration::from_secs(5),
                    ..FetchLimits::default()
                })
                .unwrap(),
            ),
            robots: Arc::new(RobotsCache::new()),
            workers: Arc::new(WorkerPool::new(Isolation::InProcess)),
            clock: Arc::new(ManualClock::new(NOW)),
            config,
            power: PowerState::default(),
            allow_in_process_pdf: false,
        }
    }

    fn deps_with(&self, clock: Arc<dyn Clock>) -> CrawlDeps {
        CrawlDeps {
            store: Arc::clone(&self.store),
            fetcher: Arc::clone(&self.fetcher),
            robots: Arc::clone(&self.robots),
            workers: Arc::clone(&self.workers),
            power: Arc::new(FixedPower(self.power)),
            clock,
            config: Arc::new(self.config.clone()),
            allow_in_process_pdf: self.allow_in_process_pdf,
        }
    }

    fn crawler(&self) -> Crawler {
        Crawler::new(self.deps_with(self.clock.clone()))
    }

    async fn run(&self, mode: RunMode) -> CrawlReport {
        self.crawler().run(mode).await.unwrap()
    }

    async fn foreground(&self) -> CrawlReport {
        self.run(RunMode::Foreground {
            wait_for_due: false,
            max_pages: None,
        })
        .await
    }

    fn store<T>(&self, f: impl FnOnce(&mut Store) -> T) -> T {
        f(&mut self.store.lock().unwrap())
    }

    fn enqueue(&self, url: &str) {
        let candidate = Candidate {
            url: Url::parse(url).unwrap(),
            priority: priority::EXPLICIT,
            source: DocSource::Explicit,
            depth: 0,
            not_before: NOW,
            title_hint: None,
        };
        self.store(|s| {
            let prefs = s.load_prefs(false).unwrap();
            s.enqueue(&candidate, &prefs, &FrontierCaps::default(), NOW)
                .unwrap()
        });
    }

    fn approve(&self, max_depth: u8) {
        let d = ApprovedDomain {
            domain: "127.0.0.1".into(),
            max_pages: 100,
            max_depth,
        };
        self.store(|s| s.approve_domain(&d, NOW).unwrap());
    }

    fn sql<T: rusqlite::types::FromSql>(&self, sql: &str) -> T {
        let db = rusqlite::Connection::open(self.dir.path().join("index.sqlite")).unwrap();
        db.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    fn documents(&self) -> i64 {
        self.sql("SELECT count(*) FROM documents")
    }

    fn frontier(&self) -> i64 {
        self.sql("SELECT count(*) FROM frontier")
    }

    fn doc(&self, url: &str) -> Option<furrowly_core::store::DocRecord> {
        self.store(|s| s.doc_by_url(&Url::parse(url).unwrap()).unwrap())
    }
}

async fn page_requests(server: &MockServer, at: &str) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == at)
        .count()
}

#[tokio::test]
async fn crawls_queued_urls_until_idle() {
    let h = Harness::new();
    let site = MockServer::start().await;
    for n in 1..=3 {
        let p = format!("/{n}");
        serve(
            &site,
            &p,
            html(&page(
                &format!("Page {n}"),
                &format!("Unique text number {n}."),
                "",
            )),
        )
        .await;
        h.enqueue(&format!("{}{p}", site.uri()));
    }
    let report = h.foreground().await;
    assert_eq!(
        (report.fetched, report.indexed, report.failed),
        (3, 3, 0),
        "{report:?}"
    );
    assert_eq!(h.documents(), 3);
    assert_eq!(h.frontier(), 0);
}

/// Records the arrival time of each page request.
struct Stamps(Arc<Mutex<Vec<Instant>>>);

impl Respond for Stamps {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        self.0.lock().unwrap().push(Instant::now());
        html(&page(
            "Timed",
            &format!("Timed page {}.", request.url.path()),
            "",
        ))
    }
}

#[tokio::test]
async fn respects_per_host_delay() {
    let mut h = Harness::new();
    h.config.crawl.per_host_delay_ms = 200;
    let site = MockServer::start().await;
    let stamps = Arc::new(Mutex::new(Vec::new()));
    for n in 1..=3 {
        let p = format!("/t{n}");
        serve(&site, &p, Stamps(Arc::clone(&stamps))).await;
        h.enqueue(&format!("{}{p}", site.uri()));
    }
    let crawler = Crawler::new(h.deps_with(Arc::new(SystemClock)));
    let report = crawler
        .run(RunMode::Foreground {
            wait_for_due: false,
            max_pages: None,
        })
        .await
        .unwrap();
    assert_eq!(report.indexed, 3, "{report:?}");
    let stamps = stamps.lock().unwrap();
    assert_eq!(stamps.len(), 3);
    for pair in stamps.windows(2) {
        let gap = pair[1].duration_since(pair[0]);
        assert!(gap >= Duration::from_millis(195), "gap {gap:?}");
    }
}

#[tokio::test]
async fn conditional_refresh_uses_304() {
    let h = Harness::new();
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/doc"))
        .and(header("if-none-match", "\"v1\""))
        .respond_with(ResponseTemplate::new(304))
        .with_priority(1)
        .mount(&site)
        .await;
    serve(
        &site,
        "/doc",
        html(&page("Doc", "Stable text.", "")).insert_header("etag", "\"v1\""),
    )
    .await;
    let url = format!("{}/doc", site.uri());
    h.enqueue(&url);
    assert_eq!(h.foreground().await.indexed, 1);
    assert_eq!(h.doc(&url).unwrap().refresh_interval_secs, 7 * DAY);

    h.clock.advance(8 * DAY);
    let report = h.foreground().await;
    assert_eq!(report.not_modified, 1, "{report:?}");
    let doc = h.doc(&url).unwrap();
    assert_eq!(doc.refresh_interval_secs, 14 * DAY);
    assert!(doc.fetched_at >= NOW + 8 * DAY);
    assert_eq!(h.frontier(), 0);
}

#[tokio::test]
async fn changed_page_creates_snapshot() {
    let h = Harness::new();
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/news"))
        .respond_with(html(&page("News", "First version of the story.", "")))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&site)
        .await;
    serve(
        &site,
        "/news",
        html(&page("News", "Second version, rewritten.", "")),
    )
    .await;
    let url = format!("{}/news", site.uri());
    h.enqueue(&url);
    h.foreground().await;

    h.clock.advance(8 * DAY);
    let report = h.foreground().await;
    assert_eq!((report.indexed, report.changed), (1, 1), "{report:?}");
    let doc = h.doc(&url).unwrap();
    assert_eq!(doc.refresh_interval_secs, 7 * DAY / 2);
    let snapshots = h.store(|s| list_snapshots(s, doc.id).unwrap());
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].fetched_at, NOW);
}

#[tokio::test]
async fn pdf_url_indexed_via_worker() {
    let mut h = Harness::new();
    h.allow_in_process_pdf = true;
    let site = MockServer::start().await;
    serve(
        &site,
        "/paper.pdf",
        ResponseTemplate::new(200)
            .set_body_raw(pdf("Crawled portable document"), "application/pdf"),
    )
    .await;
    let url = format!("{}/paper.pdf", site.uri());
    h.enqueue(&url);
    let report = h.foreground().await;
    assert_eq!(report.indexed, 1, "{report:?}");
    let doc = h.doc(&url).unwrap();
    assert_eq!(doc.content_kind, ContentKind::Pdf);
    let markdown = h.store(|s| s.markdown(doc.id).unwrap());
    assert!(markdown.contains("Crawled portable document"), "{markdown}");
}

/// A one-paragraph .docx (stored zip).
fn docx(text: &str) -> Vec<u8> {
    use std::io::Write;
    let mime = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
    let types = format!(
        r#"<Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="{mime}.main+xml"/></Types>"#
    );
    let body = format!(
        r#"<w:document xmlns:w="urn:w"><w:body><w:p><w:r><w:t>{text}</w:t></w:r></w:p></w:body></w:document>"#
    );
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, data) in [("[Content_Types].xml", types), ("word/document.xml", body)] {
        w.start_file(name, opts).unwrap();
        w.write_all(data.as_bytes()).unwrap();
    }
    w.finish().unwrap().into_inner()
}

#[tokio::test]
async fn docx_url_indexed_via_worker_and_refused_without_isolation() {
    let mime = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
    let site = MockServer::start().await;
    serve(
        &site,
        "/memo.docx",
        ResponseTemplate::new(200).set_body_raw(docx("Crawled office memo"), mime),
    )
    .await;
    let url = format!("{}/memo.docx", site.uri());

    let mut h = Harness::new();
    h.allow_in_process_pdf = true;
    h.enqueue(&url);
    let report = h.foreground().await;
    assert_eq!(report.indexed, 1, "{report:?}");
    let doc = h.doc(&url).unwrap();
    assert_eq!(doc.content_kind, ContentKind::Docx);
    let markdown = h.store(|s| s.markdown(doc.id).unwrap());
    assert!(markdown.contains("Crawled office memo"), "{markdown}");

    // An in-process pool never parses Office files unless the test says so.
    let h = Harness::new();
    h.enqueue(&url);
    let report = h.foreground().await;
    assert_eq!(report.indexed, 0, "{report:?}");
    assert!(h.doc(&url).is_none());
}

#[tokio::test]
async fn malformed_pdf_marks_failed_and_continues() {
    let mut h = Harness::new();
    h.allow_in_process_pdf = true;
    let site = MockServer::start().await;
    serve(
        &site,
        "/bad.pdf",
        ResponseTemplate::new(200).set_body_raw(b"%PDF-1.7 garbage".to_vec(), "application/pdf"),
    )
    .await;
    serve(&site, "/good", html(&page("Good", "A healthy page.", ""))).await;
    h.enqueue(&format!("{}/bad.pdf", site.uri()));
    h.enqueue(&format!("{}/good", site.uri()));
    let report = h.foreground().await;
    assert_eq!((report.failed, report.indexed), (1, 1), "{report:?}");
    assert!(!report.errors.is_empty());
    assert!(
        report
            .errors
            .iter()
            .all(|e| e.chars().count() <= 200 && !e.chars().any(char::is_control))
    );
    // The failed URL waits out its back-off in the frontier.
    let not_before: i64 = h.sql("SELECT not_before FROM frontier");
    assert!(not_before >= NOW + 3600, "{not_before}");
}

#[tokio::test]
async fn links_followed_only_within_approved_domain_and_depth() {
    let h = Harness::new();
    h.approve(1);
    let site = MockServer::start().await;
    serve(
        &site,
        "/seed",
        html(
            "<html><head><title>Seed</title></head><body><article><h1>Seed</h1>\
             <p>The seed page links to a page on the same host and one elsewhere, and it has \
             enough words to be kept as content by the extractor.</p>\
             <a href=\"/a\">a</a> <a href=\"https://example.org/x\">x</a></article></body></html>",
        ),
    )
    .await;
    serve(
        &site,
        "/a",
        html(
            "<html><head><title>A</title></head><body><article><h1>A</h1>\
             <p>Page A sits at depth one and links further down to page B, which is past the \
             approved domain's depth limit.</p><a href=\"/b\">b</a></article></body></html>",
        ),
    )
    .await;
    serve(&site, "/b", html(&page("B", "Too deep.", ""))).await;
    h.enqueue(&format!("{}/seed", site.uri()));
    let report = h.foreground().await;
    assert_eq!(report.indexed, 2, "{report:?}");
    assert!(h.doc(&format!("{}/a", site.uri())).is_some());
    assert_eq!(page_requests(&site, "/b").await, 0);
    assert_eq!(h.frontier(), 0, "example.org and /b are never queued");
}

#[tokio::test]
async fn unapproved_host_links_not_followed() {
    let h = Harness::new();
    let site = MockServer::start().await;
    serve(
        &site,
        "/seed",
        html(&page("Seed", "Links to a sibling.", "").replace("</p>", "</p><a href=\"/a\">a</a>")),
    )
    .await;
    h.enqueue(&format!("{}/seed", site.uri()));
    assert_eq!(h.foreground().await.indexed, 1);
    assert_eq!(page_requests(&site, "/a").await, 0);
    assert_eq!(h.frontier(), 0);
}

#[tokio::test]
async fn noindex_and_nofollow_obeyed() {
    let h = Harness::new();
    h.approve(3);
    let site = MockServer::start().await;
    let seed = page("Seed", "Seed text.", "").replace(
        "</p>",
        "</p><a href=\"/noindex\">n</a> <a href=\"/nofollow\">f</a> \
         <a href=\"/relnofollow\" rel=\"nofollow\">r</a>",
    );
    serve(&site, "/seed", html(&seed)).await;
    serve(
        &site,
        "/noindex",
        html(&page(
            "Hidden",
            "Do not index me.",
            "<meta name=\"robots\" content=\"noindex\">",
        )),
    )
    .await;
    let nofollow = page(
        "Shown",
        "Index me but do not follow.",
        "<meta name=\"robots\" content=\"nofollow\">",
    )
    .replace("</p>", "</p><a href=\"/hidden\">h</a>");
    serve(&site, "/nofollow", html(&nofollow)).await;
    serve(&site, "/hidden", html(&page("H", "Never fetched.", ""))).await;
    serve(
        &site,
        "/relnofollow",
        html(&page("R", "Never fetched.", "")),
    )
    .await;
    h.enqueue(&format!("{}/seed", site.uri()));
    let report = h.foreground().await;
    assert_eq!(report.indexed, 2, "{report:?}");
    assert!(report.skipped >= 1);
    assert!(h.doc(&format!("{}/noindex", site.uri())).is_none());
    assert!(h.doc(&format!("{}/nofollow", site.uri())).is_some());
    assert_eq!(page_requests(&site, "/noindex").await, 1);
    assert_eq!(page_requests(&site, "/hidden").await, 0);
    assert_eq!(page_requests(&site, "/relnofollow").await, 0);
}

#[tokio::test]
async fn duplicate_content_under_other_url_skipped() {
    let h = Harness::new();
    let site = MockServer::start().await;
    let body = page("Same", "Identical body under two URLs.", "");
    serve(&site, "/one", html(&body)).await;
    serve(&site, "/two", html(&body)).await;
    h.enqueue(&format!("{}/one", site.uri()));
    h.enqueue(&format!("{}/two", site.uri()));
    let report = h.foreground().await;
    assert_eq!((report.indexed, report.skipped), (1, 1), "{report:?}");
    assert_eq!(h.documents(), 1);
    assert_eq!(h.frontier(), 0);
}

#[tokio::test]
async fn rate_limited_host_backs_off_others_continue() {
    let h = Harness::new();
    let a = MockServer::start().await;
    let b = MockServer::start().await;
    serve(
        &a,
        "/p",
        ResponseTemplate::new(429).insert_header("retry-after", "120"),
    )
    .await;
    serve(&b, "/p", html(&page("B", "Host B is fine.", ""))).await;
    h.enqueue(&format!("{}/p", a.uri()));
    h.enqueue(&format!("{}/p", b.uri()));
    let report = h.foreground().await;
    assert_eq!((report.indexed, report.failed), (1, 0), "{report:?}");
    assert!(h.doc(&format!("{}/p", b.uri())).is_some());
    let host_a = Url::parse(&a.uri()).unwrap();
    let host_a = format!("{}:{}", host_a.host_str().unwrap(), host_a.port().unwrap());
    let backoff: i64 = h.sql(&format!(
        "SELECT backoff_until FROM hosts WHERE host = '{host_a}'"
    ));
    assert!((NOW + 120..=NOW + 121).contains(&backoff), "{backoff}");
    let not_before: i64 = h.sql("SELECT not_before FROM frontier");
    assert_eq!(not_before, backoff);
    assert_eq!(page_requests(&a, "/p").await, 1);
}

#[tokio::test]
async fn pauses_on_battery_in_background() {
    let mut h = Harness::new();
    h.power.on_battery = true;
    let site = MockServer::start().await;
    serve(&site, "/p", html(&page("P", "Battery test.", ""))).await;
    h.enqueue(&format!("{}/p", site.uri()));
    let report = h
        .run(RunMode::Background {
            max_runtime: Duration::from_secs(600),
        })
        .await;
    assert_eq!(report.paused, Some(PauseReason::OnBattery));
    assert_eq!(report.fetched, 0);
    assert!(site.received_requests().await.unwrap().is_empty());

    let report = h.foreground().await;
    assert_eq!((report.paused, report.fetched), (None, 1), "{report:?}");
}

#[tokio::test]
async fn daily_bandwidth_cap_never_exceeded() {
    let mut h = Harness::new();
    h.config.resources.daily_bandwidth_bytes = 300_000;
    let site = MockServer::start().await;
    for n in 0..10 {
        let mut body = page(&format!("Big {n}"), &format!("Big page number {n}."), "");
        let pad = 100_000 - body.len();
        body = body.replace(
            "</article>",
            &format!("</article><!--{}-->", "x".repeat(pad - 7)),
        );
        assert_eq!(body.len(), 100_000);
        let p = format!("/big{n}");
        serve(&site, &p, html(&body)).await;
        h.enqueue(&format!("{}{p}", site.uri()));
    }
    let report = h
        .run(RunMode::Background {
            max_runtime: Duration::from_secs(3600),
        })
        .await;
    assert!(report.budget_exhausted, "{report:?}");
    assert!(report.bytes <= 300_000, "{report:?}");
    assert_eq!(report.indexed, 3, "{report:?}");
    let used = h.store(|s| s.bandwidth_used(&utc_day(h.clock.now())).unwrap());
    assert!(used <= 300_000, "{used}");
    assert_eq!(h.frontier(), 7);
}

#[tokio::test]
async fn resume_after_kill_no_duplicates() {
    let h = Harness::new();
    let site = MockServer::start().await;
    serve(
        &site,
        "/slow",
        html(&page("Slow", "Slow page.", "")).set_delay(Duration::from_secs(2)),
    )
    .await;
    h.enqueue(&format!("{}/slow", site.uri()));
    let crawler = Arc::new(h.crawler());
    let task = {
        let crawler = Arc::clone(&crawler);
        tokio::spawn(async move {
            crawler
                .run(RunMode::Foreground {
                    wait_for_due: false,
                    max_pages: None,
                })
                .await
        })
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert_eq!(h.documents(), 0);
    assert_eq!(h.frontier(), 1, "the leased row survives the kill");

    // Still leased: a run now finds nothing due and leaves the row alone.
    let report = h.foreground().await;
    assert_eq!(report.fetched, 0, "{report:?}");

    h.clock.advance(601);
    let report = h.foreground().await;
    assert_eq!(report.indexed, 1, "{report:?}");
    assert_eq!(h.documents(), 1);
    assert_eq!(h.frontier(), 0);
}

#[tokio::test]
async fn eviction_runs_at_end() {
    let mut h = Harness::new();
    h.config.storage_budget_bytes = 1;
    let site = MockServer::start().await;
    for n in 1..=2 {
        let p = format!("/e{n}");
        serve(
            &site,
            &p,
            html(&page("Evict", &format!("Eviction page {n}."), "")),
        )
        .await;
        h.enqueue(&format!("{}{p}", site.uri()));
    }
    let report = h.foreground().await;
    assert_eq!(report.indexed, 2);
    let eviction = report.eviction.expect("eviction ran");
    assert!(eviction.over_budget);
    assert!(eviction.evicted >= 1, "{eviction:?}");
    assert!(h.documents() < 2);
}

#[tokio::test]
async fn eviction_skipped_when_idle() {
    let h = Harness::new();
    let site = MockServer::start().await;
    serve(&site, "/p", html(&page("P", "Idle test.", ""))).await;
    h.enqueue(&format!("{}/p", site.uri()));
    assert!(h.foreground().await.eviction.is_some());
    // Nothing written, under budget, snapshots already pruned today.
    assert!(h.foreground().await.eviction.is_none());
    // A new UTC day prunes again.
    h.clock.advance(DAY);
    assert!(h.foreground().await.eviction.is_some());
}

#[tokio::test]
async fn scoped_run_stays_under_prefix() {
    let h = Harness::new();
    let site = MockServer::start().await;
    let seed = page("Docs", "Docs index.", "").replace(
        "</p>",
        "</p><a href=\"/a/1.0/x\">x</a> <a href=\"/a/1.0/src/y\">y</a> <a href=\"/b/\">b</a>",
    );
    serve(&site, "/a/1.0/", html(&seed)).await;
    serve(&site, "/a/1.0/x", html(&page("X", "Page x.", ""))).await;
    serve(&site, "/a/1.0/src/y", html(&page("Y", "Source y.", ""))).await;
    serve(&site, "/b/", html(&page("B", "Elsewhere.", ""))).await;
    let base = site.uri();
    let scope = CrawlScope {
        seed: Url::parse(&format!("{base}/a/1.0/")).unwrap(),
        prefix: format!("{base}/a/1.0/"),
        exclude: vec![format!("{base}/a/1.0/src/")],
        max_pages: 10,
        max_depth: 2,
    };
    let report = h.run(RunMode::Scoped(scope)).await;
    assert_eq!(report.indexed, 2, "{report:?}");
    assert_eq!(h.frontier(), 0);
    assert_eq!(h.sql::<i64>("SELECT count(*) FROM domains"), 0);
    assert_eq!(page_requests(&site, "/a/1.0/src/y").await, 0);
    assert_eq!(page_requests(&site, "/b/").await, 0);
    let doc = h.doc(&format!("{base}/a/1.0/x")).unwrap();
    assert_eq!(doc.source, DocSource::Explicit);
}

#[tokio::test]
async fn gone_after_two_404s() {
    let h = Harness::new();
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/gone"))
        .respond_with(html(&page("Gone", "Soon to vanish.", "")))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&site)
        .await;
    serve(&site, "/gone", ResponseTemplate::new(404)).await;
    let url = format!("{}/gone", site.uri());
    h.enqueue(&url);
    h.foreground().await;

    h.clock.advance(8 * DAY);
    assert_eq!(h.foreground().await.failed, 1);
    let doc = h.doc(&url).unwrap();
    assert_eq!((doc.fail_count, doc.crawl_status), (1, CrawlStatus::Ok));
    assert_eq!(h.frontier(), 1);

    h.clock.advance(2 * 3600);
    assert_eq!(h.foreground().await.failed, 1);
    let doc = h.doc(&url).unwrap();
    assert_eq!((doc.fail_count, doc.crawl_status), (2, CrawlStatus::Gone));
    assert_eq!(h.frontier(), 0);
}

#[tokio::test]
async fn another_crawler_holds_the_lock() {
    let h = Harness::new();
    let site = MockServer::start().await;
    serve(&site, "/p", html(&page("P", "Lock test.", ""))).await;
    h.enqueue(&format!("{}/p", site.uri()));
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(h.dir.path().join("crawl.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let report = h.foreground().await;
    assert!(report.another_crawler_active);
    assert_eq!(report.fetched, 0);
    drop(lock);
    assert_eq!(h.foreground().await.indexed, 1);
}

#[tokio::test]
async fn max_pages_limits_a_foreground_run() {
    let h = Harness::new();
    let site = MockServer::start().await;
    for n in 1..=3 {
        let p = format!("/m{n}");
        serve(&site, &p, html(&page("M", &format!("Max pages {n}."), ""))).await;
        h.enqueue(&format!("{}{p}", site.uri()));
    }
    let report = h
        .run(RunMode::Foreground {
            wait_for_due: false,
            max_pages: Some(2),
        })
        .await;
    assert_eq!(report.fetched, 2, "{report:?}");
    assert_eq!(h.frontier(), 1);
}

fn redirect(to: &str) -> ResponseTemplate {
    ResponseTemplate::new(301).insert_header("location", to)
}

/// Mounts `first` for the first `n` requests to `at`, then `then`.
async fn sequence(
    server: &MockServer,
    at: &str,
    first: ResponseTemplate,
    n: u64,
    then: ResponseTemplate,
) {
    Mock::given(method("GET"))
        .and(path(at))
        .respond_with(first)
        .up_to_n_times(n)
        .with_priority(1)
        .mount(server)
        .await;
    serve(server, at, then).await;
}

#[tokio::test]
async fn redirected_doc_refresh_moves_out() {
    let h = Harness::new();
    let site = MockServer::start().await;
    sequence(
        &site,
        "/a",
        html(&page("A", "Original page A.", "")),
        1,
        redirect("/b"),
    )
    .await;
    serve(
        &site,
        "/b",
        html(&page("B", "Page B now holds the content.", "")),
    )
    .await;
    let a = format!("{}/a", site.uri());
    h.enqueue(&a);
    h.foreground().await;

    h.clock.advance(8 * DAY);
    let report = h.foreground().await;
    assert_eq!(report.indexed, 1, "{report:?}");
    let doc = h.doc(&a).unwrap();
    assert_eq!(doc.refresh_interval_secs, 14 * DAY);
    assert!(
        doc.next_refresh_at >= NOW + 22 * DAY,
        "{}",
        doc.next_refresh_at
    );

    h.clock.advance(8 * DAY);
    h.foreground().await;
    assert_eq!(
        page_requests(&site, "/a").await,
        2,
        "A is not refetched every run"
    );
}

#[tokio::test]
async fn rate_limits_then_404_not_gone() {
    let h = Harness::new();
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/p"))
        .respond_with(html(&page("P", "Rate limit accounting.", "")))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/p"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "60"))
        .up_to_n_times(2)
        .with_priority(2)
        .mount(&site)
        .await;
    serve(&site, "/p", ResponseTemplate::new(404)).await;
    let url = format!("{}/p", site.uri());
    h.enqueue(&url);
    h.foreground().await;
    h.clock.advance(8 * DAY);
    for _ in 0..2 {
        let report = h.foreground().await;
        assert_eq!((report.deferred, report.failed), (1, 0), "{report:?}");
        assert_eq!(h.sql::<i64>("SELECT attempts FROM frontier"), 0);
        h.clock.advance(61);
    }
    assert_eq!(h.foreground().await.failed, 1);
    let doc = h.doc(&url).unwrap();
    assert_eq!((doc.fail_count, doc.crawl_status), (1, CrawlStatus::Ok));
    assert_eq!(page_requests(&site, "/p").await, 4);
}

#[tokio::test]
async fn busy_allowance_waits_instead_of_deferring() {
    let mut h = Harness::new();
    h.config.resources.daily_bandwidth_bytes = 300_000;
    let a = MockServer::start().await;
    let b = MockServer::start().await;
    serve(
        &a,
        "/p",
        html(&page("A", "Host A page.", "")).set_delay(Duration::from_millis(300)),
    )
    .await;
    serve(
        &b,
        "/p",
        html(&page("B", "Host B page.", "")).set_delay(Duration::from_millis(300)),
    )
    .await;
    h.enqueue(&format!("{}/p", a.uri()));
    h.enqueue(&format!("{}/p", b.uri()));
    let report = h
        .run(RunMode::Background {
            max_runtime: Duration::from_secs(600),
        })
        .await;
    // One fetch at a time holds the whole remaining allowance; the other waits for it.
    assert_eq!((report.indexed, report.deferred), (2, 0), "{report:?}");
    assert!(!report.budget_exhausted);
    assert_eq!(h.frontier(), 0);
}

#[tokio::test]
async fn blocked_domain_doc_never_fetched() {
    let h = Harness::new();
    let site = MockServer::start().await;
    serve(&site, "/p", html(&page("P", "Soon blocked.", ""))).await;
    let url = format!("{}/p", site.uri());
    h.enqueue(&url);
    h.foreground().await;
    h.store(|s| s.set_rule("127.0.0.1", RuleAction::Block).unwrap());
    site.reset().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&site)
        .await;

    h.clock.advance(8 * DAY);
    let report = h.foreground().await;
    assert_eq!((report.fetched, report.skipped), (0, 1), "{report:?}");
    assert!(site.received_requests().await.unwrap().is_empty());
    assert_eq!(h.frontier(), 0);
    assert!(h.doc(&url).unwrap().next_refresh_at >= NOW + 22 * DAY);
}

#[tokio::test]
async fn redirect_to_uncrawlable_target_not_downloaded() {
    let h = Harness::new();
    let site = MockServer::start().await;
    serve(&site, "/r", redirect("/big.zip")).await;
    let big = page("Zip", &"filler words ".repeat(8_000), "");
    serve(&site, "/big.zip", html(&big)).await;
    h.enqueue(&format!("{}/r", site.uri()));
    let report = h.foreground().await;
    assert_eq!((report.indexed, report.skipped), (0, 1), "{report:?}");
    assert!(report.bytes < 1_000, "{report:?}");
    assert_eq!(h.documents(), 0);
}

#[tokio::test]
async fn redirect_to_robots_disallowed_path_skipped() {
    let h = Harness::new();
    let site = MockServer::start().await;
    serve(
        &site,
        "/robots.txt",
        ResponseTemplate::new(200)
            .set_body_raw(b"User-agent: *\nDisallow: /private".to_vec(), "text/plain"),
    )
    .await;
    serve(&site, "/public", redirect("/private")).await;
    serve(
        &site,
        "/private",
        html(&page("Private", "Private page must not be stored.", "")),
    )
    .await;
    h.enqueue(&format!("{}/public", site.uri()));
    let report = h.foreground().await;
    assert_eq!((report.indexed, report.skipped), (0, 1), "{report:?}");
    assert_eq!(h.documents(), 0);
    assert_eq!(h.frontier(), 0);
}

#[tokio::test]
async fn scoped_redirect_outside_prefix_skipped() {
    let h = Harness::new();
    let site = MockServer::start().await;
    serve(&site, "/a/1.0/", redirect("/b/")).await;
    serve(&site, "/b/", html(&page("B", "Outside the scope.", ""))).await;
    let base = site.uri();
    let scope = CrawlScope {
        seed: Url::parse(&format!("{base}/a/1.0/")).unwrap(),
        prefix: format!("{base}/a/1.0/"),
        exclude: Vec::new(),
        max_pages: 10,
        max_depth: 2,
    };
    let report = h.run(RunMode::Scoped(scope)).await;
    assert_eq!((report.indexed, report.skipped), (0, 1), "{report:?}");
    assert_eq!(h.documents(), 0);
}

#[tokio::test]
async fn mutual_canonicals_terminate() {
    let h = Harness::new();
    let site = MockServer::start().await;
    let base = site.uri();
    let canonical = |to: &str| format!("<link rel=\"canonical\" href=\"{base}{to}\">");
    serve(
        &site,
        "/a",
        html(&page("A", "Page A text.", &canonical("/b"))),
    )
    .await;
    serve(
        &site,
        "/b",
        html(&page("B", "Page B text.", &canonical("/a"))),
    )
    .await;
    h.enqueue(&format!("{base}/a"));
    let report = tokio::time::timeout(Duration::from_secs(20), h.foreground())
        .await
        .expect("canonical loop terminates");
    assert_eq!(report.indexed, 1, "{report:?}");
    assert_eq!(h.documents(), 1);
    assert_eq!(h.frontier(), 0);
}

#[tokio::test]
async fn scheme_only_canonical_indexed() {
    let h = Harness::new();
    let site = MockServer::start().await;
    let url = format!("{}/p", site.uri());
    let https = url.replacen("http://", "https://", 1);
    let extra = format!("<link rel=\"canonical\" href=\"{https}/\">");
    serve(&site, "/p", html(&page("P", "Scheme canonical.", &extra))).await;
    h.enqueue(&url);
    let report = h.foreground().await;
    assert_eq!((report.indexed, report.failed), (1, 0), "{report:?}");
    assert!(h.doc(&url).is_some());
    assert_eq!(h.frontier(), 0);
}

#[tokio::test]
async fn prune_day_write_failure_does_not_fail_run() {
    let h = Harness::new();
    std::fs::create_dir(h.dir.path().join("crawl.prune-day")).unwrap();
    let site = MockServer::start().await;
    serve(&site, "/p", html(&page("P", "Prune file test.", ""))).await;
    h.enqueue(&format!("{}/p", site.uri()));
    let report = h
        .crawler()
        .run(RunMode::Foreground {
            wait_for_due: false,
            max_pages: None,
        })
        .await
        .unwrap();
    assert_eq!(report.indexed, 1);
    assert!(report.eviction.is_some());
    assert!(
        report.errors.iter().any(|e| e.contains("prune")),
        "{report:?}"
    );
}

#[tokio::test]
async fn pdf_refused_without_isolation() {
    // Default config (isolate_workers = true) but an in-process pool: refusal follows the pool.
    let h = Harness::new();
    let site = MockServer::start().await;
    serve(
        &site,
        "/paper.pdf",
        ResponseTemplate::new(200).set_body_raw(pdf("Not parsed in process"), "application/pdf"),
    )
    .await;
    serve(
        &site,
        "/page",
        html(&page("Page", "HTML still runs in process.", "")),
    )
    .await;
    h.enqueue(&format!("{}/paper.pdf", site.uri()));
    h.enqueue(&format!("{}/page", site.uri()));
    let report = h.foreground().await;
    assert_eq!(
        (report.indexed, report.skipped, report.failed),
        (1, 1, 0),
        "{report:?}"
    );
    assert!(
        report.errors.iter().any(|e| e.contains("isolated worker")),
        "{report:?}"
    );
    assert_eq!(h.frontier(), 0);
}

#[tokio::test]
async fn robots_disallow_skips_without_fetch() {
    let h = Harness::new();
    let site = MockServer::start().await;
    serve(
        &site,
        "/robots.txt",
        ResponseTemplate::new(200).set_body_string("User-agent: *\nDisallow: /private\n"),
    )
    .await;
    serve(&site, "/private", html(&page("Private", "Disallowed.", ""))).await;
    h.enqueue(&format!("{}/private", site.uri()));
    let report = h.foreground().await;
    assert_eq!((report.fetched, report.skipped), (0, 1), "{report:?}");
    assert_eq!(page_requests(&site, "/private").await, 0);
    assert_eq!(h.frontier(), 0);
}

#[tokio::test]
async fn an_unreadable_robots_txt_defers_the_row_instead_of_dropping_it() {
    let h = Harness::new();
    let site = MockServer::start().await;
    serve(&site, "/robots.txt", ResponseTemplate::new(503)).await;
    serve(
        &site,
        "/page",
        html(&page("Page", "Behind a flaky robots.txt.", "")),
    )
    .await;
    h.enqueue(&format!("{}/page", site.uri()));
    let report = h.foreground().await;
    assert_eq!((report.fetched, report.deferred), (0, 1), "{report:?}");
    assert_eq!(page_requests(&site, "/page").await, 0);
    assert_eq!(
        h.frontier(),
        1,
        "the queued URL must survive a robots.txt blip"
    );
}

#[tokio::test]
async fn a_redirect_into_a_robots_disallowed_path_is_not_indexed() {
    let h = Harness::new();
    let site = MockServer::start().await;
    serve(
        &site,
        "/robots.txt",
        ResponseTemplate::new(200).set_body_string("User-agent: *\nDisallow: /private\n"),
    )
    .await;
    serve(
        &site,
        "/start",
        ResponseTemplate::new(302).insert_header("Location", "/private/page"),
    )
    .await;
    serve(
        &site,
        "/private/page",
        html(&page("Secret", "Forbidden by robots.", "")),
    )
    .await;
    h.enqueue(&format!("{}/start", site.uri()));
    let report = h.foreground().await;
    assert_eq!(report.indexed, 0, "{report:?}");
    assert_eq!(h.sql::<i64>("SELECT COUNT(*) FROM documents"), 0);
}

/// Records the injected clock at each page request.
struct ClockStamps(Arc<ManualClock>, Arc<Mutex<Vec<i64>>>);

impl Respond for ClockStamps {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        self.1.lock().unwrap().push(self.0.now_ms());
        html(&page(
            "Delayed",
            &format!("Crawl delay page {}.", request.url.path()),
            "",
        ))
    }
}

#[tokio::test]
async fn crawl_delay_honoured() {
    let mut h = Harness::new();
    h.config.crawl.per_host_delay_ms = 100;
    let site = MockServer::start().await;
    serve(
        &site,
        "/robots.txt",
        ResponseTemplate::new(200).set_body_string("User-agent: *\nCrawl-delay: 3\n"),
    )
    .await;
    let stamps = Arc::new(Mutex::new(Vec::new()));
    for n in 1..=2 {
        let p = format!("/d{n}");
        serve(
            &site,
            &p,
            ClockStamps(Arc::clone(&h.clock), Arc::clone(&stamps)),
        )
        .await;
        h.enqueue(&format!("{}{p}", site.uri()));
    }
    assert_eq!(h.foreground().await.indexed, 2);
    let stamps = stamps.lock().unwrap();
    assert!(stamps[1] - stamps[0] >= 3_000, "{stamps:?}");
    let host = Url::parse(&site.uri()).unwrap();
    let host = format!("{}:{}", host.host_str().unwrap(), host.port().unwrap());
    assert_eq!(
        h.sql::<i64>(&format!("SELECT delay_ms FROM hosts WHERE host = '{host}'")),
        3_000
    );
}
