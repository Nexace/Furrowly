//! GitHub specialist source (code), repository search.
//!
//! Limits: 10 requests/min unauthenticated and 30 requests/min with a token, so the gate
//! spaces requests 6 s or 2 s apart. Code search needs auth and is limited further, so it is
//! not used. <https://docs.github.com/en/rest/search/search>
//!
//! The token is sent as a sensitive `Authorization` header only when set; it is never
//! logged or put in an error.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::NaiveDate;
use reqwest::StatusCode;
use reqwest::header::{ACCEPT, AUTHORIZATION, HeaderMap, HeaderValue, USER_AGENT};
use serde::Deserialize;

use super::{
    MAX_BODY, MAX_RETRY, RateGate, clamp_limit, clean_text, date_window, empty_search,
    get_capped_raw, make_result, note_limit, parse_json, prepare_query, retry_delay, status_error,
};
use crate::filters::{FilterKind, SearchFilters};
use crate::provider::{ProviderError, ProviderSearch, WebResult, endpoint, parse_date, today};

pub const DEFAULT_BASE: &str = "https://api.github.com";
const INTERVAL_ANON: Duration = Duration::from_secs(6);
const INTERVAL_TOKEN: Duration = Duration::from_secs(2);
const RESET_HEADER: &str = "x-ratelimit-reset";
const REMAINING_HEADER: &str = "x-ratelimit-remaining";

pub struct Github {
    client: reqwest::Client,
    base: String,
    token: Option<String>,
    gate: Arc<RateGate>,
}

#[derive(Deserialize)]
struct Response {
    #[serde(default)]
    items: Vec<Repo>,
}

#[derive(Deserialize)]
struct Repo {
    full_name: Option<String>,
    html_url: Option<String>,
    description: Option<String>,
    stargazers_count: Option<u64>,
    language: Option<String>,
    pushed_at: Option<String>,
}

