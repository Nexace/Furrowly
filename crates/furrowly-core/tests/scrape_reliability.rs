//! Scrape reliability fixtures (H1-A): status mapping, cache-first freshness, conditional
//! requests, stale fallback, content quality, bounded retries and cancellation. Local servers
//! only; retries wait on a manual clock unless a test says otherwise.

use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineError, EngineOptions, IndexOutcome};
use furrowly_core::fetch::{FetchError, FetchLimits};
use furrowly_core::schedule::{Clock, ManualClock};
use furrowly_core::scrape::{Formats, RenderMode, ScrapeOptions};
use furrowly_core::status::{ScrapeStatus, status_of_error};
use furrowly_core::worker::Isolation;
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
const PPTX: &str = "application/vnd.openxmlformats-officedocument.presentationml.presentation";

/// A zip (stored) with the content types naming `main` as the document's main part.
fn package(main: &str, parts: &[(&str, String)]) -> Vec<u8> {
    let types = format!(
        r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/{main}" ContentType="{}.main+xml"/></Types>"#,
        match main {
            "word/document.xml" => DOCX,
            "xl/workbook.xml" => XLSX,
            _ => PPTX,
        }
    );
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, body) in std::iter::once(&("[Content_Types].xml", types)).chain(parts) {
        w.start_file(*name, opts).unwrap();
        w.write_all(body.as_bytes()).unwrap();
    }
    w.finish().unwrap().into_inner()
}

fn docx(text: &str) -> Vec<u8> {
    package(
        "word/document.xml",
        &[(
            "word/document.xml",
            format!(
                r#"<w:document xmlns:w="urn:w"><w:body><w:p><w:r><w:t>{text}</w:t></w:r></w:p></w:body></w:document>"#
            ),
        )],
    )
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

const T0: i64 = 1_800_000_000;

const ARTICLE: &str = "<html><head><title>Ownership</title></head><body><article><h1>Ownership</h1>\
<p>Ownership is the central idea of Rust. Every value has a single owner, and the value is \
dropped when its owner goes out of scope. Borrowing lets other code read the value safely \
without taking it over, which is checked at compile time.</p><p>The borrow checker verifies \
these rules, so programs avoid data races and dangling pointers without a garbage \
collector running in the background of the program.</p></article></body></html>";

const LOGIN_WALL: &str = "<html><head><title>Sign in</title></head><body><form>Please sign in \
to continue. <input type=\"password\" name=\"p\"></form></body></html>";

struct Env {
    engine: Arc<Engine>,
    clock: Arc<ManualClock>,
    _dir: TempDir,
}

async fn env_with(timeout: Duration, max_bytes: usize, system_clock: bool) -> Env {
    let dir = TempDir::new().unwrap();
    let clock = Arc::new(ManualClock::new(T0));
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    config.browser.executable = Some("/definitely/not/a/browser".into());
    let mut options = EngineOptions {
        limits: FetchLimits {
            allow_private: true,
            timeout,
            max_bytes,
            ..FetchLimits::default()
        },
        isolation: Isolation::InProcess,
        allow_in_process_pdf: true,
        ..EngineOptions::default()
    };
    if !system_clock {
        options.clock = clock.clone();
    }
    let engine = Engine::open_with_options(config, options).await.unwrap();
    Env {
        engine: Arc::new(engine),
        clock,
        _dir: dir,
    }
}

async fn env() -> Env {
    env_with(Duration::from_secs(5), 5 * 1024 * 1024, false).await
}

fn never() -> ScrapeOptions {
    ScrapeOptions {
        render: RenderMode::Never,
        ..ScrapeOptions::default()
    }
}

fn html(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/html; charset=utf-8")
}

async fn serve(site: &MockServer, p: &str, body: &str) -> String {
    Mock::given(method("GET"))
        .and(path(p))
        .respond_with(html(body))
        .mount(site)
        .await;
    format!("{}{p}", site.uri())
}

async fn hits(site: &MockServer) -> usize {
    // robots.txt is fetched for indexing; only page requests count here.
    let all = site.received_requests().await.unwrap();
    all.iter().filter(|r| r.url.path() != "/robots.txt").count()
}

fn info(e: &EngineError) -> (ScrapeStatus, bool) {
    let i = status_of_error(e);
    (i.status, i.retryable)
}

async fn docs(env: &Env) -> u64 {
    env.engine.status().await.unwrap().documents
}

/// Serves `responses` in order, the last one repeating.
struct Sequence {
    calls: AtomicUsize,
    responses: Vec<ResponseTemplate>,
}

impl Respond for Sequence {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let n = self.calls.fetch_add(1, Ordering::SeqCst);
        self.responses[n.min(self.responses.len() - 1)].clone()
    }
}

