//! SearXNG JSON API provider. The base URL is user-configured and trusted.

use std::time::Duration;

use serde::Deserialize;

use super::{
    ProviderError, ProviderSearch, WebResult, api_error, endpoint, parse_date, safe_domain,
    web_result,
};
use crate::filters::{Category, FilterKind, SearchFilters};

/// Redirect hops a SearXNG request may take, all within the configured origin.
pub(crate) const MAX_REDIRECTS: usize = 5;

/// The provider error text for a hop off the configured origin (or one carrying userinfo).
/// Fixed so it carries no URL or query; shown to the user as the provider's reason.
pub const REDIRECT_REFUSED: &str = "redirect refused: set the SearXNG URL to its final scheme, host and port (redirects may not leave them)";

/// The provider error text for a same-origin chain longer than [`MAX_REDIRECTS`].
pub const REDIRECT_LIMIT: &str = "too many redirects (more than 5)";

pub struct Searxng {
    client: reqwest::Client,
    base_url: String,
}

impl Searxng {
    pub fn new(client: reqwest::Client, base_url: impl Into<String>) -> Self {
        Searxng {
            client,
            base_url: base_url.into(),
        }
    }

    #[allow(dead_code)] // Used by provider unit tests.
    pub async fn search(&self, query: &str, limit: usize) -> Result<Vec<WebResult>, ProviderError> {
        let filters = SearchFilters::default();
        self.search_with(query, limit, &filters)
            .await
            .map(|found| found.results)
    }

    pub async fn search_with(
        &self,
        query: &str,
        limit: usize,
        filters: &SearchFilters,
    ) -> Result<ProviderSearch, ProviderError> {
        let (q, params, unapplied, notes) = searxng_params(query, filters);
        let mut url = endpoint(&self.base_url, "search")?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("q", &q).append_pair("format", "json");
            for (key, value) in &params {
                pairs.append_pair(key, value);
            }
        }
        let resp = self.client.get(url).send().await.map_err(|error| {
            // A refused hop gets fixed text: reqwest's message would carry the URL.
            if error.is_redirect() {
                // The policy's own text is the source; anything else (none expected) is
                // treated as an off-origin refusal.
                let limit = std::error::Error::source(&error)
                    .is_some_and(|source| source.to_string() == REDIRECT_LIMIT);
                let text = if limit {
                    REDIRECT_LIMIT
                } else {
                    REDIRECT_REFUSED
                };
                ProviderError::Network(text.to_owned())
            } else {
                ProviderError::Network(error.to_string())
            }
        })?;
        if let Some(error) = api_error(resp.status().as_u16(), resp.headers()) {
            return Err(error);
        }
        let body = super::capped_text(resp).await?;
        let parsed: SearxResponse =
            serde_json::from_str(&body).map_err(|error| ProviderError::Parse(error.to_string()))?;
        let mut results: Vec<WebResult> = parsed
            .results
            .into_iter()
            .filter_map(|item| {
                let published = item
                    .published
                    .as_ref()
                    .and_then(|value| value.as_str())
                    .and_then(parse_date);
                web_result(
                    &item.url,
                    item.title.unwrap_or_default(),
                    item.content.unwrap_or_default(),
                )
                .map(|mut result| {
                    result.published = published;
                    result
                })
            })
            .collect();
        results.truncate(limit);
        Ok(ProviderSearch {
            results,
            unapplied,
            notes,
        })
    }
}

