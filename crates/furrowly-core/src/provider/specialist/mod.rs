//! Specialist sources (arXiv, OpenAlex, GitHub, Hacker News, Wikipedia, Stack Exchange):
//! queried beside the provider chain, never as fallbacks. This module holds what every
//! adapter shares: the source names, the response reader, text cleanup and result merging.

// The shared helpers below are used by the adapters added in the following commits.
#![allow(dead_code)]

pub mod arxiv;
pub mod gate;
pub mod github;
pub mod hackernews;
pub mod openalex;
pub mod wikipedia;

use std::collections::HashSet;
use std::time::Duration;

use chrono::NaiveDate;
use reqwest::StatusCode;
use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};

pub use gate::{GatePermit, RateGate};

use super::{ProviderError, WebResult, retry_after, web_result};
use crate::filters::{Category, SearchFilters};
use crate::research::sanitize;
use crate::urlnorm;

/// Largest response any adapter reads.
pub(crate) const MAX_BODY: usize = 2 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const TITLE_MAX: usize = 300;
pub(crate) const SNIPPET_MAX: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceName {
    Arxiv,
    Openalex,
    Github,
    Hackernews,
    Wikipedia,
    Stackexchange,
}

impl SourceName {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceName::Arxiv => "arxiv",
            SourceName::Openalex => "openalex",
            SourceName::Github => "github",
            SourceName::Hackernews => "hackernews",
            SourceName::Wikipedia => "wikipedia",
            SourceName::Stackexchange => "stackexchange",
        }
    }
}

/// The specialists a category selects (`wikipedia` is reachable only through `sources`).
pub fn for_category(c: Category) -> &'static [SourceName] {
    match c {
        Category::Papers => &[SourceName::Arxiv, SourceName::Openalex],
        Category::Code => &[SourceName::Github, SourceName::Stackexchange],
        Category::News => &[SourceName::Hackernews],
        Category::General => &[],
    }
}

fn network(error: reqwest::Error) -> ProviderError {
    // Without the URL: it may carry an API key.
    ProviderError::Network(error.without_url().to_string())
}

/// Sends the request (10 s timeout) and reads at most `max_bytes` of the body. Any status
/// is returned; adapters that read rate-limit headers or error bodies use this directly.
pub(crate) async fn get_capped_raw(
    rb: reqwest::RequestBuilder,
    max_bytes: usize,
) -> Result<(StatusCode, HeaderMap, Vec<u8>), ProviderError> {
    let mut resp = rb.timeout(TIMEOUT).send().await.map_err(network)?;
    let status = resp.status();
    let headers = resp.headers().clone();
    let too_large = || ProviderError::Parse("response too large".to_owned());
    if resp.content_length().is_some_and(|n| n > max_bytes as u64) {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(network)? {
        if body.len() + chunk.len() > max_bytes {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok((status, headers, body))
}

/// [`get_capped_raw`] plus status handling: 429/503 become `RateLimited` (from
/// `Retry-After`, default 60 s), other non-2xx become `Http`.
pub(crate) async fn get_capped(
    rb: reqwest::RequestBuilder,
    max_bytes: usize,
) -> Result<(StatusCode, HeaderMap, Vec<u8>), ProviderError> {
    let (status, headers, body) = get_capped_raw(rb, max_bytes).await?;
    status_error(status, &headers)?;
    Ok((status, headers, body))
}

pub(crate) fn status_error(status: StatusCode, headers: &HeaderMap) -> Result<(), ProviderError> {
    match status.as_u16() {
        200..=299 => Ok(()),
        429 | 503 => Err(ProviderError::RateLimited {
            retry_after: retry_after(headers),
        }),
        code => Err(ProviderError::Http(code)),
    }
}

/// Parses a JSON body, mapping failures to a `Parse` error that carries no page text.
pub(crate) fn parse_json<'a, T: Deserialize<'a>>(body: &'a [u8]) -> Result<T, ProviderError> {
    serde_json::from_slice(body).map_err(|error| ProviderError::Parse(error.to_string()))
}

/// Sanitized text with whitespace collapsed, cut to `max` characters.
pub(crate) fn clean_text(s: &str, max: usize) -> String {
    let mut out = String::new();
    for word in sanitize(s).split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
        if out.chars().count() >= max {
            break;
        }
    }
    out.chars().take(max).collect()
}

/// One result with a sanitized, length-capped title and snippet; `None` unless the URL is http(s).
pub(crate) fn make_result(
    url: &str,
    title: &str,
    snippet: &str,
    published: Option<i64>,
) -> Option<WebResult> {
    let mut result = web_result(
        url,
        clean_text(title, TITLE_MAX),
        clean_text(snippet, SNIPPET_MAX),
    )?;
    result.published = published;
    Some(result)
}

/// The inclusive date window a filter set asks for; `recency_days` counts back from `today`.
pub(crate) fn date_window(
    f: &SearchFilters,
    today: NaiveDate,
) -> (Option<NaiveDate>, Option<NaiveDate>) {
    match f.recency_days {
        Some(days) => (Some(today - chrono::Duration::days(i64::from(days))), None),
        None => (f.date_from, f.date_to),
    }
}

/// Start-of-day / end-of-day Unix seconds (UTC) for a date.
pub(crate) fn day_start(d: NaiveDate) -> i64 {
    d.and_hms_opt(0, 0, 0)
        .map_or(0, |t| t.and_utc().timestamp())
}

pub(crate) fn day_end(d: NaiveDate) -> i64 {
    d.and_hms_opt(23, 59, 59)
        .map_or(0, |t| t.and_utc().timestamp())
}

pub(crate) fn clamp_limit(limit: usize) -> usize {
    limit.clamp(1, 50)
}

/// Decodes the entities that show up in API snippets; unknown ones are left as written.
fn decode_entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        _ => {
            let digits = name.strip_prefix('#')?;
            let code = match digits.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => digits.parse().ok()?,
            };
            char::from_u32(code)
        }
    }
}

