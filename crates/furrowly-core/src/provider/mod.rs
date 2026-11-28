//! Search providers that turn a query into web results.

pub mod duckduckgo;

use std::time::Duration;

use url::Url;

pub use duckduckgo::DuckDuckGo;

#[derive(Debug, Clone)]
pub struct WebResult {
    pub url: Url,
    pub title: String,
    pub snippet: String,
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

/// Task 10 adds the other variants.
pub enum Provider {
    DuckDuckGo(DuckDuckGo),
}

impl Provider {
    pub fn name(&self) -> &'static str {
        match self {
            Provider::DuckDuckGo(_) => "duckduckgo",
        }
    }

    pub async fn search(&self, query: &str, limit: usize) -> Result<Vec<WebResult>, ProviderError> {
        match self {
            Provider::DuckDuckGo(provider) => provider.search(query, limit).await,
        }
    }
}
