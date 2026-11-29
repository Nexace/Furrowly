//! Search providers that turn a query into web results.

pub mod brave;
pub mod duckduckgo;
pub mod searxng;
pub mod tavily;

use std::path::PathBuf;
use std::time::Duration;

use reqwest::header::{HeaderMap, RETRY_AFTER};
use url::Url;

use crate::config::ProviderConfig;
use crate::filters::{FilterKind, SearchFilters};

pub use brave::Brave;
pub use duckduckgo::DuckDuckGo;
pub use searxng::Searxng;
pub use tavily::Tavily;

const DUCKDUCKGO_BASE: &str = "https://html.duckduckgo.com/html/";
const BRAVE_BASE: &str = "https://api.search.brave.com";
const TAVILY_BASE: &str = "https://api.tavily.com";
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct WebResult {
    pub url: Url,
    pub title: String,
    pub snippet: String,
    pub published: Option<i64>,
}

/// A provider's results plus which filters it could not apply and any extra notes.
#[derive(Debug)]
pub struct ProviderSearch {
    pub results: Vec<WebResult>,
    pub unapplied: Vec<FilterKind>,
    pub notes: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("rate limited, retry after {retry_after:?}")]
    RateLimited { retry_after: Duration },
    #[error("provider blocked the request")]
    Blocked,
    #[error("HTTP status {0}")]
    Http(u16),
    #[error("failed to parse results: {0}")]
    Parse(String),
    #[error("network error: {0}")]
    Network(String),
    #[error("provider not configured")]
    NotConfigured,
}

pub enum Provider {
    DuckDuckGo(DuckDuckGo),
    Searxng(Searxng),
    Brave(Brave),
    Tavily(Tavily),
}

impl Provider {
    pub fn name(&self) -> &'static str {
        match self {
            Provider::DuckDuckGo(_) => "duckduckgo",
            Provider::Searxng(_) => "searxng",
            Provider::Brave(_) => "brave",
            Provider::Tavily(_) => "tavily",
        }
    }

    /// Builds the configured provider. Brave, Tavily and DuckDuckGo reuse the
    /// caller's guarded client; SearXNG is user-configured and trusted, so it gets
    /// its own unguarded client.
    pub fn from_config(
        cfg: &ProviderConfig,
        client: reqwest::Client,
        ddg_min_interval: Duration,
        ddg_state_file: Option<PathBuf>,
    ) -> Provider {
        Self::from_config_with_ddg_base(
            cfg,
            client,
            ddg_min_interval,
            DUCKDUCKGO_BASE,
            ddg_state_file,
        )
    }

    /// Like [`Provider::from_config`] with a different DuckDuckGo base URL (tests).
    pub fn from_config_with_ddg_base(
        cfg: &ProviderConfig,
        client: reqwest::Client,
        ddg_min_interval: Duration,
        ddg_base: &str,
        ddg_state_file: Option<PathBuf>,
    ) -> Provider {
        match cfg {
            ProviderConfig::DuckDuckGo => {
                let ddg = DuckDuckGo::new(client, ddg_base, ddg_min_interval);
                Provider::DuckDuckGo(match ddg_state_file {
                    Some(path) => ddg.with_state_file(path),
                    None => ddg,
                })
            }
            ProviderConfig::Searxng { base_url } => {
                Provider::Searxng(Searxng::new(searxng::trusted_client(), base_url.clone()))
            }
            ProviderConfig::Brave { api_key } => {
                Provider::Brave(Brave::new(client, BRAVE_BASE, api_key.clone()))
            }
            ProviderConfig::Tavily { api_key } => {
                Provider::Tavily(Tavily::new(client, TAVILY_BASE, api_key.clone()))
            }
        }
    }

    /// Phase 1 search: no filters, results only.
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
        match self {
            Provider::DuckDuckGo(provider) => provider.search_with(query, limit, filters).await,
            Provider::Searxng(provider) => {
                let results = provider.search(query, limit).await?;
                Ok(unsupported(results, filters))
            }
            Provider::Brave(provider) => {
                let results = provider.search(query, limit).await?;
                Ok(unsupported(results, filters))
            }
            Provider::Tavily(provider) => {
                let results = provider.search(query, limit).await?;
                Ok(unsupported(results, filters))
            }
        }
    }
}

/// Until native mapping lands (Task 14), a provider reports every set filter as unapplied.
/// Notices for those are the engine's job; `notes` is only for extra provider messages.
fn unsupported(results: Vec<WebResult>, filters: &SearchFilters) -> ProviderSearch {
    ProviderSearch {
        results,
        unapplied: set_filters(filters),
        notes: Vec::new(),
    }
}

