//! Brave Search API provider.

use chrono::NaiveDate;
use reqwest::header::{ACCEPT, HeaderValue};
use serde::Deserialize;

use super::{
    ProviderError, ProviderSearch, WebResult, api_error, endpoint, parse_date, safe_domain, today,
    web_result,
};
use crate::filters::{Category, FilterKind, SearchFilters};

const TOKEN_HEADER: &str = "x-subscription-token";
/// Brave answers `count` above 20 with an error, not a clamp.
const MAX_COUNT: usize = 20;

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
        let news = filters.category == Some(Category::News);
        let path = if news {
            "res/v1/news/search"
        } else {
            "res/v1/web/search"
        };
        let (q, params, unapplied) = brave_params(query, filters, today());
        let mut url = endpoint(&self.base_url, path)?;
        {
            let count = limit.clamp(1, MAX_COUNT).to_string();
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("q", &q).append_pair("count", &count);
            for (key, value) in &params {
                pairs.append_pair(key, value);
            }
        }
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
        let body = super::capped_text(resp).await?;
        let parsed: BraveResponse =
            serde_json::from_str(&body).map_err(|error| ProviderError::Parse(error.to_string()))?;
        let items = if news {
            parsed.results
        } else {
            parsed.web.map_or_else(Vec::new, |web| web.results)
        };
        let mut results: Vec<WebResult> = items
            .into_iter()
            .filter_map(|item| {
                let published = item
                    .page_age
                    .as_ref()
                    .and_then(|value| value.as_str())
                    .and_then(parse_date);
                web_result(
                    &item.url,
                    item.title.unwrap_or_default(),
                    item.description.unwrap_or_default(),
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

/// Builds Brave's `q` and extra params, plus the filters it cannot apply.
fn brave_params(
    query: &str,
    filters: &SearchFilters,
    today: NaiveDate,
) -> (String, Vec<(&'static str, String)>, Vec<FilterKind>) {
    let mut q = query.to_owned();
    let mut params: Vec<(&'static str, String)> = Vec::new();
    let mut unapplied = Vec::new();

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
        let freshness = match days {
            1 => "pd".to_owned(),
            7 => "pw".to_owned(),
            31 => "pm".to_owned(),
            365 => "py".to_owned(),
            _ => format!(
                "{}to{today}",
                today - chrono::Duration::days(i64::from(days))
            ),
        };
        params.push(("freshness", freshness));
    } else if let (Some(from), Some(to)) = (filters.date_from, filters.date_to) {
        params.push(("freshness", format!("{from}to{to}")));
    } else if filters.date_from.is_some() || filters.date_to.is_some() {
        unapplied.push(FilterKind::DateRange);
    }

    if let Some(language) = &filters.language {
        let language = if language == "zh" {
            "zh-hans"
        } else {
            language.as_str()
        };
        params.push(("search_lang", language.to_owned()));
    }

    if let Some(country) = &filters.country {
        params.push(("country", country.clone()));
    }

    (q, params, unapplied)
}

#[derive(Deserialize)]
struct BraveResponse {
    #[serde(default)]
    web: Option<BraveWeb>,
    #[serde(default)]
    results: Vec<BraveItem>,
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
    title: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    page_age: Option<serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::{FetchLimits, Fetcher};
    use crate::filters::{Category, FilterKind, SearchFilters};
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
    async fn null_title_and_description_do_not_fail_the_response() {
        let server = MockServer::start().await;
        let body = r#"{"web":{"results":[{"url":"https://example.com/a","title":null,"description":null}]}}"#;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;
        let results = Brave::new(client(), server.uri(), "k".into())
            .search("rust", 5)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "");
        assert_eq!(results[0].snippet, "");
    }

    #[tokio::test]
    async fn count_is_clamped_to_the_api_maximum() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/res/v1/web/search"))
            .and(query_param("count", "20"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        let brave = Brave::new(client(), server.uri(), "test-key".into());
        assert_eq!(brave.search("rust", 40).await.unwrap().len(), 2);
        server.verify().await;
    }

    #[tokio::test]
    async fn an_oversized_answer_is_refused_not_buffered() {
        let server = MockServer::start().await;
        let body = format!(
            r#"{{"web":{{"results":[]}},"pad":"{}"}}"#,
            "x".repeat(3 * 1024 * 1024)
        );
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;
        let result = Brave::new(client(), server.uri(), "k".into())
            .search("rust", 5)
            .await;
        assert!(matches!(result, Err(ProviderError::Parse(m)) if m.contains("too large")));
    }

    #[tokio::test]
    async fn http_401_maps_to_auth_failed() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;

        let result = Brave::new(client(), server.uri(), "bad".into())
            .search("rust", 5)
            .await;
        assert!(matches!(result, Err(ProviderError::AuthFailed)));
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

    #[tokio::test]
    async fn brave_freshness_exact_range() {
        let today = crate::provider::today();
        let from = today - chrono::Duration::days(10);
        let expected = format!("{from}to{today}");
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/res/v1/web/search"))
            .and(query_param("q", "rust"))
            .and(query_param("freshness", expected.as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        let filters = SearchFilters {
            recency_days: Some(10),
            ..Default::default()
        };

        let found = Brave::new(client(), server.uri(), "test-key".into())
            .search_with("rust", 2, &filters)
            .await
            .unwrap();

        assert_eq!(found.results.len(), 2);
        assert!(found.unapplied.is_empty());
        server.verify().await;
    }

    #[tokio::test]
    async fn brave_news_endpoint() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/res/v1/news/search"))
            .and(query_param("q", "rust"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"results": [
                    {"url": "https://news.example/a", "title": "A", "description": "first",
                     "page_age": "2026-01-02T03:04:05Z"}
                ]}"#,
                "application/json",
            ))
            .expect(1)
            .mount(&server)
            .await;
        let filters = SearchFilters {
            category: Some(Category::News),
            ..Default::default()
        };

        let found = Brave::new(client(), server.uri(), "test-key".into())
            .search_with("rust", 5, &filters)
            .await
            .unwrap();

        assert_eq!(found.results.len(), 1);
        assert_eq!(found.results[0].url.as_str(), "https://news.example/a");
        let expected = chrono::DateTime::parse_from_rfc3339("2026-01-02T03:04:05Z")
            .unwrap()
            .timestamp();
        assert_eq!(found.results[0].published, Some(expected));
        assert!(found.unapplied.is_empty());
        server.verify().await;
    }

    #[tokio::test]
    async fn brave_country_and_lang() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/res/v1/web/search"))
            .and(query_param("country", "jp"))
            .and(query_param("search_lang", "ja"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/res/v1/web/search"))
            .and(query_param("search_lang", "zh-hans"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        let brave = Brave::new(client(), server.uri(), "test-key".into());

        let found = brave
            .search_with(
                "rust",
                2,
                &SearchFilters {
                    country: Some("jp".into()),
                    language: Some("ja".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(found.unapplied.is_empty());

        brave
            .search_with(
                "rust",
                2,
                &SearchFilters {
                    language: Some("zh".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        server.verify().await;
    }

    #[test]
    fn brave_params_map_domains_and_date_range() {
        let day = |month| chrono::NaiveDate::from_ymd_opt(2026, month, 1).unwrap();
        let (q, params, unapplied) = brave_params(
            "rust",
            &SearchFilters {
                include_domains: vec!["docs.rs".into()],
                exclude_domains: vec!["bad.example".into()],
                date_from: Some(day(1)),
                date_to: Some(day(2)),
                ..Default::default()
            },
            day(1),
        );
        assert_eq!(q, "rust site:docs.rs -site:bad.example");
        assert_eq!(params, [("freshness", "2026-01-01to2026-02-01".to_owned())]);
        assert!(unapplied.is_empty());

        let (q, _, unapplied) = brave_params(
            "rust",
            &SearchFilters {
                include_domains: vec!["docs.rs".into(), "crates.io".into()],
                date_from: Some(day(1)),
                ..Default::default()
            },
            day(1),
        );
        assert_eq!(q, "rust");
        assert_eq!(
            unapplied,
            [FilterKind::IncludeDomains, FilterKind::DateRange]
        );
    }
}
