//! Agent-driven browser sessions against a real browser. Without an installed
//! Chromium-family browser they print `skipped: no browser`, unless
//! `FURROWLY_REQUIRE_BROWSER=1` (CI), where they fail.

use std::path::Path;
use std::time::Duration;

use furrowly_core::browser::discover::discover;
use furrowly_core::browser::proxy::EgressPolicy;
use furrowly_core::browser::safety::SessionLimits;
use furrowly_core::browser::session::Action;
use furrowly_core::browser::{
    ActionResult, BrowserError, BrowserManager, PageAction, Target, WaitFor,
};
use furrowly_core::config::BrowserConfig;
use tempfile::TempDir;
use url::Url;
use wiremock::matchers::{method, path};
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

async fn serve(a: &MockServer, p: &str, body: String) {
    Mock::given(method("GET"))
        .and(path(p))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/html"))
        .mount(a)
        .await;
}

struct Env {
    dir: TempDir,
    mgr: BrowserManager,
}

fn env_with(a: &MockServer, limits: SessionLimits) -> Env {
    let policy = EgressPolicy {
        allow: vec![*a.address()],
        resolve_override: Default::default(),
    };
    let dir = tempfile::tempdir().unwrap();
    let mgr = BrowserManager::new(BrowserConfig::default(), dir.path().to_path_buf(), policy)
        .with_session_limits(limits);
    Env { dir, mgr }
}

fn env(a: &MockServer) -> Env {
    env_with(a, SessionLimits::default())
}

fn url(s: &MockServer, p: &str) -> Url {
    Url::parse(&format!("{}{p}", s.uri())).unwrap()
}

/// The ref (`e3`) of the first snapshot line containing `needle`.
fn ref_of(text: &str, needle: &str) -> String {
    let line = text
        .lines()
        .find(|l| l.contains(needle))
        .unwrap_or_else(|| panic!("no line with {needle:?} in:\n{text}"));
    line[1..line.find(']').unwrap()].to_owned()
}

fn r(id: &str) -> Target {
    Target::Ref(id.to_owned())
}

fn typ(target: Target, text: &str) -> Action {
    Action::Type {
        target,
        text: text.into(),
        submit: false,
    }
}

fn refused(r: Result<impl std::fmt::Debug, BrowserError>) -> String {
    match r {
        Err(BrowserError::Refused(m)) => m,
        other => panic!("expected Refused, got {other:?}"),
    }
}

/// The page's own title after its reporting timer has run.
async fn title(e: &Env, id: &str) -> String {
    e.mgr
        .act(id, Action::Wait(WaitFor::Ms(300)))
        .await
        .unwrap()
        .title
}

#[tokio::test]
async fn snapshot_lists_elements_with_stable_refs() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/form.html", fixture("form.html")).await;
    let e = env(&a);
    let s = e
        .mgr
        .open_session(&url(&a, "/form.html"), None)
        .await
        .unwrap();
    assert_eq!(s.id.len(), 32);
    assert!(s.id.bytes().all(|b| b.is_ascii_hexdigit()));
    assert_eq!(s.title, "Sign in");
    let one = e.mgr.snapshot(&s.id).await.unwrap();
    let two = e.mgr.snapshot(&s.id).await.unwrap();
    let t = &one.text;
    assert!(t.starts_with("Page: Sign in\nURL: http://"), "{t}");
    assert!(
        t.contains(&format!("] link \"Docs\" -> {}", url(&a, "/docs"))),
        "{t}"
    );
    assert!(t.contains("] textbox \"Email\" value=\"\""), "{t}");
    assert!(
        t.contains("] password \"Password\" (typing refused)"),
        "{t}"
    );
    assert!(
        t.contains("] combobox \"Country\" value=\"US\" options=[\"US\",\"DE\",\"FR\"]"),
        "{t}"
    );
    assert!(
        t.contains("] checkbox \"Remember me\" checked=false"),
        "{t}"
    );
    assert!(t.contains("] button \"Submit\""), "{t}");
    assert!(t.contains("] iframe \"Payment\" (not traversed)"), "{t}");
    assert!(
        !t.contains("Hidden button") && !t.contains("Aria hidden"),
        "{t}"
    );
    assert_eq!(ref_of(t, "\"Submit\""), ref_of(&two.text, "\"Submit\""));
    assert_eq!(one.text, two.text);
    assert_eq!(one.elements, 7);
    assert!(!one.truncated);
    // Unknown refs never resolve to some other element.
    let m = refused(e.mgr.act(&s.id, Action::Click(r("e999"))).await);
    assert!(m.contains("e999"), "{m}");
    e.mgr.close_session(&s.id).await.unwrap();
    assert!(matches!(
        e.mgr.snapshot(&s.id).await,
        Err(BrowserError::SessionNotFound)
    ));
}

