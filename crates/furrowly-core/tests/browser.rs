//! Real-browser tests. Without an installed Chromium-family browser they print
//! `skipped: no browser`, unless `FURROWLY_REQUIRE_BROWSER=1` (CI), where they fail.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::time::Duration;

use furrowly_core::browser::discover::{NOT_FOUND_MESSAGE, discover};
use furrowly_core::browser::proxy::EgressPolicy;
use furrowly_core::browser::{BrowserError, BrowserManager, PageHandle};
use furrowly_core::config::BrowserConfig;
use tempfile::TempDir;
use url::Url;
use wiremock::matchers::{any, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const NAV: Duration = Duration::from_secs(20);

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

fn html(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body, "text/html")
}

/// A private target that must never see a request (verified again on drop).
async fn forbidden() -> MockServer {
    let b = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200).set_body_string("SECRET"))
        .expect(0)
        .mount(&b)
        .await;
    b
}

async fn assert_untouched(b: &MockServer) {
    let got = b.received_requests().await.unwrap();
    assert!(got.is_empty(), "private target was reached: {got:?}");
}

fn host(s: &MockServer) -> String {
    s.address().to_string()
}

struct Env {
    dir: TempDir,
    mgr: BrowserManager,
}

fn env_with(a: &MockServer, idle_secs: u64, resolve: &[&str]) -> Env {
    let resolve_override: HashMap<String, Vec<IpAddr>> = resolve
        .iter()
        .map(|h| ((*h).to_owned(), vec![IpAddr::V4(Ipv4Addr::LOCALHOST)]))
        .collect();
    let policy = EgressPolicy {
        allow: vec![*a.address()],
        resolve_override,
    };
    let dir = tempfile::tempdir().unwrap();
    let cfg = BrowserConfig {
        idle_secs,
        ..BrowserConfig::default()
    };
    let mgr = BrowserManager::new(cfg, dir.path().to_path_buf(), policy);
    Env { dir, mgr }
}

fn env(a: &MockServer) -> Env {
    env_with(a, 60, &[])
}

fn url(s: &MockServer, p: &str) -> Url {
    Url::parse(&format!("{}{p}", s.uri())).unwrap()
}

async fn settle() {
    tokio::time::sleep(Duration::from_millis(1500)).await;
}

async fn serve(a: &MockServer, p: &str, body: String) {
    Mock::given(method("GET"))
        .and(path(p))
        .respond_with(html(body))
        .mount(a)
        .await;
}

fn noticed(page: &PageHandle, needle: &str) -> Vec<String> {
    let n = page.take_notices();
    assert!(
        n.iter().any(|t| t.contains(needle)),
        "no notice naming {needle}: {n:?}"
    );
    n
}

#[tokio::test]
async fn renders_and_returns_html() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    let body = "<!doctype html><title>t</title><body><script>\
        document.body.insertAdjacentHTML('beforeend', '<p id=\"x\">rendered by script</p>');\
        </script></body>";
    serve(&a, "/page", body.into()).await;
    // `site.test` only resolves inside the egress proxy, so loading it proves the
    // browser's traffic goes through the proxy.
    let e = env_with(&a, 60, &["site.test"]);
    let page = e.mgr.open_page(None).await.unwrap();
    let target = Url::parse(&format!("http://site.test:{}/page", a.address().port())).unwrap();
    let out = page.navigate(&target, NAV).await.unwrap();
    assert_eq!(out.status, Some(200));
    assert_eq!(out.final_url, target);
    let got = page.html().await.unwrap();
    assert!(got.contains("rendered by script"), "{got}");
    page.wait(&furrowly_core::browser::WaitFor::Selector("#x".into()), NAV)
        .await
        .unwrap();
    let shot = page.screenshot(true).await.unwrap();
    assert_eq!(shot.mime, "image/jpeg");
    assert_eq!(&shot.bytes[..2], &[0xFF, 0xD8]);
    assert_eq!(page.eval_isolated("1 + 1").await.unwrap(), 2);
    assert!(page.page_loads() >= 1);
    assert_eq!(e.mgr.status().sessions, 1);
    assert!(e.mgr.status().running);
    page.close().await;
    assert_eq!(e.mgr.status().sessions, 0);
}