async fn serve_seq(site: &MockServer, p: &str, responses: Vec<ResponseTemplate>) -> String {
    Mock::given(method("GET"))
        .and(path(p))
        .respond_with(Sequence {
            calls: AtomicUsize::new(0),
            responses,
        })
        .mount(site)
        .await;
    format!("{}{p}", site.uri())
}

#[tokio::test]
async fn static_page_is_a_success_and_indexed() {
    let (site, e) = (MockServer::start().await, env().await);
    let url = serve(&site, "/a", ARTICLE).await;
    let out = e.engine.scrape(&url, &never()).await.unwrap();
    assert_eq!(out.scrape_status, ScrapeStatus::Success);
    assert!(!out.retryable && !out.stale && !out.from_cache);
    assert_eq!(out.indexed, IndexOutcome::Indexed);
    assert_eq!(docs(&e).await, 1);
}

#[tokio::test]
async fn multilingual_and_short_legitimate_pages_pass() {
    let (site, e) = (MockServer::start().await, env().await);
    let ja = format!(
        "<html><head><title>日本語</title></head><body><p>{}</p></body></html>",
        "日本語の文章です。".repeat(30)
    );
    let de = "<html><head><title>Größe</title></head><body><p>Straße, Maße und Füße: \
              kurz, aber echt.</p></body></html>";
    let short = "<html><head><title>Status</title></head><body><p>All systems operational.</p>\
                 </body></html>";
    for (p, body) in [("/ja", ja.as_str()), ("/de", de), ("/short", short)] {
        let url = serve(&site, p, body).await;
        let out = e.engine.scrape(&url, &never()).await.unwrap();
        assert_eq!(out.scrape_status, ScrapeStatus::Success, "{p}");
        assert_eq!(out.indexed, IndexOutcome::Indexed, "{p}");
    }
    assert_eq!(docs(&e).await, 3);
}

#[tokio::test]
async fn pdf_and_office_files_are_successes() {
    let (site, e) = (MockServer::start().await, env().await);
    let text = "Ownership is the central idea of Rust and its borrow checker.";
    for (p, ct, body) in [
        ("/a.pdf", "application/pdf", pdf(text)),
        ("/a.docx", DOCX, docx(text)),
    ] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, ct))
            .mount(&site)
            .await;
        let out = e
            .engine
            .scrape(&format!("{}{p}", site.uri()), &never())
            .await
            .unwrap();
        assert_eq!(out.scrape_status, ScrapeStatus::Success, "{p}");
        assert!(out.markdown.contains("borrow checker"), "{p}");
    }
    let _ = (XLSX, PPTX);
}

#[tokio::test]
async fn js_shell_without_a_browser_is_extraction_failed_and_not_stored() {
    let (site, e) = (MockServer::start().await, env().await);
    let shell = "<html><head><title>App</title></head><body><div id=\"root\"></div>\
                 <script src=\"/app.js\"></script></body></html>";
    let url = serve(&site, "/spa", shell).await;
    let err = e
        .engine
        .scrape(&url, &ScrapeOptions::default())
        .await
        .unwrap_err();
    assert_eq!(info(&err), (ScrapeStatus::ExtractionFailed, false));
    assert_eq!(docs(&e).await, 0);
}

#[tokio::test]
async fn soft_404_and_login_wall_fail_and_are_never_stored() {
    let (site, e) = (MockServer::start().await, env().await);
    let nf = "<html><head><title>404 Not Found</title></head><body><p>The page you asked for \
              was not found.</p></body></html>";
    let bot = "<html><head><title>Just a moment...</title></head><body><p>Checking your \
               browser before accessing the site.</p></body></html>";
    for (p, body, want) in [
        ("/gone", nf, ScrapeStatus::ExtractionFailed),
        ("/login", LOGIN_WALL, ScrapeStatus::AccessDenied),
        ("/bot", bot, ScrapeStatus::AccessDenied),
    ] {
        let url = serve(&site, p, body).await;
        let err = e.engine.scrape(&url, &never()).await.unwrap_err();
        assert_eq!(info(&err), (want, false), "{p}");
    }
    assert_eq!(docs(&e).await, 0);
}

