//! Search result → KRunner remote match mapping.

use std::collections::HashMap;

use furrowly_api::Client;
use furrowly_api::proto::{ApiMode, OriginDto, SearchParams, SearchResponseDto, method};
use url::Url;
use zbus::zvariant::{OwnedValue, Value};

/// `(id, text, icon, type, relevance, properties)` as KRunner's `a(sssida{sv})`.
pub type RemoteMatch = (
    String,
    String,
    String,
    i32,
    f64,
    HashMap<String, OwnedValue>,
);

const ICON: &str = "internet-web-browser";
/// `org.kde.krunner1` `RemoteMatch` type for a possible match.
const POSSIBLE_MATCH: i32 = 50;
const MIN_QUERY_CHARS: usize = 3;
const LIMIT: u32 = 8;

pub fn to_matches(r: &SearchResponseDto) -> Vec<RemoteMatch> {
    r.results
        .iter()
        .filter_map(|result| Some((web_url(&result.url)?, result)))
        .enumerate()
        .map(|(index, (url, result))| {
            let subtext = format!(
                "{} · {}",
                provenance(&result.origin),
                url.host_str().unwrap_or_default()
            );
            let mut properties = HashMap::new();
            properties.insert("subtext".to_owned(), owned_str(plain_text(&subtext)));
            (
                result.url.clone(),
                plain_text(&result.title),
                ICON.to_owned(),
                POSSIBLE_MATCH,
                1.0 - 0.05 * index as f64,
                properties,
            )
        })
        .collect()
}

pub(crate) async fn match_query(client: &Client, query: &str) -> Vec<RemoteMatch> {
    let Some(params) = query_params(query) else {
        return Vec::new();
    };
    match client
        .call::<_, SearchResponseDto>(method::SEARCH, &params)
        .await
    {
        Ok(response) => to_matches(&response),
        // Core down: KRunner shows nothing rather than an error.
        Err(_) => Vec::new(),
    }
}

/// Only web URLs are ever shown or opened; page-derived links can carry anything else.
pub(crate) fn web_url(value: &str) -> Option<Url> {
    let url = Url::parse(value).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

fn query_params(query: &str) -> Option<SearchParams> {
    let query = query.trim();
    (query.chars().count() >= MIN_QUERY_CHARS).then(|| SearchParams {
        query: query.to_owned(),
        mode: ApiMode::Local,
        limit: LIMIT,
        record_history: false,
    })
}

fn provenance(origin: &OriginDto) -> String {
    match origin {
        OriginDto::Live { provider } => format!("Live · {}", provider_name(provider)),
        OriginDto::Local => "Cached".to_owned(),
        OriginDto::Both { provider } => format!("Cached · also on {}", provider_name(provider)),
        OriginDto::Other(kind) => kind.clone(),
    }
}

fn provider_name(provider: &str) -> String {
    match provider {
        "duckduckgo" => "DuckDuckGo".to_owned(),
        "searxng" => "SearXNG".to_owned(),
        "brave" => "Brave".to_owned(),
        "tavily" => "Tavily".to_owned(),
        "marginalia" => "Marginalia".to_owned(),
        other => other.to_owned(),
    }
}

/// Page-derived text is untrusted: one plain line, no control characters.
fn plain_text(value: &str) -> String {
    let flat: String = value
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    flat.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn owned_str(value: String) -> OwnedValue {
    OwnedValue::try_from(Value::from(value)).expect("a string is a value")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> SearchResponseDto {
        let envelope: serde_json::Value = serde_json::from_str(include_str!(
            "../../furrowly-api/tests/fixtures/v1/search.response.json"
        ))
        .unwrap();
        serde_json::from_value(envelope["result"].clone()).unwrap()
    }

    fn subtext(m: &RemoteMatch) -> String {
        match &*m.5["subtext"] {
            Value::Str(text) => text.as_str().to_owned(),
            other => panic!("subtext is not a string: {other:?}"),
        }
    }

    #[test]
    fn to_matches_maps_fixture() {
        let matches = to_matches(&fixture());
        let ids: Vec<&str> = matches.iter().map(|m| m.0.as_str()).collect();
        assert_eq!(
            ids,
            [
                "https://tokio.rs/",
                "https://doc.rust-lang.org/book/ch16-00-concurrency.html",
                "https://docs.rs/tokio/latest/tokio/",
            ]
        );
        assert_eq!(matches[0].1, "Tokio - An asynchronous Rust runtime");
        assert_eq!(matches[0].2, "internet-web-browser");
        assert_eq!(matches[0].3, 50);
        assert_eq!(matches[0].4, 1.0);
        assert_eq!(matches[1].4, 0.95);
        assert_eq!(matches[2].4, 0.9);
        assert!(matches.windows(2).all(|w| w[0].4 > w[1].4));
        assert_eq!(subtext(&matches[0]), "Live · DuckDuckGo · tokio.rs");
        assert_eq!(subtext(&matches[1]), "Cached · doc.rust-lang.org");
        assert_eq!(subtext(&matches[2]), "Cached · also on Brave · docs.rs");
    }

    #[test]
    fn skips_non_http_urls() {
        let response: SearchResponseDto = serde_json::from_str(
            r#"{"results":[
                {"url":"javascript:alert(1)","title":"bad","snippet":"","origin":{"kind":"local"}},
                {"url":"file:///etc/passwd","title":"bad","snippet":"","origin":{"kind":"local"}},
                {"url":"https://ok.example/page","title":"good","snippet":"","origin":{"kind":"local"}},
                {"url":"http://plain.example/","title":"also good","snippet":"","origin":{"kind":"local"}}
            ]}"#,
        )
        .unwrap();
        let matches = to_matches(&response);
        let ids: Vec<&str> = matches.iter().map(|m| m.0.as_str()).collect();
        assert_eq!(ids, ["https://ok.example/page", "http://plain.example/"]);
        assert_eq!(matches[0].4, 1.0);
        assert_eq!(matches[1].4, 0.95);
    }

    #[tokio::test]
    async fn short_query_returns_nothing() {
        let client = Client::new(std::env::temp_dir(), "krunner-test/0");
        assert!(match_query(&client, "ab").await.is_empty());
        assert!(match_query(&client, " a ").await.is_empty());

        let params = query_params("tokio").unwrap();
        assert_eq!(params.mode, ApiMode::Local);
        assert_eq!(params.limit, 8);
        assert!(!params.record_history);
    }

    #[test]
    fn remote_match_has_krunner_signature() {
        use zbus::zvariant::Type;
        assert_eq!(<Vec<RemoteMatch>>::SIGNATURE.to_string(), "a(sssida{sv})");
    }

    #[test]
    fn flattens_page_text() {
        let response: SearchResponseDto = serde_json::from_str(
            r#"{"results":[{"url":"https://x.example/","title":"a\n\t\u0007<b>","snippet":"","origin":{"kind":"local"}}]}"#,
        )
        .unwrap();
        assert_eq!(to_matches(&response)[0].1, "a <b>");
    }
}
