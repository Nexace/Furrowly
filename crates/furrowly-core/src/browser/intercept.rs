//! CDP-side guards for one browser process. Every target (pages, iframes, workers,
//! service workers) is auto-attached paused (`waitForDebuggerOnStart`), gets `Fetch`
//! interception, and only then runs. Paused requests to forbidden schemes or blocked
//! literal IPs fail; frames committing to local schemes close their page; popups close.
//! The egress proxy behind the browser remains the authority for hostnames.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};
use tokio::sync::{broadcast, oneshot};
use url::{Host, Url};

use super::cdp::{CdpConn, CdpEvent, OVERSIZED};
use crate::fetch::is_blocked_ip;

const MAX_NOTICES: usize = 50;
const MAX_NOTICE_LEN: usize = 2048;
/// Committing a frame to one of these (or to `about:` other than blank/srcdoc) closes
/// the page. `data:` and `blob:` documents stay allowed.
const LOCAL_SCHEMES: [&str; 7] = [
    "file",
    "chrome",
    "chrome-extension",
    "chrome-untrusted",
    "devtools",
    "view-source",
    "filesystem",
];

fn is_local(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let scheme = lower.split(':').next().unwrap_or("");
    if scheme == "about" {
        let page = lower.split(['#', '?']).next().unwrap_or("");
        return page != "about:blank" && page != "about:srcdoc";
    }
    LOCAL_SCHEMES.contains(&scheme)
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// One Furrowly page (one browser context, or a named profile's default context).
#[derive(Default)]
pub(crate) struct PageState {
    notices: Mutex<Vec<String>>,
    blocked: Mutex<Option<String>>,
    loads: AtomicU32,
    session: Mutex<Option<String>>,
    target: Mutex<Option<String>>,
    expect: Mutex<Option<oneshot::Sender<(String, String)>>>,
    /// The current document's `furrowly` isolated world, cleared on main-frame commits.
    world: Mutex<Option<i64>>,
    worlds: AtomicU32,
}

impl PageState {
    pub(crate) fn notice(&self, text: String) {
        let mut n = lock(&self.notices);
        if n.len() < MAX_NOTICES && !n.contains(&text) {
            n.push(truncate(text, MAX_NOTICE_LEN));
        }
    }

    pub(crate) fn take_notices(&self) -> Vec<String> {
        std::mem::take(&mut *lock(&self.notices))
    }

    pub(crate) fn blocked(&self) -> Option<String> {
        lock(&self.blocked).clone()
    }

    pub(crate) fn loads(&self) -> u32 {
        self.loads.load(Ordering::Relaxed)
    }

    pub(crate) fn world(&self) -> Option<i64> {
        *lock(&self.world)
    }

    pub(crate) fn set_world(&self, id: i64) {
        *lock(&self.world) = Some(id);
        self.worlds.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn clear_world(&self) {
        *lock(&self.world) = None;
    }

    pub(crate) fn worlds(&self) -> u32 {
        self.worlds.load(Ordering::Relaxed)
    }
}

pub(crate) fn truncate(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
    s
}

pub(crate) struct Interceptor {
    conn: Arc<CdpConn>,
    allow: Vec<SocketAddr>,
    user_agent: String,
    /// browserContextId -> page.
    pages: Mutex<HashMap<String, Arc<PageState>>>,
    /// sessionId -> (browserContextId, targetId).
    sessions: Mutex<HashMap<String, (String, String)>>,
}

impl Interceptor {
    pub(crate) fn new(conn: Arc<CdpConn>, allow: Vec<SocketAddr>, user_agent: String) -> Self {
        Interceptor {
            conn,
            allow,
            user_agent,
            pages: Mutex::default(),
            sessions: Mutex::default(),
        }
    }

    /// Registers the page about to be created in `ctx`; the receiver yields its
    /// `(sessionId, targetId)` once it is guarded and running. Any other new page in
    /// `ctx` is a popup.
    pub(crate) fn register(
        &self,
        ctx: &str,
    ) -> (Arc<PageState>, oneshot::Receiver<(String, String)>) {
        let (tx, rx) = oneshot::channel();
        let state = Arc::new(PageState {
            expect: Mutex::new(Some(tx)),
            ..PageState::default()
        });
        lock(&self.pages).insert(ctx.to_owned(), state.clone());
        (state, rx)
    }

    pub(crate) fn unregister(&self, ctx: &str) {
        lock(&self.pages).remove(ctx);
    }

    /// Handles events until the connection closes. Returns early (and the caller kills
    /// the browser) if events were dropped: a missed attach or request would fail open.
    pub(crate) async fn run(self: Arc<Self>, mut rx: broadcast::Receiver<CdpEvent>) {
        loop {
            let ev = match rx.recv().await {
                Ok(ev) => ev,
                Err(
                    broadcast::error::RecvError::Lagged(_) | broadcast::error::RecvError::Closed,
                ) => {
                    return;
                }
            };
            match ev.method.as_str() {
                "Target.attachedToTarget" => {
                    tokio::spawn(self.clone().on_attached(ev.params));
                }
                "Target.detachedFromTarget" => {
                    if let Some(sid) = ev.params["sessionId"].as_str() {
                        lock(&self.sessions).remove(sid);
                    }
                }
                "Fetch.requestPaused" => {
                    if let Some(sid) = ev.session {
                        tokio::spawn(self.clone().on_paused(sid, ev.params));
                    }
                }
                "Page.frameNavigated" => {
                    if let Some(sid) = ev.session {
                        tokio::spawn(self.clone().on_navigated(sid, ev.params));
                    }
                }
                // Dialogs would block every later call; dismiss them, but always let
                // the page be left (`beforeunload`).
                "Page.javascriptDialogOpening" => {
                    if let Some(sid) = ev.session {
                        let accept = ev.params["type"] == "beforeunload";
                        let me = self.clone();
                        tokio::spawn(async move {
                            let _ = me
                                .conn
                                .call(
                                    Some(&sid),
                                    "Page.handleJavaScriptDialog",
                                    json!({"accept": accept}),
                                )
                                .await;
                        });
                    }
                }
                // A message of this session was skipped unread; it may have been a request
                // or a commit the guards needed, so the page goes. Unknown session: kill.
                OVERSIZED => {
                    let Some(sid) = ev.session else { return };
                    let Some(target) = self.oversized(&sid) else {
                        return;
                    };
                    let me = self.clone();
                    tokio::spawn(async move {
                        // Closing detaches the session, and the browser lets a paused request
                        // go out when its interceptor detaches: fail it first.
                        if let Some(id) = ev.params["requestId"].as_str() {
                            let fail = json!({"requestId": id, "errorReason": "BlockedByClient"});
                            let _ = me.conn.call(Some(&sid), "Fetch.failRequest", fail).await;
                        }
                        me.close_target(&target).await
                    });
                }
                // Backstop for pages that never auto-attach: a page in a context with
                // no Furrowly page registered is not ours.
                "Target.targetCreated" => {
                    let info = &ev.params["targetInfo"];
                    let ctx = info["browserContextId"].as_str().unwrap_or("");
                    if info["type"] == "page"
                        && !lock(&self.pages).contains_key(ctx)
                        && let Some(t) = info["targetId"].as_str()
                    {
                        let (me, t) = (self.clone(), t.to_owned());
                        tokio::spawn(async move { me.close_target(&t).await });
                    }
                }
                _ => {}
            }
        }
    }

    fn page_of(&self, sid: &str) -> Option<Arc<PageState>> {
        let ctx = lock(&self.sessions).get(sid)?.0.clone();
        lock(&self.pages).get(&ctx).cloned()
    }

    /// Marks the page of session `sid` blocked and returns the target to close: the page,
    /// else the session's own target. `None` when the session is unknown.
    fn oversized(&self, sid: &str) -> Option<String> {
        let page = self.page_of(sid);
        if let Some(page) = &page {
            *lock(&page.blocked) =
                Some("the page made the browser send a message over the size limit".into());
        }
        page.and_then(|p| lock(&p.target).clone())
            .or_else(|| lock(&self.sessions).get(sid).map(|s| s.1.clone()))
    }

    async fn close_target(&self, target: &str) {
        let _ = self
            .conn
            .call(None, "Target.closeTarget", json!({"targetId": target}))
            .await;
    }

    async fn on_attached(self: Arc<Self>, p: Value) {
        let (Some(sid), Some(target)) = (
            p["sessionId"].as_str(),
            p["targetInfo"]["targetId"].as_str(),
        ) else {
            return;
        };
        let kind = p["targetInfo"]["type"].as_str().unwrap_or("");
        let ctx = p["targetInfo"]["browserContextId"].as_str().unwrap_or("");
        let waiting = p["waitingForDebugger"].as_bool().unwrap_or(false);
        lock(&self.sessions).insert(sid.to_owned(), (ctx.to_owned(), target.to_owned()));
        let page = lock(&self.pages).get(ctx).cloned();
        let mut expected = None;
        if kind == "page" {
            // Ours is created after auto-attach is on, so it attaches paused; a page that
            // already existed (the launch `about:blank`) must not take its place.
            if waiting {
                expected = page.as_ref().and_then(|p| lock(&p.expect).take());
            }
            // A page Furrowly did not ask for is closed: a new one (still paused here)
            // is a popup; one that already existed (the launch `about:blank`, restored
            // tabs) is closed too.
            if expected.is_none() {
                self.close_target(target).await;
                if let (true, Some(page)) = (waiting, &page) {
                    page.notice("popup blocked".into());
                }
                return;
            }
        }
        if !self.guard(sid, kind).await {
            self.close_target(target).await;
            return;
        }
        if waiting {
            let _ = self
                .conn
                .call(Some(sid), "Runtime.runIfWaitingForDebugger", json!({}))
                .await;
        }
        if let (Some(tx), Some(page)) = (expected, page) {
            *lock(&page.session) = Some(sid.to_owned());
            *lock(&page.target) = Some(target.to_owned());
            let _ = tx.send((sid.to_owned(), target.to_owned()));
        }
    }

    /// Interception first, then the target's own auto-attach so its children are paused
    /// too. `false` means the target cannot be guarded and must not run.
    async fn guard(&self, sid: &str, kind: &str) -> bool {
        let call = |method: &'static str, params: Value| self.conn.call(Some(sid), method, params);
        let fetch = call("Fetch.enable", json!({"patterns": [{"urlPattern": "*"}]})).await;
        // Dedicated workers have no Fetch domain: their requests pause on the owning
        // frame's session (checked by `workers_and_cross_site_frames_...`).
        if fetch.is_err() && kind != "worker" {
            return false;
        }
        let attach = json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true});
        let attached = call("Target.setAutoAttach", attach).await.is_ok();
        let ua = json!({"userAgent": self.user_agent});
        match kind {
            "page" => attached
                && call("Page.enable", json!({})).await.is_ok()
                && call("Network.setUserAgentOverride", ua).await.is_ok()
                && call(
                    "Emulation.setDeviceMetricsOverride",
                    json!({"width": 1280, "height": 800, "deviceScaleFactor": 1, "mobile": false}),
                )
                .await
                .is_ok(),
            "iframe" => {
                let _ = call("Network.setUserAgentOverride", ua).await;
                attached && call("Page.enable", json!({})).await.is_ok()
            }
            // Workers: Fetch is what matters; their own auto-attach is best effort.
            "shared_worker" => {
                let _ = call("Network.setUserAgentOverride", ua).await;
                true
            }
            // Dedicated workers use their frame's UA; a paused service worker never
            // answers the UA override (its requests get the header in `on_paused`).
            _ => true,
        }
    }

    async fn on_paused(self: Arc<Self>, sid: String, p: Value) {
        let Some(id) = p["requestId"].as_str() else {
            return;
        };
        let url = p["request"]["url"].as_str().unwrap_or("");
        let verdict = self.check(url);
        let (method, params) = match &verdict {
            None => (
                "Fetch.continueRequest",
                self.continue_params(id, &p["request"]["headers"]),
            ),
            Some(_) => (
                "Fetch.failRequest",
                json!({"requestId": id, "errorReason": "BlockedByClient"}),
            ),
        };
        let _ = self.conn.call(Some(&sid), method, params).await;
        if let (Some(reason), Some(page)) = (verdict, self.page_of(&sid)) {
            page.notice(format!(
                "blocked request to {} ({reason})",
                truncate(url.to_owned(), 512)
            ));
        }
    }

    /// Service workers start (and fetch) before a UA override can land on their session,
    /// so a request without the suffixed UA gets it as a header.
    fn continue_params(&self, id: &str, headers: &Value) -> Value {
        let Some(map) = headers.as_object() else {
            return json!({"requestId": id});
        };
        let ua = map
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("user-agent"));
        if ua.is_some_and(|(_, v)| v.as_str() == Some(self.user_agent.as_str())) {
            return json!({"requestId": id});
        }
        let mut headers: Vec<Value> = map
            .iter()
            .filter(|(k, _)| !k.eq_ignore_ascii_case("user-agent"))
            .map(|(k, v)| json!({"name": k, "value": v.as_str().unwrap_or("")}))
            .collect();
        headers.push(json!({"name": "User-Agent", "value": self.user_agent}));
        json!({"requestId": id, "headers": headers})
    }

    /// `None` lets the request continue; `Some(reason)` fails it.
    fn check(&self, raw: &str) -> Option<&'static str> {
        let Ok(url) = Url::parse(raw) else {
            return Some("unparseable URL");
        };
        if !matches!(url.scheme(), "http" | "https" | "data" | "blob") {
            return Some("scheme not allowed");
        }
        let ip = match url.host() {
            Some(Host::Ipv4(ip)) => IpAddr::V4(ip),
            Some(Host::Ipv6(ip)) => IpAddr::V6(ip),
            _ => return None,
        };
        let port = url.port_or_known_default().unwrap_or(0);
        if is_blocked_ip(ip) && !self.allow.contains(&SocketAddr::new(ip, port)) {
            return Some("private or local address");
        }
        None
    }

    async fn on_navigated(self: Arc<Self>, sid: String, p: Value) {
        let url = p["frame"]["url"].as_str().unwrap_or("");
        let main = p["frame"]["parentId"].is_null();
        let page = self.page_of(&sid);
        if let Some(page) = &page
            && main
            && lock(&page.session).as_deref() == Some(sid.as_str())
        {
            page.loads.fetch_add(1, Ordering::Relaxed);
            page.clear_world();
        }
        if !is_local(url) {
            return;
        }
        let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
        let target = match &page {
            Some(page) => {
                *lock(&page.blocked) = Some(format!("a frame navigated to a {scheme}: URL"));
                lock(&page.target).clone()
            }
            None => lock(&self.sessions).get(&sid).map(|s| s.1.clone()),
        };
        if let Some(t) = target {
            self.close_target(&t).await;
        }
    }
}
