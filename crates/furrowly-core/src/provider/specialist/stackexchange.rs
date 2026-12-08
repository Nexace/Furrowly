//! Stack Exchange specialist source (code), `search/advanced` on Stack Overflow.
//!
//! Limits used: one request per second, 250 requests per UTC day without a key and 9,000
//! with an app key (counted in memory), and the `backoff` field of a response is obeyed.
//! Secondary source for the daily numbers (300/day per IP keyless, 10,000/day with a free app
//! key): <https://apis.io/rate-limits/stackexchange/stackexchange-rate-limits/>. The official
//! <https://api.stackexchange.com/docs/throttle> could not be fetched when this was written
//! (no network), so these numbers were NOT re-verified against it; the daily caps are set
//! below the published ones on purpose. Re-check before relying on them.
//!
//! The API always answers gzip; reqwest decodes it, and the 2 MiB cap counts decoded bytes.
//! App keys are not secret (Stack Apps), but the key is still kept out of errors.

use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{ACCEPT, HeaderValue};
use serde::Deserialize;

use super::{
    MAX_BODY, RateGate, clamp_limit, clean_text, date_window, day_end, day_start, empty_search,
    get_capped_raw, make_result, note_limit, parse_json, prepare_query, retry_delay, status_error,
    strip_html,
};
use crate::filters::{FilterKind, SearchFilters};
use crate::provider::{ProviderError, ProviderSearch, WebResult, endpoint, today};

pub const DEFAULT_BASE: &str = "https://api.stackexchange.com";
const MIN_INTERVAL: Duration = Duration::from_secs(1);
const DAILY_CAP_KEYLESS: u32 = 250;
const DAILY_CAP_KEYED: u32 = 9_000;
/// A `backoff` larger than this is not believed (it would stall the gate for the process).
const MAX_BACKOFF_SECS: u64 = 3_600;
const MAX_TAGS: usize = 5;

pub struct Stackexchange {
    client: reqwest::Client,
    base: String,
    key: Option<String>,
    gate: Arc<RateGate>,
}

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    items: Vec<Question>,
    backoff: Option<u64>,
    error_name: Option<String>,
}

#[derive(Deserialize)]
struct Question {
    title: Option<String>,
    link: Option<String>,
    score: Option<i64>,
    answer_count: Option<u64>,
    accepted_answer_id: Option<u64>,
    #[serde(default)]
    tags: Vec<String>,
    creation_date: Option<i64>,
}

impl Stackexchange {
    pub fn new(client: reqwest::Client, base: impl Into<String>, key: Option<String>) -> Self {
        let key = key.filter(|k| !k.is_empty());
        let cap = if key.is_some() {
            DAILY_CAP_KEYED
        } else {
            DAILY_CAP_KEYLESS
        };
        Stackexchange {
            client,
            base: base.into(),
            key,
            gate: Arc::new(RateGate::new(MIN_INTERVAL, Some(cap))),
        }
    }