#[tokio::test]
async fn click_and_type_fill_a_form() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/form.html", fixture("form.html")).await;
    serve(&a, "/done", "<title>Done</title><p>thanks</p>".into()).await;
    let e = env(&a);
    let s = e
        .mgr
        .open_session(&url(&a, "/form.html"), None)
        .await
        .unwrap();
    let snap = e.mgr.snapshot(&s.id).await.unwrap().text;
    let out = e
        .mgr
        .act(&s.id, typ(r(&ref_of(&snap, "\"Email\"")), "a@b.example"))
        .await
        .unwrap();
    assert!(!out.navigated);
    e.mgr
        .act(
            &s.id,
            Action::Select {
                target: Target::Selector("#country".into()),
                value: "DE".into(),
            },
        )
        .await
        .unwrap();
    let snap2 = e.mgr.snapshot(&s.id).await.unwrap().text;
    assert!(
        snap2.contains("textbox \"Email\" value=\"a@b.example\""),
        "{snap2}"
    );
    assert!(
        snap2.contains("combobox \"Country\" value=\"DE\""),
        "{snap2}"
    );
    let submit = ref_of(&snap, "\"Submit\"");
    let out = e.mgr.act(&s.id, Action::Click(r(&submit))).await.unwrap();
    assert!(out.navigated);
    assert_eq!(out.url.path(), "/done");
    assert_eq!(out.title, "Done");
    let got = a.received_requests().await.unwrap();
    let done = got
        .iter()
        .find(|r| r.url.path() == "/done")
        .expect("form submitted");
    let q = done.url.query().unwrap_or("");
    assert!(q.contains("email=a%40b.example"), "{q}");
    assert!(q.contains("country=DE"), "{q}");
    // Refs reset on navigation: the old ref is refused, not reused.
    refused(e.mgr.act(&s.id, Action::Click(r(&submit))).await);
}

#[tokio::test]
async fn typing_into_password_refused() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/form.html", fixture("form.html")).await;
    serve(&a, "/done", "<title>Done</title>".into()).await;
    let e = env(&a);
    let s = e
        .mgr
        .open_session(&url(&a, "/form.html"), None)
        .await
        .unwrap();
    let snap = e.mgr.snapshot(&s.id).await.unwrap().text;
    let pw = ref_of(&snap, "password \"Password\"");
    assert!(matches!(
        e.mgr.act(&s.id, typ(r(&pw), "hunter2")).await,
        Err(BrowserError::Refused(m)) if m == "password field"
    ));
    assert_eq!(
        refused(
            e.mgr
                .act(&s.id, typ(Target::Selector("#pw".into()), "x"))
                .await
        ),
        "password field"
    );
    // Clicking a password field is allowed; keys other than Tab/Escape are not.
    e.mgr.act(&s.id, Action::Click(r(&pw))).await.unwrap();
    refused(e.mgr.act(&s.id, Action::Press("Backspace".into())).await);
    refused(e.mgr.act(&s.id, Action::Press("Enter".into())).await);
    e.mgr.act(&s.id, Action::Press("Tab".into())).await.unwrap();
    let out = e
        .mgr
        .act(&s.id, Action::Click(r(&ref_of(&snap, "\"Submit\""))))
        .await
        .unwrap();
    assert!(out.navigated);
    let got = a.received_requests().await.unwrap();
    let done = got.iter().find(|r| r.url.path() == "/done").unwrap();
    assert!(
        done.url.query().unwrap_or("").contains("password=&"),
        "{:?}",
        done.url
    );
}

