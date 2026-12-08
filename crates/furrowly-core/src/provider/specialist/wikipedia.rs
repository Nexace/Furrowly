//! Wikipedia specialist source, reachable only through explicit `sources`.
//!
//! No fixed read limit is published; the etiquette is serial requests, `maxlag`, honouring
//! `Retry-After`, and a descriptive User-Agent with contact information, so the gate allows
//! one request in flight, 1 s apart.
//! <https://www.mediawiki.org/wiki/API:Etiquette>,
//! <https://foundation.wikimedia.org/wiki/Policy:Wikimedia_Foundation_User-Agent_Policy>
//!
//! Off until `specialists.contact` is set: without it every search answers with no results
//! and a note, and no request is made.

use std::sync::Arc;
use std::time::Duration;

use reqwest::header::{ACCEPT, HeaderMap, HeaderValue, RETRY_AFTER, USER_AGENT};
use serde::Deserialize;
use url::Url;

use super::{
    MAX_BODY, RateGate, clamp_limit, get_capped_raw, make_result, parse_json, status_error,
    strip_html,
};
use crate::filters::{FilterKind, SearchFilters};
use crate::provider::{ProviderError, ProviderSearch, WebResult};

/// `{lang}` is replaced by the language subdomain; a base without it is used as is (tests).
pub const DEFAULT_BASE: &str = "https://{lang}.wikipedia.org";
const MIN_INTERVAL: Duration = Duration::from_secs(1);
const DEFAULT_LANG: &str = "en";
const MAXLAG_RETRY: Duration = Duration::from_secs(5);
const NOTE_NO_CONTACT: &str =
    "wikipedia: set specialists.contact (email or URL) to enable Wikipedia; Wikimedia requires it";

pub struct Wikipedia {
    client: reqwest::Client,
    base: String,
    contact: Option<String>,
    gate: Arc<RateGate>,
}

#[derive(Deserialize)]
struct Response {
    error: Option<ApiError>,
    query: Option<Query>,
}

#[derive(Deserialize)]
struct ApiError {
    code: Option<String>,
}

#[derive(Deserialize)]
struct Query {
    #[serde(default)]
    search: Vec<Hit>,
}

#[derive(Deserialize)]
struct Hit {
    title: Option<String>,
    snippet: Option<String>,
}

impl Wikipedia {
    pub fn new(
        client: reqwest::Client,
        base: impl Into<String>,
        contact: Option<String>,
    ) -> Wikipedia {
        Wikipedia {
            client,
            base: base.into(),
            contact: contact
                .map(|c| c.trim().to_owned())
                .filter(|c| !c.is_empty()),
            gate: Arc::new(RateGate::new(MIN_INTERVAL, None)),
        }
    }

    pub async fn search_with(
        &self,
        query: &str,
        limit: usize,
        f: &SearchFilters,
    ) -> Result<ProviderSearch, ProviderError> {
        let Some(contact) = &self.contact else {
            return Ok(ProviderSearch {
                results: Vec::new(),
                unapplied: Vec::new(),
                notes: vec![NOTE_NO_CONTACT.to_owned()],
            });
        };
        let limit = clamp_limit(limit);
        let (lang, mut unapplied) = pick_language(f);
        if f.recency_days.is_some() {
            unapplied.push(FilterKind::Recency);
        }
        if f.date_from.is_some() || f.date_to.is_some() {
            unapplied.push(FilterKind::DateRange);
        }
        if f.country.is_some() {
            unapplied.push(FilterKind::Country);
        }
        let agent = HeaderValue::from_str(&format!("Furrowly/0.1 ({contact}) bot"))
            .map_err(|_| ProviderError::NotConfigured)?;
        let base = self.base.replace("{lang}", &lang);
        let mut url = Url::parse(&format!("{}/w/api.php", base.trim_end_matches('/')))
            .map_err(|_| ProviderError::NotConfigured)?;
        url.query_pairs_mut()
            .append_pair("action", "query")
            .append_pair("list", "search")
            .append_pair("srsearch", query)
            .append_pair("srlimit", &limit.to_string())
            .append_pair("format", "json")
            .append_pair("utf8", "1")
            .append_pair("maxlag", "5");
        let _permit = self.gate.acquire().await?;
        let rb = self
            .client
            .get(url)
            .header(USER_AGENT, agent)
            .header(ACCEPT, HeaderValue::from_static("application/json"));
        let (status, headers, body) = get_capped_raw(rb, MAX_BODY).await?;
        let parsed: Option<Response> = parse_json(&body).ok();
        let code = parsed
            .as_ref()
            .and_then(|r| r.error.as_ref())
            .and_then(|e| e.code.as_deref());
        if code == Some("maxlag") {
            return Err(ProviderError::RateLimited {
                retry_after: maxlag_retry(&headers),
            });
        }
        status_error(status, &headers)?;
        let parsed = match parsed {
            Some(parsed) if parsed.error.is_none() => parsed,
            _ => return Err(ProviderError::Parse("unexpected API response".to_owned())),
        };
        let results = parsed
            .query
            .map(|q| q.search)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|hit| map_hit(hit, &lang))
            .take(limit)
            .collect();
        Ok(ProviderSearch {
            results,
            unapplied,
            notes: Vec::new(),
        })
    }
}

fn maxlag_retry(headers: &HeaderMap) -> Duration {
    headers
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(MAXLAG_RETRY, Duration::from_secs)
}