/// Builds SearXNG's `q` and extra params, plus the filters it cannot apply.
// SearXNG takes `language` as a language-region tag, so country rides along with it.
#[allow(clippy::type_complexity)]
fn searxng_params(
    query: &str,
    filters: &SearchFilters,
) -> (
    String,
    Vec<(&'static str, String)>,
    Vec<FilterKind>,
    Vec<String>,
) {
    let mut q = query.to_owned();
    let mut params: Vec<(&'static str, String)> = Vec::new();
    let mut unapplied = Vec::new();
    let mut notes = Vec::new();

    if filters.include_domains.len() == 1 && safe_domain(&filters.include_domains[0]) {
        q.push_str(" site:");
        q.push_str(&filters.include_domains[0]);
    } else if !filters.include_domains.is_empty() {
        unapplied.push(FilterKind::IncludeDomains);
    }

    if !filters.exclude_domains.is_empty() {
        let mut skipped = false;
        for domain in &filters.exclude_domains {
            if !safe_domain(domain) {
                skipped = true;
                continue;
            }
            q.push_str(" -site:");
            q.push_str(domain);
        }
        if skipped {
            unapplied.push(FilterKind::ExcludeDomains);
        }
    }

    if let Some(days) = filters.recency_days {
        let bucket = [(1, "day"), (7, "week"), (31, "month"), (365, "year")]
            .into_iter()
            .find(|(max, _)| days <= *max);
        match bucket {
            Some((max, label)) => {
                params.push(("time_range", label.to_owned()));
                if days != max {
                    notes.push(format!("searxng: recency rounded up to the past {label}"));
                }
            }
            None => unapplied.push(FilterKind::Recency),
        }
    } else if filters.date_from.is_some() || filters.date_to.is_some() {
        unapplied.push(FilterKind::DateRange);
    }

    if let Some(language) = &filters.language {
        let value = match &filters.country {
            Some(country) => format!("{language}-{country}"),
            None => language.clone(),
        };
        params.push(("language", value));
    } else if filters.country.is_some() {
        unapplied.push(FilterKind::Country);
    }

    match filters.category {
        Some(Category::News) => params.push(("categories", "news".to_owned())),
        Some(Category::Papers) => params.push(("categories", "science".to_owned())),
        Some(Category::Code) => params.push(("categories", "it".to_owned())),
        Some(Category::General) | None => {}
    }

    (q, params, unapplied, notes)
}

/// SearXNG is typically local (`http://localhost:8888`), so it must not go through
/// the SSRF-guarded fetcher client. A user-configured base is trusted; locked down
/// where it can be: no proxy, no cookies (`cookies` feature is off), no referer, and
/// redirects only within the origin (scheme, host and port) of the first request, which
/// is the configured base, without userinfo, at most [`MAX_REDIRECTS`] hops. Any other hop
/// is refused before it is sent, so a redirect cannot reach another host, a private or
/// metadata address, or the same host over another scheme or port.
pub(crate) fn trusted_client() -> reqwest::Client {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        let hop = attempt.url();
        let same_origin = attempt
            .previous()
            .first()
            .is_some_and(|first| first.origin() == hop.origin());
        let no_userinfo = hop.username().is_empty() && hop.password().is_none();
        if !same_origin || !no_userinfo {
            attempt.error(REDIRECT_REFUSED)
        } else if attempt.previous().len() > MAX_REDIRECTS {
            attempt.error(REDIRECT_LIMIT)
        } else {
            attempt.follow()
        }
    });
    reqwest::Client::builder()
        .user_agent("Furrowly/0.1")
        .timeout(Duration::from_secs(15))
        .no_proxy()
        .referer(false)
        .redirect(policy)
        .build()
        // Only fails when the TLS backend cannot initialise (`Client::default()` would panic too,
        // and would read proxy variables).
        .expect("TLS backend initialises")
}

#[derive(Deserialize)]
struct SearxResponse {
    #[serde(default)]
    results: Vec<SearxItem>,
}