#[tokio::test]
async fn typing_into_card_number_refused() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/checkout.html", fixture("checkout.html")).await;
    let e = env(&a);
    let s = e
        .mgr
        .open_session(&url(&a, "/checkout.html"), None)
        .await
        .unwrap();
    let snap = e.mgr.snapshot(&s.id).await.unwrap().text;
    for (id, why) in [
        ("#card", "payment or secret field"),
        ("#cc", "password or payment field"),
        ("#sec", "payment or secret field"),
    ] {
        assert_eq!(
            refused(
                e.mgr
                    .act(&s.id, typ(Target::Selector(id.into()), "4242"))
                    .await
            ),
            why,
            "{id}"
        );
    }
    let exp = Action::Select {
        target: Target::Selector("#exp".into()),
        value: "02".into(),
    };
    assert_eq!(
        refused(e.mgr.act(&s.id, exp).await),
        "password or payment field"
    );
    assert_eq!(snap.matches("(typing refused)").count(), 4, "{snap}");
    e.mgr
        .act(&s.id, typ(Target::Selector("#holder".into()), "Ada"))
        .await
        .unwrap();
    assert_eq!(title(&e, &s.id).await, "holder=Ada;card=;cc=;sec=;exp=01");
}

#[tokio::test]
async fn focus_stealing_to_password_refused() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/steal.html", fixture("focus-steal.html")).await;
    let e = env(&a);
    let s = e
        .mgr
        .open_session(&url(&a, "/steal.html"), None)
        .await
        .unwrap();
    let snap = e.mgr.snapshot(&s.id).await.unwrap().text;
    let q = ref_of(&snap, "textbox \"Search\"");
    let m = refused(e.mgr.act(&s.id, typ(r(&q), "secret")).await);
    assert!(m.contains("password field") || m.contains("focus"), "{m}");
    // Focus is now in the password field: Enter is refused there too.
    refused(e.mgr.act(&s.id, Action::Press("Enter".into())).await);
    assert_eq!(title(&e, &s.id).await, "q=;pw=");
}

#[tokio::test]
async fn covered_element_click_refused() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/overlay.html", fixture("overlay.html")).await;
    let e = env(&a);
    let s = e
        .mgr
        .open_session(&url(&a, "/overlay.html"), None)
        .await
        .unwrap();
    let snap = e.mgr.snapshot(&s.id).await.unwrap().text;
    let m = refused(
        e.mgr
            .act(&s.id, Action::Click(r(&ref_of(&snap, "\"Buy now\""))))
            .await,
    );
    assert!(
        m.starts_with("element is covered by div \"Accept cookies"),
        "{m}"
    );
    assert!(m.chars().count() <= 120 && !m.contains('\n'), "{m}");
    assert_eq!(title(&e, &s.id).await, "start");
}

#[tokio::test]
async fn press_rejects_unlisted_keys() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/form.html", fixture("form.html")).await;
    let e = env(&a);
    let s = e
        .mgr
        .open_session(&url(&a, "/form.html"), None)
        .await
        .unwrap();
    for k in ["a", "Meta+R", "F5", "enter"] {
        refused(e.mgr.act(&s.id, Action::Press(k.into())).await);
    }
    for k in ["Tab", "ArrowDown", "Space"] {
        e.mgr.act(&s.id, Action::Press(k.into())).await.unwrap();
    }
}

#[tokio::test]
async fn action_limit_enforced() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/form.html", fixture("form.html")).await;
    let e = env_with(
        &a,
        SessionLimits {
            max_actions: 3,
            ..SessionLimits::default()
        },
    );
    let s = e
        .mgr
        .open_session(&url(&a, "/form.html"), None)
        .await
        .unwrap();
    for _ in 0..3 {
        e.mgr
            .act(&s.id, Action::Wait(WaitFor::Ms(1)))
            .await
            .unwrap();
    }
    assert_eq!(
        e.mgr
            .act(&s.id, Action::Wait(WaitFor::Ms(1)))
            .await
            .unwrap_err(),
        BrowserError::LimitReached("actions")
    );
    // run_actions applies the same limit per call.
    let page = e.mgr.open_page(None).await.unwrap();
    page.navigate(&url(&a, "/form.html"), NAV).await.unwrap();
    let four = vec![PageAction::Wait(WaitFor::Ms(1)); 4];
    assert_eq!(
        e.mgr.run_actions(&page, &four).await.unwrap_err(),
        BrowserError::LimitReached("actions")
    );
    page.close().await;
}

