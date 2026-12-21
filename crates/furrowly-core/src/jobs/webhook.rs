//! Webhook delivery for jobs: Firecrawl-shaped payloads, retried, ordered, SSRF-guarded.
//!
//! Targets are user or agent supplied. Every delivery goes through the guarded fetch client
//! built without redirects, except to an origin listed in `api.webhook_allow_local`, which uses
//! a separate client that never follows redirects either: a 3xx is a failed attempt, so the
//! body and custom headers never go to another host. Error strings never carry the URL or
//! header values.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::fetch::is_allowed_target;
use crate::store::Store;
use crate::urlnorm::Url;
use crate::urlpolicy::{has_credentials, is_intranet_host};

const TIMEOUT: Duration = Duration::from_secs(10);
const ATTEMPTS: usize = 3;
const WAITS: [Duration; ATTEMPTS - 1] = [Duration::from_secs(1), Duration::from_secs(5)];
const MAX_HEADERS: usize = 20;
const MAX_HEADER_BYTES: usize = 1024;
const MAX_PAYLOAD_BYTES: usize = 10 * 1024 * 1024;
/// Events waiting for one job's delivery task; beyond this new events are dropped, not blocked on.
const QUEUE_CAP: usize = 1024;
/// Serialized bytes waiting for one job's delivery task (plus a fixed per-event envelope).
const QUEUE_MAX_BYTES: usize = 32 * 1024 * 1024;
const EVENT_OVERHEAD: usize = 512;
/// Hop-by-hop or framing headers the client sets itself.
const FORBIDDEN_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "te",
    "trailer",
    "upgrade",
    "keep-alive",
    "proxy-authorization",
    "proxy-connection",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebhookEvent {
    Started,
    Page,
    Completed,
    Failed,
    /// A monitor saw something (sent as `monitor.change`).
    Change,
}

impl WebhookEvent {
    fn as_str(self) -> &'static str {
        match self {
            WebhookEvent::Started => "started",
            WebhookEvent::Page => "page",
            WebhookEvent::Completed => "completed",
            WebhookEvent::Failed => "failed",
            WebhookEvent::Change => "change",
        }
    }
}

/// Where and how to deliver job events. Empty `events` means all of them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WebhookTarget {
    pub url: Url,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub metadata: Value,
    #[serde(default)]
    pub events: Vec<WebhookEvent>,
    /// The target belongs to a key's job or monitor, so the local allow-list does not apply.
    /// Never stored or read from a request: whoever loads or builds a target sets it from the
    /// owner of the job or monitor.
    #[serde(skip)]
    pub remote: bool,
}

/// Messages are safe to show API callers: they never contain the URL or a header value.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum WebhookError {
    #[error("bad webhook url: {0}")]
    BadUrl(String),
    #[error("bad webhook header: {0}")]
    ForbiddenHeader(String),
    #[error("webhook delivery failed: {0}")]
    Delivery(String),
}

fn parse_origins(entries: &[String]) -> Vec<Url> {
    entries
        .iter()
        .filter_map(|entry| Url::parse(entry).ok())
        .filter(|url| matches!(url.scheme(), "http" | "https"))
        .collect()
}

/// Exact match on the parsed origin (scheme, host, port); never on a string prefix.
fn is_allow_listed(url: &Url, allow: &[Url]) -> bool {
    matches!(url.scheme(), "http" | "https") && allow.iter().any(|a| a.origin() == url.origin())
}

fn validate_with(t: &WebhookTarget, allow: &[Url]) -> Result<(), WebhookError> {
    let bad = |msg: &str| Err(WebhookError::BadUrl(msg.to_owned()));
    let url = &t.url;
    if !matches!(url.scheme(), "http" | "https") {
        return bad("scheme must be http or https");
    }
    if url.host().is_none() {
        return bad("missing host");
    }
    if has_credentials(url) {
        return bad("credentials in url");
    }
    let intranet = url.host_str().is_some_and(is_intranet_host);
    let allow = if t.remote { &[] } else { allow };
    if !is_allow_listed(url, allow) && (intranet || !is_allowed_target(url)) {
        return bad("private or reserved address");
    }
    build_headers(&t.headers).map(drop)
}

