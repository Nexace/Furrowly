//! GitHub starred-repos importer. The token (optional for public users) travels only
//! in the `Authorization` header (reqwest strips it on cross-origin redirects).

use super::{
    ImportError, ImportItem, ImportKind, MAX_IMPORT_ITEMS, api_url, parse_page, send_capped,
};
use serde::Deserialize;

const MAX_PAGES: u32 = 100;

#[derive(Deserialize)]
struct Repo {
    html_url: Option<String>,
    full_name: Option<String>,
    description: Option<String>,
    homepage: Option<String>,
    #[serde(default)]
    topics: Vec<String>,
}

/// Production base is `https://api.github.com`; pass `Fetcher::no_redirect_client()`: a redirect must not carry the token on.
pub async fn fetch_github_stars(
    client: &reqwest::Client,
    base: &url::Url,
    user: Option<&str>,
    token: Option<&str>,
) -> Result<Vec<ImportItem>, ImportError> {
    let path = match (user, token) {
        (Some(u), _) => format!("/users/{}/starred", urlencode(u)),
        (None, Some(_)) => "/user/starred".to_owned(),
        (None, None) => return Err(ImportError::NotConfigured("github token".to_owned())),
    };
    let mut out = Vec::new();
    for page in 1..=MAX_PAGES {
        let url = api_url(
            base,
            &path,
            &[("per_page", "100".into()), ("page", page.to_string())],
        )?;
        let mut req = client
            .get(url)
            .header("Accept", "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28");
        if let Some(t) = token {
            req = req.bearer_auth(t);
        }
        let repos: Vec<Repo> = parse_page(&send_capped(req).await?)?;
        if repos.is_empty() {
            break;
        }
        for r in repos {
            let Some(url) = r.html_url.filter(|u| !u.is_empty()) else {
                continue;
            };
            let title = match (r.full_name, r.description.filter(|d| !d.is_empty())) {
                (Some(n), Some(d)) => Some(format!("{n} — {d}")),
                (n, _) => n,
            };
            out.push(ImportItem {
                url,
                title,
                tags: r.topics.clone(),
                added_at: None,
                kind: ImportKind::Starred,
            });
            if let Some(h) = r.homepage.filter(|h| is_http(h)) {
                out.push(ImportItem {
                    url: h,
                    title: None,
                    tags: r.topics,
                    added_at: None,
                    kind: ImportKind::Starred,
                });
            }
            if out.len() >= MAX_IMPORT_ITEMS {
                out.truncate(MAX_IMPORT_ITEMS);
                return Ok(out);
            }
        }
    }
    Ok(out)
}

fn is_http(s: &str) -> bool {
    url::Url::parse(s).is_ok_and(|u| matches!(u.scheme(), "http" | "https"))
}

/// Keeps a user name from adding path segments.
fn urlencode(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    const TOKEN: &str = "ghp_sekrit";

    fn base(s: &MockServer) -> url::Url {
        url::Url::parse(&s.uri()).unwrap()
    }

    async fn serve(s: &MockServer, p: &str, pages: [serde_json::Value; 2]) {
        for (n, body) in ["1", "2"].into_iter().zip(pages) {
            Mock::given(method("GET"))
                .and(path(p))
                .and(query_param("per_page", "100"))
                .and(query_param("page", n))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .mount(s)
                .await;
        }
    }

    #[tokio::test]
    async fn github_user_stars_without_token() {
        let s = MockServer::start().await;
        serve(&s, "/users/bob/starred", [
            serde_json::json!([{"html_url":"https://github.com/o/r","full_name":"o/r","description":"d","topics":["rust"]}]),
            serde_json::json!([]),
        ]).await;
        let items = fetch_github_stars(&reqwest::Client::new(), &base(&s), Some("bob"), None)
            .await
            .unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title.as_deref(), Some("o/r — d"));
        assert_eq!(items[0].tags, ["rust"]);
        assert!(matches!(items[0].kind, ImportKind::Starred));
        let reqs: Vec<Request> = s.received_requests().await.unwrap();
        for r in reqs {
            assert!(!r.headers.contains_key("authorization"));
            assert_eq!(r.headers["accept"], "application/vnd.github+json");
            assert_eq!(r.headers["x-github-api-version"], "2022-11-28");
        }
    }

    #[tokio::test]
    async fn github_homepage_becomes_second_item() {
        let s = MockServer::start().await;
        serve(&s, "/user/starred", [
            serde_json::json!([
                {"html_url":"https://github.com/o/a","full_name":"o/a","homepage":"https://a.example"},
                {"html_url":"https://github.com/o/b","full_name":"o/b","homepage":"javascript:alert(1)"}
            ]),
            serde_json::json!([]),
        ]).await;
        let items = fetch_github_stars(&reqwest::Client::new(), &base(&s), None, Some(TOKEN))
            .await
            .unwrap();
        let urls: Vec<_> = items.iter().map(|i| i.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://github.com/o/a",
                "https://a.example",
                "https://github.com/o/b"
            ]
        );
        let r = &s.received_requests().await.unwrap()[0];
        assert_eq!(
            r.headers["authorization"],
            format!("Bearer {TOKEN}").as_str()
        );
    }

    #[tokio::test]
    async fn github_self_stars_need_token() {
        let s = MockServer::start().await;
        let e = fetch_github_stars(&reqwest::Client::new(), &base(&s), None, None)
            .await
            .unwrap_err();
        assert!(matches!(e, ImportError::NotConfigured(_)));
        assert!(s.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn github_rate_limit_and_rejection() {
        let s = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403).insert_header("x-ratelimit-remaining", "0"))
            .mount(&s)
            .await;
        let c = reqwest::Client::new();
        let e = fetch_github_stars(&c, &base(&s), Some("bob"), Some(TOKEN)).await;
        assert!(matches!(e, Err(ImportError::Http(429))));
        s.reset().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&s)
            .await;
        let e = fetch_github_stars(&c, &base(&s), Some("bob"), Some(TOKEN)).await;
        assert!(matches!(e, Err(ImportError::NotConfigured(_))));
    }

    #[tokio::test]
    async fn token_never_in_error_text() {
        let s = MockServer::start().await;
        let c = reqwest::Client::new();
        for (code, body) in [(401u16, ""), (500, "x"), (200, "{bad")] {
            s.reset().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(code).set_body_string(body))
                .mount(&s)
                .await;
            let e = fetch_github_stars(&c, &base(&s), None, Some(TOKEN))
                .await
                .unwrap_err();
            assert!(!format!("{e} {e:?}").contains(TOKEN));
        }
        let dead = url::Url::parse("http://127.0.0.1:1/").unwrap();
        let e = fetch_github_stars(&c, &dead, None, Some(TOKEN))
            .await
            .unwrap_err();
        let text = format!("{e} {e:?}");
        assert!(!text.contains(TOKEN) && !text.contains("127.0.0.1"));
    }
}
