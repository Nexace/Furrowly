//! Best-effort structured logs and in-process counters.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::status::ScrapeStatus;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const MAX_LOG_BYTES: u64 = 5 * 1024 * 1024;
const BOUNDS: [u64; 8] = [1, 5, 10, 25, 50, 100, 500, 1000];
const STATUSES: [ScrapeStatus; 9] = [
    ScrapeStatus::Success,
    ScrapeStatus::Unchanged,
    ScrapeStatus::SkippedPolicy,
    ScrapeStatus::AccessDenied,
    ScrapeStatus::RateLimited,
    ScrapeStatus::NetworkError,
    ScrapeStatus::ExtractionFailed,
    ScrapeStatus::BudgetExhausted,
    ScrapeStatus::Cancelled,
];
/// A key is secret when its name contains any of these (case-insensitive). Over-redacting a
/// log field is cheap; leaking a credential is not.
const SECRET_PARTS: &[&str] = &[
    "key",
    "token",
    "secret",
    "password",
    "passwd",
    "auth",
    "cookie",
    "session",
    "credential",
];
/// Keys that look secret but are not (a flag, not the key).
const NOT_SECRET: &[&str] = &["key_configured"];
const BODY_KEYS: &[&str] = &[
    "body", "content", "html", "raw_html", "markdown", "text", "headers",
];

fn is_secret_key(key: &str) -> bool {
    let key = key
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .to_ascii_lowercase();
    !key.is_empty()
        && !NOT_SECRET.contains(&key.as_str())
        && SECRET_PARTS.iter().any(|part| key.contains(part))
}

pub fn log_path(data_dir: &Path) -> PathBuf {
    data_dir.join("logs").join("furrowly.jsonl")
}

/// A unique id for one log event. It is NOT a request or job correlation id: nothing threads
/// the same id through a request, its job and its retries (see docs/launch-checklist.md).
pub fn new_event_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{:x}-{:x}-{:x}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed),
        nanos
    )
}

pub fn record(data_dir: &Path, event: &str, fields: Value) {
    record_capped(data_dir, &new_event_id(), event, fields, MAX_LOG_BYTES);
}

/// [`record`] for async callers: the same line, but the file I/O (directory, size check,
/// rotation, append) runs on Tokio's blocking pool instead of the runtime thread. It returns
/// once the line is written, so one caller's lines keep their order. A runtime that is
/// shutting down may drop the line; the log is best-effort.
pub async fn record_async(data_dir: &Path, event: &'static str, fields: Value) {
    let data_dir = data_dir.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || record(&data_dir, event, fields)).await;
}

/// The threads that wrote a log line, per data dir (tests only).
#[cfg(test)]
static WRITERS: Mutex<Vec<(PathBuf, std::thread::ThreadId)>> = Mutex::new(Vec::new());

fn record_capped(data_dir: &Path, event_id: &str, event: &str, fields: Value, cap: u64) {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(test)]
    WRITERS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push((data_dir.to_path_buf(), std::thread::current().id()));
    let path = log_path(data_dir);
    let Some(parent) = path.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut obj = json!({"ts": ts, "event_id": event_id, "event": event});
    if let Some(map) = fields.as_object() {
        for (key, value) in map {
            obj[key] = value.clone();
        }
    } else {
        obj["value"] = fields;
    }
    redact_value(&mut obj);
    let Ok(mut line) = serde_json::to_vec(&obj) else {
        return;
    };
    line.push(b'\n');
    if std::fs::metadata(&path)
        .is_ok_and(|m| m.len() > 0 && m.len().saturating_add(line.len() as u64) > cap)
    {
        let backup = path.with_extension("jsonl.1");
        let _ = std::fs::remove_file(&backup);
        let _ = std::fs::rename(&path, backup);
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    if let Ok(mut file) = options.open(path) {
        let _ = file.write_all(&line);
    }
}