/// `^[a-z]{2,3}(-[a-z]+)?$`; anything else is English plus an unapplied Language filter.
fn valid_language(code: &str) -> bool {
    let (head, tail) = match code.split_once('-') {
        Some((head, tail)) => (head, Some(tail)),
        None => (code, None),
    };
    let lower = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase());
    (2..=3).contains(&head.len()) && lower(head) && tail.is_none_or(lower)
}

fn pick_language(f: &SearchFilters) -> (String, Vec<FilterKind>) {
    match f.language.as_deref() {
        None => (DEFAULT_LANG.to_owned(), Vec::new()),
        Some(code) if valid_language(code) => (code.to_owned(), Vec::new()),
        Some(_) => (DEFAULT_LANG.to_owned(), vec![FilterKind::Language]),
    }
}

fn map_hit(hit: Hit, lang: &str) -> Option<WebResult> {
    let title = hit.title.filter(|t| !t.trim().is_empty())?;
    let mut url = Url::parse(&format!("https://{lang}.wikipedia.org/wiki/")).ok()?;
    url.path_segments_mut()
        .ok()?
        .pop_if_empty()
        .push(&title.trim().replace(' ', "_"));
    make_result(
        url.as_str(),
        &title,
        &strip_html(hit.snippet.as_deref().unwrap_or_default()),
        None,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{header, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const BODY: &str = include_str!("../../../tests/fixtures/specialists/wikipedia.json");
    const MAXLAG: &str = include_str!("../../../tests/fixtures/specialists/wikipedia_maxlag.json");

    fn wiki(server: &MockServer, contact: Option<&str>) -> Wikipedia {
        Wikipedia::new(
            reqwest::Client::new(),
            server.uri(),
            contact.map(str::to_owned),
        )
    }

    async fn serve() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/w/api.php"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn disabled_without_contact() {
        let server = serve().await;
        for contact in [None, Some("   ")] {
            let found = wiki(&server, contact)
                .search_with("rust", 5, &SearchFilters::default())
                .await
                .unwrap();
            assert!(found.results.is_empty());
            assert_eq!(found.notes, [NOTE_NO_CONTACT]);
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn user_agent_has_contact() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(header("user-agent", "Furrowly/0.1 (me@example.com) bot"))
            .and(query_param("maxlag", "5"))
            .and(query_param("srsearch", "rust"))
            .and(query_param("list", "search"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        let found = wiki(&server, Some("me@example.com"))
            .search_with("rust", 5, &SearchFilters::default())
            .await
            .unwrap();
        assert_eq!(found.results.len(), 2);
        server.verify().await;
    }

    #[tokio::test]
    async fn language_picks_subdomain() {
        assert_eq!(
            "https://{lang}.wikipedia.org".replace("{lang}", "fr"),
            "https://fr.wikipedia.org"
        );
        for (code, ok) in [
            ("fr", true),
            ("zh-yue", true),
            ("ast", true),
            ("e", false),
            ("EN", false),
            ("en-", false),
            ("en_US", false),
            ("a.b", false),
        ] {
            assert_eq!(valid_language(code), ok, "{code}");
        }
        let server = serve().await;
        let f = SearchFilters {
            language: Some("fr".into()),
            ..SearchFilters::default()
        };
        let found = wiki(&server, Some("c"))
            .search_with("rust", 5, &f)
            .await
            .unwrap();
        assert!(found.unapplied.is_empty());
        assert_eq!(
            found.results[0].url.as_str(),
            "https://fr.wikipedia.org/wiki/Rust_(programming_language)"
        );
        let bad = SearchFilters {
            language: Some("../x".into()),
            ..SearchFilters::default()
        };
        let found = wiki(&server, Some("c"))
            .search_with("rust", 5, &bad)
            .await
            .unwrap();
        assert_eq!(found.unapplied, [FilterKind::Language]);
        assert!(
            found.results[0]
                .url
                .as_str()
                .starts_with("https://en.wikipedia.org/wiki/")
        );
    }

    #[tokio::test]
    async fn maxlag_is_rate_limited() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("srsearch", "default"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(MAXLAG, "application/json"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(query_param("srsearch", "header"))
            .respond_with(
                ResponseTemplate::new(503)
                    .insert_header("retry-after", "9")
                    .set_body_raw(MAXLAG, "application/json"),
            )
            .mount(&server)
            .await;
        let w = wiki(&server, Some("c"));
        let f = SearchFilters::default();
        assert!(matches!(
            w.search_with("default", 5, &f).await,
            Err(ProviderError::RateLimited { retry_after }) if retry_after == Duration::from_secs(5)
        ));
        assert!(matches!(
            w.search_with("header", 5, &f).await,
            Err(ProviderError::RateLimited { retry_after }) if retry_after == Duration::from_secs(9)
        ));
    }

    #[tokio::test]
    async fn snippet_html_stripped() {
        let server = serve().await;
        let found = wiki(&server, Some("c"))
            .search_with("rust", 5, &SearchFilters::default())
            .await
            .unwrap();
        assert_eq!(
            found.results[0].snippet,
            "Rust is a general-purpose language & more"
        );
        assert_eq!(found.results[0].title, "Rust (programming language)");
        assert_eq!(found.results[0].published, None);
        assert_eq!(
            found.results[1].url.as_str(),
            "https://en.wikipedia.org/wiki/C_&_Rust_interop%2FFFI"
        );
    }
}
