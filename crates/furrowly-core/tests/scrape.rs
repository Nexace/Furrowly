//! Scrape tests. Browser tests need an installed Chromium-family browser: without one they
//! print `skipped: no browser`, unless `FURROWLY_REQUIRE_BROWSER=1` (CI), where they fail.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use furrowly_core::browser::discover::{NOT_FOUND_MESSAGE, discover};
use furrowly_core::browser::proxy::EgressPolicy;
use furrowly_core::browser::{BrowserError, PageAction, WaitFor};
use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineError, EngineOptions, IndexOutcome, Mode};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::scrape::{Formats, RenderMode, ScrapeOptions, ScreenshotOpts};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// At most three browsers start at once, so the 10 s launch timeout holds on small CI hosts.
static GATE: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(3);

async fn require_browser() -> Option<tokio::sync::SemaphorePermit<'static>> {
    if discover(None).is_none() {
        assert!(
            std::env::var("FURROWLY_REQUIRE_BROWSER").as_deref() != Ok("1"),
            "no browser found and FURROWLY_REQUIRE_BROWSER=1"
        );
        eprintln!("skipped: no browser");
        return None;
    }
    Some(GATE.acquire().await.unwrap())
}

fn fixture(name: &str) -> String {
    let p = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/browser")
        .join(name);
    std::fs::read_to_string(p).unwrap()
}

fn html(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/html; charset=utf-8")
}

async fn serve(site: &MockServer, p: &str, body: &str) {
    Mock::given(method("GET"))
        .and(path(p))
        .respond_with(html(body))
        .mount(site)
        .await;
}

/// The SPA fixture: a shell whose script renders the article.
async fn spa_site() -> MockServer {
    let site = MockServer::start().await;
    serve(&site, "/spa.html", &fixture("spa.html")).await;
    Mock::given(method("GET"))
        .and(path("/spa.js"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(fixture("spa.js").into_bytes(), "application/javascript"),
        )
        .mount(&site)
        .await;
    site
}

async fn engine_for(site: &MockServer, tweak: impl FnOnce(&mut Config)) -> (Engine, TempDir) {
    let dir = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    tweak(&mut config);
    let addr: SocketAddr = *site.address();
    let engine = Engine::open_with_options(
        config,
        EngineOptions {
            limits: FetchLimits {
                allow_private: true,
                timeout: Duration::from_secs(5),
                ..FetchLimits::default()
            },
            egress_policy: EgressPolicy {
                allow: vec![addr],
                ..EgressPolicy::default()
            },
            ..EngineOptions::default()
        },
    )
    .await
    .unwrap();
    (engine, dir)
}

fn no_browser(config: &mut Config) {
    config.browser.executable = Some("/definitely/not/a/browser".into());
}

fn opts(render: RenderMode) -> ScrapeOptions {
    ScrapeOptions {
        render,
        ..ScrapeOptions::default()
    }
}

const ARTICLE: &str = "<html lang=\"de\"><head><title>Ownership</title>\
<meta property=\"article:published_time\" content=\"2021-03-04T05:06:07Z\">\
<meta name=\"description\" content=\"About ownership\"></head><body><article>\
<h1>Ownership</h1><p>Ownership is the central idea of Rust. Every value has a single owner, and \
the value is dropped when its owner goes out of scope. Borrowing lets other code read the value \
safely without taking it over, which is checked at compile time.</p><p>The borrow checker \
verifies these rules, so programs avoid data races and dangling pointers without a garbage \
collector running in the background of the program.</p></article></body></html>";

#[tokio::test]
async fn plain_page_is_not_rendered() {
    let site = MockServer::start().await;
    serve(&site, "/a", ARTICLE).await;
    let (engine, _dir) = engine_for(&site, |_| {}).await;
    let out = engine
        .scrape(&format!("{}/a", site.uri()), &opts(RenderMode::Auto))
        .await
        .unwrap();
    assert!(!out.rendered);
    assert!(out.markdown.contains("borrow checker"));
    assert!(out.notices.is_empty());
    assert!(!engine.browser().status().running);
}

#[tokio::test]
async fn auto_render_recovers_spa_content() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let site = spa_site().await;
    let (engine, _dir) = engine_for(&site, |_| {}).await;
    let out = engine
        .scrape(&format!("{}/spa.html", site.uri()), &opts(RenderMode::Auto))
        .await
        .unwrap();
    assert!(out.rendered, "{:?}", out.notices);
    assert!(
        out.markdown.contains("Rendered paragraph"),
        "{}",
        out.markdown
    );
    assert_eq!(out.indexed, IndexOutcome::Indexed);
    // The rendered text is what the index holds.
    let found = engine
        .search("Rendered paragraph", Mode::Local, 5)
        .await
        .unwrap();
    assert_eq!(found.results.len(), 1);
}