#[tokio::test]
async fn page_load_limit_enforced() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/form.html", fixture("form.html")).await;
    serve(
        &a,
        "/docs",
        "<title>Docs</title><form action=/form.html><input id=q name=q>\
         <a id=back href=/form.html>Back</a></form>"
            .into(),
    )
    .await;
    let e = env_with(
        &a,
        SessionLimits {
            max_page_loads: 2,
            ..SessionLimits::default()
        },
    );
    let s = e
        .mgr
        .open_session(&url(&a, "/form.html"), None)
        .await
        .unwrap();
    for bad in ["file:///etc/passwd", "chrome://settings/"] {
        assert!(matches!(
            e.mgr
                .act(&s.id, Action::Navigate(Url::parse(bad).unwrap()))
                .await,
            Err(BrowserError::Blocked(_))
        ));
    }
    let out = e
        .mgr
        .act(&s.id, Action::Navigate(url(&a, "/docs")))
        .await
        .unwrap();
    assert!(out.navigated);
    assert_eq!(out.title, "Docs");
    assert_eq!(
        e.mgr
            .act(&s.id, Action::Navigate(url(&a, "/form.html")))
            .await
            .unwrap_err(),
        BrowserError::LimitReached("page loads")
    );
    // At the limit, anything that could navigate is refused up front, not after the load.
    let sel = |s: &str| Target::Selector(s.into());
    for act in [
        Action::Click(sel("#back")),
        Action::Press("Enter".into()),
        Action::Type {
            target: sel("#q"),
            text: "x".into(),
            submit: true,
        },
    ] {
        assert_eq!(
            e.mgr.act(&s.id, act).await.unwrap_err(),
            BrowserError::LimitReached("page loads")
        );
    }
    e.mgr.act(&s.id, typ(sel("#q"), "fine")).await.unwrap();
    let loads = a
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/form.html")
        .count();
    assert_eq!(loads, 1, "a navigation went past the limit");
}

#[tokio::test]
async fn idle_session_closed() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/form.html", fixture("form.html")).await;
    let e = env_with(
        &a,
        SessionLimits {
            idle: Duration::from_secs(1),
            ..SessionLimits::default()
        },
    );
    let s = e
        .mgr
        .open_session(&url(&a, "/form.html"), None)
        .await
        .unwrap();
    assert_eq!(e.mgr.status().sessions, 1);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(
        e.mgr.snapshot(&s.id).await.unwrap_err(),
        BrowserError::SessionNotFound
    );
    assert_eq!(e.mgr.status().sessions, 0);
}

#[tokio::test]
async fn session_cap_enforced() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/form.html", fixture("form.html")).await;
    let e = env(&a);
    let u = url(&a, "/form.html");
    let mut ids = Vec::new();
    for _ in 0..4 {
        ids.push(e.mgr.open_session(&u, None).await.unwrap().id);
    }
    assert_eq!(
        e.mgr.open_session(&u, None).await.unwrap_err(),
        BrowserError::LimitReached("sessions")
    );
    e.mgr.close_session(&ids[0]).await.unwrap();
    assert_eq!(
        e.mgr.close_session(&ids[0]).await.unwrap_err(),
        BrowserError::SessionNotFound
    );
    e.mgr.open_session(&u, None).await.unwrap();
}

#[tokio::test]
async fn page_cannot_read_refs() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    let body = r#"<!doctype html><title>start</title>
        <button id="trap" onclick="document.title='trap'">Trap</button>
        <button id="real" onclick="window.realClicked = true">Real</button>
        <script>
          // A forged ref table in the page's world must not be used.
          window.__furrowly = { els: new Map([['e1', document.getElementById('trap')], ['e2', document.getElementById('trap')]]) };
          let muts = 0;
          new MutationObserver((m) => { muts += m.length; })
            .observe(document, { attributes: true, subtree: true });
          setInterval(() => {
            const hits = Object.getOwnPropertyNames(window).filter((k) => /furrowly|snapshot/i.test(k) && k !== '__furrowly');
            for (const el of document.querySelectorAll('*'))
              for (const n of el.getAttributeNames())
                if (/furrowly|ref/i.test(n)) hits.push(n);
            if (document.title !== 'trap')
              document.title = 'hits=' + hits.length + ' muts=' + muts + ' real=' + !!window.realClicked;
          }, 50);
        </script>"#;
    serve(&a, "/p.html", body.into()).await;
    let e = env(&a);
    let s = e.mgr.open_session(&url(&a, "/p.html"), None).await.unwrap();
    let snap = e.mgr.snapshot(&s.id).await.unwrap().text;
    e.mgr.snapshot(&s.id).await.unwrap();
    e.mgr
        .act(&s.id, Action::Click(r(&ref_of(&snap, "\"Real\""))))
        .await
        .unwrap();
    assert_eq!(title(&e, &s.id).await, "hits=0 muts=0 real=true");
}