#[tokio::test]
async fn page_subresources_to_private_targets_never_arrive() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let (a, b) = (MockServer::start().await, forbidden().await);
    serve(
        &a,
        "/ssrf.html",
        fixture("ssrf.html")
            .replace("{B}", &host(&b))
            .replace("{BPORT}", &b.address().port().to_string()),
    )
    .await;
    let e = env(&a);
    let page = e.mgr.open_page(None).await.unwrap();
    page.navigate(&url(&a, "/ssrf.html"), NAV).await.unwrap();
    settle().await;
    assert_untouched(&b).await;
    let n = noticed(&page, "169.254.169.254");
    assert!(n.iter().any(|t| t.contains(&host(&b))), "{n:?}");
    // `localhost` by name goes through the proxy (`<-loopback>`), which refuses it.
    assert!(n.iter().any(|t| t.contains("localhost")), "{n:?}");
    page.close().await;
}

#[tokio::test]
async fn redirect_into_loopback_blocked() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let (a, b) = (MockServer::start().await, forbidden().await);
    Mock::given(path("/redirect"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", format!("{}/r", b.uri())),
        )
        .mount(&a)
        .await;
    serve(
        &a,
        "/redirect.html",
        fixture("redirect.html").replace("{B}", &host(&b)),
    )
    .await;
    let e = env(&a);
    let page = e.mgr.open_page(None).await.unwrap();
    let r = page.navigate(&url(&a, "/redirect"), NAV).await;
    if let Ok(out) = r {
        assert_ne!(
            out.final_url.port(),
            b.uri().parse::<Url>().unwrap().port(),
            "{out:?}"
        );
    }
    let _ = page.navigate(&url(&a, "/redirect.html"), NAV).await;
    settle().await;
    assert_untouched(&b).await;
    noticed(&page, &host(&b));
    page.close().await;
}

#[tokio::test]
async fn rebinding_hostname_blocked() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let (a, b) = (MockServer::start().await, forbidden().await);
    let body = format!(
        "<!doctype html><body><iframe src=\"http://rebind.test:{0}/\"></iframe>\
         <script>fetch('http://rebind.test:{0}/f').catch(() => {{}});</script></body>",
        b.address().port()
    );
    serve(&a, "/rebind.html", body).await;
    let e = env_with(&a, 60, &["rebind.test"]);
    let page = e.mgr.open_page(None).await.unwrap();
    page.navigate(&url(&a, "/rebind.html"), NAV).await.unwrap();
    settle().await;
    assert_untouched(&b).await;
    noticed(&page, "rebind.test");
    // A top-level navigation to the rebinding name is refused too.
    let target = Url::parse(&format!("http://rebind.test:{}/", b.address().port())).unwrap();
    let _ = page.navigate(&target, NAV).await;
    assert_untouched(&b).await;
    page.close().await;
}

#[tokio::test]
async fn file_and_chrome_schemes_refused() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(
        &a,
        "/frame.html",
        "<!doctype html><body><iframe src=\"file:///etc/hosts\"></iframe></body>".into(),
    )
    .await;
    let e = env(&a);
    let page = e.mgr.open_page(None).await.unwrap();
    for bad in [
        "file:///etc/hosts",
        "chrome://settings",
        "view-source:http://example.com/",
    ] {
        let r = page.navigate(&Url::parse(bad).unwrap(), NAV).await;
        assert!(matches!(r, Err(BrowserError::Blocked(_))), "{bad}: {r:?}");
    }
    page.navigate(&url(&a, "/frame.html"), NAV).await.unwrap();
    settle().await;
    let href = page
        .eval_isolated("(() => { try { return frames[0].location.href; } catch (e) { return 'cross-origin'; } })()")
        .await;
    match href {
        Ok(v) => assert_eq!(v, "about:blank", "the file: iframe loaded"),
        Err(e) => assert!(matches!(e, BrowserError::Blocked(_)), "{e:?}"),
    }
    page.close().await;
}

