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

use super::cdp::{CdpConn, CdpEvent};
use crate::fetch::is_blocked_ip;

const MAX_NOTICES: usize = 50;
const MAX_NOTICE_LEN: usize = 2048;
/// Committing a frame to one of these closes the page.
const LOCAL_SCHEMES: [&str; 5] = [
    "file",
    "chrome",
    "chrome-extension",
    "devtools",
    "view-source",
];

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
                        self.on_navigated(&sid, &ev.params).await;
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
            expected = page.as_ref().and_then(|p| lock(&p.expect).take());
            // A new page Furrowly did not ask for is a popup; it is still paused here.
            // Pages that already existed when we attached (the launch `about:blank`) stay.
            if expected.is_none() && waiting {
                self.close_target(target).await;
                if let Some(page) = &page {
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
                && call(
                    "Network.enable",
                    json!({"maxTotalBufferSize": 1_000_000, "maxResourceBufferSize": 500_000}),
                )
                .await
                .is_ok()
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
            None => ("Fetch.continueRequest", json!({"requestId": id})),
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

    async fn on_navigated(&self, sid: &str, p: &Value) {
        let url = p["frame"]["url"].as_str().unwrap_or("");
        let scheme = url.split(':').next().unwrap_or("").to_ascii_lowercase();
        let main = p["frame"]["parentId"].is_null();
        let page = self.page_of(sid);
        if let Some(page) = &page
            && main
            && lock(&page.session).as_deref() == Some(sid)
        {
            page.loads.fetch_add(1, Ordering::Relaxed);
        }
        if !LOCAL_SCHEMES.contains(&scheme.as_str()) {
            return;
        }
        let target = match &page {
            Some(page) => {
                *lock(&page.blocked) = Some(format!("a frame navigated to a {scheme}: URL"));
                lock(&page.target).clone()
            }
            None => lock(&self.sessions).get(sid).map(|s| s.1.clone()),
        };
        if let Some(t) = target {
            self.close_target(&t).await;
        }
    }
}
