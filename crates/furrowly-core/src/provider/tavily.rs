//! Tavily Search API provider.

use reqwest::header::CONTENT_TYPE;
use serde::{Deserialize, Serialize};

use super::{
    ProviderError, ProviderSearch, WebResult, api_error, endpoint, parse_date, today, web_result,
};
use crate::filters::{Category, FilterKind, SearchFilters, tavily_country_name};

/// Tavily documents `max_results` as 0 to 20.
const MAX_RESULTS: usize = 20;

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
        let mut unapplied = Vec::new();
        let news = filters.category == Some(Category::News);
        let country = match (&filters.country, news) {
            (Some(_), true) => {
                unapplied.push(FilterKind::Country);
                None
            }
            (Some(code), false) => match tavily_country_name(code) {
                Some(name) => Some(name.to_owned()),
                None => {
                    unapplied.push(FilterKind::Country);
                    None
                }
            },
            (None, _) => None,
        };
        let dated = filters.recency_days.is_some()
            || filters.date_from.is_some()
            || filters.date_to.is_some();
        let (start_date, end_date) = match filters.recency_days {
            Some(days) => (
                Some((today() - chrono::Duration::days(i64::from(days))).to_string()),
                None,
            ),
            None => (
                filters.date_from.map(|date| date.to_string()),
                filters.date_to.map(|date| date.to_string()),
            ),
        };
        let url = endpoint(&self.base_url, "search")?;
        let body = serde_json::to_string(&TavilyRequest {
            api_key: &self.api_key,
            query,
            max_results: limit.clamp(1, MAX_RESULTS),
            topic: news.then_some("news"),
            start_date,
            end_date,
            include_domains: filters.include_domains.clone(),
            exclude_domains: filters.exclude_domains.clone(),
            country,
            language: filters.language.clone(),
            include_published_date: dated.then_some(true),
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
        let body = super::capped_text(resp).await?;
        let parsed: TavilyResponse =
            serde_json::from_str(&body).map_err(|error| ProviderError::Parse(error.to_string()))?;
        let mut results: Vec<WebResult> = parsed
            .results
            .into_iter()
            .filter_map(|item| {
                let published = item
                    .published_date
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
            notes: Vec::new(),
        })
    }
}

#[derive(Serialize)]
struct TavilyRequest<'a> {
    api_key: &'a str,
    query: &'a str,
    max_results: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    topic: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_date: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_date: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    include_domains: Vec<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    exclude_domains: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    country: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    include_published_date: Option<bool>,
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
    title: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    published_date: Option<serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::{FetchLimits, Fetcher};
    use crate::filters::{Category, FilterKind, SearchFilters};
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
    async fn max_results_is_clamped_to_the_api_maximum() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"max_results": 20}),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(r#"{"results": []}"#, "application/json"),
            )
            .expect(1)
            .mount(&server)
            .await;
        let tavily = Tavily::new(client(), server.uri(), "tvly-key".into());
        assert!(tavily.search("rust", 40).await.unwrap().is_empty());
        server.verify().await;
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
    async fn null_title_and_content_do_not_fail_the_response() {
        let server = MockServer::start().await;
        let body = r#"{"results":[{"url":"https://example.com/a","title":null,"content":null}]}"#;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;
        let results = Tavily::new(client(), server.uri(), "k".into())
            .search("rust", 5)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "");
        assert_eq!(results[0].snippet, "");
    }

    #[tokio::test]
    async fn http_401_maps_to_auth_failed() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let result = Tavily::new(client(), server.uri(), "bad".into())
            .search("rust", 5)
            .await;
        assert!(matches!(result, Err(ProviderError::AuthFailed)));
    }

    #[tokio::test]
    async fn tavily_native_domains_dates_topic_country() {
        let today = crate::provider::today();
        let since = today - chrono::Duration::days(7);
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(body_json(serde_json::json!({
                "api_key": "tvly-key",
                "query": "rust",
                "max_results": 3,
                "include_domains": ["example.com"],
                "exclude_domains": ["bad.example"],
                "topic": "news",
                "language": "de",
                "start_date": since.to_string(),
                "include_published_date": true
            })))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"results": [
                    {"url": "https://example.com/a", "title": "A", "content": "first",
                     "published_date": "2026-01-15"},
                    {"url": "https://example.com/b", "title": "B", "content": "second",
                     "published_date": 123}
                ]}"#,
                "application/json",
            ))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/search"))
            .and(body_json(serde_json::json!({
                "api_key": "tvly-key",
                "query": "rust",
                "max_results": 3,
                "start_date": "2026-01-01",
                "end_date": "2026-02-01",
                "country": "japan",
                "include_published_date": true
            })))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        let tavily = Tavily::new(client(), server.uri(), "tvly-key".into());

        let found = tavily
            .search_with(
                "rust",
                3,
                &SearchFilters {
                    include_domains: vec!["example.com".into()],
                    exclude_domains: vec!["bad.example".into()],
                    recency_days: Some(7),
                    language: Some("de".into()),
                    country: Some("JP".into()),
                    category: Some(Category::News),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(found.results.len(), 2);
        assert_eq!(found.unapplied, [FilterKind::Country]);
        let expected = chrono::NaiveDate::from_ymd_opt(2026, 1, 15)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp();
        assert_eq!(found.results[0].published, Some(expected));
        assert_eq!(found.results[1].published, None);

        let found = tavily
            .search_with(
                "rust",
                3,
                &SearchFilters {
                    date_from: Some(chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()),
                    date_to: Some(chrono::NaiveDate::from_ymd_opt(2026, 2, 1).unwrap()),
                    country: Some("JP".into()),
                    category: Some(Category::General),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(found.results.len(), 2);
        assert!(found.unapplied.is_empty());
        server.verify().await;
    }
}