impl Github {
    pub fn new(client: reqwest::Client, base: impl Into<String>, token: Option<String>) -> Github {
        let token = token.filter(|t| !t.is_empty());
        let interval = if token.is_some() {
            INTERVAL_TOKEN
        } else {
            INTERVAL_ANON
        };
        Github {
            client,
            base: base.into(),
            token,
            gate: Arc::new(RateGate::new(interval, None)),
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
        let (q, unapplied) = build_query(&query, f, today());
        let mut url = endpoint(&self.base, "search/repositories")?;
        url.query_pairs_mut()
            .append_pair("q", &q)
            .append_pair("per_page", &limit.to_string());
        let mut rb = self
            .client
            .get(url)
            .header(
                ACCEPT,
                HeaderValue::from_static("application/vnd.github+json"),
            )
            .header(USER_AGENT, HeaderValue::from_static("Furrowly/0.1"))
            .header(
                "x-github-api-version",
                HeaderValue::from_static("2022-11-28"),
            );
        if let Some(token) = &self.token {
            let mut value = HeaderValue::from_str(&format!("Bearer {token}"))
                .map_err(|_| ProviderError::NotConfigured)?;
            value.set_sensitive(true);
            rb = rb.header(AUTHORIZATION, value);
        }
        let _permit = self.gate.acquire_within(super::MAX_GATE_WAIT).await?;
        let results = note_limit(&self.gate, fetch(rb, limit).await)?;
        Ok(ProviderSearch {
            results,
            unapplied,
            notes: Vec::new(),
        })
    }
}

async fn fetch(rb: reqwest::RequestBuilder, limit: usize) -> Result<Vec<WebResult>, ProviderError> {
    let (status, headers, body) = get_capped_raw(rb, MAX_BODY).await?;
    if let Some(error) = limit_error(status, &headers, now_unix()) {
        return Err(error);
    }
    if status == StatusCode::UNAUTHORIZED {
        return Err(ProviderError::NotConfigured);
    }
    status_error(status, &headers)?;
    let parsed: Response = parse_json(&body)?;
    Ok(parsed
        .items
        .into_iter()
        .filter_map(map_repo)
        .take(limit)
        .collect())
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// 403/429 with `x-ratelimit-remaining: 0` waits until `x-ratelimit-reset`; a secondary
/// limit (403/429 with `Retry-After`) waits that long.
fn limit_error(status: StatusCode, headers: &HeaderMap, now: u64) -> Option<ProviderError> {
    if !matches!(status.as_u16(), 403 | 429) {
        return None;
    }
    let header = |name: &str| headers.get(name)?.to_str().ok()?.trim().parse::<u64>().ok();
    if header(REMAINING_HEADER) == Some(0)
        && let Some(reset) = header(RESET_HEADER)
    {
        return Some(ProviderError::RateLimited {
            retry_after: Duration::from_secs(reset.saturating_sub(now).max(1)).min(MAX_RETRY),
        });
    }
    (status.as_u16() == 429 || headers.contains_key("retry-after")).then(|| {
        ProviderError::RateLimited {
            retry_after: retry_delay(headers, Duration::from_secs(60)),
        }
    })
}

/// The query plus a `pushed:` qualifier; language and country mean nothing to GitHub.
fn build_query(query: &str, f: &SearchFilters, today: NaiveDate) -> (String, Vec<FilterKind>) {
    let mut q = query.trim().to_owned();
    let (from, to) = date_window(f, today);
    let pushed = match (from, to) {
        (Some(from), Some(to)) => Some(format!("{from}..{to}")),
        (Some(from), None) => Some(format!(">={from}")),
        (None, Some(to)) => Some(format!("<={to}")),
        (None, None) => None,
    };
    if let Some(pushed) = pushed {
        q.push_str(" pushed:");
        q.push_str(&pushed);
    }
    let mut unapplied = Vec::new();
    if f.language.is_some() {
        unapplied.push(FilterKind::Language);
    }
    if f.country.is_some() {
        unapplied.push(FilterKind::Country);
    }
    (q, unapplied)
}

fn map_repo(repo: Repo) -> Option<WebResult> {
    let mut parts = Vec::new();
    if let Some(description) = repo.description.as_deref().filter(|d| !d.trim().is_empty()) {
        parts.push(clean_text(description, 300));
    }
    if let Some(stars) = repo.stargazers_count {
        parts.push(format!("★{stars}"));
    }
    if let Some(language) = repo.language.as_deref().filter(|l| !l.is_empty()) {
        parts.push(clean_text(language, 40));
    }
    let published = repo.pushed_at.as_deref().and_then(parse_date);
    make_result(
        repo.html_url.as_deref()?,
        repo.full_name.as_deref().unwrap_or_default(),
        &parts.join(" · "),
        published,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    const BODY: &str = include_str!("../../../tests/fixtures/specialists/github.json");

    fn github(server: &MockServer, token: Option<&str>) -> Github {
        Github::new(
            reqwest::Client::new(),
            server.uri(),
            token.map(str::to_owned),
        )
    }

    async fn serve() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search/repositories"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn maps_repositories() {
        let server = serve().await;
        let found = github(&server, None)
            .search_with("rust", 5, &SearchFilters::default())
            .await
            .unwrap();
        assert_eq!(found.results.len(), 2);
        let first = &found.results[0];
        assert_eq!(first.url.as_str(), "https://github.com/rust-lang/rust");
        assert_eq!(first.title, "rust-lang/rust");
        assert_eq!(
            first.snippet,
            "Empowering everyone to build <reliable> software. · ★98000 · Rust"
        );
        assert_eq!(first.published, Some(1_768_032_000));
        assert_eq!(found.results[1].snippet, "★3");
        let request = &server.received_requests().await.unwrap()[0];
        let headers = &request.headers;
        assert_eq!(
            headers.get("accept").unwrap().to_str().unwrap(),
            "application/vnd.github+json"
        );
        assert_eq!(
            headers
                .get("x-github-api-version")
                .unwrap()
                .to_str()
                .unwrap(),
            "2022-11-28"
        );
    }

    #[tokio::test]
    async fn pushed_qualifier() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("q", "rust pushed:2026-01-01..2026-02-01"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        let f = SearchFilters {
            date_from: NaiveDate::from_ymd_opt(2026, 1, 1),
            date_to: NaiveDate::from_ymd_opt(2026, 2, 1),
            ..SearchFilters::default()
        };
        github(&server, None)
            .search_with("rust", 5, &f)
            .await
            .unwrap();
        server.verify().await;
        let day = NaiveDate::from_ymd_opt(2026, 3, 1).unwrap();
        let recent = SearchFilters {
            recency_days: Some(10),
            ..SearchFilters::default()
        };
        assert_eq!(build_query("x", &recent, day).0, "x pushed:>=2026-02-19");
    }

    #[tokio::test]
    async fn rate_limit_headers_map_to_retry_after() {
        let server = MockServer::start().await;
        let reset = now_unix() + 30;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(403)
                    .insert_header("x-ratelimit-remaining", "0")
                    .insert_header("x-ratelimit-reset", reset.to_string().as_str()),
            )
            .mount(&server)
            .await;
        match github(&server, None)
            .search_with("rust", 5, &SearchFilters::default())
            .await
        {
            Err(ProviderError::RateLimited { retry_after }) => {
                assert!(
                    (25..=31).contains(&retry_after.as_secs()),
                    "{retry_after:?}"
                );
            }
            other => panic!("expected RateLimited, got {:?}", other.map(|_| ())),
        }
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_static("12"));
        assert!(matches!(
            limit_error(StatusCode::FORBIDDEN, &headers, 0),
            Some(ProviderError::RateLimited { retry_after }) if retry_after.as_secs() == 12
        ));
        // A plain 403 is not a rate limit.
        assert!(limit_error(StatusCode::FORBIDDEN, &HeaderMap::new(), 0).is_none());
    }

