//! OpenAlex specialist source (papers), `works` search.
//!
//! Limits: 10 requests/s without a key, 30 with a free key, and a daily budget about ten
//! times larger with a key; keyless callers cannot page past page 1. The gate spaces
//! requests 200 ms apart. <https://help.openalex.org/how-to-use-the-api/rate-limits-and-authentication>
//!
//! The optional API key goes in the `api_key` query parameter and is never logged or put in
//! an error (network errors are stripped of their URL).

use std::sync::Arc;
use std::time::Duration;

use chrono::NaiveDate;
use reqwest::header::{ACCEPT, HeaderValue};
use serde::Deserialize;

use super::{
    MAX_BODY, RateGate, clamp_limit, clean_text, date_window, empty_search, get_capped,
    make_result, note_limit, parse_json, prepare_query,
};
use crate::filters::{FilterKind, SearchFilters};
use crate::provider::{ProviderError, ProviderSearch, WebResult, endpoint, parse_date, today};

pub const DEFAULT_BASE: &str = "https://api.openalex.org";
const MIN_INTERVAL: Duration = Duration::from_millis(200);
const MAX_AUTHORS: usize = 3;
const ABSTRACT_MAX: usize = 300;

pub struct Openalex {
    client: reqwest::Client,
    base: String,
    api_key: Option<String>,
    gate: Arc<RateGate>,
}