fn build_headers(headers: &BTreeMap<String, String>) -> Result<HeaderMap, WebhookError> {
    let bad = |msg: &str| Err(WebhookError::ForbiddenHeader(msg.to_owned()));
    if headers.len() > MAX_HEADERS {
        return bad("too many headers");
    }
    let mut map = HeaderMap::new();
    for (name, value) in headers {
        if name.len() + value.len() > MAX_HEADER_BYTES {
            return bad("header too large");
        }
        if value.bytes().any(|b| matches!(b, b'\r' | b'\n' | 0)) {
            return bad("header value has control characters");
        }
        let Ok(header_name) = HeaderName::from_bytes(name.as_bytes()) else {
            return bad("invalid header name");
        };
        if FORBIDDEN_HEADERS.contains(&header_name.as_str()) {
            return Err(WebhookError::ForbiddenHeader(format!(
                "{} is not allowed",
                header_name.as_str()
            )));
        }
        let Ok(mut header_value) = HeaderValue::from_str(value) else {
            return bad("invalid header value");
        };
        header_value.set_sensitive(true);
        map.insert(header_name, header_value);
    }
    Ok(map)
}

impl WebhookTarget {
    /// Checks the URL and headers before a job is accepted. A hostname that later resolves to
    /// a private address is refused at delivery time by the guarded client.
    pub fn validate(&self, allow_local: &[String]) -> Result<(), WebhookError> {
        validate_with(self, &parse_origins(allow_local))
    }
}

/// Sends job events. `guarded` must be the production client from `Fetcher::no_redirect_client()`
/// built with `allow_private = false`: it is the only SSRF protection for targets outside the
/// allow-list, and it must not follow redirects.
pub struct WebhookSender {
    guarded: reqwest::Client,
    /// Delivery tasks of the queues started by `spawn_queue`, for `drain`.
    tasks: Mutex<Vec<JoinHandle<()>>>,
    /// Used only for allow-listed origins; follows no redirects.
    local: reqwest::Client,
    allow: Vec<Url>,
    waits: [Duration; ATTEMPTS - 1],
}

impl WebhookSender {
    pub fn new(guarded: reqwest::Client, allow_local: Vec<String>) -> Result<Self, WebhookError> {
        let allow = parse_origins(&allow_local);
        if allow.len() != allow_local.len() {
            return Err(WebhookError::BadUrl("invalid allow-list entry".into()));
        }
        let local = reqwest::Client::builder()
            .user_agent("Furrowly/0.1")
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .build()
            .map_err(|_| WebhookError::Delivery("client setup failed".into()))?;
        Ok(WebhookSender {
            guarded,
            tasks: Mutex::new(Vec::new()),
            local,
            allow,
            waits: WAITS,
        })
    }

    /// Replaces the waits between attempts (tests use zero).
    #[allow(dead_code)] // Used by webhook unit tests.
    pub fn with_waits(mut self, waits: [Duration; ATTEMPTS - 1]) -> Self {
        self.waits = waits;
        self
    }

    /// Delivers one event, with retries. Events not in `t.events` are skipped (`Ok`). Any
    /// redirect counts as a failed attempt.
    pub async fn send(
        &self,
        t: &WebhookTarget,
        job_kind: &str,
        job_id: &str,
        event: WebhookEvent,
        data: Vec<Value>,
        error: Option<&str>,
    ) -> Result<(), WebhookError> {
        self.send_inner(t, job_kind, job_id, event, data, error)
            .await
            .map_err(|f| f.error)
    }

