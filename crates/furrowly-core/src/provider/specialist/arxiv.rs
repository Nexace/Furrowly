//! arXiv specialist source (papers), Atom API parsed with `feed-rs`.
//!
//! Limits: one request every 3 s and a single connection at a time, all machines combined
//! (<https://info.arxiv.org/help/api/tou.html>). Metadata is CC0; results link the abstract
//! page and never claim arXiv's endorsement.

use std::sync::Arc;
use std::time::Duration;

use chrono::NaiveDate;
use reqwest::header::{ACCEPT, HeaderValue};

use super::{
    MAX_BODY, RateGate, clamp_limit, clean_text, date_window, empty_search, get_capped,
    make_result, note_limit, prepare_query,
};
use crate::filters::{FilterKind, SearchFilters};
use crate::provider::{ProviderError, ProviderSearch, WebResult, endpoint, today};

pub const DEFAULT_BASE: &str = "https://export.arxiv.org";
const MIN_INTERVAL: Duration = Duration::from_secs(3);
const MAX_AUTHORS: usize = 3;

pub struct Arxiv {
    client: reqwest::Client,
    base: String,
    gate: Arc<RateGate>,
}

impl Arxiv {
    pub fn new(client: reqwest::Client, base: impl Into<String>) -> Arxiv {
        Arxiv {
            client,
            base: base.into(),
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
        let (search_query, unapplied) = build_query(&query, f, today());
        let Some(search_query) = search_query else {
            return Ok(ProviderSearch {
                results: Vec::new(),
                unapplied,
                notes: Vec::new(),
            });
        };
        let mut url = endpoint(&self.base, "api/query")?;
        url.query_pairs_mut()
            .append_pair("search_query", &search_query)
            .append_pair("start", "0")
            .append_pair("max_results", &limit.to_string())
            .append_pair("sortBy", "relevance");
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
            .header(ACCEPT, HeaderValue::from_static("application/atom+xml"));
        let (_, _, body) = get_capped(rb, MAX_BODY).await?;
        parse_atom(&body, limit)
    }
}

/// `all:` per term, joined with `AND`, plus the `submittedDate` window. `None` for an empty query.
fn build_query(
    query: &str,
    f: &SearchFilters,
    today: NaiveDate,
) -> (Option<String>, Vec<FilterKind>) {
    let mut unapplied = Vec::new();
    if f.language.is_some() {
        unapplied.push(FilterKind::Language);
    }
    if f.country.is_some() {
        unapplied.push(FilterKind::Country);
    }
    // Quotes, parentheses and colons would let a term inject fields or grouping.
    let terms: Vec<String> = query
        .split_whitespace()
        .map(|term| term.replace(['"', '(', ')', ':'], ""))
        .filter(|term| !term.is_empty())
        .map(|term| format!("all:{term}"))
        .collect();
    if terms.is_empty() {
        return (None, unapplied);
    }
    let mut q = terms.join(" AND ");
    let (from, to) = date_window(f, today);
    if from.is_some() || to.is_some() {
        // arXiv's first submissions are from 1991.
        let from = from.unwrap_or(NaiveDate::from_ymd_opt(1991, 1, 1).unwrap_or(NaiveDate::MIN));
        let to = to.unwrap_or(today);
        q.push_str(&format!(
            " AND submittedDate:[{}0000 TO {}2359]",
            from.format("%Y%m%d"),
            to.format("%Y%m%d")
        ));
    }
    (Some(q), unapplied)
}

fn parse_atom(body: &[u8], limit: usize) -> Result<Vec<WebResult>, ProviderError> {
    let feed =
        feed_rs::parser::parse(body).map_err(|error| ProviderError::Parse(error.to_string()))?;
    Ok(feed
        .entries
        .into_iter()
        .filter_map(|entry| {
            let abs =
                abs_url(&entry.id).or_else(|| entry.links.iter().find_map(|l| abs_url(&l.href)))?;
            let title = entry.title.map(|t| t.content).unwrap_or_default();
            let summary = entry.summary.map(|t| t.content).unwrap_or_default();
            let names: Vec<String> = entry
                .authors
                .iter()
                .take(MAX_AUTHORS)
                .map(|a| clean_text(a.name.as_deref().unwrap_or_default(), 80))
                .filter(|n| !n.is_empty())
                .collect();
            let mut snippet = names.join(", ");
            if entry.authors.len() > MAX_AUTHORS {
                snippet.push_str(" et al.");
            }
            if !snippet.is_empty() {
                snippet.push_str(" — ");
            }
            snippet.push_str(&summary);
            let published = entry.published.map(|d| d.timestamp().as_second());
            make_result(&abs, &title, &snippet, published)
        })
        .take(limit)
        .collect())
}

/// `https://arxiv.org/abs/<id>` from any arXiv abs URL (version suffix kept, scheme forced).
fn abs_url(raw: &str) -> Option<String> {
    let (_, id) = raw.split_once("arxiv.org/abs/")?;
    let id = id.trim().trim_matches('/');
    let ok = !id.is_empty()
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'/' | b'-' | b'_'));
    ok.then(|| format!("https://arxiv.org/abs/{id}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const FEED: &str = include_str!("../../../tests/fixtures/specialists/arxiv.atom");
    const EMPTY: &str = include_str!("../../../tests/fixtures/specialists/arxiv_empty.atom");

    fn arxiv(server: &MockServer) -> Arxiv {
        Arxiv::new(reqwest::Client::new(), server.uri())
    }

    async fn serve(body: &str) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/api/query"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/atom+xml"))
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn maps_entries_to_abs_urls() {
        let server = serve(FEED).await;
        let found = arxiv(&server)
            .search_with("rust", 5, &SearchFilters::default())
            .await
            .unwrap();
        assert_eq!(found.results.len(), 2);
        let first = &found.results[0];
        assert_eq!(first.url.as_str(), "https://arxiv.org/abs/2401.01234v2");
        assert_eq!(first.title, "Ownership Types for Safe Systems Programming");
        assert_eq!(
            first.snippet,
            "Ada Lovelace, Grace Hopper, Alan Turing et al. — We study ownership types in Rust and show that they prevent data races."
        );
        assert_eq!(first.published, Some(1_704_187_800));
        assert_eq!(found.results[1].snippet, "Barbara Liskov — Short summary.");
        assert!(found.unapplied.is_empty());
        let request = &server.received_requests().await.unwrap()[0];
        let query = request.url.query().unwrap();
        assert!(query.contains("max_results=5") && query.contains("sortBy=relevance"));
    }

    #[tokio::test]
    async fn date_range_in_query() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param(
                "search_query",
                "all:rust AND submittedDate:[202601010000 TO 202602012359]",
            ))
            .respond_with(ResponseTemplate::new(200).set_body_raw(EMPTY, "application/atom+xml"))
            .expect(1)
            .mount(&server)
            .await;
        let f = SearchFilters {
            date_from: NaiveDate::from_ymd_opt(2026, 1, 1),
            date_to: NaiveDate::from_ymd_opt(2026, 2, 1),
            ..SearchFilters::default()
        };
        arxiv(&server).search_with("rust", 5, &f).await.unwrap();
        server.verify().await;
    }

    #[tokio::test]
    async fn empty_feed_is_empty_ok() {
        let server = serve(EMPTY).await;
        let found = arxiv(&server)
            .search_with("nothing", 5, &SearchFilters::default())
            .await
            .unwrap();
        assert!(found.results.is_empty());
    }

    #[tokio::test]
    async fn unapplied_language() {
        let server = serve(EMPTY).await;
        let f = SearchFilters {
            language: Some("fr".into()),
            country: Some("fr".into()),
            ..SearchFilters::default()
        };
        let found = arxiv(&server).search_with("rust", 5, &f).await.unwrap();
        assert_eq!(found.unapplied, [FilterKind::Language, FilterKind::Country]);
    }

    #[test]
    fn multi_term_query_and_junk_url() {
        let (q, _) = build_query("rust  async", &SearchFilters::default(), today());
        assert_eq!(q.as_deref(), Some("all:rust AND all:async"));
        assert_eq!(
            build_query("  ", &SearchFilters::default(), today()).0,
            None
        );
        assert_eq!(abs_url("http://evil.test/x"), None);
        assert_eq!(
            abs_url("http://arxiv.org/abs/hep-th/9901001v1").as_deref(),
            Some("https://arxiv.org/abs/hep-th/9901001v1")
        );
    }

    #[tokio::test]
    async fn hostile_query_stays_in_one_param_and_limit_clamps() {
        use super::super::test_util::{HOSTILE, names, pairs, value};
        let server = serve(EMPTY).await;
        let f = SearchFilters::default();
        arxiv(&server).search_with(HOSTILE, 999, &f).await.unwrap();
        arxiv(&server).search_with("x", 0, &f).await.unwrap();
        arxiv(&server).search_with("  ", 5, &f).await.unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        let first = pairs(&requests[0]);
        assert_eq!(
            names(&first),
            ["search_query", "start", "max_results", "sortBy"]
        );
        assert_eq!(value(&first, "search_query"), "all:a&b=c#d AND all:é");
        assert_eq!(value(&first, "max_results"), "50");
        assert_eq!(value(&pairs(&requests[1]), "max_results"), "1");
    }

    #[test]
    fn field_injection_stripped_from_terms() {
        let (q, _) = build_query(
            "foo\" OR all:bar (x):y \"\" ()",
            &SearchFilters::default(),
            today(),
        );
        assert_eq!(
            q.as_deref(),
            Some("all:foo AND all:OR AND all:allbar AND all:xy")
        );
        assert_eq!(
            build_query("\"():", &SearchFilters::default(), today()).0,
            None
        );
    }
}
