//! Marginalia Search API provider.
//!
//! API facts verified from the official docs on 2026-12-08:
//! - <https://about.marginalia-search.com/article/api/> (current API, `api2.marginalia-search.com`):
//!   `GET /search?query=...` with the key in the `API-Key` header; `count` is 1-100.
//!   The key `public` works for experiments but cannot create custom filters and "often
//!   hits a rate limit". A free non-commercial key comes from emailing the operator;
//!   keys are provided under CC-BY-NC-SA 4.0 (commercial keys are a separate paid tier).
//!   The sample code reads `query`, `license` and `results[].{url,title,description}`.
//! - <https://www.marginalia.nu/marginalia-search/api/> (outdated): the shared `public` key
//!   answers HTTP 503 when its rate limit is hit. The current page names no status code,
//!   so both 429 and 503 map to `RateLimited`.
//!
//! Marginalia indexes the small and independent web; it is a supplementary provider.

use reqwest::header::{ACCEPT, HeaderValue};
use serde::Deserialize;

use super::{
    ProviderError, ProviderSearch, WebResult, api_error, endpoint, retry_after, web_result,
};
use crate::filters::{FilterKind, SearchFilters};

/// The shared public key from Marginalia's docs: heavily rate limited, no custom filters.
pub const SHARED_KEY: &str = "public";
const KEY_HEADER: &str = "api-key";
const MAX_COUNT: usize = 100;

pub struct Marginalia {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl Marginalia {
    /// An empty `api_key` falls back to the shared public key.
    pub fn new(client: reqwest::Client, base_url: impl Into<String>, api_key: String) -> Self {
        let api_key = if api_key.is_empty() {
            SHARED_KEY.to_owned()
        } else {
            api_key
        };
        Marginalia {
            client,
            base_url: base_url.into(),
            api_key,
        }
    }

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
        // Marginalia has no per-request filters; custom filters need a non-public key and
        // a stored XML definition, which this provider does not manage.
        let unapplied = unapplied_filters(filters);
        let mut url = endpoint(&self.base_url, "search")?;
        url.query_pairs_mut()
            .append_pair("query", query)
            .append_pair("count", &limit.clamp(1, MAX_COUNT).to_string());
        let key = HeaderValue::from_str(&self.api_key).map_err(|_| ProviderError::NotConfigured)?;
        let resp = self
            .client
            .get(url)
            .header(KEY_HEADER, key)
            .header(ACCEPT, HeaderValue::from_static("application/json"))
            .send()
            .await
            .map_err(|error| ProviderError::Network(error.to_string()))?;
        let status = resp.status().as_u16();
        if status == 503 {
            return Err(ProviderError::RateLimited {
                retry_after: retry_after(resp.headers()),
            });
        }
        if let Some(error) = api_error(status, resp.headers()) {
            return Err(error);
        }
        let body = resp
            .text()
            .await
            .map_err(|error| ProviderError::Network(error.to_string()))?;
        let parsed: MarginaliaResponse =
            serde_json::from_str(&body).map_err(|error| ProviderError::Parse(error.to_string()))?;
        let mut results: Vec<WebResult> = parsed
            .results
            .into_iter()
            .filter_map(|item| {
                web_result(
                    &item.url,
                    item.title.unwrap_or_default(),
                    item.description.unwrap_or_default(),
                )
            })
            .collect();
        results.truncate(limit);
        Ok(ProviderSearch {
            results,
            unapplied,
            notes: Vec::new(),
        })
    }
}

fn unapplied_filters(filters: &SearchFilters) -> Vec<FilterKind> {
    let wanted = [
        (
            !filters.include_domains.is_empty(),
            FilterKind::IncludeDomains,
        ),
        (
            !filters.exclude_domains.is_empty(),
            FilterKind::ExcludeDomains,
        ),
        (filters.recency_days.is_some(), FilterKind::Recency),
        (
            filters.date_from.is_some() || filters.date_to.is_some(),
            FilterKind::DateRange,
        ),
        (filters.language.is_some(), FilterKind::Language),
        (filters.country.is_some(), FilterKind::Country),
        (filters.category.is_some(), FilterKind::Category),
    ];
    wanted
        .into_iter()
        .filter_map(|(set, kind)| set.then_some(kind))
        .collect()
}