fn contains_file(dir: &Path, name: &str) -> bool {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .any(|e| {
            let p = e.path();
            e.file_name().to_string_lossy().contains(name)
                || (p.is_dir() && contains_file(&p, name))
        })
}

#[tokio::test]
async fn downloads_denied() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    let name = format!("furrowly-dl-{}.bin", std::process::id());
    serve(
        &a,
        "/download.html",
        fixture("download.html").replace("{NAME}", &name),
    )
    .await;
    Mock::given(path(format!("/{name}")))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header(
                    "content-disposition",
                    format!("attachment; filename=\"{name}\""),
                )
                .set_body_raw(vec![7u8; 4096], "application/octet-stream"),
        )
        .mount(&a)
        .await;
    let e = env(&a);
    let page = e.mgr.open_page(None).await.unwrap();
    page.navigate(&url(&a, "/download.html"), NAV)
        .await
        .unwrap();
    let _ = page.navigate(&url(&a, &format!("/{name}")), NAV).await;
    settle().await;
    assert!(
        !contains_file(e.dir.path(), &name),
        "download landed in the data dir"
    );
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        assert!(
            !Path::new(&home).join("Downloads").join(&name).exists(),
            "download landed in ~/Downloads"
        );
    }
    page.close().await;
}

#[tokio::test]
async fn popups_closed() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/popup.html", fixture("popup.html")).await;
    serve(&a, "/popup-target", "<p>popup</p>".into()).await;
    let e = env(&a);
    let page = e.mgr.open_page(None).await.unwrap();
    page.navigate(&url(&a, "/popup.html"), NAV).await.unwrap();
    settle().await;
    // Without a user gesture the browser's own popup blocker normally stops `window.open`;
    // ignore unrelated browser-background egress blocks and check specifically for popups.
    let notices = page.take_notices();
    assert!(
        !notices.iter().any(|n| n == "popup blocked"),
        "unexpected popup blocked notice: {notices:?}"
    );
    // A plain eval grants no user activation, so it cannot open one either.
    page.eval_isolated("document.getElementById('l').click()")
        .await
        .unwrap();
    settle().await;
    let notices = page.take_notices();
    assert!(
        !notices.iter().any(|n| n == "popup blocked"),
        "unexpected popup blocked notice: {notices:?}"
    );
    page.eval_isolated_with_gesture("document.getElementById('l').click()")
        .await
        .unwrap();
    settle().await;
    noticed(&page, "popup blocked");
    assert_eq!(e.mgr.status().sessions, 1);
    page.close().await;
}

#[tokio::test]
async fn contexts_do_not_share_cookies() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    Mock::given(path("/set"))
        .respond_with(html("<p>set</p>".into()).insert_header("set-cookie", "sid=secret; Path=/"))
        .mount(&a)
        .await;
    serve(&a, "/check", "<p>check</p>".into()).await;
    let e = env(&a);
    let one = e.mgr.open_page(None).await.unwrap();
    one.navigate(&url(&a, "/set"), NAV).await.unwrap();
    one.navigate(&url(&a, "/check"), NAV).await.unwrap();
    let two = e.mgr.open_page(None).await.unwrap();
    two.navigate(&url(&a, "/check"), NAV).await.unwrap();
    let checks: Vec<_> = a
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.url.path() == "/check")
        .collect();
    assert_eq!(checks.len(), 2);
    let cookie = |i: usize| {
        checks[i]
            .headers
            .get("cookie")
            .map(|v| v.to_str().unwrap().to_owned())
    };
    assert_eq!(
        cookie(0).as_deref(),
        Some("sid=secret"),
        "session 1 kept its cookie"
    );
    assert_eq!(cookie(1), None, "session 2 saw session 1's cookie");
    one.close().await;
    two.close().await;
}