    async fn send_inner(
        &self,
        t: &WebhookTarget,
        job_kind: &str,
        job_id: &str,
        event: WebhookEvent,
        data: Vec<Value>,
        error: Option<&str>,
    ) -> Result<(), Failure> {
        let refused = |error| Failure {
            error,
            gave_up: false,
        };
        if !t.events.is_empty() && !t.events.contains(&event) {
            return Ok(());
        }
        validate_with(t, &self.allow).map_err(refused)?;
        let payload = json!({
            "success": event != WebhookEvent::Failed,
            "type": format!("{job_kind}.{}", event.as_str()),
            "id": job_id,
            "data": data,
            "metadata": t.metadata,
            "error": error,
        });
        let body = serde_json::to_vec(&payload)
            .map_err(|_| refused(WebhookError::Delivery("payload not serializable".into())))?;
        if body.len() > MAX_PAYLOAD_BYTES {
            return Err(refused(WebhookError::Delivery("payload too large".into())));
        }
        let mut headers = build_headers(&t.headers).map_err(refused)?;
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let client = if !t.remote && is_allow_listed(&t.url, &self.allow) {
            &self.local
        } else {
            &self.guarded
        };

        let mut last = WebhookError::Delivery("no attempt".into());
        for attempt in 0..ATTEMPTS {
            let sent = client
                .post(t.url.clone())
                .headers(headers.clone())
                .body(body.clone())
                .timeout(TIMEOUT)
                .send()
                .await;
            // The response is dropped unread: the body is never needed and may be hostile.
            last = match sent {
                // Neither client follows redirects: a 3xx would otherwise carry the body and
                // custom headers to another host.
                Ok(response) if response.status().is_redirection() => {
                    WebhookError::Delivery("redirect refused".into())
                }
                Ok(response) if response.status().is_success() => return Ok(()),
                Ok(response) => {
                    WebhookError::Delivery(format!("status {}", response.status().as_u16()))
                }
                Err(e) => WebhookError::Delivery(describe(&e).into()),
            };
            if let Some(wait) = self.waits.get(attempt) {
                tokio::time::sleep(*wait).await;
            }
        }
        Err(Failure {
            error: last,
            gave_up: true,
        })
    }

    /// Starts the delivery task for one job. Events are sent one at a time in push order, off
    /// the caller's path; each delivered event records its sequence number so that a restart
    /// does not resend it.
    ///
    /// Delivery is best effort. Once one event has used all its attempts the target is treated
    /// as dead: the rest of the queue is dropped, later pushes return false and the task ends.
    /// A given-up event can also be overtaken by a later seq, so there is no at-least-once
    /// guarantee.
    pub fn spawn_queue(
        self: Arc<Self>,
        target: WebhookTarget,
        job_kind: String,
        job_id: String,
        store: Arc<Mutex<Store>>,
    ) -> WebhookQueue {
        let (tx, mut rx) = mpsc::channel::<Queued>(QUEUE_CAP);
        let state = Arc::new(QueueState {
            open: AtomicBool::new(true),
            bytes: AtomicUsize::new(0),
        });
        let task_state = Arc::clone(&state);
        let sender = Arc::clone(&self);
        let task = tokio::spawn(async move {
            while let Some(q) = rx.recv().await {
                let sent = self
                    .send_inner(
                        &target,
                        &job_kind,
                        &job_id,
                        q.event,
                        q.data,
                        q.error.as_deref(),
                    )
                    .await;
                task_state.bytes.fetch_sub(q.bytes, Ordering::SeqCst);
                match sent {
                    Ok(()) => {}
                    Err(f) if f.gave_up => {
                        task_state.open.store(false, Ordering::SeqCst);
                        rx.close();
                        while rx.try_recv().is_ok() {}
                        task_state.bytes.store(0, Ordering::SeqCst);
                        return;
                    }
                    Err(_) => continue, // this event cannot be sent; later ones still go out
                }
                let (store, id) = (Arc::clone(&store), job_id.clone());
                // shortcut: a failed write only means a resend after a restart.
                let _ = tokio::task::spawn_blocking(move || {
                    if let Ok(mut store) = store.lock() {
                        let _ = store.set_webhook_seq(&id, q.seq);
                    }
                })
                .await;
            }
        });
        let mut tasks = sender.tasks.lock().unwrap_or_else(PoisonError::into_inner);
        tasks.retain(|t| !t.is_finished());
        tasks.push(task);
        WebhookQueue { tx, state }
    }