fn set_filters(filters: &SearchFilters) -> Vec<FilterKind> {
    let mut kinds = Vec::new();
    if !filters.include_domains.is_empty() {
        kinds.push(FilterKind::IncludeDomains);
    }
    if !filters.exclude_domains.is_empty() {
        kinds.push(FilterKind::ExcludeDomains);
    }
    if filters.recency_days.is_some() {
        kinds.push(FilterKind::Recency);
    }
    if filters.date_from.is_some() || filters.date_to.is_some() {
        kinds.push(FilterKind::DateRange);
    }
    if filters.language.is_some() {
        kinds.push(FilterKind::Language);
    }
    if filters.country.is_some() {
        kinds.push(FilterKind::Country);
    }
    if filters.category.is_some() {
        kinds.push(FilterKind::Category);
    }
    kinds
}

/// Outcome of a chain run: the winning results (if any), which provider served
/// them, and every provider that failed before the win.
#[derive(Debug)]
pub struct ChainResult {
    pub results: Vec<WebResult>,
    pub provider: Option<&'static str>,
    pub errors: Vec<(&'static str, ProviderError)>,
}

pub struct ProviderChain {
    providers: Vec<Provider>,
}

impl ProviderChain {
    pub fn new(providers: Vec<Provider>) -> Self {
        ProviderChain { providers }
    }

    /// Tries providers in configured order and stops at the first non-empty success.
    pub async fn search(&self, query: &str, limit: usize) -> ChainResult {
        let mut errors = Vec::new();
        for provider in &self.providers {
            match provider.search(query, limit).await {
                Ok(results) if !results.is_empty() => {
                    return ChainResult {
                        results,
                        provider: Some(provider.name()),
                        errors,
                    };
                }
                Ok(_) => {}
                Err(error) => errors.push((provider.name(), error)),
            }
        }
        ChainResult {
            results: Vec::new(),
            provider: None,
            errors,
        }
    }
}

/// Joins a configured base (trailing slash tolerated) with a fixed endpoint path.
pub(crate) fn endpoint(base: &str, path: &str) -> Result<Url, ProviderError> {
    Url::parse(&format!("{}/{path}", base.trim_end_matches('/')))
        .map_err(|_| ProviderError::NotConfigured)
}

/// Maps one JSON result, dropping URLs that are not http(s).
pub(crate) fn web_result(url: &str, title: String, snippet: String) -> Option<WebResult> {
    let url = Url::parse(url.trim()).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(WebResult {
        url,
        title,
        snippet,
        published: None,
    })
}

/// Status handling shared by the API providers: auth failures mean the provider is
/// not configured, 429 carries the server's back-off, anything else is a plain
/// HTTP error.
pub(crate) fn api_error(status: u16, headers: &HeaderMap) -> Option<ProviderError> {
    match status {
        200..=299 => None,
        401 | 403 => Some(ProviderError::NotConfigured),
        429 => Some(ProviderError::RateLimited {
            retry_after: retry_after(headers),
        }),
        code => Some(ProviderError::Http(code)),
    }
}

/// `Retry-After` in whole seconds; a missing or HTTP-date value falls back to 60 s.
// shortcut: HTTP-date Retry-After values are ignored, keep the 60 s fallback until a
// provider is seen sending dates.
pub(crate) fn retry_after(headers: &HeaderMap) -> Duration {
    headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map_or(DEFAULT_RETRY_AFTER, Duration::from_secs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filters::{Category, FilterKind, SearchFilters};
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const SEARX_BODY: &str = r#"{"results": [
        {"url": "https://example.com/a", "title": "A", "content": "first"}
    ]}"#;

    fn ddg(server: &MockServer) -> Provider {
        Provider::DuckDuckGo(DuckDuckGo::new(
            reqwest::Client::new(),
            Url::parse(&server.uri()).unwrap(),
            Duration::ZERO,
        ))
    }

    fn searxng(server: &MockServer) -> Provider {
        Provider::Searxng(Searxng::new(reqwest::Client::new(), server.uri()))
    }

    fn brave(server: &MockServer) -> Provider {
        Provider::Brave(Brave::new(
            reqwest::Client::new(),
            server.uri(),
            "test-key".into(),
        ))
    }