#[tokio::test]
async fn closes_after_idle() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    let e = env_with(&a, 1, &[]);
    let page = e.mgr.open_page(None).await.unwrap();
    let tmp = e.dir.path().join("browser/tmp");
    assert_eq!(std::fs::read_dir(&tmp).unwrap().count(), 1);
    page.close().await;
    assert!(e.mgr.status().running);
    let mut stopped = false;
    // The idle timer is 1 s; a slow CI machine (Windows) needs more than 3 s to finish stopping.
    for _ in 0..100 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if !e.mgr.status().running && std::fs::read_dir(&tmp).unwrap().count() == 0 {
            stopped = true;
            break;
        }
    }
    assert!(
        stopped,
        "browser still running or throwaway dir left after idle"
    );
    // Relaunches on next use.
    let page = e.mgr.open_page(None).await.unwrap();
    assert!(e.mgr.status().running);
    page.close().await;
}

#[tokio::test]
async fn user_agent_has_furrowly_suffix() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/ua", "<p>ua</p>".into()).await;
    let e = env(&a);
    let page = e.mgr.open_page(None).await.unwrap();
    page.navigate(&url(&a, "/ua"), NAV).await.unwrap();
    let reqs = a.received_requests().await.unwrap();
    let ua = reqs[0].headers.get("user-agent").unwrap().to_str().unwrap();
    assert!(ua.ends_with(" Furrowly/0.1"), "{ua}");
    assert!(ua.contains("Mozilla/5.0"), "{ua}");
    page.close().await;
}

#[tokio::test]
async fn not_found_message_when_no_browser() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = BrowserConfig {
        executable: Some(dir.path().join("no-such-browser")),
        ..BrowserConfig::default()
    };
    let mgr = BrowserManager::new(cfg, dir.path().to_path_buf(), EgressPolicy::default());
    let err = mgr.open_page(None).await.err().unwrap();
    assert_eq!(err, BrowserError::NotFound);
    assert_eq!(err.to_string(), NOT_FOUND_MESSAGE);
    assert!(mgr.status().found.is_none());
    assert!(!mgr.status().running);
    let disabled = BrowserManager::new(
        BrowserConfig {
            enabled: false,
            ..BrowserConfig::default()
        },
        dir.path().to_path_buf(),
        EgressPolicy::default(),
    );
    assert_eq!(
        disabled.open_page(None).await.err(),
        Some(BrowserError::Disabled)
    );
}

/// A second manager on the same data dir (another furrowly process) sweeps stale throwaway
/// profiles, but never the one a live browser owns; `shutdown` stops that browser.
#[tokio::test]
async fn sweep_spares_a_live_browser_and_shutdown_stops_it() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    let e = env(&a);
    let stale = e.dir.path().join("browser/tmp/pstale");
    std::fs::create_dir_all(&stale).unwrap();
    let page = e.mgr.open_page(None).await.unwrap();
    let live: Vec<_> = std::fs::read_dir(e.dir.path().join("browser/tmp"))
        .unwrap()
        .flatten()
        .map(|d| d.path())
        .filter(|p| *p != stale)
        .collect();
    assert_eq!(live.len(), 1, "{live:?}");

    let second = BrowserManager::new(
        BrowserConfig::default(),
        e.dir.path().to_path_buf(),
        EgressPolicy::default(),
    );
    assert!(live[0].is_dir(), "the live browser's dir survives");
    // The stale dir had no lock and is brand new, so only age could remove it: it stays.
    assert!(stale.is_dir());
    drop(second);

    drop(page);
    e.mgr.shutdown().await;
    assert!(!e.mgr.status().running);
    // The waiter task deletes the throwaway dir once the browser has exited, retrying for up
    // to 10 s while exiting helper processes still write into it: wait out that whole window.
    for _ in 0..240 {
        if !live[0].exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!live[0].exists());
}