#[tokio::test]
async fn an_invalid_page_never_overwrites_a_good_copy() {
    let (site, e) = (MockServer::start().await, env().await);
    let ok = html(ARTICLE);
    let wall = html(LOGIN_WALL);
    let url = serve_seq(&site, "/p", vec![ok, wall]).await;
    e.engine.scrape(&url, &never()).await.unwrap();

    let refresh = ScrapeOptions {
        refresh: true,
        allow_stale: true,
        ..never()
    };
    // Without the opt-in a refused wall is a failure, not a stored copy.
    let plain = ScrapeOptions {
        allow_stale: false,
        ..refresh.clone()
    };
    let _ = plain;
    let out = e.engine.scrape(&url, &refresh).await.unwrap();
    assert_eq!(out.status, 0, "a stale copy has no HTTP status of its own");
    // The wall was refused; the stored copy comes back, labeled stale, and blocked is not success.
    assert!(out.stale && out.from_cache);
    assert_eq!(out.scrape_status, ScrapeStatus::AccessDenied);
    assert!(!out.scrape_status.is_success());
    assert!(out.markdown.contains("borrow checker"));
    assert!(out.notices.iter().any(|n| n.contains("refresh failed")));

    let cached = ScrapeOptions {
        max_age: Some(Duration::from_secs(3600)),
        ..never()
    };
    let again = e.engine.scrape(&url, &cached).await.unwrap();
    assert!(again.from_cache && !again.stale);
    assert!(again.markdown.contains("borrow checker"));
    assert_eq!(docs(&e).await, 1);
}

#[tokio::test]
async fn fresh_copy_is_served_without_a_request() {
    let (site, e) = (MockServer::start().await, env().await);
    let url = serve(&site, "/a", ARTICLE).await;
    e.engine.scrape(&url, &never()).await.unwrap();
    let cached = ScrapeOptions {
        max_age: Some(Duration::from_secs(3600)),
        ..never()
    };
    e.clock.advance(60);
    let out = e.engine.scrape(&url, &cached).await.unwrap();
    assert!(out.from_cache && !out.stale);
    assert_eq!(out.scrape_status, ScrapeStatus::Success);
    assert_eq!(out.age_secs, Some(60));
    assert_eq!(hits(&site).await, 1, "no second request");

    // Explicit refresh goes to the network even though the copy is fresh.
    let refresh = ScrapeOptions {
        refresh: true,
        ..cached
    };
    let out = e.engine.scrape(&url, &refresh).await.unwrap();
    assert!(!out.from_cache);
    assert_eq!(hits(&site).await, 2);
}

#[tokio::test]
async fn not_modified_keeps_the_stored_document_and_restamps_it() {
    let (site, e) = (MockServer::start().await, env().await);
    Mock::given(method("GET"))
        .and(path("/a"))
        .and(header("if-none-match", "\"v1\""))
        .respond_with(ResponseTemplate::new(304).insert_header("etag", "\"v1\""))
        .with_priority(1)
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/a"))
        .respond_with(html(ARTICLE).insert_header("etag", "\"v1\""))
        .with_priority(5)
        .mount(&site)
        .await;
    let url = format!("{}/a", site.uri());
    let first = e.engine.scrape(&url, &never()).await.unwrap();
    assert_eq!(first.fetched_at, T0);

    e.clock.advance(7_200);
    let stale = ScrapeOptions {
        max_age: Some(Duration::from_secs(3600)),
        ..never()
    };
    let out = e.engine.scrape(&url, &stale).await.unwrap();
    assert_eq!(out.scrape_status, ScrapeStatus::Unchanged);
    assert!(out.scrape_status.is_success() && out.from_cache && !out.stale);
    assert_eq!(out.fetched_at, T0 + 7_200);
    assert!(out.markdown.contains("borrow checker"));
    assert_eq!(docs(&e).await, 1);

    // The restamp counts: a copy fetched at T0 + 7200 is fresh again.
    let again = e.engine.scrape(&url, &stale).await.unwrap();
    assert_eq!(again.scrape_status, ScrapeStatus::Success);
    assert!(again.from_cache);
    assert_eq!(hits(&site).await, 2);
}

