//! Brave Search API provider.

use reqwest::header::{ACCEPT, HeaderValue};
use serde::Deserialize;

use super::{ProviderError, WebResult, api_error, endpoint, web_result};

const TOKEN_HEADER: &str = "x-subscription-token";

pub struct Brave {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl Brave {
    pub fn new(client: reqwest::Client, base_url: impl Into<String>, api_key: String) -> Self {
        Brave {
            client,
            base_url: base_url.into(),
            api_key,
        }
    }

    pub async fn search(&self, query: &str, limit: usize) -> Result<Vec<WebResult>, ProviderError> {
        let mut url = endpoint(&self.base_url, "res/v1/web/search")?;
        let count = limit.to_string();
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("count", &count);
        let token =
            HeaderValue::from_str(&self.api_key).map_err(|_| ProviderError::NotConfigured)?;
        let resp = self
            .client
            .get(url)
            .header(TOKEN_HEADER, token)
            .header(ACCEPT, HeaderValue::from_static("application/json"))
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
        let parsed: BraveResponse =
            serde_json::from_str(&body).map_err(|error| ProviderError::Parse(error.to_string()))?;
        let mut results: Vec<WebResult> = parsed
            .web
            .map_or_else(Vec::new, |web| web.results)
            .into_iter()
            .filter_map(|item| web_result(&item.url, item.title, item.description))
            .collect();
        results.truncate(limit);
        Ok(results)
    }
}

#[derive(Deserialize)]
struct BraveResponse {
    #[serde(default)]
    web: Option<BraveWeb>,
}

#[derive(Deserialize)]
struct BraveWeb {
    #[serde(default)]
    results: Vec<BraveItem>,
}

#[derive(Deserialize)]
struct BraveItem {
    url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::{FetchLimits, Fetcher};
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const BODY: &str = r#"{
        "web": {
            "results": [
                {"url": "https://example.com/a", "title": "A", "description": "first"},
                {"url": "https://example.com/b", "title": "B", "description": "second"}
            ]
        }
    }"#;

    fn client() -> reqwest::Client {
        Fetcher::new(FetchLimits {
            allow_private: true,
            ..Default::default()
        })
        .unwrap()
        .client()
        .clone()
    }

    #[tokio::test]
    async fn sends_token_and_maps_web_results() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/res/v1/web/search"))
            .and(query_param("q", "rust"))
            .and(query_param("count", "2"))
            .and(header("x-subscription-token", "test-key"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;

        let brave = Brave::new(client(), server.uri(), "test-key".into());
        let results = brave.search("rust", 2).await.unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].url.as_str(), "https://example.com/a");
        assert_eq!(results[0].title, "A");
        assert_eq!(results[0].snippet, "first");
        server.verify().await;
    }

    #[tokio::test]
    async fn http_401_maps_to_not_configured() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let result = Brave::new(client(), server.uri(), "bad".into())
            .search("rust", 5)
            .await;
        assert!(matches!(result, Err(ProviderError::NotConfigured)));
    }

    #[tokio::test]
    async fn missing_web_section_is_empty() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("{}", "application/json"))
            .mount(&server)
            .await;

        let results = Brave::new(client(), server.uri(), "test-key".into())
            .search("rust", 5)
            .await
            .unwrap();
        assert!(results.is_empty());
    }
}