#[tokio::test]
async fn named_profile_single_use_and_bad_names() {
    let a = MockServer::start().await;
    let mut e = env(&a);
    e.mgr = BrowserManager::new(
        BrowserConfig {
            allow_devtools_port: true,
            ..BrowserConfig::default()
        },
        e.dir.path().to_path_buf(),
        EgressPolicy {
            allow: vec![*a.address()],
            ..EgressPolicy::default()
        },
    );
    for bad in ["../x", "a/b", "A", "", "-x"] {
        assert_eq!(
            e.mgr.open_page(Some(bad)).await.err(),
            Some(BrowserError::BadProfileName),
            "{bad}"
        );
        assert_eq!(
            e.mgr.remove_profile(bad).err(),
            Some(BrowserError::BadProfileName),
            "{bad}"
        );
    }
    // Naming a profile never creates it: only `login` does.
    assert_eq!(
        e.mgr.open_page(Some("made-by-api")).await.err(),
        Some(BrowserError::UnknownProfile)
    );
    assert!(!e.dir.path().join("browser/profiles/made-by-api").exists());
    assert!(e.mgr.profiles().is_empty());
    let Some(_gate) = require_browser().await else {
        return;
    };
    std::fs::create_dir_all(e.dir.path().join("browser/profiles/work")).unwrap();
    let page = e.mgr.open_page(Some("work")).await.unwrap();
    assert_eq!(
        e.mgr.open_page(Some("work")).await.err(),
        Some(BrowserError::ProfileInUse("work".into()))
    );
    assert_eq!(
        e.mgr.remove_profile("work").err(),
        Some(BrowserError::ProfileInUse("work".into()))
    );
    assert_eq!(e.mgr.profiles(), vec!["work".to_owned()]);
    let dir = e.dir.path().join("browser/profiles/work");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
    // A throwaway page runs alongside it in its own process.
    let other = e.mgr.open_page(None).await.unwrap();
    assert_eq!(e.mgr.status().sessions, 2);
    other.close().await;
    page.close().await;
    // The profile is reusable once closed, and survives.
    let again = e.mgr.open_page(Some("work")).await.unwrap();
    again.close().await;
    assert!(dir.is_dir());
}

#[tokio::test]
async fn workers_and_cross_site_frames_are_guarded_and_still_run() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let (a, b) = (MockServer::start().await, forbidden().await);
    let port = a.address().port();
    let bad = format!("fetch('http://{}/x').catch(() => {{}});", host(&b));
    let js = |body: String| ResponseTemplate::new(200).set_body_raw(body, "text/javascript");
    serve(
        &a,
        "/workers.html",
        format!(
            "<!doctype html><body>\
             <iframe src=\"http://site.test:{port}/inner.html\"></iframe><script>\
             new Worker('/w.js');\
             new SharedWorker('/shw.js');\
             navigator.serviceWorker.register('/sw.js');\
             </script></body>"
        ),
    )
    .await;
    serve(
        &a,
        "/inner.html",
        format!("<script>fetch('/from-frame'); {bad}</script>"),
    )
    .await;
    Mock::given(path("/w.js"))
        .respond_with(js(format!("fetch('/from-worker'); {bad}")))
        .mount(&a)
        .await;
    Mock::given(path("/sw.js"))
        .respond_with(js(format!("fetch('/from-sw'); {bad}")))
        .mount(&a)
        .await;
    Mock::given(path("/shw.js"))
        .respond_with(js(format!("fetch('/from-shared'); {bad}")))
        .mount(&a)
        .await;
    for p in ["/from-frame", "/from-worker", "/from-sw", "/from-shared"] {
        Mock::given(path(p))
            .respond_with(ResponseTemplate::new(204))
            .mount(&a)
            .await;
    }
    let e = env_with(&a, 60, &["site.test"]);
    let page = e.mgr.open_page(None).await.unwrap();
    page.navigate(&url(&a, "/workers.html"), NAV).await.unwrap();
    let expected = ["/from-frame", "/from-worker", "/from-sw", "/from-shared"];
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    let seen = loop {
        let seen: Vec<String> = a
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_owned())
            .collect();
        if expected.iter().all(|p| seen.iter().any(|s| s == p))
            || tokio::time::Instant::now() >= deadline
        {
            break seen;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    for p in expected {
        assert!(seen.iter().any(|s| s == p), "{p} never ran: {seen:?}");
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    for r in a.received_requests().await.unwrap() {
        let ua = r.headers.get("user-agent").unwrap().to_str().unwrap();
        assert!(ua.ends_with(" Furrowly/0.1"), "{}: {ua}", r.url.path());
    }
    assert_untouched(&b).await;
    page.close().await;
}

#[tokio::test]
async fn session_limit_and_html_cap() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    let big = format!(
        "<!doctype html><body><p>{}</p></body>",
        "é".repeat(3 * 1024 * 1024)
    );
    serve(&a, "/big", big).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = BrowserConfig {
        max_sessions: 1,
        ..BrowserConfig::default()
    };
    let policy = EgressPolicy {
        allow: vec![*a.address()],
        ..EgressPolicy::default()
    };
    let mgr = BrowserManager::new(cfg, dir.path().to_path_buf(), policy);
    let page = mgr.open_page(None).await.unwrap();
    assert!(matches!(
        mgr.open_page(None).await.err(),
        Some(BrowserError::LimitReached(_))
    ));
    page.navigate(&url(&a, "/big"), NAV).await.unwrap();
    let got = page.html().await.unwrap();
    assert!(
        got.len() <= 5 * 1024 * 1024 && got.len() > 4 * 1024 * 1024,
        "{}",
        got.len()
    );
    page.close().await;
    let again = mgr.open_page(None).await.unwrap();
    again.close().await;
}