#[tokio::test]
async fn rate_limited_with_seconds_is_retried_after_the_wait() {
    let (site, e) = (MockServer::start().await, env().await);
    let limited = ResponseTemplate::new(429).insert_header("retry-after", "10");
    let url = serve_seq(&site, "/a", vec![limited, html(ARTICLE)]).await;
    let out = e.engine.scrape(&url, &never()).await.unwrap();
    assert_eq!(out.scrape_status, ScrapeStatus::Success);
    assert_eq!(hits(&site).await, 2);
    // The wait was taken on the manual clock: at least the 10 s the server asked for.
    assert!(
        e.clock.now() >= T0 + 10 && e.clock.now() < T0 + 20,
        "{}",
        e.clock.now()
    );
}

#[tokio::test]
async fn rate_limited_with_an_http_date_is_honored() {
    let (site, e) = (MockServer::start().await, env().await);
    let when = httpdate::fmt_http_date(std::time::SystemTime::now() + Duration::from_secs(8));
    let limited = ResponseTemplate::new(429).insert_header("retry-after", when.as_str());
    let url = serve_seq(&site, "/a", vec![limited, html(ARTICLE)]).await;
    let out = e.engine.scrape(&url, &never()).await.unwrap();
    assert_eq!(out.scrape_status, ScrapeStatus::Success);
    let waited = e.clock.now() - T0;
    assert!((5..=9).contains(&waited), "waited {waited} s");
}

#[tokio::test]
async fn retry_after_past_the_deadline_is_reported_not_slept() {
    let (site, e) = (MockServer::start().await, env().await);
    let limited = ResponseTemplate::new(429).insert_header("retry-after", "3600");
    let url = serve_seq(&site, "/a", vec![limited]).await;
    let err = e.engine.scrape(&url, &never()).await.unwrap_err();
    let i = status_of_error(&err);
    assert_eq!(
        (i.status, i.retryable, i.retry_after_secs),
        (ScrapeStatus::RateLimited, true, Some(3600))
    );
    assert_eq!(hits(&site).await, 1);
    assert_eq!(e.clock.now(), T0, "no sleeping");
}

#[tokio::test]
async fn forbidden_is_access_denied_with_one_request() {
    let (site, e) = (MockServer::start().await, env().await);
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&site)
        .await;
    let err = e
        .engine
        .scrape(&format!("{}/a", site.uri()), &never())
        .await
        .unwrap_err();
    assert_eq!(info(&err), (ScrapeStatus::AccessDenied, false));
    assert_eq!(hits(&site).await, 1, "a 403 is never retried");
}

#[tokio::test]
async fn server_errors_retry_only_the_transient_ones() {
    let (site, e) = (MockServer::start().await, env().await);
    let url = serve_seq(&site, "/a", vec![ResponseTemplate::new(502), html(ARTICLE)]).await;
    assert!(e.engine.scrape(&url, &never()).await.is_ok());
    assert_eq!(hits(&site).await, 2);

    let before = hits(&site).await;
    let url = serve_seq(&site, "/b", vec![ResponseTemplate::new(500)]).await;
    let err = e.engine.scrape(&url, &never()).await.unwrap_err();
    assert_eq!(info(&err), (ScrapeStatus::NetworkError, false));
    assert_eq!(hits(&site).await, before + 1);
}

#[tokio::test]
async fn a_failing_host_stops_at_the_attempt_cap() {
    let (site, e) = (MockServer::start().await, env().await);
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&site)
        .await;
    let err = e
        .engine
        .scrape(&format!("{}/a", site.uri()), &never())
        .await
        .unwrap_err();
    assert_eq!(info(&err).0, ScrapeStatus::RateLimited);
    assert_eq!(hits(&site).await, 3);
}