#[derive(Deserialize)]
struct SearxItem {
    url: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default, rename = "publishedDate")]
    published: Option<serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filters::{Category, FilterKind, SearchFilters};
    use crate::provider::ProviderOutcome;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const BODY: &str = r#"{
        "results": [
            {"url": "https://example.com/a", "title": "A", "content": "first"},
            {"url": "https://example.com/b", "title": "B", "content": "second"},
            {"url": "javascript:alert(1)", "title": "bad", "content": "dropped"}
        ]
    }"#;

    fn client() -> reqwest::Client {
        reqwest::Client::new()
    }

    #[tokio::test]
    async fn maps_json_results() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .and(query_param("q", "rust"))
            .and(query_param("format", "json"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;

        let searxng = Searxng::new(client(), format!("{}/", server.uri()));
        let results = searxng.search("rust", 10).await.unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].url.as_str(), "https://example.com/a");
        assert_eq!(results[0].title, "A");
        assert_eq!(results[0].snippet, "first");
        server.verify().await;
    }

    #[tokio::test]
    async fn null_title_and_content_do_not_fail_the_response() {
        let server = MockServer::start().await;
        let body = r#"{"results":[{"url":"https://example.com/a","title":null,"content":null}]}"#;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;
        let results = Searxng::new(client(), server.uri())
            .search("rust", 10)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "");
        assert_eq!(results[0].snippet, "");
    }

    #[tokio::test]
    async fn truncates_to_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .mount(&server)
            .await;

        let results = Searxng::new(client(), server.uri())
            .search("rust", 1)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
    }

    #[tokio::test]
    async fn http_401_maps_to_auth_failed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let result = Searxng::new(client(), server.uri()).search("rust", 5).await;
        assert!(matches!(result, Err(ProviderError::AuthFailed)));
    }

    #[tokio::test]
    async fn http_429_uses_retry_after() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "7"))
            .mount(&server)
            .await;

        let result = Searxng::new(client(), server.uri()).search("rust", 5).await;
        match result {
            Err(ProviderError::RateLimited { retry_after }) => {
                assert_eq!(retry_after, Duration::from_secs(7));
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn http_429_with_http_date_uses_the_date() {
        let server = MockServer::start().await;
        let date = httpdate::fmt_http_date(std::time::SystemTime::now() + Duration::from_secs(120));
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", date))
            .mount(&server)
            .await;

        let result = Searxng::new(client(), server.uri()).search("rust", 5).await;
        match result {
            Err(ProviderError::RateLimited { retry_after }) => {
                assert!(
                    (110..=120).contains(&retry_after.as_secs()),
                    "{retry_after:?}"
                );
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn junk_json_is_a_parse_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("not json", "application/json"))
            .mount(&server)
            .await;

        let result = Searxng::new(client(), server.uri()).search("rust", 5).await;
        assert!(matches!(result, Err(ProviderError::Parse(_))));
    }

    /// A answers `/search` with a redirect to `location`; records what arrives.
    async fn redirecting(location: &str) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", location))
            .mount(&server)
            .await;
        server
    }

    fn assert_redirect_refused(result: Result<Vec<WebResult>, ProviderError>) {
        assert_refused_with(result, REDIRECT_REFUSED);
    }

    fn assert_refused_with(result: Result<Vec<WebResult>, ProviderError>, text: &str) {
        match result {
            Err(error @ ProviderError::Network(_)) => {
                assert!(error.is_redirect_refused(), "{error:?}");
                assert_eq!(error.public_message(), text, "fixed, non-secret text");
                assert_eq!(error.outcome(), ProviderOutcome::Unavailable);
            }
            other => panic!("expected a refused redirect, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn same_origin_redirect_with_userinfo_is_refused() {
        let server = MockServer::start().await;
        let port = server.address().port();
        Mock::given(method("GET"))
            .and(path("/search"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("http://u:p@127.0.0.1:{port}/moved")),
            )
            .mount(&server)
            .await;
        let result = Searxng::new(trusted_client(), server.uri())
            .search("rust", 10)
            .await;
        assert_redirect_refused(result);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn same_origin_redirect_is_followed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .respond_with(ResponseTemplate::new(302).insert_header("location", "/moved"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/moved"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;

        let results = Searxng::new(trusted_client(), server.uri())
            .search("rust", 10)
            .await
            .unwrap();
        assert_eq!(results.len(), 2);
        server.verify().await;
    }

    #[tokio::test]
    /// Both mocks listen on 127.0.0.1, so this is a port change; a host change is
    /// `same_port_other_host_name_is_refused` and `private_address_redirect_is_refused`.
    async fn other_port_redirect_is_refused_before_any_request() {
        let target = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .mount(&target)
            .await;
        let base = redirecting(&format!("{}/stolen", target.uri())).await;

        let result = Searxng::new(trusted_client(), base.uri())
            .search("rust", 10)
            .await;
        assert_redirect_refused(result);
        assert_eq!(base.received_requests().await.unwrap().len(), 1);
        assert!(target.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn same_port_other_host_name_is_refused() {
        // Base is reached as `localhost`; the hop names 127.0.0.1 on the same port, which
        // is another host to the origin check even though it is the same socket.
        let server = MockServer::start().await;
        let port = server.address().port();
        Mock::given(method("GET"))
            .and(path("/search"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("http://127.0.0.1:{port}/stolen")),
            )
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/stolen"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(0)
            .mount(&server)
            .await;

        let result = Searxng::new(trusted_client(), format!("http://localhost:{port}"))
            .search("rust", 10)
            .await;
        assert_redirect_refused(result);
        server.verify().await;
    }

    #[tokio::test]
    async fn private_address_redirect_is_refused() {
        let base = redirecting("http://169.254.169.254/latest/meta-data/").await;
        let result = Searxng::new(trusted_client(), base.uri())
            .search("rust", 10)
            .await;
        assert_redirect_refused(result);
        assert_eq!(base.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn scheme_change_redirect_is_refused() {
        let server = MockServer::start().await;
        let port = server.address().port();
        Mock::given(method("GET"))
            .and(path("/search"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("https://127.0.0.1:{port}/search")),
            )
            .mount(&server)
            .await;
        let result = Searxng::new(trusted_client(), server.uri())
            .search("rust", 10)
            .await;
        assert_redirect_refused(result);
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn same_origin_redirect_loop_stops_at_the_hop_limit() {
        let server = redirecting("/search").await;
        let result = Searxng::new(trusted_client(), server.uri())
            .search("rust", 10)
            .await;
        assert_refused_with(result, REDIRECT_LIMIT);
        assert_eq!(
            server.received_requests().await.unwrap().len(),
            MAX_REDIRECTS + 1
        );
    }

    #[tokio::test]
    async fn invalid_base_url_is_not_configured() {
        let result = Searxng::new(client(), "").search("rust", 5).await;
        assert!(matches!(result, Err(ProviderError::NotConfigured)));
    }

    #[tokio::test]
    async fn searxng_language_time_range_categories() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .and(query_param("q", "rust"))
            .and(query_param("format", "json"))
            .and(query_param("language", "de-DE"))
            .and(query_param("time_range", "week"))
            .and(query_param("categories", "it"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        let filters = SearchFilters {
            language: Some("de".into()),
            country: Some("DE".into()),
            recency_days: Some(7),
            category: Some(Category::Code),
            ..Default::default()
        };

        let found = Searxng::new(client(), server.uri())
            .search_with("rust", 10, &filters)
            .await
            .unwrap();

        assert_eq!(found.results.len(), 2);
        assert!(found.unapplied.is_empty());
        assert!(found.notes.is_empty());
        server.verify().await;
    }

    #[tokio::test]
    async fn searxng_parses_published_date() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"results": [
                    {"url": "https://example.com/a", "title": "A", "content": "first",
                     "publishedDate": "2026-05-01T10:00:00+00:00"},
                    {"url": "https://example.com/b", "title": "B", "content": "second",
                     "publishedDate": "not a date"},
                    {"url": "https://example.com/c", "title": "C", "content": "third",
                     "publishedDate": 123}
                ]}"#,
                "application/json",
            ))
            .mount(&server)
            .await;

        let found = Searxng::new(client(), server.uri())
            .search_with("rust", 10, &SearchFilters::default())
            .await
            .unwrap();

        assert_eq!(found.results.len(), 3);
        let expected = chrono::DateTime::parse_from_rfc3339("2026-05-01T10:00:00+00:00")
            .unwrap()
            .timestamp();
        assert_eq!(found.results[0].published, Some(expected));
        assert_eq!(found.results[1].published, None);
        assert_eq!(found.results[2].published, None);
    }

    #[test]
    fn searxng_params_map_domains_and_unapplied() {
        let (q, params, unapplied, notes) = searxng_params(
            "rust",
            &SearchFilters {
                include_domains: vec!["docs.rs".into()],
                exclude_domains: vec!["bad.example".into()],
                ..Default::default()
            },
        );
        assert_eq!(q, "rust site:docs.rs -site:bad.example");
        assert!(params.is_empty());
        assert!(unapplied.is_empty());
        assert!(notes.is_empty());

        let (q, _, unapplied, _) = searxng_params(
            "rust",
            &SearchFilters {
                include_domains: vec!["docs.rs".into(), "crates.io".into()],
                exclude_domains: vec!["x.com inurl:admin".into()],
                ..Default::default()
            },
        );
        assert_eq!(q, "rust");
        assert_eq!(
            unapplied,
            [FilterKind::IncludeDomains, FilterKind::ExcludeDomains]
        );
    }

    #[test]
    fn searxng_params_round_recency_and_reject_ranges() {
        let (_, params, unapplied, notes) = searxng_params(
            "rust",
            &SearchFilters {
                recency_days: Some(3),
                ..Default::default()
            },
        );
        assert_eq!(params, [("time_range", "week".to_owned())]);
        assert!(unapplied.is_empty());
        assert_eq!(notes, ["searxng: recency rounded up to the past week"]);

        let (_, params, unapplied, _) = searxng_params(
            "rust",
            &SearchFilters {
                recency_days: Some(400),
                ..Default::default()
            },
        );
        assert!(params.is_empty());
        assert_eq!(unapplied, [FilterKind::Recency]);

        let (_, params, unapplied, _) = searxng_params(
            "rust",
            &SearchFilters {
                date_from: Some(chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()),
                date_to: Some(chrono::NaiveDate::from_ymd_opt(2026, 2, 1).unwrap()),
                ..Default::default()
            },
        );
        assert!(params.is_empty());
        assert_eq!(unapplied, [FilterKind::DateRange]);

        let (_, _, unapplied, _) = searxng_params(
            "rust",
            &SearchFilters {
                country: Some("DE".into()),
                ..Default::default()
            },
        );
        assert_eq!(unapplied, [FilterKind::Country]);
    }
}
