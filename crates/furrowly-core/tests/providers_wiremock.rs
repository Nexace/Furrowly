//! Integration tests for web search providers using a local wiremock server.

use std::time::Duration;

use furrowly_core::filters::{Category, FilterKind, SearchFilters};
use furrowly_core::provider::ProviderError;
use furrowly_core::provider::brave::Brave;
use furrowly_core::provider::marginalia::{Marginalia, SHARED_KEY};
use furrowly_core::provider::searxng::Searxng;
use furrowly_core::provider::tavily::Tavily;
use wiremock::matchers::{body_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client() -> reqwest::Client {
    reqwest::Client::new()
}

// ---- Brave -----------------------------------------------------------------------------------

#[tokio::test]
async fn brave_success_headers_and_limit() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/res/v1/web/search"))
        .and(query_param("q", "rust async"))
        .and(query_param("count", "2"))
        .and(header("x-subscription-token", "brave-secret"))
        .and(header("accept", "application/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "web": {
                "results": [
                    {
                        "url": "https://example.com/1",
                        "title": "One",
                        "description": "first snippet",
                        "page_age": "2026-10-01T12:00:00"
                    },
                    {
                        "url": "https://example.com/2",
                        "title": "Two",
                        "description": "second snippet"
                    },
                    {
                        "url": "https://example.com/3",
                        "title": "Three",
                        "description": "truncated"
                    }
                ]
            }
        })))
        .expect(1)
        .mount(&server)
        .await;

    let provider = Brave::new(client(), server.uri(), "brave-secret".into());
    let results = provider.search("rust async", 2).await.unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].url.as_str(), "https://example.com/1");
    assert_eq!(results[0].title, "One");
    assert_eq!(results[0].snippet, "first snippet");
    assert!(results[0].published.is_some());
    assert_eq!(results[1].url.as_str(), "https://example.com/2");
}