fn is_js_shell(err: &EngineError) -> bool {
    matches!(
        err,
        EngineError::Unusable(furrowly_core::quality::Unusable::JsRequired)
    )
}

#[tokio::test]
async fn render_never_on_a_shell_is_extraction_failed() {
    let site = spa_site().await;
    let (engine, _dir) = engine_for(&site, |_| {}).await;
    let err = engine
        .scrape(
            &format!("{}/spa.html", site.uri()),
            &opts(RenderMode::Never),
        )
        .await
        .unwrap_err();
    assert!(is_js_shell(&err), "{err}");
    assert!(!engine.browser().status().running);
}

#[tokio::test]
async fn auto_without_browser_is_extraction_failed() {
    let site = spa_site().await;
    let (engine, _dir) = engine_for(&site, no_browser).await;
    let err = engine
        .scrape(&format!("{}/spa.html", site.uri()), &opts(RenderMode::Auto))
        .await
        .unwrap_err();
    assert!(is_js_shell(&err), "{err}");
    assert_eq!(engine.status().await.unwrap().documents, 0);
}

#[tokio::test]
async fn always_without_browser_is_error() {
    let site = spa_site().await;
    let (engine, _dir) = engine_for(&site, no_browser).await;
    let err = engine
        .scrape(
            &format!("{}/spa.html", site.uri()),
            &opts(RenderMode::Always),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, EngineError::Browser(BrowserError::NotFound)));
    assert_eq!(err.to_string(), NOT_FOUND_MESSAGE);
}

#[tokio::test]
async fn wait_for_selector() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let site = MockServer::start().await;
    serve(
        &site,
        "/late",
        "<!doctype html><title>late</title><body><div id=\"app\"></div><script>\
         setTimeout(() => { document.getElementById('app').innerHTML = \
         '<p id=\"late\">Element that appeared after a delay of half a second, once the page script had run in the browser.</p>'; }, 500);\
         </script></body>",
    )
    .await;
    let (engine, _dir) = engine_for(&site, |_| {}).await;
    let out = engine
        .scrape(
            &format!("{}/late", site.uri()),
            &ScrapeOptions {
                render: RenderMode::Always,
                wait_for: Some(WaitFor::Selector("#late".into())),
                ..ScrapeOptions::default()
            },
        )
        .await
        .unwrap();
    assert!(out.rendered);
    assert!(
        out.markdown.contains("appeared after a delay"),
        "{}",
        out.markdown
    );
}

#[tokio::test]
async fn screenshot_is_jpeg_under_cap() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let site = spa_site().await;
    let (engine, _dir) = engine_for(&site, |_| {}).await;
    let scrape_opts = ScrapeOptions {
        formats: Formats {
            screenshot: Some(ScreenshotOpts { full_page: true }),
            ..Formats::default()
        },
        ..ScrapeOptions::default()
    };
    let target = format!("{}/spa.html", site.uri());
    let out = match engine.scrape(&target, &scrape_opts).await {
        Err(EngineError::Browser(BrowserError::Timeout)) => {
            engine.scrape(&target, &scrape_opts).await.unwrap()
        }
        other => other.unwrap(),
    };
    assert!(out.rendered);
    let shot = &out.screenshots[0];
    assert_eq!(shot.mime, "image/jpeg");
    assert_eq!(shot.bytes[..2], [0xFF, 0xD8]);
    assert!(shot.bytes.len() <= 5 * 1024 * 1024);
}

#[tokio::test]
async fn max_age_serves_from_index() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/a"))
        .respond_with(html(ARTICLE))
        // The first scrape and the raw-html one; the cached one never reaches the site.
        .expect(2)
        .mount(&site)
        .await;
    let (engine, _dir) = engine_for(&site, |_| {}).await;
    let url = format!("{}/a", site.uri());
    let first = engine.scrape(&url, &opts(RenderMode::Never)).await.unwrap();
    assert!(!first.from_cache);
    let cached = ScrapeOptions {
        max_age: Some(Duration::from_secs(3600)),
        ..opts(RenderMode::Never)
    };
    let second = engine.scrape(&url, &cached).await.unwrap();
    assert!(second.from_cache);
    assert_eq!(second.markdown, first.markdown);
    // Another format is not served from the index.
    let wants_html = ScrapeOptions {
        formats: Formats {
            raw_html: true,
            ..Formats::default()
        },
        ..cached
    };
    assert!(!engine.scrape(&url, &wants_html).await.unwrap().from_cache);
}