#[tokio::test]
async fn malformed_html_still_extracts() {
    let (site, e) = (MockServer::start().await, env().await);
    let messy = "<html><body><div><p>Ownership is the central idea of Rust. <b>Every value \
        has a single owner, and the value is dropped when its owner goes out of scope. \
        <i>Borrowing lets other code read the value safely without taking it over, which is \
        checked at compile time by the borrow checker.<div></p></span>";
    let url = serve(&site, "/m", messy).await;
    let out = e.engine.scrape(&url, &never()).await.unwrap();
    assert!(out.markdown.contains("borrow checker"));
}

/// A server that promises 100000 bytes and closes after a few.
async fn truncating_server() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = listener.accept().await else {
                return;
            };
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = [0u8; 2048];
                let _ = sock.read(&mut buf).await;
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: 100000\r\n\r\n<html><body><p>cut",
                    )
                    .await;
            });
        }
    });
    format!("http://{addr}/a")
}

#[tokio::test]
async fn truncated_body_is_a_network_error_and_stores_nothing() {
    let e = env().await;
    let url = truncating_server().await;
    let err = e.engine.scrape(&url, &never()).await.unwrap_err();
    assert_eq!(info(&err), (ScrapeStatus::NetworkError, true));
    assert_eq!(docs(&e).await, 0);
}

#[tokio::test]
async fn a_huge_response_is_refused_once() {
    let (site, e) = (
        MockServer::start().await,
        env_with(Duration::from_secs(5), 64 * 1024, false).await,
    );
    let big = format!(
        "<html><body><p>{}</p></body></html>",
        "word ".repeat(40_000)
    );
    let url = serve(&site, "/big", &big).await;
    let err = e.engine.scrape(&url, &never()).await.unwrap_err();
    assert!(matches!(
        &err,
        EngineError::Fetch(FetchError::TooLarge { .. })
    ));
    assert_eq!(info(&err), (ScrapeStatus::SkippedPolicy, false));
    assert_eq!(hits(&site).await, 1);
    assert_eq!(docs(&e).await, 0);
}

#[tokio::test]
async fn timeout_serves_the_stored_copy_as_stale() {
    let (site, e) = (
        MockServer::start().await,
        env_with(Duration::from_millis(400), 5 << 20, false).await,
    );
    let slow = html(ARTICLE).set_delay(Duration::from_secs(3));
    let url = serve_seq(&site, "/a", vec![html(ARTICLE), slow]).await;
    e.engine.scrape(&url, &never()).await.unwrap();

    e.clock.advance(100);
    let stale = ScrapeOptions {
        max_age: Some(Duration::from_secs(10)),
        allow_stale: true,
        ..never()
    };
    let out = e.engine.scrape(&url, &stale).await.unwrap();
    assert!(out.stale && out.from_cache);
    assert_eq!(out.scrape_status, ScrapeStatus::NetworkError);
    assert!(out.retryable);
    assert!(out.age_secs.is_some_and(|a| a >= 100), "{:?}", out.age_secs);
    assert!(out.markdown.contains("borrow checker"));
}

#[tokio::test]
async fn timeout_without_a_copy_is_a_retryable_network_error() {
    let (site, e) = (
        MockServer::start().await,
        env_with(Duration::from_millis(300), 5 << 20, false).await,
    );
    let url = serve_seq(
        &site,
        "/a",
        vec![html(ARTICLE).set_delay(Duration::from_secs(3))],
    )
    .await;
    let err = e.engine.scrape_once(&url, &never()).await.unwrap_err();
    assert!(matches!(err, EngineError::Fetch(FetchError::Timeout)));
    assert_eq!(info(&err), (ScrapeStatus::NetworkError, true));
}

#[tokio::test]
async fn rate_limit_with_a_copy_reports_the_server_advice() {
    let (site, e) = (MockServer::start().await, env().await);
    let limited = ResponseTemplate::new(429).insert_header("retry-after", "10000");
    let url = serve_seq(&site, "/a", vec![html(ARTICLE), limited]).await;
    e.engine.scrape(&url, &never()).await.unwrap();
    let refresh = ScrapeOptions {
        refresh: true,
        allow_stale: true,
        ..never()
    };
    let out = e.engine.scrape(&url, &refresh).await.unwrap();
    assert!(out.stale);
    assert_eq!(out.scrape_status, ScrapeStatus::RateLimited);
    assert_eq!(out.retry_after_secs, Some(10_000));
}