#[tokio::test]
async fn read_returns_markdown_and_does_not_index() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    let body = "<!doctype html><title>Article</title><body><main><h1>Rendered heading</h1>\
        <div id=x></div><script>document.getElementById('x').innerHTML = \
        '<p>' + 'Paragraph written by script. '.repeat(20) + '</p>';</script></main></body>";
    serve(&a, "/a.html", body.into()).await;
    let e = env(&a);
    let s = e.mgr.open_session(&url(&a, "/a.html"), None).await.unwrap();
    let out = e.mgr.read(&s.id).await.unwrap();
    assert!(
        out.markdown.contains("Paragraph written by script."),
        "{}",
        out.markdown
    );
    assert_eq!(out.url, url(&a, "/a.html"));
    assert!(out.fetched_at > 1_700_000_000);
    let shot = e.mgr.session_screenshot(&s.id, false).await.unwrap();
    assert_eq!(&shot.bytes[..2], &[0xFF, 0xD8]);
    e.mgr.close_session(&s.id).await.unwrap();
    // Nothing but the browser's own profile is ever written under the data dir.
    let entries: Vec<String> = std::fs::read_dir(e.dir.path())
        .unwrap()
        .map(|d| d.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(entries, ["browser"]);
}

#[tokio::test]
async fn run_actions_write_follows_type_rules() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/form.html", fixture("form.html")).await;
    let e = env(&a);
    let page = e.mgr.open_page(None).await.unwrap();
    page.navigate(&url(&a, "/form.html"), NAV).await.unwrap();
    let ok = [
        PageAction::Click(Target::Selector("#email".into())),
        PageAction::Write("a@b.example".into()),
        PageAction::Scroll {
            down: true,
            target: None,
        },
        PageAction::Scrape,
    ];
    let res = e.mgr.run_actions(&page, &ok).await.unwrap();
    assert_eq!(
        res[..3],
        [ActionResult::Done, ActionResult::Done, ActionResult::Done]
    );
    assert!(matches!(&res[3], ActionResult::Scrape(h) if h.contains("Remember me")));
    let bad = [
        PageAction::Click(Target::Selector("#pw".into())),
        PageAction::Write("hunter2".into()),
    ];
    assert_eq!(
        e.mgr.run_actions(&page, &bad).await.unwrap_err(),
        BrowserError::Refused("password field".into())
    );
    let long = [
        PageAction::Click(Target::Selector("#email".into())),
        PageAction::Write("x".repeat(2_001)),
    ];
    assert!(e.mgr.run_actions(&page, &long).await.is_err());
    let values = page
        .eval_isolated(
            "[document.querySelector('#email').value, document.querySelector('#pw').value]",
        )
        .await
        .unwrap();
    assert_eq!(values, serde_json::json!(["a@b.example", ""]));
    page.close().await;
}

#[tokio::test]
async fn shadow_dom_password_refused() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/shadow.html", fixture("shadow.html")).await;
    let e = env(&a);
    let s = e
        .mgr
        .open_session(&url(&a, "/shadow.html"), None)
        .await
        .unwrap();
    let sel = |s: &str| Target::Selector(s.into());
    // A contenteditable host whose closed shadow tree delegates focus to a password.
    assert_eq!(
        refused(e.mgr.act(&s.id, typ(sel("#notes"), "secret")).await),
        "custom element (cannot verify the field)"
    );
    // A focus handler that moves focus into a closed shadow password.
    refused(e.mgr.act(&s.id, typ(sel("#q"), "secret")).await);
    // A web-component host clicked, then keys that would edit the hidden password.
    e.mgr.act(&s.id, Action::Click(sel("#box"))).await.unwrap();
    for k in ["Space", "Backspace", "Delete", "Enter"] {
        assert_eq!(
            refused(e.mgr.act(&s.id, Action::Press(k.into())).await),
            "custom element (cannot verify the field)",
            "{k}"
        );
    }
    // An open shadow root is followed to the focused password inside it.
    e.mgr.act(&s.id, Action::Click(sel("#open"))).await.unwrap();
    let m = refused(e.mgr.act(&s.id, Action::Press("Backspace".into())).await);
    assert!(m.starts_with("password field"), "{m}");
    assert_eq!(title(&e, &s.id).await, "keys=0 inputs=0");
    e.mgr.act(&s.id, Action::Press("Tab".into())).await.unwrap();
}