#[derive(Deserialize)]
struct MarginaliaResponse {
    #[serde(default)]
    results: Vec<MarginaliaItem>,
}

#[derive(Deserialize)]
struct MarginaliaItem {
    url: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filters::Category;
    use std::time::Duration;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // Shape from the documented sample code: query, license, results[url,title,description].
    const BODY: &str = r#"{
        "query": "linear b",
        "license": "CC-BY-NC-SA 4.0",
        "results": [
            {"url": "https://example.com/a", "title": "A", "description": "first"},
            {"url": "https://example.com/b", "title": "B", "description": null},
            {"url": "ftp://example.com/c", "title": "C", "description": "dropped"}
        ]
    }"#;

    fn marginalia(server: &MockServer, key: &str) -> Marginalia {
        Marginalia::new(reqwest::Client::new(), server.uri(), key.into())
    }

    #[tokio::test]
    async fn sends_key_header_query_and_parses_results() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/search"))
            .and(query_param("query", "linear b"))
            .and(query_param("count", "5"))
            .and(header("API-Key", "my-key"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;

        let results = marginalia(&server, "my-key")
            .search("linear b", 5)
            .await
            .unwrap();

        assert_eq!(results.len(), 2);
        assert_eq!(results[0].url.as_str(), "https://example.com/a");
        assert_eq!(results[0].title, "A");
        assert_eq!(results[0].snippet, "first");
        assert_eq!(results[1].snippet, "");
        server.verify().await;
    }

    #[tokio::test]
    async fn missing_key_uses_shared_public_key() {
        use crate::config::ProviderConfig;
        use crate::provider::Provider;

        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(header("API-Key", SHARED_KEY))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(2)
            .mount(&server)
            .await;

        for api_key in [None, Some(String::new())] {
            let provider = Provider::from_config(
                &ProviderConfig::Marginalia {
                    api_key,
                    base_url: Some(server.uri()),
                },
                reqwest::Client::new(),
                Duration::ZERO,
                None,
            );
            assert_eq!(provider.name(), "marginalia");
            assert_eq!(provider.search("rust", 5).await.unwrap().len(), 2);
        }
        server.verify().await;
    }

    #[tokio::test]
    async fn rate_limit_carries_retry_after() {
        for status in [429, 503] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(status).insert_header("retry-after", "7"))
                .mount(&server)
                .await;

            let result = marginalia(&server, "k").search("rust", 5).await;
            assert!(
                matches!(result, Err(ProviderError::RateLimited { retry_after })
                    if retry_after == Duration::from_secs(7)),
                "status {status}"
            );
        }
    }

    #[tokio::test]
    async fn auth_failures_map_to_not_configured() {
        for status in [401, 403] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;
            let result = marginalia(&server, "bad").search("rust", 5).await;
            assert!(matches!(result, Err(ProviderError::NotConfigured)));
        }
    }

    #[tokio::test]
    async fn other_status_and_bad_body_map_to_errors() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("query", "boom"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(query_param("query", "junk"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("<html>", "text/html"))
            .mount(&server)
            .await;
        let provider = marginalia(&server, "k");

        assert!(matches!(
            provider.search("boom", 5).await,
            Err(ProviderError::Http(500))
        ));
        assert!(matches!(
            provider.search("junk", 5).await,
            Err(ProviderError::Parse(_))
        ));
        let dead = Marginalia::new(reqwest::Client::new(), "http://127.0.0.1:1", "k".into());
        assert!(matches!(
            dead.search("x", 5).await,
            Err(ProviderError::Network(_))
        ));
    }

    #[tokio::test]
    async fn filters_are_reported_unapplied() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .mount(&server)
            .await;
        let provider = marginalia(&server, "k");

        let found = provider
            .search_with(
                "rust",
                5,
                &SearchFilters {
                    include_domains: vec!["example.com".into()],
                    recency_days: Some(7),
                    language: Some("de".into()),
                    category: Some(Category::News),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(found.results.len(), 2);
        assert_eq!(
            found.unapplied,
            [
                FilterKind::IncludeDomains,
                FilterKind::Recency,
                FilterKind::Language,
                FilterKind::Category
            ]
        );

        let plain = provider
            .search_with("rust", 5, &SearchFilters::default())
            .await
            .unwrap();
        assert!(plain.unapplied.is_empty());
    }
}