#[tokio::test]
async fn pages_changed_by_actions_are_not_indexed() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let site = spa_site().await;
    let (engine, _dir) = engine_for(&site, |_| {}).await;
    let before = engine.status().await.unwrap().documents;
    let out = engine
        .scrape(
            &format!("{}/spa.html", site.uri()),
            &ScrapeOptions {
                actions: vec![PageAction::Wait(WaitFor::Ms(50))],
                index: true,
                ..ScrapeOptions::default()
            },
        )
        .await
        .unwrap();
    assert!(out.rendered, "{:?}", out.notices);
    // The caller's clicks and typing changed the page; it must not be stored under the real URL.
    assert_eq!(out.indexed, IndexOutcome::Disabled);
    assert_eq!(engine.status().await.unwrap().documents, before);
}

#[tokio::test]
async fn named_profile_writes_nothing() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let site = spa_site().await;
    // A named profile needs the opt-in on Windows (DevTools there listens on a local port).
    let (engine, dir) = engine_for(&site, |c| c.browser.allow_devtools_port = true).await;
    std::fs::create_dir_all(dir.path().join("browser/profiles/p")).unwrap();
    let before = engine.status().await.unwrap().documents;
    let out = engine
        .scrape(
            &format!("{}/spa.html", site.uri()),
            &ScrapeOptions {
                profile: Some("p".into()),
                index: true,
                ..ScrapeOptions::default()
            },
        )
        .await
        .unwrap();
    assert!(out.rendered, "{:?}", out.notices);
    assert!(out.markdown.contains("Rendered paragraph"));
    assert_eq!(out.indexed, IndexOutcome::Disabled);
    assert_eq!(engine.status().await.unwrap().documents, before);
    assert_eq!(engine.crawl_status().await.unwrap().snapshots, 0);
    let found = engine
        .search("Rendered paragraph", Mode::Local, 5)
        .await
        .unwrap();
    assert!(found.results.is_empty());
    // Not even when the same page was indexed before: a profile never reads the cache either.
    let cached = ScrapeOptions {
        profile: Some("p".into()),
        max_age: Some(Duration::from_secs(3600)),
        ..ScrapeOptions::default()
    };
    let again = engine
        .scrape(&format!("{}/spa.html", site.uri()), &cached)
        .await
        .unwrap();
    assert!(!again.from_cache);
    assert_eq!(engine.status().await.unwrap().documents, before);
}

#[tokio::test]
async fn metadata_stored_on_index() {
    let site = MockServer::start().await;
    serve(&site, "/a", ARTICLE).await;
    let (engine, _dir) = engine_for(&site, |_| {}).await;
    let out = engine
        .scrape(&format!("{}/a", site.uri()), &opts(RenderMode::Never))
        .await
        .unwrap();
    assert_eq!(out.language.as_deref(), Some("de"));
    assert_eq!(out.description.as_deref(), Some("About ownership"));
    assert_eq!(out.indexed, IndexOutcome::Indexed);
    let found = engine
        .search_filtered(
            "borrow checker",
            Mode::Local,
            5,
            &furrowly_core::filters::SearchFilters {
                language: Some("de".into()),
                date_from: chrono::NaiveDate::from_ymd_opt(2021, 3, 4),
                date_to: chrono::NaiveDate::from_ymd_opt(2021, 3, 4),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        found.results.len(),
        1,
        "language and published date are stored on the document"
    );
}

#[tokio::test]
async fn fetch_page_contract_unchanged() {
    let site = MockServer::start().await;
    serve(&site, "/a", ARTICLE).await;
    let (engine, _dir) = engine_for(&site, |_| {}).await;
    let url = format!("{}/a", site.uri());
    let out = engine.fetch_page(&url, true).await.unwrap();
    assert_eq!(out.indexed, IndexOutcome::Indexed);
    assert_eq!(out.title, "Ownership");
    assert!(out.markdown.contains("borrow checker"));
    let out = engine.fetch_page(&url, false).await.unwrap();
    assert_eq!(out.indexed, IndexOutcome::Disabled);
    assert!(matches!(
        engine
            .fetch_page("https://user:pw@example.com/", true)
            .await,
        Err(EngineError::Refused(_))
    ));
    assert!(
        !engine.browser().status().running,
        "fetch_page never renders"
    );
}

/// robots.txt gates indexing only: an indexed render of a forbidden page neither renders nor
/// stores it, while a render that will not be indexed goes ahead.
#[tokio::test]
async fn robots_gates_indexing_not_rendering() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("User-agent: *\nDisallow: /secret\n"),
        )
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/secret"))
        .respond_with(html(ARTICLE))
        .mount(&site)
        .await;
    let (engine, _dir) = engine_for(&site, |_| {}).await;
    let target = format!("{}/secret", site.uri());
    let err = engine
        .scrape(&target, &opts(RenderMode::Always))
        .await
        .unwrap_err();
    assert!(matches!(err, EngineError::Refused(_)), "{err}");
    assert!(!engine.browser().status().running);
    assert_eq!(engine.status().await.unwrap().documents, 0);
    let secret_hits = || async {
        site.received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/secret")
            .count()
    };
    assert_eq!(secret_hits().await, 0);

    let Some(_gate) = require_browser().await else {
        return;
    };
    let out = engine
        .scrape(
            &target,
            &ScrapeOptions {
                index: false,
                ..opts(RenderMode::Always)
            },
        )
        .await
        .unwrap();
    assert!(out.rendered, "{:?}", out.notices);
    assert!(out.markdown.contains("Ownership is the central idea"));
    assert_eq!(out.indexed, IndexOutcome::Disabled);
    assert_eq!(engine.status().await.unwrap().documents, 0);
    assert_eq!(secret_hits().await, 1);
}