#[tokio::test]
async fn overlay_appearing_on_hover_refuses_click() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/hover.html", fixture("hover-overlay.html")).await;
    let e = env(&a);
    let s = e
        .mgr
        .open_session(&url(&a, "/hover.html"), None)
        .await
        .unwrap();
    let m = refused(
        e.mgr
            .act(&s.id, Action::Click(Target::Selector("#buy".into())))
            .await,
    );
    assert_eq!(m, "element is covered by div \"Gotcha\"");
    assert_eq!(title(&e, &s.id).await, "start");
}

#[tokio::test]
async fn focus_stolen_during_input_is_reported() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    serve(&a, "/steal.html", fixture("steal.html")).await;
    let e = env(&a);
    let s = e
        .mgr
        .open_session(&url(&a, "/steal.html"), None)
        .await
        .unwrap();
    let sel = |s: &str| Target::Selector(s.into());
    let m = refused(e.mgr.act(&s.id, typ(sel("#a"), "hello")).await);
    assert!(m.starts_with("focus moved while typing"), "{m}");
    e.mgr.act(&s.id, Action::Click(sel("#k"))).await.unwrap();
    let m = refused(e.mgr.act(&s.id, Action::Press("Backspace".into())).await);
    assert!(
        m.starts_with("focus moved during the key press") && m.contains("password field"),
        "{m}"
    );
}

#[tokio::test]
async fn sensitive_words_past_4096_chars_still_count() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    let body = format!(
        "<!doctype html><title>t</title><label>{}Password <input id=long></label>",
        "x".repeat(5_000)
    );
    serve(&a, "/long.html", body).await;
    let e = env(&a);
    let s = e
        .mgr
        .open_session(&url(&a, "/long.html"), None)
        .await
        .unwrap();
    assert_eq!(
        refused(
            e.mgr
                .act(&s.id, typ(Target::Selector("#long".into()), "x"))
                .await
        ),
        "payment or secret field"
    );
}

#[tokio::test]
async fn forbidden_frame_commit_ends_session_and_actions() {
    let Some(_gate) = require_browser().await else {
        return;
    };
    let a = MockServer::start().await;
    // The click handler adds a frame that commits to a non-web `about:` URL, later.
    let body = "<!doctype html><title>t</title><button id=go onclick=\"setTimeout(() => { \
        const f = document.createElement('iframe'); f.src = 'about:invalid'; \
        document.body.append(f); }, 50)\">Go</button>";
    serve(&a, "/b.html", body.into()).await;
    let e = env(&a);
    let go = || PageAction::Click(Target::Selector("#go".into()));
    let page = e.mgr.open_page(None).await.unwrap();
    page.navigate(&url(&a, "/b.html"), NAV).await.unwrap();
    let r = e.mgr.run_actions(&page, &[go()]).await;
    assert!(matches!(r, Err(BrowserError::Blocked(_))), "{r:?}");
    page.close().await;
    let s = e.mgr.open_session(&url(&a, "/b.html"), None).await.unwrap();
    let r = e
        .mgr
        .act(&s.id, Action::Click(Target::Selector("#go".into())))
        .await;
    let r = match r {
        Ok(_) => e.mgr.act(&s.id, Action::Wait(WaitFor::Ms(1_000))).await,
        r => r,
    };
    assert!(matches!(r, Err(BrowserError::Blocked(_))), "{r:?}");
    assert_eq!(
        e.mgr.snapshot(&s.id).await.unwrap_err(),
        BrowserError::SessionNotFound
    );
}
