//! SearXNG JSON API provider. The base URL is user-configured and trusted.

use std::time::Duration;

use serde::Deserialize;

use super::{ProviderError, WebResult, api_error, endpoint, web_result};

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

    pub async fn search(&self, query: &str, limit: usize) -> Result<Vec<WebResult>, ProviderError> {
        let mut url = endpoint(&self.base_url, "search")?;
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("format", "json");
        let resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|error| ProviderError::Network(error.to_string()))?;
        if let Some(error) = api_error(resp.status().as_u16(), resp.headers()) {
            return Err(error);
        }
        let body = resp
            .text()
            .await
            .map_err(|error| ProviderError::Network(error.to_string()))?;
        let parsed: SearxResponse =
            serde_json::from_str(&body).map_err(|error| ProviderError::Parse(error.to_string()))?;
        let mut results: Vec<WebResult> = parsed
            .results
            .into_iter()
            .filter_map(|item| web_result(&item.url, item.title, item.content))
            .collect();
        results.truncate(limit);
        Ok(results)
    }
}

/// SearXNG is typically local (`http://localhost:8888`), so it must not go through
/// the SSRF-guarded fetcher client. A user-configured base is trusted; locked down
/// where it can be: no proxy, no cookies (`cookies` feature is off), bounded hops.
pub(crate) fn trusted_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent("Furrowly/0.1")
        .timeout(Duration::from_secs(15))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::limited(5))
        .build()
        // Only fails when the TLS backend cannot initialise.
        .unwrap_or_default()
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
    title: String,
    #[serde(default)]
    content: String,
}

#[cfg(test)]
mod tests {
    use super::*;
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
    async fn http_401_maps_to_not_configured() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let result = Searxng::new(client(), server.uri()).search("rust", 5).await;
        assert!(matches!(result, Err(ProviderError::NotConfigured)));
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
    async fn junk_json_is_a_parse_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("not json", "application/json"))
            .mount(&server)
            .await;

        let result = Searxng::new(client(), server.uri()).search("rust", 5).await;
        assert!(matches!(result, Err(ProviderError::Parse(_))));
    }

    #[tokio::test]
    async fn invalid_base_url_is_not_configured() {
        let result = Searxng::new(client(), "").search("rust", 5).await;
        assert!(matches!(result, Err(ProviderError::NotConfigured)));
    }
}