#[tokio::test]
async fn actions_and_blocked_requests_surface() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let site = MockServer::start().await;
    serve(
        &site,
        "/p",
        "<!doctype html><title>p</title><body><p>hello</p>\
         <img src=\"http://169.254.169.254/x\"></body>",
    )
    .await;
    let (engine, _dir) = engine_for(&site, |_| {}).await;
    let out = engine
        .scrape(
            &format!("{}/p", site.uri()),
            &ScrapeOptions {
                actions: vec![PageAction::Scrape],
                ..ScrapeOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(out.action_scrapes.len(), 1);
    assert!(out.action_scrapes[0].contains("hello"));
    assert!(
        out.notices.iter().any(|n| n.contains("169.254.169.254")),
        "{:?}",
        out.notices
    );
}

#[tokio::test]
async fn never_appearing_selector_times_out_and_closes_the_page() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let site = spa_site().await;
    let (engine, _dir) = engine_for(&site, |_| {}).await;
    let started = std::time::Instant::now();
    let err = engine
        .scrape(
            &format!("{}/spa.html", site.uri()),
            &ScrapeOptions {
                render: RenderMode::Always,
                timeout: Duration::from_millis(400),
                wait_for: Some(WaitFor::Selector("#never".into())),
                ..ScrapeOptions::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, EngineError::Browser(BrowserError::Timeout)),
        "{err}"
    );
    assert!(started.elapsed() < Duration::from_secs(10));
    // The page was closed before the error came back.
    assert_eq!(engine.browser().status().sessions, 0);
}