#[tokio::test]
async fn an_aborted_open_does_not_leak_its_session_slot() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = BrowserConfig {
        max_sessions: 1,
        ..BrowserConfig::default()
    };
    let policy = EgressPolicy {
        allow: vec![*a.address()],
        ..EgressPolicy::default()
    };
    let mgr = BrowserManager::new(cfg, dir.path().to_path_buf(), policy);
    // A timeout or a dropped request cancels the launch half way.
    for ms in [1, 50, 200] {
        let _ = tokio::time::timeout(Duration::from_millis(ms), mgr.open_page(None)).await;
    }
    settle().await;
    let page = mgr
        .open_page(None)
        .await
        .expect("the single session slot must be free after aborted opens");
    page.close().await;
}

#[cfg(unix)]
#[tokio::test]
async fn relaunches_after_a_crash() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/p", "<p>p</p>".into()).await;
    let e = env(&a);
    let page = e.mgr.open_page(None).await.unwrap();
    let profile = std::fs::read_dir(e.dir.path().join("browser/tmp"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let killed = std::process::Command::new("pkill")
        .arg("-KILL")
        .arg("-f")
        .arg(profile.to_str().unwrap())
        .status()
        .unwrap();
    assert!(killed.success());
    for _ in 0..50 {
        if !e.mgr.status().running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(!e.mgr.status().running);
    assert!(page.navigate(&url(&a, "/p"), NAV).await.is_err());
    drop(page);
    let page = e.mgr.open_page(None).await.unwrap();
    page.navigate(&url(&a, "/p"), NAV).await.unwrap();
    page.close().await;
}

#[tokio::test]
async fn cdp_reader_death_closes_the_connection() {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        // Larger than the client's message cap.
        let huge = "x".repeat(40 * 1024 * 1024);
        let _ = ws.send(Message::text(huge)).await;
        tokio::time::sleep(Duration::from_secs(30)).await;
    });
    let conn = furrowly_core::browser::cdp::CdpConn::connect(&format!("ws://{addr}/"))
        .await
        .unwrap();
    let mut events = conn.events();
    let got = tokio::time::timeout(Duration::from_secs(10), events.recv()).await;
    assert!(
        matches!(
            got,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed))
        ),
        "events not closed: {got:?}"
    );
    assert!(conn.is_closed());
    assert!(
        conn.call(None, "Browser.getVersion", serde_json::json!({}))
            .await
            .is_err()
    );
}

