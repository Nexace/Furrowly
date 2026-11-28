//! Tavily Search API provider.

use reqwest::header::CONTENT_TYPE;
use serde::{Deserialize, Serialize};

use super::{ProviderError, WebResult, api_error, endpoint, web_result};

pub struct Tavily {
    client: reqwest::Client,
    base_url: String,
    api_key: String,
}

impl Tavily {
    pub fn new(client: reqwest::Client, base_url: impl Into<String>, api_key: String) -> Self {
        Tavily {
            client,
            base_url: base_url.into(),
            api_key,
        }
    }

    pub async fn search(&self, query: &str, limit: usize) -> Result<Vec<WebResult>, ProviderError> {
        let url = endpoint(&self.base_url, "search")?;
        let body = serde_json::to_string(&TavilyRequest {
            api_key: &self.api_key,
            query,
            max_results: limit,
        })
        .map_err(|error| ProviderError::Parse(error.to_string()))?;
        let resp = self
            .client
            .post(url)
            .header(CONTENT_TYPE, "application/json")
            .body(body)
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
        let parsed: TavilyResponse =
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

#[derive(Serialize)]
struct TavilyRequest<'a> {
    api_key: &'a str,
    query: &'a str,
    max_results: usize,
}

#[derive(Deserialize)]
struct TavilyResponse {
    #[serde(default)]
    results: Vec<TavilyItem>,
}

#[derive(Deserialize)]
struct TavilyItem {
    url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    content: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::{FetchLimits, Fetcher};
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const BODY: &str = r#"{
        "results": [
            {"url": "https://example.com/a", "title": "A", "content": "first"},
            {"url": "https://example.com/b", "title": "B", "content": "second"}
        ]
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
    async fn posts_key_query_and_maps_results() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(header("content-type", "application/json"))
            .and(body_json(serde_json::json!({
                "api_key": "tvly-key",
                "query": "rust",
                "max_results": 3
            })))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;

        let tavily = Tavily::new(client(), server.uri(), "tvly-key".into());
        let results = tavily.search("rust", 3).await.unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].url.as_str(), "https://example.com/a");
        assert_eq!(results[0].title, "A");
        assert_eq!(results[0].snippet, "first");
        server.verify().await;
    }

    #[tokio::test]
    async fn http_401_maps_to_not_configured() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let result = Tavily::new(client(), server.uri(), "bad".into())
            .search("rust", 5)
            .await;
        assert!(matches!(result, Err(ProviderError::NotConfigured)));
    }
}