pub fn redact_value(v: &mut Value) {
    match v {
        Value::Object(map) => {
            for (key, value) in map {
                if is_secret_key(key) || BODY_KEYS.contains(&key.to_ascii_lowercase().as_str()) {
                    *value = Value::String("<redacted>".into());
                } else {
                    redact_value(value);
                }
            }
        }
        Value::Array(values) => {
            for value in values {
                redact_value(value);
            }
        }
        Value::String(s) => *s = redact_text(s),
        _ => {}
    }
}

/// Redacts free text: URL userinfo, query and fragment (a URL may sit anywhere in a word, in
/// any letter case, inside quotes or brackets), `key=value` and `key: value` pairs whose key
/// looks secret, and everything after an `Authorization:` header on its line. Whitespace is
/// kept as it was.
pub fn redact_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    // The next word is a value to hide.
    let mut pending = false;
    // Everything up to the end of the line is a credential (`Authorization: Basic abc`).
    let mut rest_of_line = false;
    let mut chars = s.char_indices().peekable();
    while let Some(&(start, c)) = chars.peek() {
        let is_space = c.is_whitespace();
        let mut end = start;
        while let Some(&(i, c)) = chars.peek() {
            if c.is_whitespace() != is_space {
                break;
            }
            end = i + c.len_utf8();
            chars.next();
        }
        let part = &s[start..end];
        if is_space {
            if part.contains('\n') {
                rest_of_line = false;
            }
            out.push_str(part);
            continue;
        }
        if rest_of_line {
            out.push_str("<redacted>");
            continue;
        }
        let lower = part.to_ascii_lowercase();
        let scheme_word = matches!(lower.as_str(), "bearer" | "basic" | "digest");
        if pending {
            if scheme_word {
                out.push_str(part);
            } else {
                out.push_str("<redacted>");
                pending = false;
            }
            continue;
        }
        if scheme_word {
            out.push_str(part);
            pending = true;
            continue;
        }
        if let Some(pos) = part.find(['=', ':']) {
            let key = &part[..pos];
            // `https://...` and `host:80` are not keys; a key is only judged when the
            // separator is not the start of `://`.
            let url_colon = part[pos..].starts_with("://");
            if !url_colon && is_secret_key(key) {
                let value = &part[pos + 1..];
                out.push_str(&part[..=pos]);
                let lower_key = key.to_ascii_lowercase();
                if lower_key.contains("authorization") {
                    rest_of_line = true;
                    if !value.is_empty() {
                        out.push_str("<redacted>");
                    }
                } else if value.is_empty() {
                    pending = true;
                } else if matches!(value.to_ascii_lowercase().as_str(), "bearer" | "basic") {
                    out.push_str(value);
                    pending = true;
                } else {
                    out.push_str("<redacted>");
                }
                continue;
            }
        }
        if let Some(at) = lower.find("://") {
            let scheme_start = part[..at]
                .rfind(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
                .map_or(0, |i| i + 1);
            let url_end = part
                .trim_end_matches(|c: char| {
                    matches!(
                        c,
                        ')' | '>' | ']' | '}' | '"' | '\'' | ',' | ';' | '.' | '!'
                    )
                })
                .len()
                .max(at + 3);
            out.push_str(&part[..scheme_start]);
            out.push_str(&crate::urlpolicy::redact_input(
                &part[scheme_start..url_end],
            ));
            out.push_str(&part[url_end..]);
            continue;
        }
        out.push_str(part);
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct LatencyHist {
    pub bounds_ms: [u64; 8],
    pub counts: [u64; 9],
    pub count: u64,
}

impl Default for LatencyHist {
    fn default() -> Self {
        Self {
            bounds_ms: BOUNDS,
            counts: [0; 9],
            count: 0,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct CountersSnapshot {
    pub source: String,
    pub cache_hits: u64,
    pub cache_misses: u64,
    /// `null` when nothing was looked up: no scrapes is not a measured 0%.
    pub cache_hit_ratio: Option<f64>,
    /// Scrapes by outcome, `success` and `unchanged` included.
    pub scrape_outcomes: BTreeMap<String, u64>,
    /// `null` when this source does not record it (the log never does).
    pub retries: Option<u64>,
    pub budget_exhausted: u64,
    /// `null` when this source does not record it (the log never does).
    pub queue_depth: Option<u64>,
    pub search_latency_ms: LatencyHist,
    pub scrape_latency_ms: LatencyHist,
}

impl Default for CountersSnapshot {
    fn default() -> Self {
        Self {
            source: "none".into(),
            cache_hits: 0,
            cache_misses: 0,
            cache_hit_ratio: None,
            scrape_outcomes: STATUSES
                .iter()
                .map(|s| (s.as_str().to_owned(), 0))
                .collect(),
            retries: None,
            budget_exhausted: 0,
            queue_depth: None,
            search_latency_ms: LatencyHist::default(),
            scrape_latency_ms: LatencyHist::default(),
        }
    }
}

#[derive(Default)]
struct AtomicHist {
    counts: [AtomicU64; 9],
}
impl AtomicHist {
    fn record(&self, latency: Duration) {
        let bucket = BOUNDS
            .iter()
            .position(|&bound| latency <= Duration::from_millis(bound))
            .unwrap_or(8);
        self.counts[bucket].fetch_add(1, Ordering::Relaxed);
    }
    fn snapshot(&self) -> LatencyHist {
        let counts = std::array::from_fn(|i| self.counts[i].load(Ordering::Relaxed));
        LatencyHist {
            bounds_ms: BOUNDS,
            count: counts.iter().sum(),
            counts,
        }
    }
}

#[derive(Default)]
pub struct Counters {
    statuses: [AtomicU64; 9],
    hits: AtomicU64,
    misses: AtomicU64,
    retries: AtomicU64,
    budget: AtomicU64,
    depth: AtomicU64,
    search: AtomicHist,
    scrape: AtomicHist,
}

impl Counters {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn record_scrape(&self, status: ScrapeStatus, cache_hit: bool, latency: Duration) {
        let index = match status {
            ScrapeStatus::Success => 0,
            ScrapeStatus::Unchanged => 1,
            ScrapeStatus::SkippedPolicy => 2,
            ScrapeStatus::AccessDenied => 3,
            ScrapeStatus::RateLimited => 4,
            ScrapeStatus::NetworkError => 5,
            ScrapeStatus::ExtractionFailed => 6,
            ScrapeStatus::BudgetExhausted => 7,
            ScrapeStatus::Cancelled => 8,
        };
        self.statuses[index].fetch_add(1, Ordering::Relaxed);
        if cache_hit { &self.hits } else { &self.misses }.fetch_add(1, Ordering::Relaxed);
        if status == ScrapeStatus::BudgetExhausted {
            self.budget.fetch_add(1, Ordering::Relaxed);
        }
        self.scrape.record(latency);
    }
    pub fn record_search(&self, latency: Duration) {
        self.search.record(latency);
    }
    pub fn record_retry(&self) {
        self.retries.fetch_add(1, Ordering::Relaxed);
    }
    pub fn set_queue_depth(&self, depth: u64) {
        self.depth.store(depth, Ordering::Relaxed);
    }
    pub fn snapshot(&self) -> CountersSnapshot {
        let hits = self.hits.load(Ordering::Relaxed);
        let misses = self.misses.load(Ordering::Relaxed);
        CountersSnapshot {
            source: "in_process".into(),
            cache_hits: hits,
            cache_misses: misses,
            cache_hit_ratio: (hits + misses > 0).then(|| hits as f64 / (hits + misses) as f64),
            scrape_outcomes: STATUSES
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    (
                        s.as_str().to_owned(),
                        self.statuses[i].load(Ordering::Relaxed),
                    )
                })
                .collect(),
            retries: Some(self.retries.load(Ordering::Relaxed)),
            budget_exhausted: self.budget.load(Ordering::Relaxed),
            queue_depth: Some(self.depth.load(Ordering::Relaxed)),
            search_latency_ms: self.search.snapshot(),
            scrape_latency_ms: self.scrape.snapshot(),
        }
    }
}

/// Counters rebuilt from the current log file only (a rotation starts them over). The log
/// holds `scrape` and `search` events, so retries and queue depth are reported as unknown
/// (`null`), never as zero; worker loads are not measured at all.
pub fn aggregate_log(data_dir: &Path) -> CountersSnapshot {
    let Ok(text) = std::fs::read_to_string(log_path(data_dir)) else {
        return CountersSnapshot::default();
    };
    let counters = Counters::new();
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let latency = || {
            v["latency_ms"]
                .as_f64()
                .and_then(|ms| Duration::try_from_secs_f64(ms / 1000.0).ok())
        };
        match v["event"].as_str() {
            Some("scrape") => {
                if let Some(status) = STATUSES
                    .iter()
                    .find(|s| Some(s.as_str()) == v["status"].as_str())
                {
                    counters.record_scrape(
                        *status,
                        v["cache_hit"].as_bool().unwrap_or(false),
                        latency().unwrap_or_default(),
                    );
                }
            }
            Some("search") => {
                if let Some(d) = latency() {
                    counters.record_search(d);
                }
            }
            _ => {}
        }
    }
    let mut snapshot = counters.snapshot();
    snapshot.source = "log".into();
    snapshot.retries = None;
    snapshot.queue_depth = None;
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::ScrapeStatus;
    use serde_json::json;
    use std::time::Duration;

    /// The line `record_async` writes is the line `record` writes, and the file I/O runs on a
    /// blocking-pool thread, not on the thread that drives the async caller.
    #[tokio::test]
    async fn record_async_writes_the_same_line_off_the_runtime_thread() {
        let dir = tempfile::tempdir().unwrap();
        let here = std::thread::current().id();
        record(dir.path(), "search", json!({"latency_ms": 1.5}));
        record_async(dir.path(), "search", json!({"latency_ms": 1.5})).await;
        let writers: Vec<_> = WRITERS
            .lock()
            .unwrap()
            .iter()
            .filter(|(d, _)| d == dir.path())
            .map(|(_, t)| *t)
            .collect();
        assert_eq!(writers.len(), 2);
        assert_eq!(writers[0], here, "the sync write runs on the caller");
        assert_ne!(
            writers[1], here,
            "the async write must not run on the runtime thread"
        );
        // Written by the time it returns, and identical but for the time and event id.
        let text = std::fs::read_to_string(log_path(dir.path())).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| {
                let mut v: Value = serde_json::from_str(l).unwrap();
                let map = v.as_object_mut().unwrap();
                assert!(map.remove("ts").is_some() && map.remove("event_id").is_some());
                v
            })
            .collect();
        assert_eq!(lines.len(), 2, "{text}");
        assert_eq!(lines[0], lines[1]);
        assert_eq!(lines[0], json!({"event": "search", "latency_ms": 1.5}));
    }

    #[test]
    fn redaction() {
        let mut v = json!({"nested": [{"api_key": "FAKEKEY-not-real-12345", "message": "Authorization: Bearer FAKEKEY-not-real-12345 https://user:pass@host/path?api_key=FAKE&x=1"}], "body": "FAKE"});
        redact_value(&mut v);
        let s = v.to_string();
        assert!(
            !s.contains("FAKE") && !s.contains("user:pass") && !s.contains('?'),
            "{s}"
        );
        assert_eq!(v["body"], "<redacted>");
        assert!(!redact_text("token=FAKE password: FAKE Bearer FAKE").contains("FAKE"));
    }

    #[test]
    fn redaction_bypasses_are_closed() {
        let cases = [
            "Authorization: Basic dXNlcjpwYXNz-FAKE",
            "Authorization: Token FAKE",
            "proxy-authorization: Basic FAKE",
            "HTTPS://h/?token=FAKE",
            "\"https://h/?key=FAKE\"",
            "error sending request for url (https://h/search?api_key=FAKE&q=1)",
            "url=https://h/?key=FAKE",
            "<https://u:FAKE@h/x>",
            "x-api-key: FAKE",
            "X-Subscription-Token: FAKE",
            "api-key=FAKE",
            "client_secret=FAKE",
            "key=FAKE",
            "session=FAKE",
            "{\"api_key\":\"FAKE\"}",
            "{\"api_key\": \"FAKE\"}",
            "token: Bearer FAKE",
        ];
        for case in cases {
            let out = redact_text(case);
            assert!(
                !out.contains("FAKE") && !out.contains("dXNlcjpwYXNz"),
                "{case} -> {out}"
            );
        }
        for key in [
            "brave_api_key",
            "x-subscription-token",
            "client_secret",
            "key",
            "headers",
            "cookies",
            "Session_Id",
        ] {
            let mut v = json!({ key: "FAKE" });
            redact_value(&mut v);
            assert_eq!(v[key], "<redacted>", "{key}");
        }
        // Whitespace is kept and harmless text survives.
        assert_eq!(redact_text("a  b\n c"), "a  b\n c");
        assert_eq!(
            redact_text("scraped https://h/p?x=1 ok"),
            "scraped https://h/p ok"
        );
        let mut flag = json!({"key_configured": true});
        redact_value(&mut flag);
        assert_eq!(flag["key_configured"], true);
    }

    #[test]
    fn rotation() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..30 {
            record_capped(dir.path(), &format!("id-{i}"), "test", json!({}), 300);
        }
        let path = log_path(dir.path());
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(path.with_extension("jsonl.1").exists());
        assert!(content.len() <= 400);
        assert!(content.contains("id-29") && !content.contains("\"id-0\""));
    }

    #[test]
    fn counters_and_ids() {
        let ids: std::collections::HashSet<_> = (0..100).map(|_| new_event_id()).collect();
        assert_eq!(ids.len(), 100);
        let c = Counters::new();
        c.record_scrape(ScrapeStatus::Success, true, Duration::from_millis(3));
        c.record_scrape(ScrapeStatus::Success, true, Duration::from_millis(3));
        c.record_scrape(ScrapeStatus::AccessDenied, false, Duration::from_millis(3));
        c.record_scrape(
            ScrapeStatus::BudgetExhausted,
            false,
            Duration::from_millis(1001),
        );
        c.record_retry();
        c.record_retry();
        let s = c.snapshot();
        assert_eq!(s.cache_hit_ratio, Some(0.5));
        assert_eq!(Counters::new().snapshot().cache_hit_ratio, None);
        assert_eq!(s.scrape_outcomes["success"], 2);
        assert_eq!(s.scrape_outcomes["access_denied"], 1);
        assert_eq!(s.budget_exhausted, 1);
        assert_eq!(s.retries, Some(2));
        assert_eq!(s.scrape_latency_ms.counts[1], 3);
        assert_eq!(s.scrape_latency_ms.counts[8], 1);
    }

    #[test]
    fn aggregate() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(aggregate_log(dir.path()).source, "none");
        for (event, fields) in [
            (
                "scrape",
                json!({"status":"success","cache_hit":true,"latency_ms":3.0}),
            ),
            (
                "scrape",
                json!({"status":"budget_exhausted","cache_hit":false,"latency_ms":3.0}),
            ),
            ("search", json!({"latency_ms": 6.0})),
        ] {
            record_capped(dir.path(), "id", event, fields, 10000);
        }
        let s = aggregate_log(dir.path());
        assert_eq!(s.source, "log");
        assert_eq!(s.scrape_outcomes["success"], 1);
        assert_eq!(s.cache_hits, 1);
        assert_eq!(s.budget_exhausted, 1);
        // Never written to the log: unknown, not zero.
        assert_eq!((s.retries, s.queue_depth), (None, None));
        assert_eq!(s.scrape_latency_ms.counts[1], 2);
        assert_eq!(s.search_latency_ms.counts[2], 1);
    }
}