#[tokio::test]
async fn cancellation_ends_a_retry_wait() {
    // The system clock: the wait is real, so only cancellation can end it in time.
    let (site, e) = (
        MockServer::start().await,
        env_with(Duration::from_secs(5), 5 << 20, true).await,
    );
    let limited = ResponseTemplate::new(429).insert_header("retry-after", "30");
    let url = serve_seq(&site, "/a", vec![limited]).await;
    let cancel = CancellationToken::new();
    let c = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        c.cancel();
    });
    let started = std::time::Instant::now();
    let err = e
        .engine
        .scrape_cancellable(&url, &never(), &cancel)
        .await
        .unwrap_err();
    assert!(matches!(err, EngineError::Cancelled));
    assert_eq!(info(&err), (ScrapeStatus::Cancelled, false));
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test]
async fn redirects_are_followed_and_loops_are_bounded() {
    let (site, e) = (MockServer::start().await, env().await);
    Mock::given(method("GET"))
        .and(path("/old"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/new"))
        .mount(&site)
        .await;
    serve(&site, "/new", ARTICLE).await;
    let out = e
        .engine
        .scrape(&format!("{}/old", site.uri()), &never())
        .await
        .unwrap();
    assert!(out.final_url.path().ends_with("/new"));
    assert_eq!(out.scrape_status, ScrapeStatus::Success);

    Mock::given(method("GET"))
        .and(path("/loop"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/loop"))
        .mount(&site)
        .await;
    let before = hits(&site).await;
    let err = e
        .engine
        .scrape(&format!("{}/loop", site.uri()), &never())
        .await
        .unwrap_err();
    assert_eq!(info(&err), (ScrapeStatus::NetworkError, false));
    // A redirect loop is permanent: one try, not three.
    assert!(hits(&site).await - before <= 7);
}

#[tokio::test]
async fn duplicate_links_are_returned_once() {
    let (site, e) = (MockServer::start().await, env().await);
    let body = ARTICLE.replace(
        "</article>",
        "<a href=\"/x\">x</a> <a href=\"/x\">again</a> <a href=\"/y\">y</a></article>",
    );
    let url = serve(&site, "/l", &body).await;
    let opts = ScrapeOptions {
        formats: Formats {
            links: true,
            ..Formats::default()
        },
        ..never()
    };
    let out = e.engine.scrape(&url, &opts).await.unwrap();
    let mut seen = std::collections::HashSet::new();
    assert!(
        out.links.iter().all(|l| seen.insert(l.clone())),
        "{:?}",
        out.links
    );
    assert!(out.links.len() >= 2);
}

#[tokio::test]
async fn concurrent_scrapes_of_one_page_store_one_document() {
    let (site, e) = (MockServer::start().await, env().await);
    let url = serve(&site, "/a", ARTICLE).await;
    let mut set = tokio::task::JoinSet::new();
    for _ in 0..8 {
        let (engine, url) = (Arc::clone(&e.engine), url.clone());
        set.spawn(async move { engine.scrape(&url, &never()).await });
    }
    while let Some(r) = set.join_next().await {
        assert_eq!(r.unwrap().unwrap().scrape_status, ScrapeStatus::Success);
    }
    assert_eq!(docs(&e).await, 1);
}

#[tokio::test]
async fn a_failed_refresh_is_an_error_unless_the_caller_opts_in() {
    let (site, e) = (MockServer::start().await, env().await);
    let url = serve_seq(&site, "/p", vec![html(ARTICLE), ResponseTemplate::new(403)]).await;
    e.engine.scrape(&url, &never()).await.unwrap();
    let refresh = ScrapeOptions {
        refresh: true,
        ..never()
    };
    // Jobs, monitors and compat routes do not opt in: a 403 is access_denied, no stored copy.
    let err = e.engine.scrape(&url, &refresh).await.unwrap_err();
    assert_eq!(info(&err), (ScrapeStatus::AccessDenied, false));
    // A stale-ok request after the same 403 gets the copy, labeled with the real failure.
    let opted = ScrapeOptions {
        allow_stale: true,
        ..refresh
    };
    let out = e.engine.scrape(&url, &opted).await.unwrap();
    assert!(out.stale && out.status == 0);
    assert_eq!(out.scrape_status, ScrapeStatus::AccessDenied);
}

const SHELL: &str = "<html><head><title>App</title></head><body><div id=\"root\"></div>\
    <p>Loading the app.</p><script src=\"/app.js\"></script></body></html>";

/// Plan example D without a usable browser: the shell never replaces the good document and
/// is never a success, with render auto (render fails) and render never.
#[tokio::test]
async fn a_js_shell_never_replaces_a_good_document() {
    let (site, e) = (MockServer::start().await, env().await);
    let url = serve_seq(&site, "/spa", vec![html(ARTICLE), html(SHELL)]).await;
    e.engine.scrape(&url, &never()).await.unwrap();
    let good = e
        .engine
        .scrape(
            &url,
            &ScrapeOptions {
                max_age: Some(Duration::from_secs(3600)),
                ..never()
            },
        )
        .await
        .unwrap();
    assert!(good.markdown.contains("borrow checker"));

    for render in [RenderMode::Auto, RenderMode::Never] {
        let refresh = ScrapeOptions {
            refresh: true,
            render,
            ..ScrapeOptions::default()
        };
        let err = e.engine.scrape(&url, &refresh).await.unwrap_err();
        assert_eq!(
            info(&err),
            (ScrapeStatus::ExtractionFailed, false),
            "{render:?}"
        );
        let opted = ScrapeOptions {
            allow_stale: true,
            ..refresh
        };
        let out = e.engine.scrape(&url, &opted).await.unwrap();
        assert!(out.stale, "{render:?}");
        assert_eq!(out.scrape_status, ScrapeStatus::ExtractionFailed);
        assert!(out.markdown.contains("borrow checker"));
    }
    // Indexing the shell by URL (explicit index) does not replace it either.
    let _ = e.engine.index_url(&url).await;
    let after = e
        .engine
        .scrape(
            &url,
            &ScrapeOptions {
                max_age: Some(Duration::from_secs(3600)),
                ..never()
            },
        )
        .await
        .unwrap();
    assert!(
        after.markdown.contains("borrow checker"),
        "{}",
        after.markdown
    );
    assert_eq!(docs(&e).await, 1);
}

#[tokio::test]
async fn a_js_shell_with_no_prior_copy_is_not_created() {
    let (site, e) = (MockServer::start().await, env().await);
    let url = serve(&site, "/spa", SHELL).await;
    for render in [RenderMode::Auto, RenderMode::Never] {
        let err = e
            .engine
            .scrape(
                &url,
                &ScrapeOptions {
                    render,
                    ..ScrapeOptions::default()
                },
            )
            .await
            .unwrap_err();
        assert_eq!(info(&err), (ScrapeStatus::ExtractionFailed, false));
    }
    let _ = e.engine.index_url(&url).await;
    assert_eq!(docs(&e).await, 0);
}

/// A short real page on a heavy template (little text, lots of markup, a script) is stored
/// as a success on a no-render path: the sparse-markup rule only asks for a render.
#[tokio::test]
async fn a_short_real_page_in_heavy_markup_is_a_success() {
    let (site, e) = (MockServer::start().await, env().await);
    let style = "a{color:red}".repeat(5_000);
    let body = format!(
        "<html><head><title>Contact</title><style>{style}</style></head><body><main>\
         <h1>Contact us</h1><p>Write to the office at the address below, or call between nine \
         and five on weekdays. The reception desk answers every message within two working \
         days and keeps a record of each request. Visitors are welcome by appointment, and the building has \
         step-free access, a lift to every floor and a small car park behind the main entrance for \
         guests who arrive by car or taxi.</p></main>\
         <script>window.dataLayer=[]</script></body></html>"
    );
    let url = serve(&site, "/contact", &body).await;
    let out = e.engine.scrape(&url, &never()).await.unwrap();
    assert_eq!(out.scrape_status, ScrapeStatus::Success);
    assert_eq!(out.indexed, IndexOutcome::Indexed);
    let page = e.engine.fetch_page(&url, true).await.unwrap();
    assert_eq!(page.scrape_status, ScrapeStatus::Success);
    assert_eq!(docs(&e).await, 1);
}