/// A response over the CDP message cap fails its own call; the browser keeps running.
#[tokio::test]
async fn oversized_cdp_response_fails_only_its_call() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/p", "<p>p</p>".into()).await;
    let e = env(&a);
    let page = e.mgr.open_page(None).await.unwrap();
    page.navigate(&url(&a, "/p"), NAV).await.unwrap();
    assert!(
        page.eval_isolated("'x'.repeat(40 * 1024 * 1024)")
            .await
            .is_err()
    );
    assert!(e.mgr.status().running);
    assert_eq!(page.eval_isolated("1 + 1").await.unwrap(), 2);
    page.close().await;
}

/// A page that makes the browser send a paused request over the CDP cap (a huge POST body)
/// loses its own page; the request never goes out and a concurrent render is unharmed.
#[tokio::test]
async fn oversized_post_closes_only_its_own_page() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/ok", "<p id=\"ok\">ok</p>".into()).await;
    serve(
        &a,
        "/hostile",
        "<p>h</p><script>fetch('/sink', {method: 'POST', body: 'x'.repeat(40 * 1024 * 1024)});\
         </script>"
            .into(),
    )
    .await;
    Mock::given(method("POST"))
        .and(path("/sink"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&a)
        .await;
    let e = env(&a);
    let other = e.mgr.open_page(None).await.unwrap();
    other.navigate(&url(&a, "/ok"), NAV).await.unwrap();
    let hostile = e.mgr.open_page(None).await.unwrap();
    let _ = hostile.navigate(&url(&a, "/hostile"), NAV).await;
    let mut blocked = false;
    for _ in 0..100 {
        if matches!(hostile.html().await, Err(BrowserError::Blocked(_))) {
            blocked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(blocked, "the hostile page was not closed");
    assert!(e.mgr.status().running, "the shared browser was killed");
    other.navigate(&url(&a, "/ok"), NAV).await.unwrap();
    assert!(other.html().await.unwrap().contains("id=\"ok\""));
    let posts = a
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/sink")
        .count();
    assert_eq!(posts, 0);
    other.close().await;
    hostile.close().await;
}

/// Oversized messages over a fake DevTools socket: a response fails its call, a target's
/// event becomes `Furrowly.oversized` for that session, and the connection stays up.
#[tokio::test]
async fn oversized_cdp_messages_fail_only_their_owner() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(tcp).await.unwrap();
        let huge = "x".repeat(40 * 1024 * 1024);
        let _first = ws.next().await;
        let reply = format!(r#"{{"id":1,"result":{{"data":"{huge}"}}}}"#);
        ws.send(Message::text(reply)).await.unwrap();
        // Page text is escaped, so a forged session id inside it does not count.
        let event = format!(
            r#"{{"method":"Fetch.requestPaused","params":{{"requestId":"r","request":{{"postData":"{huge}\",\"sessionId\":\"EVIL\"}}"}}}},"sessionId":"ABC123"}}"#
        );
        ws.send(Message::text(event)).await.unwrap();
        let _second = ws.next().await;
        ws.send(Message::text(r#"{"id":2,"result":{"ok":true}}"#))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
    });
    let conn = furrowly_core::browser::cdp::CdpConn::connect(&format!("ws://{addr}/"))
        .await
        .unwrap();
    let mut events = conn.events();
    let first = tokio::time::timeout(
        Duration::from_secs(10),
        conn.call(None, "A.a", serde_json::json!({})),
    )
    .await
    .expect("the oversized reply must fail the call at once");
    assert!(matches!(first, Err(BrowserError::Cdp(_))), "{first:?}");
    let ev = tokio::time::timeout(Duration::from_secs(10), events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ev.method, "Furrowly.oversized");
    assert_eq!(ev.session.as_deref(), Some("ABC123"));
    // The paused request's id survives, so it can be failed before the page closes.
    assert_eq!(ev.params["requestId"], "r");
    let second = conn.call(None, "B.b", serde_json::json!({})).await.unwrap();
    assert_eq!(second["ok"], true);
    assert!(!conn.is_closed());
}

#[tokio::test]
async fn one_isolated_world_per_document() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/p", "<p>p</p>".into()).await;
    let e = env(&a);
    let page = e.mgr.open_page(None).await.unwrap();
    page.navigate(&url(&a, "/p"), NAV).await.unwrap();
    for i in 0..50 {
        assert_eq!(
            page.eval_isolated(&format!("{i} + 1")).await.unwrap(),
            i + 1
        );
    }
    page.wait(
        &furrowly_core::browser::WaitFor::Selector("#never".into()),
        Duration::from_millis(500),
    )
    .await
    .unwrap_err();
    assert_eq!(page.isolated_worlds(), 1);
    page.navigate(&url(&a, "/p"), NAV).await.unwrap();
    assert_eq!(page.eval_isolated("2").await.unwrap(), 2);
    assert_eq!(page.isolated_worlds(), 2);
    page.close().await;
}

#[tokio::test]
async fn dialogs_are_dismissed() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(
        &a,
        "/alert",
        "<!doctype html><body><script>alert('hi'); confirm('sure?'); document.body.id = 'done';</script></body>".into(),
    )
    .await;
    let e = env(&a);
    let page = e.mgr.open_page(None).await.unwrap();
    let start = std::time::Instant::now();
    page.navigate(&url(&a, "/alert"), NAV).await.unwrap();
    page.wait(
        &furrowly_core::browser::WaitFor::Selector("body#done".into()),
        Duration::from_secs(5),
    )
    .await
    .unwrap();
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );
    page.close().await;
}