#[tokio::test]
async fn brave_news_path_and_query_filters() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/res/v1/news/search"))
        .and(query_param("q", "rust site:rust-lang.org -site:spam.test"))
        .and(query_param("count", "20"))
        .and(query_param("freshness", "pw"))
        .and(query_param("search_lang", "zh-hans"))
        .and(query_param("country", "US"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [
                {"url": "https://rust-lang.org/news", "title": "News", "description": "release"}
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let filters = SearchFilters {
        category: Some(Category::News),
        include_domains: vec!["rust-lang.org".into()],
        exclude_domains: vec!["spam.test".into()],
        recency_days: Some(7),
        language: Some("zh".into()),
        country: Some("US".into()),
        ..SearchFilters::default()
    };
    let provider = Brave::new(client(), server.uri(), "k".into());
    let found = provider.search_with("rust", 50, &filters).await.unwrap();
    assert_eq!(found.results.len(), 1);
    assert!(found.unapplied.is_empty());
}

#[tokio::test]
async fn brave_empty_auth_error_http_error_and_rate_limit() {
    let server = MockServer::start().await;
    let provider = Brave::new(client(), server.uri(), "k".into());

    Mock::given(method("GET"))
        .and(query_param("q", "empty"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(&server)
        .await;
    assert!(provider.search("empty", 5).await.unwrap().is_empty());

    Mock::given(method("GET"))
        .and(query_param("q", "unauth"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    assert!(matches!(
        provider.search("unauth", 5).await,
        Err(ProviderError::AuthFailed)
    ));

    Mock::given(method("GET"))
        .and(query_param("q", "boom"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    assert!(matches!(
        provider.search("boom", 5).await,
        Err(ProviderError::Http(500))
    ));

    Mock::given(method("GET"))
        .and(query_param("q", "slow"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "12"))
        .mount(&server)
        .await;
    assert!(matches!(
        provider.search("slow", 5).await,
        Err(ProviderError::RateLimited { retry_after }) if retry_after == Duration::from_secs(12)
    ));
}

// ---- Tavily ----------------------------------------------------------------------------------

#[tokio::test]
async fn tavily_success_body_and_limit() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/search"))
        .and(header("content-type", "application/json"))
        .and(body_json(serde_json::json!({
            "api_key": "tvly-key",
            "query": "sqlite fts5",
            "max_results": 20
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [
                {
                    "url": "https://sqlite.org/fts5.html",
                    "title": "FTS5",
                    "content": "full text search",
                    "published_date": "2026-09-15"
                },
                {
                    "url": "https://example.com/2",
                    "title": "Second",
                    "content": "more"
                }
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let provider = Tavily::new(client(), server.uri(), "tvly-key".into());
    let results = provider.search("sqlite fts5", 30).await.unwrap();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0].url.as_str(), "https://sqlite.org/fts5.html");
    assert_eq!(results[0].title, "FTS5");
    assert_eq!(results[0].snippet, "full text search");
    assert!(results[0].published.is_some());
}

#[tokio::test]
async fn tavily_empty_auth_error_http_error_and_rate_limit() {
    let server = MockServer::start().await;
    let provider = Tavily::new(client(), server.uri(), "tvly-key".into());

    Mock::given(method("POST"))
        .and(body_json(serde_json::json!({
            "api_key": "tvly-key",
            "query": "empty",
            "max_results": 5
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": []
        })))
        .mount(&server)
        .await;
    assert!(provider.search("empty", 5).await.unwrap().is_empty());

    Mock::given(method("POST"))
        .and(body_json(serde_json::json!({
            "api_key": "tvly-key",
            "query": "forbidden",
            "max_results": 5
        })))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    assert!(matches!(
        provider.search("forbidden", 5).await,
        Err(ProviderError::AuthFailed)
    ));

    Mock::given(method("POST"))
        .and(body_json(serde_json::json!({
            "api_key": "tvly-key",
            "query": "bad-gw",
            "max_results": 5
        })))
        .respond_with(ResponseTemplate::new(502))
        .mount(&server)
        .await;
    assert!(matches!(
        provider.search("bad-gw", 5).await,
        Err(ProviderError::Http(502))
    ));

    Mock::given(method("POST"))
        .and(body_json(serde_json::json!({
            "api_key": "tvly-key",
            "query": "limited",
            "max_results": 5
        })))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "3"))
        .mount(&server)
        .await;
    assert!(matches!(
        provider.search("limited", 5).await,
        Err(ProviderError::RateLimited { retry_after }) if retry_after == Duration::from_secs(3)
    ));
}

// ---- SearXNG ---------------------------------------------------------------------------------

#[tokio::test]
async fn searxng_base_url_joining_and_params() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/sub/path/search"))
        .and(query_param("q", "rust site:docs.rs"))
        .and(query_param("format", "json"))
        .and(query_param("time_range", "month"))
        .and(query_param("language", "en-US"))
        .and(query_param("categories", "it"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [
                {
                    "url": "https://docs.rs/tokio",
                    "title": "tokio",
                    "content": "async runtime",
                    "publishedDate": "2026-10-02T00:00:00Z"
                },
                {
                    "url": "https://docs.rs/serde",
                    "title": "serde",
                    "content": "serialization"
                }
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let base = format!("{}/sub/path/", server.uri());
    let provider = Searxng::new(client(), base);
    let filters = SearchFilters {
        include_domains: vec!["docs.rs".into()],
        recency_days: Some(30),
        language: Some("en".into()),
        country: Some("US".into()),
        category: Some(Category::Code),
        ..SearchFilters::default()
    };
    let found = provider.search_with("rust", 1, &filters).await.unwrap();
    assert_eq!(found.results.len(), 1);
    assert_eq!(found.results[0].url.as_str(), "https://docs.rs/tokio");
    assert_eq!(found.results[0].title, "tokio");
    assert!(found.results[0].published.is_some());
    assert!(found.unapplied.is_empty());
    assert!(found.notes.iter().any(|n| n.contains("month")));
}

#[tokio::test]
async fn searxng_empty_auth_error_http_error_and_rate_limit() {
    let server = MockServer::start().await;
    let provider = Searxng::new(client(), server.uri());

    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("q", "empty"))
        .and(query_param("format", "json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": []
        })))
        .mount(&server)
        .await;
    assert!(provider.search("empty", 5).await.unwrap().is_empty());

    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("q", "denied"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&server)
        .await;
    assert!(matches!(
        provider.search("denied", 5).await,
        Err(ProviderError::AuthFailed)
    ));

    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("q", "err"))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    assert!(matches!(
        provider.search("err", 5).await,
        Err(ProviderError::Http(503))
    ));

    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("q", "limited"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "7"))
        .mount(&server)
        .await;
    assert!(matches!(
        provider.search("limited", 5).await,
        Err(ProviderError::RateLimited { retry_after }) if retry_after == Duration::from_secs(7)
    ));
}

// ---- Marginalia ------------------------------------------------------------------------------

#[tokio::test]
async fn marginalia_public_key_fallback_headers_and_unapplied_filters() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/search"))
        .and(query_param("query", "indie web"))
        .and(query_param("count", "100"))
        .and(header("api-key", SHARED_KEY))
        .and(header("accept", "application/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "query": "indie web",
            "license": "CC-BY-NC-SA 4.0",
            "results": [
                {"url": "https://indie.example/a", "title": "A", "description": "alpha"},
                {"url": "ftp://indie.example/bad", "title": "Bad", "description": "ignored"}
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let provider = Marginalia::new(client(), server.uri(), String::new());
    let filters = SearchFilters {
        language: Some("en".into()),
        category: Some(Category::News),
        ..SearchFilters::default()
    };
    let found = provider
        .search_with("indie web", 200, &filters)
        .await
        .unwrap();
    assert_eq!(found.results.len(), 1);
    assert_eq!(found.results[0].url.as_str(), "https://indie.example/a");
    assert_eq!(found.results[0].snippet, "alpha");
    assert_eq!(
        found.unapplied,
        [FilterKind::Language, FilterKind::Category]
    );
}

#[tokio::test]
async fn marginalia_empty_auth_http_error_and_rate_limits() {
    let server = MockServer::start().await;
    let provider = Marginalia::new(client(), server.uri(), "marg-key".into());

    Mock::given(method("GET"))
        .and(query_param("query", "empty"))
        .and(header("api-key", "marg-key"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": []
        })))
        .mount(&server)
        .await;
    assert!(provider.search("empty", 5).await.unwrap().is_empty());

    Mock::given(method("GET"))
        .and(query_param("query", "unauth"))
        .respond_with(ResponseTemplate::new(401))
        .mount(&server)
        .await;
    assert!(matches!(
        provider.search("unauth", 5).await,
        Err(ProviderError::AuthFailed)
    ));

    Mock::given(method("GET"))
        .and(query_param("query", "server-err"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&server)
        .await;
    assert!(matches!(
        provider.search("server-err", 5).await,
        Err(ProviderError::Http(500))
    ));

    Mock::given(method("GET"))
        .and(query_param("query", "rl429"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "9"))
        .mount(&server)
        .await;
    assert!(matches!(
        provider.search("rl429", 5).await,
        Err(ProviderError::RateLimited { retry_after }) if retry_after == Duration::from_secs(9)
    ));

    Mock::given(method("GET"))
        .and(query_param("query", "rl503"))
        .respond_with(ResponseTemplate::new(503).insert_header("retry-after", "4"))
        .mount(&server)
        .await;
    assert!(matches!(
        provider.search("rl503", 5).await,
        Err(ProviderError::RateLimited { retry_after }) if retry_after == Duration::from_secs(4)
    ));
}
