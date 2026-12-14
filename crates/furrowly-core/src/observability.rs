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
const SECRET_KEYS: &[&str] = &[
    "api_key",
    "apikey",
    "api-key",
    "x-api-key",
    "token",
    "access_token",
    "refresh_token",
    "authorization",
    "auth",
    "cookie",
    "set-cookie",
    "password",
    "secret",
    "private_key",
];
const BODY_KEYS: &[&str] = &["body", "content", "html", "raw_html", "markdown", "text"];
const TEXT_KEYS: &[&str] = &[
    "api_key",
    "apikey",
    "token",
    "secret",
    "password",
    "authorization",
    "cookie",
    "access_token",
];

pub fn log_path(data_dir: &Path) -> PathBuf {
    data_dir.join("logs").join("furrowly.jsonl")
}

pub fn new_correlation_id() -> String {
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

pub fn record(
    data_dir: &Path,
    correlation_id: &str,
    job_id: Option<i64>,
    event: &str,
    fields: Value,
) {
    record_capped(
        data_dir,
        correlation_id,
        job_id,
        event,
        fields,
        MAX_LOG_BYTES,
    );
}

fn record_capped(
    data_dir: &Path,
    correlation_id: &str,
    job_id: Option<i64>,
    event: &str,
    fields: Value,
    cap: u64,
) {
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let path = log_path(data_dir);
    let Some(parent) = path.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut obj = json!({"ts": ts, "correlation_id": correlation_id, "event": event});
    if let Some(id) = job_id {
        obj["job_id"] = json!(id);
    }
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
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = file.write_all(&line);
    }
}