/// A loopback WebSocket server (allowed by the test policy) that greets each client.
async fn ws_server() -> std::net::SocketAddr {
    use futures_util::SinkExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((tcp, _)) = listener.accept().await {
            tokio::spawn(async move {
                if let Ok(mut ws) = tokio_tungstenite::accept_async(tcp).await {
                    let _ = ws
                        .send(tokio_tungstenite::tungstenite::Message::text("hello"))
                        .await;
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
            });
        }
    });
    addr
}

#[tokio::test]
async fn allowed_websocket_connects_through_the_proxy() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    let ws = ws_server().await;
    serve(
        &a,
        "/ws",
        format!(
            "<!doctype html><body><script>const w = new WebSocket('ws://{ws}/');\
             w.onmessage = (e) => {{ document.body.dataset.ws = e.data; }};</script></body>"
        ),
    )
    .await;
    let policy = EgressPolicy {
        allow: vec![*a.address(), ws],
        ..EgressPolicy::default()
    };
    let dir = tempfile::tempdir().unwrap();
    let mgr = BrowserManager::new(BrowserConfig::default(), dir.path().to_path_buf(), policy);
    let page = mgr.open_page(None).await.unwrap();
    page.navigate(&url(&a, "/ws"), NAV).await.unwrap();
    page.wait(
        &furrowly_core::browser::WaitFor::Selector("body[data-ws=hello]".into()),
        Duration::from_secs(10),
    )
    .await
    .unwrap_or_else(|e| panic!("websocket never connected: {e:?} {:?}", page.take_notices()));
    page.close().await;
}

#[test]
fn dropping_a_page_without_a_runtime_frees_its_profile() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let Some(gate) = rt.block_on(require_browser()) else {
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let mgr = BrowserManager::new(
        BrowserConfig {
            allow_devtools_port: true,
            ..BrowserConfig::default()
        },
        dir.path().to_path_buf(),
        EgressPolicy::default(),
    );
    std::fs::create_dir_all(dir.path().join("browser/profiles/work")).unwrap();
    let page = rt.block_on(mgr.open_page(Some("work"))).unwrap();
    drop(page); // outside any runtime context
    assert_eq!(mgr.status().sessions, 0);
    let page = rt.block_on(mgr.open_page(Some("work"))).unwrap();
    rt.block_on(page.close());
    drop(gate);
}
