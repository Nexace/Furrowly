//! Hacker News specialist source (news), via the Algolia search API.
//!
//! Limit: 10,000 requests per hour per IP; the gate spaces requests 500 ms apart.
//! <https://hn.algolia.com/api>

use std::sync::Arc;
use std::time::Duration;

use chrono::NaiveDate;
use reqwest::header::{ACCEPT, HeaderValue};
use serde::Deserialize;

use super::{
    MAX_BODY, RateGate, clamp_limit, date_window, day_end, day_start, empty_search, get_capped,
    make_result, note_limit, parse_json, prepare_query,
};
use crate::filters::{FilterKind, SearchFilters};
use crate::provider::{ProviderError, ProviderSearch, WebResult, endpoint, today};

pub const DEFAULT_BASE: &str = "https://hn.algolia.com";
const MIN_INTERVAL: Duration = Duration::from_millis(500);
const ITEM_URL: &str = "https://news.ycombinator.com/item?id=";

pub struct Hackernews {
    client: reqwest::Client,
    base: String,
    gate: Arc<RateGate>,
}

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    hits: Vec<Hit>,
}

#[derive(Deserialize)]
struct Hit {
    #[serde(rename = "objectID")]
    object_id: Option<String>,
    title: Option<String>,
    url: Option<String>,
    points: Option<u64>,
    num_comments: Option<u64>,
    created_at_i: Option<i64>,
}

impl Hackernews {
    pub fn new(client: reqwest::Client, base: impl Into<String>) -> Hackernews {
        Hackernews {
            client,
            base: base.into(),
            gate: Arc::new(RateGate::new(MIN_INTERVAL, None)),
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
        let (numeric, unapplied) = build_filters(f, today());
        let mut url = endpoint(&self.base, "api/v1/search")?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs
                .append_pair("query", &query)
                .append_pair("tags", "story")
                .append_pair("hitsPerPage", &limit.to_string());
            if let Some(numeric) = &numeric {
                pairs.append_pair("numericFilters", numeric);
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
        let (_, _, body) = get_capped(rb, MAX_BODY).await?;
        let parsed: Response = parse_json(&body)?;
        Ok(parsed
            .hits
            .into_iter()
            .filter_map(map_hit)
            .take(limit)
            .collect())
    }
}

fn build_filters(f: &SearchFilters, today: NaiveDate) -> (Option<String>, Vec<FilterKind>) {
    let (from, to) = date_window(f, today);
    let mut parts = Vec::new();
    if let Some(from) = from {
        parts.push(format!("created_at_i>={}", day_start(from)));
    }
    if let Some(to) = to {
        parts.push(format!("created_at_i<={}", day_end(to)));
    }
    let mut unapplied = Vec::new();
    if f.language.is_some() {
        unapplied.push(FilterKind::Language);
    }
    if f.country.is_some() {
        unapplied.push(FilterKind::Country);
    }
    ((!parts.is_empty()).then(|| parts.join(",")), unapplied)
}

fn map_hit(hit: Hit) -> Option<WebResult> {
    // The id becomes part of a URL, so only digits are accepted.
    let id = hit
        .object_id
        .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))?;
    let discussion = format!("{ITEM_URL}{id}");
    let url = hit
        .url
        .filter(|u| !u.trim().is_empty())
        .unwrap_or_else(|| discussion.clone());
    let snippet = format!(
        "{} points · {} comments · discussion: {discussion}",
        hit.points.unwrap_or(0),
        hit.num_comments.unwrap_or(0)
    );
    make_result(
        &url,
        hit.title.as_deref().unwrap_or_default(),
        &snippet,
        hit.created_at_i,
    )
    .or_else(|| {
        // A non-http(s) story URL: fall back to the discussion page.
        make_result(
            &discussion,
            hit.title.as_deref().unwrap_or_default(),
            &snippet,
            hit.created_at_i,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const BODY: &str = include_str!("../../../tests/fixtures/specialists/hackernews.json");

    fn hn(server: &MockServer) -> Hackernews {
        Hackernews::new(reqwest::Client::new(), server.uri())
    }

    async fn serve() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/v1/search"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn story_without_url_links_discussion() {
        let server = serve().await;
        let found = hn(&server)
            .search_with("rust", 5, &SearchFilters::default())
            .await
            .unwrap();
        assert_eq!(
            found.results[1].url.as_str(),
            "https://news.ycombinator.com/item?id=222"
        );
        assert_eq!(found.results[1].title, "Ask HN: Is Rust worth learning?");
        let request = &server.received_requests().await.unwrap()[0];
        let query = request.url.query().unwrap();
        assert!(query.contains("tags=story") && query.contains("hitsPerPage=5"));
        assert!(!query.contains("numericFilters"));
    }

    #[tokio::test]
    async fn numeric_filters() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param(
                "numericFilters",
                "created_at_i>=1767225600,created_at_i<=1769990399",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        let f = SearchFilters {
            date_from: NaiveDate::from_ymd_opt(2026, 1, 1),
            date_to: NaiveDate::from_ymd_opt(2026, 2, 1),
            language: Some("de".into()),
            ..SearchFilters::default()
        };
        let found = hn(&server).search_with("rust", 5, &f).await.unwrap();
        assert_eq!(found.unapplied, [FilterKind::Language]);
        server.verify().await;
    }

    #[tokio::test]
    async fn maps_points_and_comments() {
        let server = serve().await;
        let found = hn(&server)
            .search_with("rust", 5, &SearchFilters::default())
            .await
            .unwrap();
        let first = &found.results[0];
        assert_eq!(first.url.as_str(), "https://blog.example.com/rust-2026");
        assert_eq!(
            first.snippet,
            "321 points · 45 comments · discussion: https://news.ycombinator.com/item?id=111"
        );
        assert_eq!(first.published, Some(1_767_225_600));
    }

    #[test]
    fn hostile_object_id_dropped() {
        let hit = Hit {
            object_id: Some("1&x=<".into()),
            title: Some("t".into()),
            url: None,
            points: None,
            num_comments: None,
            created_at_i: None,
        };
        assert!(map_hit(hit).is_none());
    }

    #[tokio::test]
    async fn hostile_query_stays_in_one_param_and_limit_clamps() {
        use super::super::test_util::{HOSTILE, names, pairs, value};
        let server = serve().await;
        let f = SearchFilters::default();
        hn(&server).search_with(HOSTILE, 999, &f).await.unwrap();
        hn(&server).search_with("x", 0, &f).await.unwrap();
        hn(&server).search_with("", 5, &f).await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        let first = pairs(&requests[0]);
        assert_eq!(names(&first), ["query", "tags", "hitsPerPage"]);
        assert_eq!(value(&first, "query"), HOSTILE);
        assert_eq!(value(&first, "hitsPerPage"), "50");
        assert_eq!(value(&pairs(&requests[1]), "hitsPerPage"), "1");
    }

    // Real time: a paused clock would fire reqwest's request timeout at once.
    #[tokio::test]
    async fn rate_limited_response_parks_the_gate() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "2"))
            .mount(&server)
            .await;
        let adapter = hn(&server);
        let f = SearchFilters::default();
        let started = std::time::Instant::now();
        assert!(matches!(
            adapter.search_with("a", 5, &f).await,
            Err(ProviderError::RateLimited { .. })
        ));
        let _ = adapter.search_with("a", 5, &f).await;
        assert!(
            started.elapsed() >= Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
    }
}