pub fn redact_value(v: &mut Value) {
    match v {
        Value::Object(map) => {
            for (key, value) in map {
                let key = key.to_ascii_lowercase();
                if SECRET_KEYS.contains(&key.as_str()) || BODY_KEYS.contains(&key.as_str()) {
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

pub fn redact_text(s: &str) -> String {
    let mut result = Vec::new();
    let mut pending = false;
    for word in s.split_whitespace() {
        if pending {
            if word.eq_ignore_ascii_case("bearer") {
                result.push("Bearer".to_owned());
            } else {
                result.push("<redacted>".to_owned());
                pending = false;
            }
        } else if word.eq_ignore_ascii_case("bearer") {
            result.push("Bearer".to_owned());
            pending = true;
        } else if word.starts_with("http://") || word.starts_with("https://") {
            result.push(crate::urlpolicy::redact_input(word));
        } else if let Some(pos) = word.find(['=', ':']) {
            let key = &word[..pos];
            if TEXT_KEYS.contains(&key.to_ascii_lowercase().as_str()) {
                let value = &word[pos + 1..];
                if value.is_empty() {
                    result.push(word.to_owned());
                    pending = true;
                } else if value.eq_ignore_ascii_case("bearer") {
                    result.push(format!("{}Bearer", &word[..=pos]));
                    pending = true;
                } else {
                    result.push(format!("{}<redacted>", &word[..=pos]));
                }
            } else {
                result.push(word.to_owned());
            }
        } else {
            result.push(word.to_owned());
        }
    }
    result.join(" ")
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
    pub cache_hit_ratio: f64,
    pub scrape_failures: BTreeMap<String, u64>,
    pub retries: u64,
    pub budget_exhausted: u64,
    pub model_loads: u64,
    pub model_unloads: u64,
    pub queue_depth: u64,
    pub search_latency_ms: LatencyHist,
    pub scrape_latency_ms: LatencyHist,
}

impl Default for CountersSnapshot {
    fn default() -> Self {
        Self {
            source: "none".into(),
            cache_hits: 0,
            cache_misses: 0,
            cache_hit_ratio: 0.0,
            scrape_failures: STATUSES
                .iter()
                .map(|s| (s.as_str().to_owned(), 0))
                .collect(),
            retries: 0,
            budget_exhausted: 0,
            model_loads: 0,
            model_unloads: 0,
            queue_depth: 0,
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
    loads: AtomicU64,
    unloads: AtomicU64,
    depth: AtomicU64,
    search: AtomicHist,
    scrape: AtomicHist,
}

impl Counters {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn record_scrape(
        &self,
        status: ScrapeStatus,
        cache_hit: bool,
        retries: u64,
        latency: Duration,
    ) {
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
        self.retries.fetch_add(retries, Ordering::Relaxed);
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
    pub fn record_model_load(&self) {
        self.loads.fetch_add(1, Ordering::Relaxed);
    }
    pub fn record_model_unload(&self) {
        self.unloads.fetch_add(1, Ordering::Relaxed);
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
            cache_hit_ratio: if hits == 0 && misses == 0 {
                0.0
            } else {
                hits as f64 / (hits as f64 + misses as f64)
            },
            scrape_failures: STATUSES
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    (
                        s.as_str().to_owned(),
                        self.statuses[i].load(Ordering::Relaxed),
                    )
                })
                .collect(),
            retries: self.retries.load(Ordering::Relaxed),
            budget_exhausted: self.budget.load(Ordering::Relaxed),
            model_loads: self.loads.load(Ordering::Relaxed),
            model_unloads: self.unloads.load(Ordering::Relaxed),
            queue_depth: self.depth.load(Ordering::Relaxed),
            search_latency_ms: self.search.snapshot(),
            scrape_latency_ms: self.scrape.snapshot(),
        }
    }
}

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
                        v["retries"].as_u64().unwrap_or(0),
                        latency().unwrap_or_default(),
                    );
                }
            }
            Some("search") => {
                if let Some(d) = latency() {
                    counters.record_search(d);
                }
            }
            Some("retry") => {
                counters
                    .retries
                    .fetch_add(v["count"].as_u64().unwrap_or(1), Ordering::Relaxed);
            }
            Some("budget_exhausted") => {
                counters.budget.fetch_add(1, Ordering::Relaxed);
            }
            Some("model_load") => counters.record_model_load(),
            Some("model_unload") => counters.record_model_unload(),
            Some("queue_depth") => {
                if let Some(depth) = v["depth"].as_u64() {
                    counters.set_queue_depth(depth);
                }
            }
            _ => {}
        }
    }
    let mut snapshot = counters.snapshot();
    snapshot.source = "log".into();
    snapshot
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::status::ScrapeStatus;
    use serde_json::json;
    use std::time::Duration;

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
    fn rotation() {
        let dir = tempfile::tempdir().unwrap();
        for i in 0..30 {
            record_capped(dir.path(), &format!("id-{i}"), None, "test", json!({}), 300);
        }
        let path = log_path(dir.path());
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(path.with_extension("jsonl.1").exists());
        assert!(content.len() <= 400);
        assert!(content.contains("id-29") && !content.contains("\"id-0\""));
    }

    #[test]
    fn counters_and_ids() {
        let ids: std::collections::HashSet<_> = (0..100).map(|_| new_correlation_id()).collect();
        assert_eq!(ids.len(), 100);
        let c = Counters::new();
        c.record_scrape(ScrapeStatus::Success, true, 0, Duration::from_millis(3));
        c.record_scrape(ScrapeStatus::Success, true, 0, Duration::from_millis(3));
        c.record_scrape(
            ScrapeStatus::AccessDenied,
            false,
            0,
            Duration::from_millis(3),
        );
        c.record_scrape(
            ScrapeStatus::BudgetExhausted,
            false,
            2,
            Duration::from_millis(1001),
        );
        let s = c.snapshot();
        assert_eq!(s.cache_hit_ratio, 0.5);
        assert_eq!(s.scrape_failures["success"], 2);
        assert_eq!(s.scrape_failures["access_denied"], 1);
        assert_eq!(s.budget_exhausted, 1);
        assert_eq!(s.retries, 2);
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
                json!({"status":"success","cache_hit":true,"retries":2,"latency_ms":3.0}),
            ),
            ("search", json!({"latency_ms": 6.0})),
            ("retry", json!({"count":3})),
            ("budget_exhausted", json!({})),
            ("model_load", json!({})),
            ("model_unload", json!({})),
            ("queue_depth", json!({"depth":7})),
        ] {
            record_capped(dir.path(), "id", None, event, fields, 10000);
        }
        let s = aggregate_log(dir.path());
        assert_eq!(s.source, "log");
        assert_eq!(s.scrape_failures["success"], 1);
        assert_eq!(s.cache_hits, 1);
        assert_eq!(s.retries, 5);
        assert_eq!(s.budget_exhausted, 1);
        assert_eq!((s.model_loads, s.model_unloads, s.queue_depth), (1, 1, 7));
        assert_eq!(s.scrape_latency_ms.counts[1], 1);
        assert_eq!(s.search_latency_ms.counts[2], 1);
    }
}