#[derive(Deserialize)]
struct Response {
    /// Parsed per work, so one odd entry cannot fail the response.
    #[serde(default)]
    results: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct Work {
    id: Option<String>,
    doi: Option<String>,
    display_name: Option<String>,
    publication_year: Option<i32>,
    publication_date: Option<String>,
    primary_location: Option<Location>,
    #[serde(default)]
    authorships: Vec<Authorship>,
    /// Kept loose: word -> positions, with bad entries skipped when it is read.
    abstract_inverted_index: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Location {
    landing_page_url: Option<String>,
}

#[derive(Deserialize)]
struct Authorship {
    author: Option<Author>,
}

#[derive(Deserialize)]
struct Author {
    display_name: Option<String>,
}

impl Openalex {
    pub fn new(
        client: reqwest::Client,
        base: impl Into<String>,
        api_key: Option<String>,
    ) -> Openalex {
        Openalex {
            client,
            base: base.into(),
            api_key: api_key.filter(|key| !key.is_empty()),
            gate: Arc::new(RateGate::new(MIN_INTERVAL, None)),
        }
    }

    pub async fn search_with(
        &self,
        query: &str,
        limit: usize,
        f: &SearchFilters,
    ) -> Result<ProviderSearch, ProviderError> {
        let Some(query) = prepare_query(query) else {
            return Ok(empty_search());
        };
        let limit = clamp_limit(limit);
        let (filter, unapplied) = build_filter(f, today());
        let mut url = endpoint(&self.base, "works")?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs
                .append_pair("search", &query)
                .append_pair("per_page", &limit.to_string());
            if !filter.is_empty() {
                pairs.append_pair("filter", &filter);
            }
            if let Some(key) = &self.api_key {
                pairs.append_pair("api_key", key);
            }
        }
        let _permit = self.gate.acquire_within(super::MAX_GATE_WAIT).await?;
        let results = note_limit(&self.gate, self.fetch(url, limit).await)?;
        Ok(ProviderSearch {
            results,
            unapplied,
            notes: Vec::new(),
        })
    }

    async fn fetch(&self, url: url::Url, limit: usize) -> Result<Vec<WebResult>, ProviderError> {
        let rb = self
            .client
            .get(url)
            .header(ACCEPT, HeaderValue::from_static("application/json"));
        let (_, _, body) = get_capped(rb, MAX_BODY).await?;
        let parsed: Response = parse_json(&body)?;
        Ok(parsed
            .results
            .into_iter()
            .filter_map(|value| serde_json::from_value::<Work>(value).ok())
            .filter_map(map_work)
            .take(limit)
            .collect())
    }
}

/// The comma-joined `filter` value and the filters OpenAlex cannot apply.
fn build_filter(f: &SearchFilters, today: NaiveDate) -> (String, Vec<FilterKind>) {
    let mut parts = Vec::new();
    let mut unapplied = Vec::new();
    let (from, to) = date_window(f, today);
    if let Some(from) = from {
        parts.push(format!("from_publication_date:{from}"));
    }
    if let Some(to) = to {
        parts.push(format!("to_publication_date:{to}"));
    }
    if let Some(language) = &f.language {
        let ok =
            (2..=3).contains(&language.len()) && language.bytes().all(|b| b.is_ascii_lowercase());
        if ok {
            parts.push(format!("language:{language}"));
        } else {
            unapplied.push(FilterKind::Language);
        }
    }
    if f.country.is_some() {
        unapplied.push(FilterKind::Country);
    }
    (parts.join(","), unapplied)
}

/// Words placed by position; gaps and malformed entries (non-integer, negative) are skipped.
fn rebuild_abstract(index: &serde_json::Value) -> String {
    let Some(index) = index.as_object() else {
        return String::new();
    };
    let mut placed: Vec<(u64, &str)> = index
        .iter()
        .filter_map(|(word, positions)| Some((word.as_str(), positions.as_array()?)))
        .flat_map(|(word, positions)| {
            positions
                .iter()
                .filter_map(serde_json::Value::as_u64)
                .map(move |p| (p, word))
        })
        .collect();
    placed.sort_unstable();
    // Expand only up to the size the snippet will keep: a single huge word or many positions
    // must not materialize a multi-gigabyte string before `map_work` truncates it.
    let mut out = String::new();
    let mut chars = 0usize;
    for (_, word) in placed {
        if chars >= ABSTRACT_MAX {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
            chars += 1;
            if chars >= ABSTRACT_MAX {
                break;
            }
        }
        for c in word.chars() {
            if chars >= ABSTRACT_MAX {
                break;
            }
            out.push(c);
            chars += 1;
        }
    }
    out
}

fn map_work(work: Work) -> Option<WebResult> {
    let candidates = [
        work.doi.clone(),
        work.primary_location
            .as_ref()
            .and_then(|l| l.landing_page_url.clone()),
        work.id.clone(),
    ];
    let names: Vec<String> = work
        .authorships
        .iter()
        .filter_map(|a| a.author.as_ref()?.display_name.as_deref())
        .take(MAX_AUTHORS)
        .map(|n| clean_text(n, 80))
        .collect();
    let mut snippet = names.join(", ");
    if work.authorships.len() > MAX_AUTHORS {
        snippet.push_str(" et al.");
    }
    if let Some(year) = work.publication_year {
        if !snippet.is_empty() {
            snippet.push(' ');
        }
        snippet.push_str(&format!("({year})"));
    }
    let abstract_text = work
        .abstract_inverted_index
        .as_ref()
        .map(rebuild_abstract)
        .map(|text| clean_text(&text, ABSTRACT_MAX))
        .unwrap_or_default();
    if !abstract_text.is_empty() {
        if !snippet.is_empty() {
            snippet.push_str(" — ");
        }
        snippet.push_str(&abstract_text);
    }
    let published = work.publication_date.as_deref().and_then(parse_date);
    // The first of DOI, landing page, id that is a usable http(s) URL.
    candidates.iter().flatten().find_map(|url| {
        make_result(
            url,
            work.display_name.as_deref().unwrap_or_default(),
            &snippet,
            published,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const BODY: &str = include_str!("../../../tests/fixtures/specialists/openalex.json");

    fn openalex(server: &MockServer, key: Option<&str>) -> Openalex {
        Openalex::new(reqwest::Client::new(), server.uri(), key.map(str::to_owned))
    }

    async fn serve() -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/works"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn abstract_rebuilt_from_inverted_index() {
        let server = serve().await;
        let found = openalex(&server, None)
            .search_with("rust", 5, &SearchFilters::default())
            .await
            .unwrap();
        assert_eq!(
            found.results[0].snippet,
            "Ann One, Bob Two, Cy Three et al. (2021) — Rust makes concurrency safe. Rust fast"
        );
        assert_eq!(found.results[0].title, "Fearless Concurrency in Rust");
        assert_eq!(found.results[0].published, Some(1_620_086_400));
        assert_eq!(found.results[1].snippet, "(2020)");
    }

    #[tokio::test]
    async fn doi_preferred() {
        let server = serve().await;
        let found = openalex(&server, None)
            .search_with("rust", 5, &SearchFilters::default())
            .await
            .unwrap();
        let urls: Vec<&str> = found.results.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://doi.org/10.1000/rust.1",
                "https://example.org/landing/2",
                "https://openalex.org/W3333"
            ]
        );
    }

    #[tokio::test]
    async fn filters_joined_with_commas() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param(
                "filter",
                "from_publication_date:2026-01-01,to_publication_date:2026-02-01,language:en",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        let f = SearchFilters {
            date_from: NaiveDate::from_ymd_opt(2026, 1, 1),
            date_to: NaiveDate::from_ymd_opt(2026, 2, 1),
            language: Some("en".into()),
            country: Some("de".into()),
            ..SearchFilters::default()
        };
        let found = openalex(&server, None)
            .search_with("rust", 5, &f)
            .await
            .unwrap();
        assert_eq!(found.unapplied, [FilterKind::Country]);
        server.verify().await;
    }

    #[tokio::test]
    async fn key_sent_only_when_set() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("api_key", "secret-key"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(query_param_is_missing("api_key"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        let f = SearchFilters::default();
        openalex(&server, Some("secret-key"))
            .search_with("a", 5, &f)
            .await
            .unwrap();
        openalex(&server, None)
            .search_with("a", 5, &f)
            .await
            .unwrap();
        server.verify().await;
    }

    #[tokio::test]
    async fn errors_never_contain_the_key() {
        // A dead port: the reqwest error text normally includes the URL, key and all.
        let dead = Openalex::new(
            reqwest::Client::new(),
            "http://127.0.0.1:1",
            Some("secret-key".into()),
        );
        let error = dead
            .search_with("a", 5, &SearchFilters::default())
            .await
            .unwrap_err();
        assert!(!format!("{error:?} {error}").contains("secret-key"));
    }

    #[tokio::test]
    async fn hostile_query_stays_in_one_param_and_limit_clamps() {
        use super::super::test_util::{HOSTILE, names, pairs, value};
        let server = serve().await;
        let f = SearchFilters::default();
        openalex(&server, None)
            .search_with(HOSTILE, 999, &f)
            .await
            .unwrap();
        openalex(&server, None)
            .search_with("x", 0, &f)
            .await
            .unwrap();
        openalex(&server, None)
            .search_with(" ", 5, &f)
            .await
            .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        let first = pairs(&requests[0]);
        assert_eq!(names(&first), ["search", "per_page"]);
        assert_eq!(value(&first, "search"), HOSTILE);
        assert_eq!(value(&first, "per_page"), "50");
        assert_eq!(value(&pairs(&requests[1]), "per_page"), "1");
    }

    #[tokio::test]
    async fn odd_entries_do_not_fail_the_response() {
        let body = r#"{"results": [
            {"id": "https://openalex.org/W1", "doi": "not a url",
             "primary_location": {"landing_page_url": "https://example.org/ok"},
             "display_name": "Odd positions",
             "abstract_inverted_index": {"a": [0, -1, "x", 1.5, null], "b": "oops", "c": [2]}},
            {"id": 12, "display_name": 5},
            "junk",
            {"id": "ftp://x", "doi": "mailto:a@b", "display_name": "No usable URL",
             "primary_location": {"landing_page_url": "javascript:1"}},
            {"id": "https://openalex.org/W9", "display_name": "Fine", "abstract_inverted_index": "str"}
        ]}"#;
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(&server)
            .await;
        let found = openalex(&server, None)
            .search_with("x", 5, &SearchFilters::default())
            .await
            .unwrap();
        let urls: Vec<&str> = found.results.iter().map(|r| r.url.as_str()).collect();
        assert_eq!(urls, ["https://example.org/ok", "https://openalex.org/W9"]);
        assert_eq!(found.results[0].snippet, "a c");
    }
}