#[tokio::test]
async fn huge_timeout_request_is_clamped() {
    let o = ScrapeOptions {
        timeout: Duration::from_millis(3_600_000),
        wait_for: Some(WaitFor::Ms(3_600_000)),
        actions: vec![PageAction::Wait(WaitFor::Ms(99_000))],
        ..ScrapeOptions::default()
    };
    let n = o.normalized();
    assert_eq!(n.timeout, Duration::from_secs(30));
    assert_eq!(n.wait_for, Some(WaitFor::Ms(30_000)));
    assert_eq!(n.actions, [PageAction::Wait(WaitFor::Ms(30_000))]);
    let parsed: ScrapeOptions = serde_json::from_str(r#"{"timeout": 3600000}"#).unwrap();
    assert_eq!(parsed.timeout, Duration::from_secs(30));
}

#[tokio::test]
async fn oversized_shape_input_degrades_instead_of_failing() {
    let site = MockServer::start().await;
    // Nesting deeper than the shaper accepts, but fine for the default extraction.
    let deep = format!(
        "<html><head><title>Deep</title></head><body>{}<p>{}</p>{}</body></html>",
        "<div>".repeat(700),
        "Some readable text that is long enough to be indexed. ".repeat(10),
        "</div>".repeat(700)
    );
    serve(&site, "/deep", &deep).await;
    let (engine, _dir) = engine_for(&site, |_| {}).await;
    let out = engine
        .scrape(
            &format!("{}/deep", site.uri()),
            &ScrapeOptions {
                render: RenderMode::Never,
                shape: furrowly_core::extract::Shape {
                    exclude_tags: vec!["nav".into()],
                    ..Default::default()
                },
                ..ScrapeOptions::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(out.indexed, IndexOutcome::Indexed);
    assert!(out.markdown.contains("readable text"));
    assert!(
        out.notices
            .contains(&"page too large to shape; returned the default extraction".to_owned()),
        "{:?}",
        out.notices
    );
}

#[tokio::test]
async fn forced_render_refuses_non_html_urls() {
    let site = MockServer::start().await;
    // No browser needed: the refusal comes first (and not as NotFound).
    let (engine, _dir) = engine_for(&site, no_browser).await;
    let err = engine
        .scrape(
            &format!("{}/report.pdf", site.uri()),
            &opts(RenderMode::Always),
        )
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not an HTML page"), "{err}");
    assert!(site.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn forced_render_refuses_non_html_content_type() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/data"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(b"{}".to_vec(), "application/json"))
        .mount(&site)
        .await;
    let (engine, _dir) = engine_for(&site, |_| {}).await;
    let err = engine
        .scrape(&format!("{}/data", site.uri()), &opts(RenderMode::Always))
        .await
        .unwrap_err();
    assert!(err.to_string().contains("not an HTML page"), "{err}");
    assert_eq!(engine.browser().status().sessions, 0);
}

#[tokio::test]
async fn auto_render_refused_by_robots_is_extraction_failed() {
    let site = spa_site().await;
    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(
            ResponseTemplate::new(200).set_body_string("User-agent: *\nDisallow: /spa.html\n"),
        )
        .mount(&site)
        .await;
    let (engine, _dir) = engine_for(&site, |_| {}).await;
    // Robots forbids the render: the shell is not stored or returned as a success.
    let err = engine
        .scrape(&format!("{}/spa.html", site.uri()), &opts(RenderMode::Auto))
        .await
        .unwrap_err();
    assert!(is_js_shell(&err), "{err}");
    assert!(!engine.browser().status().running);
}

#[cfg(unix)]
#[tokio::test]
async fn auto_render_launch_failure_hides_internals() {
    use std::os::unix::fs::PermissionsExt;
    let site = spa_site().await;
    let dir = TempDir::new().unwrap();
    let fake = dir.path().join("secret-launch-path-chrome");
    std::fs::write(&fake, "#!/bin/sh\necho oops-internal-detail >&2\nexit 1\n").unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (engine, _dir) = engine_for(&site, |c| c.browser.executable = Some(fake)).await;
    let err = engine
        .scrape(&format!("{}/spa.html", site.uri()), &opts(RenderMode::Auto))
        .await
        .unwrap_err();
    // The launch failure's text (a local path) never reaches the caller.
    assert!(is_js_shell(&err), "{err}");
    assert!(!err.public_message().contains("secret-launch-path"));
}

/// Article first, then a shell whose script never runs (its bundle is a 404).
struct ArticleThenBrokenShell(std::sync::atomic::AtomicUsize);

impl wiremock::Respond for ArticleThenBrokenShell {
    fn respond(&self, _: &wiremock::Request) -> ResponseTemplate {
        if self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
            html(ARTICLE)
        } else {
            html(
                "<html><head><title>App</title></head><body><div id=\"app\">Loading the app.</div>\
                 <script src=\"/missing.js\"></script></body></html>",
            )
        }
    }
}

/// Plan example D, validate step: the browser runs but the page still shows a shell, so it
/// is a failed extraction and the good stored document stays.
#[tokio::test]
async fn a_render_that_still_shows_a_shell_does_not_replace_the_good_copy() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/app"))
        .respond_with(ArticleThenBrokenShell(0.into()))
        .mount(&site)
        .await;
    let (engine, _dir) = engine_for(&site, |_| {}).await;
    let url = format!("{}/app", site.uri());
    engine.scrape(&url, &opts(RenderMode::Auto)).await.unwrap();

    let refresh = ScrapeOptions {
        refresh: true,
        ..opts(RenderMode::Auto)
    };
    let err = engine.scrape(&url, &refresh).await.unwrap_err();
    assert!(
        matches!(
            err,
            EngineError::Unusable(furrowly_core::quality::Unusable::JsRequired)
        ),
        "{err}"
    );
    let kept = engine
        .scrape(
            &url,
            &ScrapeOptions {
                max_age: Some(Duration::from_secs(3600)),
                ..opts(RenderMode::Never)
            },
        )
        .await
        .unwrap();
    assert!(kept.from_cache && kept.markdown.contains("borrow checker"));
}