    /// True while a delivery task still runs (events queued or being retried).
    pub fn delivering(&self) -> bool {
        self.tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .any(|t| !t.is_finished())
    }

    /// Waits up to `limit` for the delivery tasks to finish what is queued. A task ends once its
    /// queue handle is dropped and its events are sent or given up on, so call this after the
    /// jobs stopped. Returns false when the limit ran out first (the rest is lost).
    pub async fn drain(&self, limit: Duration) -> bool {
        let tasks = std::mem::take(&mut *self.tasks.lock().unwrap_or_else(PoisonError::into_inner));
        tokio::time::timeout(limit, async {
            for task in tasks {
                let _ = task.await;
            }
        })
        .await
        .is_ok()
    }
}

/// A failed send; `gave_up` means every attempt was used against the target.
struct Failure {
    error: WebhookError,
    gave_up: bool,
}

fn describe(e: &reqwest::Error) -> &'static str {
    if e.is_timeout() {
        "timeout"
    } else if e.is_redirect() {
        "redirect refused"
    } else if e.is_connect() {
        "connection failed"
    } else {
        "request failed"
    }
}

struct Queued {
    seq: i64,
    event: WebhookEvent,
    data: Vec<Value>,
    error: Option<String>,
    bytes: usize,
}

struct QueueState {
    open: AtomicBool,
    /// Serialized size of events queued or in flight.
    bytes: AtomicUsize,
}

/// Handle to one job's delivery task. Dropping it lets the task finish what is queued.
pub struct WebhookQueue {
    tx: mpsc::Sender<Queued>,
    state: Arc<QueueState>,
}

impl WebhookQueue {
    /// Queues an event without waiting. Returns false (event dropped) when the queue is full
    /// by count or bytes, or after the target was given up on.
    pub fn push(
        &self,
        seq: i64,
        event: WebhookEvent,
        data: Vec<Value>,
        error: Option<String>,
    ) -> bool {
        if !self.state.open.load(Ordering::SeqCst) {
            return false;
        }
        let Ok(data_json) = serde_json::to_vec(&data) else {
            return false;
        };
        let bytes = data_json.len() + error.as_ref().map_or(0, String::len) + EVENT_OVERHEAD;
        if self.state.bytes.fetch_add(bytes, Ordering::SeqCst) + bytes > QUEUE_MAX_BYTES {
            self.state.bytes.fetch_sub(bytes, Ordering::SeqCst);
            return false;
        }
        let queued = Queued {
            seq,
            event,
            data,
            error,
            bytes,
        };
        let ok = self.tx.try_send(queued).is_ok();
        if !ok {
            self.state.bytes.fetch_sub(bytes, Ordering::SeqCst);
        }
        ok
    }