    #[tokio::test]
    async fn chain_uses_first_success() {
        let blocked = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403))
            .expect(1)
            .mount(&blocked)
            .await;
        let ok = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(SEARX_BODY, "application/json"))
            .expect(1)
            .mount(&ok)
            .await;
        let later = MockServer::start().await;

        let chain = ProviderChain::new(vec![ddg(&blocked), searxng(&ok), searxng(&later)]);
        let result = chain.search("rust", 5).await;

        assert_eq!(result.provider, Some("searxng"));
        assert_eq!(result.results.len(), 1);
        assert_eq!(result.errors.len(), 1);
        assert_eq!(result.errors[0].0, "duckduckgo");
        assert!(matches!(result.errors[0].1, ProviderError::Blocked));
        blocked.verify().await;
        ok.verify().await;
        assert!(later.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn chain_all_fail_returns_empty_with_errors() {
        let blocked = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&blocked)
            .await;
        let broken = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&broken)
            .await;

        let chain = ProviderChain::new(vec![ddg(&blocked), searxng(&broken)]);
        let result = chain.search("rust", 5).await;

        assert!(result.results.is_empty());
        assert_eq!(result.provider, None);
        assert_eq!(result.errors.len(), 2);
        assert_eq!(result.errors[0].0, "duckduckgo");
        assert_eq!(result.errors[1].0, "searxng");
        assert!(matches!(result.errors[1].1, ProviderError::Http(500)));
    }

    #[tokio::test]
    async fn chain_skips_empty_success() {
        let empty = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("{}", "application/json"))
            .expect(1)
            .mount(&empty)
            .await;
        let ok = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"web": {"results": [
                        {"url": "https://example.com/b", "title": "B", "description": "second"}
                    ]}}"#,
                "application/json",
            ))
            .expect(1)
            .mount(&ok)
            .await;

        let chain = ProviderChain::new(vec![searxng(&empty), brave(&ok)]);
        let result = chain.search("rust", 5).await;

        assert_eq!(result.provider, Some("brave"));
        assert_eq!(result.results.len(), 1);
        assert!(result.errors.is_empty());
    }

    #[test]
    fn from_config_names_match_variants() {
        let cases = [
            (ProviderConfig::DuckDuckGo, "duckduckgo"),
            (
                ProviderConfig::Searxng {
                    base_url: "http://localhost:8888".into(),
                },
                "searxng",
            ),
            (
                ProviderConfig::Brave {
                    api_key: "k".into(),
                },
                "brave",
            ),
            (
                ProviderConfig::Tavily {
                    api_key: "k".into(),
                },
                "tavily",
            ),
        ];
        for (cfg, name) in cases {
            let provider =
                Provider::from_config(&cfg, reqwest::Client::new(), Duration::ZERO, None);
            assert_eq!(provider.name(), name);
        }
    }

    #[tokio::test]
    async fn from_config_searxng_reaches_configured_base() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(SEARX_BODY, "application/json"))
            .mount(&server)
            .await;

        let provider = Provider::from_config(
            &ProviderConfig::Searxng {
                base_url: server.uri(),
            },
            reqwest::Client::new(),
            Duration::ZERO,
            None,
        );
        let results = provider.search("rust", 5).await.unwrap();
        assert_eq!(results.len(), 1);
    }

    #[tokio::test]
    async fn unsupported_providers_report_every_set_filter() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{
                    "results": [{"url": "https://example.com/a", "title": "A", "content": "first"}],
                    "web": {"results": [{"url": "https://example.com/a", "title": "A", "description": "first"}]}
                }"#,
                "application/json",
            ))
            .expect(2)
            .mount(&server)
            .await;
        let filters = SearchFilters {
            include_domains: vec!["example.com".into()],
            exclude_domains: vec!["bad.example".into()],
            recency_days: Some(7),
            language: Some("en".into()),
            country: Some("US".into()),
            category: Some(Category::News),
            ..Default::default()
        };
        let expected = [
            FilterKind::IncludeDomains,
            FilterKind::ExcludeDomains,
            FilterKind::Recency,
            FilterKind::Language,
            FilterKind::Country,
            FilterKind::Category,
        ];

        for provider in [searxng(&server), brave(&server)] {
            let found = provider.search_with("rust", 5, &filters).await.unwrap();
            assert_eq!(found.results.len(), 1);
            assert_eq!(found.unapplied, expected);
            assert!(found.notes.is_empty());
        }
        server.verify().await;
    }

    #[tokio::test]
    async fn tavily_reports_set_filters() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(SEARX_BODY, "application/json"))
            .mount(&server)
            .await;
        let provider = Provider::Tavily(Tavily::new(
            reqwest::Client::new(),
            server.uri(),
            "k".into(),
        ));
        let filters = SearchFilters {
            language: Some("de".into()),
            ..Default::default()
        };

        let found = provider.search_with("rust", 5, &filters).await.unwrap();

        assert_eq!(found.results.len(), 1);
        assert_eq!(found.unapplied, [FilterKind::Language]);
    }

    #[tokio::test]
    async fn search_is_search_with_default_filters() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(SEARX_BODY, "application/json"))
            .expect(2)
            .mount(&server)
            .await;
        let provider = searxng(&server);

        let plain = provider.search("rust", 5).await.unwrap();
        let found = provider
            .search_with("rust", 5, &SearchFilters::default())
            .await
            .unwrap();

        assert_eq!(found.results.len(), plain.len());
        assert!(found.unapplied.is_empty());
        assert!(found.notes.is_empty());
    }
}