    pub async fn search_with(
        &self,
        query: &str,
        limit: usize,
        f: &SearchFilters,
    ) -> Result<ProviderSearch, ProviderError> {
        let Some(query) = prepare_query(query) else {
            return Ok(empty_search());
        };
        let limit = clamp_limit(limit);
        let mut unapplied = Vec::new();
        if f.language.is_some() {
            unapplied.push(FilterKind::Language);
        }
        if f.country.is_some() {
            unapplied.push(FilterKind::Country);
        }
        let mut url = endpoint(&self.base, "2.3/search/advanced")?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs
                .append_pair("q", &query)
                .append_pair("site", "stackoverflow")
                .append_pair("order", "desc")
                .append_pair("sort", "relevance")
                .append_pair("pagesize", &limit.to_string())
                .append_pair("filter", "default");
            let (from, to) = date_window(f, today());
            if let Some(from) = from {
                pairs.append_pair("fromdate", &day_start(from).to_string());
            }
            if let Some(to) = to {
                pairs.append_pair("todate", &day_end(to).to_string());
            }
            if let Some(key) = &self.key {
                pairs.append_pair("key", key);
            }
        }
        let _permit = self.gate.acquire_within(super::MAX_GATE_WAIT).await?;
        let results = note_limit(&self.gate, self.fetch(url, limit).await)?;
        Ok(ProviderSearch {
            results,
            unapplied,
            notes: Vec::new(),
        })
    }

    async fn fetch(&self, url: url::Url, limit: usize) -> Result<Vec<WebResult>, ProviderError> {
        let rb = self
            .client
            .get(url)
            .header(ACCEPT, HeaderValue::from_static("application/json"));
        let (status, headers, body) = get_capped_raw(rb, MAX_BODY).await?;
        let parsed: Option<Response> = parse_json(&body).ok();
        let backoff = parsed
            .as_ref()
            .and_then(|r| r.backoff)
            .filter(|&b| b > 0)
            .map(|b| Duration::from_secs(b.min(MAX_BACKOFF_SECS)));
        if let Some(backoff) = backoff {
            self.gate.back_off(backoff);
        }
        let throttled = parsed
            .as_ref()
            .and_then(|r| r.error_name.as_deref())
            .is_some_and(|name| name == "throttle_violation");
        if throttled {
            return Err(ProviderError::RateLimited {
                retry_after: retry_delay(&headers, Duration::from_secs(60))
                    .max(backoff.unwrap_or_default()),
            });
        }
        status_error(status, &headers)?;
        let parsed =
            parsed.ok_or_else(|| ProviderError::Parse("unexpected response".to_owned()))?;
        Ok(parsed
            .items
            .into_iter()
            .filter_map(map_question)
            .take(limit)
            .collect())
    }
}