    /// True once the task has ended (target given up on).
    pub fn is_closed(&self) -> bool {
        self.tx.is_closed()
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use wiremock::matchers::{header, method};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::fetch::{FetchLimits, Fetcher};
    use crate::jobs::{JobKind, NewJob};

    fn guarded() -> reqwest::Client {
        Fetcher::new(FetchLimits::default())
            .unwrap()
            .no_redirect_client()
            .clone()
    }

    fn sender(allow: &[&str]) -> WebhookSender {
        WebhookSender::new(guarded(), allow.iter().map(|s| (*s).to_owned()).collect())
            .unwrap()
            .with_waits([Duration::ZERO; 2])
    }

    fn target(url: &str) -> WebhookTarget {
        WebhookTarget {
            url: Url::parse(url).unwrap(),
            headers: BTreeMap::new(),
            metadata: json!({ "run": 7 }),
            events: Vec::new(),
            remote: false,
        }
    }

    async fn requests(server: &MockServer) -> usize {
        server.received_requests().await.unwrap().len()
    }

    async fn send_page(s: &WebhookSender, t: &WebhookTarget) -> Result<(), WebhookError> {
        s.send(
            t,
            "crawl",
            "job-1",
            WebhookEvent::Page,
            vec![json!({ "markdown": "hi" })],
            None,
        )
        .await
    }

    #[tokio::test]
    async fn delivers_firecrawl_shaped_payload() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(header("content-type", "application/json"))
            .and(header("x-token", "s3cret"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let mut t = target(&server.uri());
        t.headers.insert("X-Token".into(), "s3cret".into());
        send_page(&sender(&[&server.uri()]), &t).await.unwrap();
        let reqs = server.received_requests().await.unwrap();
        let body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
        assert_eq!(
            body,
            json!({
                "success": true, "type": "crawl.page", "id": "job-1",
                "data": [{ "markdown": "hi" }], "metadata": { "run": 7 }, "error": null
            })
        );
    }

    #[tokio::test]
    async fn failed_event_reports_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let s = sender(&[&server.uri()]);
        s.send(
            &target(&server.uri()),
            "batch_scrape",
            "j",
            WebhookEvent::Failed,
            vec![],
            Some("boom"),
        )
        .await
        .unwrap();
        let reqs = server.received_requests().await.unwrap();
        let body: Value = serde_json::from_slice(&reqs[0].body).unwrap();
        assert_eq!(body["success"], false);
        assert_eq!(body["type"], "batch_scrape.failed");
        assert_eq!(body["error"], "boom");
    }

    #[tokio::test]
    async fn private_target_refused_without_allowlist() {
        let server = MockServer::start().await; // 127.0.0.1
        let err = send_page(&sender(&[]), &target(&server.uri()))
            .await
            .unwrap_err();
        assert!(matches!(err, WebhookError::BadUrl(_)), "{err:?}");
        assert_eq!(requests(&server).await, 0);
        // `localhost` is refused up front by validate (intranet name), before any connect.
        let port = server.address().port();
        let err = send_page(&sender(&[]), &target(&format!("http://localhost:{port}/"))).await;
        assert!(err.is_err());
        assert_eq!(requests(&server).await, 0);
    }

    #[tokio::test]
    async fn allowlist_is_exact_origin() {
        let (allowed, other) = (MockServer::start().await, MockServer::start().await);
        let s = sender(&[&allowed.uri()]);
        assert!(send_page(&s, &target(&other.uri())).await.is_err());
        let port = other.address().port();
        assert!(
            send_page(&s, &target(&format!("http://localhost:{port}/")))
                .await
                .is_err()
        );
        assert_eq!(requests(&other).await, 0);
        assert_eq!(requests(&allowed).await, 0);
    }

    #[test]
    fn allowlist_matches_parsed_origin_not_prefix() {
        let allow = parse_origins(&["http://localhost:5678".to_owned()]);
        let listed = |u: &str| is_allow_listed(&Url::parse(u).unwrap(), &allow);
        assert!(listed("http://localhost:5678/hook?x=1"));
        assert!(listed("http://LOCALHOST:5678/"));
        for other in [
            "http://localhost:5679/",
            "https://localhost:5678/",
            "http://localhost/",
            "http://localhost:56781/",
            "http://localhost:5678@evil.com/", // host is evil.com
            "http://localhost.evil.com:5678/",
            "http://127.0.0.1:5678/",
        ] {
            assert!(!listed(other), "{other}");
        }
        assert!(Url::parse("http://localhost:5678.evil.com").is_err());
        // Not listed, so private hosts are refused up front.
        let none: &[String] = &[];
        let t = target("http://localhost:5679/");
        assert!(t.validate(none).is_err());
        assert!(t.validate(&["http://localhost:5678".to_owned()]).is_err());
        assert!(
            target("http://localhost:5678/")
                .validate(&["http://localhost:5678".to_owned()])
                .is_ok()
        );
    }

    #[tokio::test]
    async fn allowlisted_client_does_not_follow_redirects() {
        let (first, second) = (MockServer::start().await, MockServer::start().await);
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("location", second.uri().as_str()),
            )
            .mount(&first)
            .await;
        let s = sender(&[&first.uri(), &second.uri()]);
        assert!(send_page(&s, &target(&first.uri())).await.is_err());
        assert_eq!(requests(&second).await, 0);
    }

