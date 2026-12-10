//! Raindrop.io API importer. The token travels only in the `Authorization` header
//! (reqwest strips it on cross-origin redirects); errors never contain it.

use super::{
    ImportError, ImportItem, ImportKind, MAX_IMPORT_ITEMS, api_url, parse_page, send_capped,
};
use serde::Deserialize;

const MAX_PAGES: u32 = 200;

#[derive(Deserialize)]
struct Page {
    #[serde(default)]
    items: Vec<Raw>,
}

#[derive(Deserialize)]
struct Raw {
    link: Option<String>,
    title: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    created: Option<String>,
}

/// Production base is `https://api.raindrop.io`; pass `Fetcher::no_redirect_client()`: a redirect must not carry the token on.
pub async fn fetch_raindrop(
    client: &reqwest::Client,
    base: &url::Url,
    token: &str,
) -> Result<Vec<ImportItem>, ImportError> {
    let mut out = Vec::new();
    for page in 0..MAX_PAGES {
        let url = api_url(
            base,
            "/rest/v1/raindrops/0",
            &[("perpage", "50".into()), ("page", page.to_string())],
        )?;
        let body = send_capped(client.get(url).bearer_auth(token)).await?;
        let page: Page = parse_page(&body)?;
        if page.items.is_empty() {
            break;
        }
        for r in page.items {
            let Some(url) = r.link.filter(|l| !l.is_empty()) else {
                continue;
            };
            out.push(ImportItem {
                url,
                title: r.title.filter(|t| !t.is_empty()),
                tags: r.tags,
                added_at: r.created.as_deref().and_then(crate::feeds::parse_timestamp),
                kind: ImportKind::Bookmark,
            });
            if out.len() >= MAX_IMPORT_ITEMS {
                return Ok(out);
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TOKEN: &str = "sekrit-rd-token";

    fn base(s: &MockServer) -> url::Url {
        url::Url::parse(&s.uri()).unwrap()
    }

    async fn page(s: &MockServer, n: &str, body: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path("/rest/v1/raindrops/0"))
            .and(query_param("perpage", "50"))
            .and(query_param("page", n))
            .and(header("authorization", format!("Bearer {TOKEN}").as_str()))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(s)
            .await;
    }

    #[tokio::test]
    async fn raindrop_paginates_until_empty() {
        let s = MockServer::start().await;
        page(&s, "0", serde_json::json!({"items":[{"link":"https://a.example/","title":"A","tags":["x"],"created":"2024-01-02T03:04:05.000Z"}]})).await;
        page(
            &s,
            "1",
            serde_json::json!({"items":[{"link":"https://b.example/"}]}),
        )
        .await;
        page(&s, "2", serde_json::json!({"items":[]})).await;
        let items = fetch_raindrop(&reqwest::Client::new(), &base(&s), TOKEN)
            .await
            .unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].tags, ["x"]);
        assert_eq!(items[0].added_at, Some(1_704_164_645));
        assert!(items[1].title.is_none());
    }

    #[tokio::test]
    async fn raindrop_401_is_not_configured() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&s)
            .await;
        let e = fetch_raindrop(&reqwest::Client::new(), &base(&s), TOKEN)
            .await
            .unwrap_err();
        assert!(matches!(e, ImportError::NotConfigured(_)));
    }

    #[tokio::test]
    async fn raindrop_errors_never_contain_token() {
        let s = MockServer::start().await;
        for (code, body) in [(500u16, "x"), (200, "not json"), (429, "")] {
            s.reset().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(code).set_body_string(body))
                .mount(&s)
                .await;
            let e = fetch_raindrop(&reqwest::Client::new(), &base(&s), TOKEN)
                .await
                .unwrap_err();
            assert!(!format!("{e} {e:?}").contains(TOKEN));
        }
        // Connection failure: reqwest's own message would include the URL.
        let dead = url::Url::parse("http://127.0.0.1:1/").unwrap();
        let e = fetch_raindrop(&reqwest::Client::new(), &dead, TOKEN)
            .await
            .unwrap_err();
        let text = format!("{e} {e:?}");
        assert!(!text.contains(TOKEN) && !text.contains("127.0.0.1"));
    }

    #[tokio::test]
    async fn raindrop_oversized_body_rejected() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(200).set_body_bytes(vec![b' '; 5 * 1024 * 1024 + 1]),
            )
            .mount(&s)
            .await;
        let e = fetch_raindrop(&reqwest::Client::new(), &base(&s), TOKEN)
            .await
            .unwrap_err();
        assert!(matches!(e, ImportError::Parse(_)));
    }
}