fn map_question(q: Question) -> Option<WebResult> {
    let mut snippet = format!(
        "score {} · {} answers",
        q.score.unwrap_or(0),
        q.answer_count.unwrap_or(0)
    );
    if q.accepted_answer_id.is_some() {
        snippet.push_str(" · accepted");
    }
    let tags: Vec<String> = q
        .tags
        .iter()
        .take(MAX_TAGS)
        .map(|t| clean_text(t, 40))
        .collect();
    if !tags.is_empty() {
        snippet.push_str(" · tags: ");
        snippet.push_str(&tags.join(", "));
    }
    make_result(
        q.link.as_deref()?,
        &strip_html(q.title.as_deref().unwrap_or_default()),
        &snippet,
        q.creation_date,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const BODY: &str = include_str!("../../../tests/fixtures/specialists/stackexchange.json");

    fn se(server: &MockServer, key: Option<&str>) -> Stackexchange {
        Stackexchange::new(reqwest::Client::new(), server.uri(), key.map(str::to_owned))
    }

    async fn serve_body(body: &str, status: u16) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/2.3/search/advanced"))
            .respond_with(ResponseTemplate::new(status).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn maps_questions() {
        let server = serve_body(BODY, 200).await;
        let found = se(&server, None)
            .search_with("rust borrow", 5, &SearchFilters::default())
            .await
            .unwrap();
        assert_eq!(found.results.len(), 2);
        let first = &found.results[0];
        assert_eq!(first.title, "How do I borrow & mutate in Rust?");
        assert_eq!(
            first.url.as_str(),
            "https://stackoverflow.com/questions/1/how-do-i-borrow"
        );
        assert_eq!(
            first.snippet,
            "score 42 · 3 answers · accepted · tags: rust, borrow-checker, ownership, lifetime, mutability"
        );
        assert_eq!(first.published, Some(1_700_000_000));
        assert_eq!(found.results[1].snippet, "score 0 · 0 answers · tags: rust");
        let query = server.received_requests().await.unwrap()[0]
            .url
            .query()
            .unwrap()
            .to_owned();
        for part in [
            "site=stackoverflow",
            "order=desc",
            "sort=relevance",
            "pagesize=5",
            "filter=default",
        ] {
            assert!(query.contains(part), "{query}");
        }
        assert!(!query.contains("fromdate") && !query.contains("key="));
    }

    #[tokio::test]
    async fn dates_become_epoch_params() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("fromdate", "1767225600"))
            .and(query_param("todate", "1769990399"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        let f = SearchFilters {
            date_from: NaiveDate::from_ymd_opt(2026, 1, 1),
            date_to: NaiveDate::from_ymd_opt(2026, 2, 1),
            ..SearchFilters::default()
        };
        se(&server, None).search_with("rust", 5, &f).await.unwrap();
        server.verify().await;
    }

    // Real time: a paused clock would fire reqwest's request timeout at once.
    #[tokio::test]
    async fn backoff_field_honored() {
        let body = r#"{"items": [], "backoff": 2}"#;
        let server = serve_body(body, 200).await;
        let adapter = se(&server, None);
        let f = SearchFilters::default();
        let start = std::time::Instant::now();
        adapter.search_with("a", 5, &f).await.unwrap();
        adapter.search_with("a", 5, &f).await.unwrap();
        assert!(
            start.elapsed() >= Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
    }

    #[tokio::test]
    async fn throttle_violation_is_rate_limited() {
        let body = r#"{"error_id": 502, "error_name": "throttle_violation", "error_message": "too many requests"}"#;
        for status in [400, 503] {
            let server = serve_body(body, status).await;
            let error = se(&server, None)
                .search_with("a", 5, &SearchFilters::default())
                .await
                .unwrap_err();
            assert!(
                matches!(error, ProviderError::RateLimited { .. }),
                "{status}: {error:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn key_raises_daily_cap() {
        let server = serve_body(BODY, 200).await;
        let anon = se(&server, None);
        for _ in 0..DAILY_CAP_KEYLESS {
            drop(anon.gate.acquire().await.unwrap());
        }
        assert!(matches!(
            anon.gate.acquire().await,
            Err(ProviderError::RateLimited { .. })
        ));
        let keyed = se(&server, Some("app-key"));
        for _ in 0..DAILY_CAP_KEYLESS {
            drop(keyed.gate.acquire().await.unwrap());
        }
        assert!(keyed.gate.acquire().await.is_ok());
    }

    #[tokio::test]
    async fn key_sent_only_when_set() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("key", "app-key"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(query_param_is_missing("key"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        let f = SearchFilters::default();
        se(&server, Some("app-key"))
            .search_with("a", 5, &f)
            .await
            .unwrap();
        se(&server, None).search_with("a", 5, &f).await.unwrap();
        server.verify().await;
    }

    #[tokio::test]
    async fn hostile_query_stays_in_one_param_and_limit_clamps() {
        use super::super::test_util::{HOSTILE, names, pairs, value};
        let server = serve_body(BODY, 200).await;
        let f = SearchFilters::default();
        se(&server, None)
            .search_with(HOSTILE, 999, &f)
            .await
            .unwrap();
        se(&server, None).search_with("x", 0, &f).await.unwrap();
        se(&server, None).search_with(" ", 5, &f).await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        let first = pairs(&requests[0]);
        assert_eq!(
            names(&first),
            ["q", "site", "order", "sort", "pagesize", "filter"]
        );
        assert_eq!(value(&first, "q"), HOSTILE);
        assert_eq!(value(&first, "pagesize"), "50");
        assert_eq!(value(&pairs(&requests[1]), "pagesize"), "1");
    }

    #[tokio::test]
    async fn errors_never_contain_the_key() {
        let dead = Stackexchange::new(
            reqwest::Client::new(),
            "http://127.0.0.1:1",
            Some("app-key-123".into()),
        );
        let error = dead
            .search_with("a", 5, &SearchFilters::default())
            .await
            .unwrap_err();
        assert!(!format!("{error:?} {error}").contains("app-key-123"));
    }

    #[tokio::test]
    async fn throttle_retry_after_date_is_honoured_and_clamped() {
        let body = r#"{"error_name": "throttle_violation"}"#;
        let server = MockServer::start().await;
        let far = httpdate::fmt_http_date(
            std::time::SystemTime::now() + Duration::from_secs(10 * 24 * 3600),
        );
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(400)
                    .insert_header("retry-after", far.as_str())
                    .set_body_raw(body, "application/json"),
            )
            .mount(&server)
            .await;
        match se(&server, None)
            .search_with("a", 5, &SearchFilters::default())
            .await
        {
            Err(ProviderError::RateLimited { retry_after }) => {
                assert_eq!(retry_after, super::super::MAX_RETRY);
            }
            other => panic!("expected RateLimited, got {:?}", other.map(|_| ())),
        }
    }
}