/// Removes tags, decodes entities and collapses whitespace (Wikipedia and Stack Exchange snippets).
pub fn strip_html(s: &str) -> String {
    let mut text = String::with_capacity(s.len());
    let mut in_tag = false;
    for c in s.chars() {
        match c {
            '<' => in_tag = true,
            '>' if in_tag => {
                in_tag = false;
                text.push(' ');
            }
            _ if !in_tag => text.push(c),
            _ => {}
        }
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let decoded = rest
            .find(';')
            .filter(|&end| end <= 10)
            .and_then(|end| decode_entity(&rest[1..end]).map(|c| (c, end)));
        match decoded {
            Some((c, end)) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    sanitize(&out)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Round-robin over the lists (first list first), one result per canonical URL, at most `limit`.
pub fn interleave(lists: Vec<Vec<WebResult>>, limit: usize) -> Vec<WebResult> {
    let mut iters: Vec<_> = lists.into_iter().map(Vec::into_iter).collect();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    while out.len() < limit {
        let mut any = false;
        for iter in &mut iters {
            if out.len() >= limit {
                break;
            }
            if let Some(result) = iter.next() {
                any = true;
                let key = urlnorm::canonicalize(result.url.as_str())
                    .map_or_else(|_| result.url.to_string(), |u| u.to_string());
                if seen.insert(key) {
                    out.push(result);
                }
            }
        }
        if !any {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn web(url: &str) -> WebResult {
        make_result(url, "t", "s", None).unwrap()
    }

    #[test]
    fn interleave_round_robin_dedupe() {
        let a = vec![web("https://a.test/1"), web("https://a.test/2")];
        let b = vec![
            web("https://A.test/1?utm_source=x#frag"),
            web("https://b.test/1"),
        ];
        let c = vec![web("https://c.test/1")];
        let urls: Vec<String> = interleave(vec![a, b, c], 10)
            .iter()
            .map(|r| r.url.to_string())
            .collect();
        assert_eq!(
            urls,
            [
                "https://a.test/1",
                "https://c.test/1",
                "https://a.test/2",
                "https://b.test/1"
            ]
        );
        let limited = interleave(
            vec![vec![web("https://a.test/1"), web("https://a.test/2")]],
            1,
        );
        assert_eq!(limited.len(), 1);
    }

    #[test]
    fn strip_html_decodes() {
        assert_eq!(
            strip_html("<span class=\"searchmatch\">Rust</span> &amp; C"),
            "Rust & C"
        );
        assert_eq!(
            strip_html("a&#39;b &#x41; &bogus; &lt;b&gt;"),
            "a'b A &bogus; <b>"
        );
    }

    #[test]
    fn category_mapping() {
        assert_eq!(
            for_category(Category::Papers),
            [SourceName::Arxiv, SourceName::Openalex]
        );
        assert_eq!(
            for_category(Category::Code),
            [SourceName::Github, SourceName::Stackexchange]
        );
        assert_eq!(for_category(Category::News), [SourceName::Hackernews]);
        assert!(for_category(Category::General).is_empty());
    }

    #[test]
    fn clean_text_caps_and_sanitizes() {
        assert_eq!(clean_text("a\u{202e}b \n\t c", 10), "ab c");
        assert_eq!(clean_text(&"x ".repeat(400), 300).chars().count(), 300);
    }

    #[tokio::test]
    async fn get_capped_maps_statuses_and_size() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(wiremock::matchers::path("/big"))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![b'x'; 2048]))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(wiremock::matchers::path("/limited"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "7"))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(wiremock::matchers::path("/boom"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let client = reqwest::Client::new();
        let get = |p: &str| client.get(format!("{}{p}", server.uri()));
        assert!(matches!(
            get_capped(get("/big"), 1024).await,
            Err(ProviderError::Parse(_))
        ));
        assert_eq!(get_capped(get("/big"), 4096).await.unwrap().2.len(), 2048);
        assert!(matches!(
            get_capped(get("/limited"), 1024).await,
            Err(ProviderError::RateLimited { retry_after }) if retry_after == Duration::from_secs(7)
        ));
        assert!(matches!(
            get_capped(get("/boom"), 1024).await,
            Err(ProviderError::Http(500))
        ));
    }
}