    #[tokio::test]
    async fn token_header_only_with_token() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(header("authorization", "Bearer ghp_secret"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(|req: &Request| {
                assert!(!req.headers.contains_key("authorization"));
                ResponseTemplate::new(200).set_body_raw(BODY, "application/json")
            })
            .expect(1)
            .mount(&server)
            .await;
        let f = SearchFilters::default();
        github(&server, None).search_with("a", 5, &f).await.unwrap();
        github(&server, Some("ghp_secret"))
            .search_with("a", 5, &f)
            .await
            .unwrap();
        server.verify().await;
    }

    #[tokio::test]
    async fn hostile_query_stays_in_one_param_and_limit_clamps() {
        use super::super::test_util::{HOSTILE, names, pairs, value};
        let server = serve().await;
        let f = SearchFilters::default();
        github(&server, None)
            .search_with(HOSTILE, 999, &f)
            .await
            .unwrap();
        github(&server, None).search_with("x", 0, &f).await.unwrap();
        github(&server, None)
            .search_with("\n", 5, &f)
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        let first = pairs(&requests[0]);
        assert_eq!(names(&first), ["q", "per_page"]);
        assert_eq!(value(&first, "q"), HOSTILE);
        assert_eq!(value(&first, "per_page"), "50");
        assert_eq!(value(&pairs(&requests[1]), "per_page"), "1");
    }

    #[tokio::test]
    async fn errors_never_contain_the_token() {
        let dead = Github::new(
            reqwest::Client::new(),
            "http://127.0.0.1:1",
            Some("ghp_secret".into()),
        );
        let error = dead
            .search_with("a", 5, &SearchFilters::default())
            .await
            .unwrap_err();
        assert!(!format!("{error:?} {error}").contains("ghp_secret"));
    }

    #[tokio::test]
    async fn primary_limit_parks_the_gate() {
        let server = MockServer::start().await;
        let reset = now_unix() + 2;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(403)
                    .insert_header("x-ratelimit-remaining", "0")
                    .insert_header("x-ratelimit-reset", reset.to_string().as_str()),
            )
            .mount(&server)
            .await;
        // Token: 2 s interval, so only the park can make the wait longer than that.
        let gh = github(&server, Some("t"));
        let started = std::time::Instant::now();
        let f = SearchFilters::default();
        assert!(gh.search_with("a", 5, &f).await.is_err());
        assert!(gh.search_with("a", 5, &f).await.is_err());
        assert!(started.elapsed() >= Duration::from_secs(2));
    }
}