    #[tokio::test]
    async fn retries_then_gives_up() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let err = send_page(&sender(&[&server.uri()]), &target(&server.uri()))
            .await
            .unwrap_err();
        assert_eq!(err, WebhookError::Delivery("status 500".into()));
        assert_eq!(requests(&server).await, 3);
    }

    #[tokio::test]
    async fn retry_succeeds_and_waits_between_attempts() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let s = WebhookSender::new(guarded(), vec![server.uri()])
            .unwrap()
            .with_waits([Duration::from_millis(150), Duration::ZERO]);
        let start = Instant::now();
        send_page(&s, &target(&server.uri())).await.unwrap();
        assert!(start.elapsed() >= Duration::from_millis(150));
        assert_eq!(requests(&server).await, 2);
    }

    /// A target of a key's job or monitor is refused at delivery like any private address,
    /// even when its origin is on the operator's allow-list (which a stored row could name).
    #[tokio::test]
    async fn remote_target_ignores_the_allow_list() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let s = sender(&[&server.uri()]);
        let mut t = target(&server.uri());
        t.remote = true;
        let err = send_page(&s, &t).await.unwrap_err();
        assert_eq!(
            err,
            WebhookError::BadUrl("private or reserved address".into())
        );
        assert_eq!(requests(&server).await, 0);
        assert_eq!(
            t.validate(&[server.uri()]),
            Err(WebhookError::BadUrl("private or reserved address".into()))
        );
        t.remote = false;
        send_page(&s, &t).await.unwrap();
        assert_eq!(requests(&server).await, 1);
    }

    #[tokio::test]
    async fn filtered_events_not_sent() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let mut t = target(&server.uri());
        t.events = vec![WebhookEvent::Completed];
        let s = sender(&[&server.uri()]);
        send_page(&s, &t).await.unwrap();
        assert_eq!(requests(&server).await, 0);
        s.send(&t, "crawl", "j", WebhookEvent::Completed, vec![], None)
            .await
            .unwrap();
        assert_eq!(requests(&server).await, 1);
    }

    #[test]
    fn validate_rejects_credentials_and_hop_headers() {
        let none: &[String] = &[];
        for url in [
            "ftp://hook.example/",
            "https://user:pw@hook.example/",
            "https://hook.example/?token=abc",
            "http://127.0.0.1:9/",
            "http://[::1]:9/",
            "http://10.0.0.5/",
        ] {
            assert!(
                matches!(target(url).validate(none), Err(WebhookError::BadUrl(_))),
                "{url}"
            );
        }
        assert!(
            target("https://hook.example/path?a=1")
                .validate(none)
                .is_ok()
        );
        for name in ["Host", "content-length", "Transfer-Encoding", "CONNECTION"] {
            let mut t = target("https://hook.example/");
            t.headers.insert(name.into(), "x".into());
            assert!(
                matches!(t.validate(none), Err(WebhookError::ForbiddenHeader(_))),
                "{name}"
            );
        }
        let mut t = target("https://hook.example/");
        t.headers.insert("Authorization".into(), "Bearer x".into());
        assert!(t.validate(none).is_ok());
    }

    #[test]
    fn validate_bounds_and_sanitizes_headers() {
        let none: &[String] = &[];
        let with = |name: &str, value: &str| {
            let mut t = target("https://hook.example/");
            t.headers.insert(name.into(), value.into());
            t.validate(none)
        };
        for value in ["a\r\nX-Evil: 1", "a\nb", "a\0b"] {
            let err = with("X-A", value).unwrap_err();
            assert!(!err.to_string().contains("Evil"), "{err}");
            assert!(matches!(err, WebhookError::ForbiddenHeader(_)));
        }
        assert!(with("X A", "v").is_err());
        assert!(with("", "v").is_err());
        assert!(with("X-A", &"v".repeat(1100)).is_err());
        let mut t = target("https://hook.example/");
        for i in 0..21 {
            t.headers.insert(format!("x-h{i}"), "v".into());
        }
        assert!(t.validate(none).is_err());
        t.headers.remove("x-h0");
        assert!(t.validate(none).is_ok());
    }

    #[tokio::test]
    async fn errors_do_not_leak_url_or_header_values() {
        let mut t = target("http://hook.invalid.example:1/path-secret");
        t.headers.insert("X-Token".into(), "hdr-secret".into());
        // Nothing listens, and the guarded resolver or connect fails.
        let err = send_page(&sender(&[]), &t).await.unwrap_err().to_string();
        assert!(
            !err.contains("secret") && !err.contains("invalid.example"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn oversized_payload_is_refused_unsent() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let big = json!({ "markdown": "x".repeat(MAX_PAYLOAD_BYTES) });
        let err = sender(&[&server.uri()])
            .send(
                &target(&server.uri()),
                "crawl",
                "j",
                WebhookEvent::Page,
                vec![big],
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(err, WebhookError::Delivery("payload too large".into()));
        assert_eq!(requests(&server).await, 0);
    }

    #[tokio::test]
    async fn queue_delivers_in_order_and_records_seq() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("db.sqlite")).unwrap();
        let id = store
            .create_job(
                &NewJob {
                    kind: JobKind::Crawl,
                    request: json!({}),
                    webhook: None,
                    max_items: 5,
                    owner: None,
                },
                1_700_000_000,
            )
            .unwrap();
        let store = Arc::new(Mutex::new(store));
        let s = Arc::new(sender(&[&server.uri()]));
        let queue = s.spawn_queue(
            target(&server.uri()),
            "crawl".into(),
            id.clone(),
            Arc::clone(&store),
        );
        for n in 0..4 {
            assert!(queue.push(n, WebhookEvent::Page, vec![json!({ "n": n })], None));
        }
        for _ in 0..200 {
            if store.lock().unwrap().job(&id).unwrap().unwrap().webhook_seq == 3 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            store.lock().unwrap().job(&id).unwrap().unwrap().webhook_seq,
            3
        );
        let order: Vec<i64> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                serde_json::from_slice::<Value>(&r.body).unwrap()["data"][0]["n"]
                    .as_i64()
                    .unwrap()
            })
            .collect();
        assert_eq!(order, [0, 1, 2, 3]);
    }

    #[tokio::test]
    async fn queue_push_never_blocks_on_slow_target() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(300)))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(
            Store::open(&dir.path().join("db.sqlite")).unwrap(),
        ));
        let queue = Arc::new(sender(&[&server.uri()])).spawn_queue(
            target(&server.uri()),
            "crawl".into(),
            "no-such-job".into(),
            store,
        );
        let start = Instant::now();
        for n in 0..5 {
            queue.push(n, WebhookEvent::Page, vec![], None);
        }
        assert!(start.elapsed() < Duration::from_millis(100));
    }

    #[tokio::test]
    async fn dead_target_stops_the_queue_after_one_given_up_event() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(
            Store::open(&dir.path().join("db.sqlite")).unwrap(),
        ));
        let queue = Arc::new(sender(&[&server.uri()])).spawn_queue(
            target(&server.uri()),
            "crawl".into(),
            "j".into(),
            store,
        );
        for n in 0..6 {
            queue.push(n, WebhookEvent::Page, vec![json!({ "n": n })], None);
        }
        for _ in 0..200 {
            if queue.is_closed() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(queue.is_closed());
        assert!(!queue.push(9, WebhookEvent::Page, vec![], None));
        assert_eq!(requests(&server).await, 3);
    }

    #[tokio::test]
    async fn oversized_event_does_not_trip_the_breaker() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(
            Store::open(&dir.path().join("db.sqlite")).unwrap(),
        ));
        let queue = Arc::new(sender(&[&server.uri()])).spawn_queue(
            target(&server.uri()),
            "crawl".into(),
            "j".into(),
            store,
        );
        let big = json!({ "m": "x".repeat(MAX_PAYLOAD_BYTES) });
        assert!(queue.push(0, WebhookEvent::Page, vec![big], None));
        assert!(queue.push(1, WebhookEvent::Page, vec![], None));
        for _ in 0..200 {
            if requests(&server).await == 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(requests(&server).await, 1);
        assert!(!queue.is_closed());
    }

    #[tokio::test]
    async fn queue_is_bounded_by_bytes() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(2)))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(
            Store::open(&dir.path().join("db.sqlite")).unwrap(),
        ));
        let queue = Arc::new(sender(&[&server.uri()])).spawn_queue(
            target(&server.uri()),
            "crawl".into(),
            "j".into(),
            store,
        );
        let page = || vec![json!({ "m": "x".repeat(8 * 1024 * 1024) })];
        let accepted: Vec<bool> = (0..5)
            .map(|n| queue.push(n, WebhookEvent::Page, page(), None))
            .collect();
        assert_eq!(accepted, [true, true, true, false, false]);
        // Small events still fit under the cap.
        assert!(queue.push(9, WebhookEvent::Page, vec![json!({})], None));
    }

    #[tokio::test]
    async fn guarded_client_returns_a_redirect_instead_of_resending_the_body() {
        let (first, second) = (MockServer::start().await, MockServer::start().await);
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(307).insert_header("location", second.uri().as_str()),
            )
            .mount(&first)
            .await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&second)
            .await;
        let limits = FetchLimits {
            allow_private: true,
            ..FetchLimits::default()
        };
        let fetcher = Fetcher::new(limits).unwrap();
        let post = |client: &reqwest::Client| {
            client
                .post(first.uri())
                .header("x-api-key", "secret")
                .body("payload")
                .send()
        };
        // The ordinary client follows a 307 and re-posts the body with the custom header.
        assert!(post(fetcher.client()).await.unwrap().status().is_success());
        assert_eq!(requests(&second).await, 1);
        let before = requests(&second).await;
        let response = post(fetcher.no_redirect_client()).await.unwrap();
        assert_eq!(response.status().as_u16(), 307);
        assert_eq!(requests(&second).await, before);
    }

    #[tokio::test]
    async fn drain_waits_for_queued_events_up_to_the_limit() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(200)))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(
            Store::open(&dir.path().join("db.sqlite")).unwrap(),
        ));
        let s = Arc::new(sender(&[&server.uri()]));
        let start = |s: &Arc<WebhookSender>| {
            let queue = Arc::clone(s).spawn_queue(
                target(&server.uri()),
                "crawl".into(),
                "no-such-job".into(),
                Arc::clone(&store),
            );
            for n in 0..3 {
                assert!(queue.push(n, WebhookEvent::Page, vec![], None));
            }
        };
        // The queue handle is dropped; the task still owes three deliveries.
        start(&s);
        assert!(s.drain(Duration::from_secs(5)).await);
        assert_eq!(requests(&server).await, 3);
        // Too little time: gives up and says so.
        start(&s);
        assert!(!s.drain(Duration::from_millis(50)).await);
    }
}
