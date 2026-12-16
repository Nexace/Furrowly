//! Specialist sources (arXiv, OpenAlex, GitHub, Hacker News, Wikipedia, Stack Exchange):
//! queried beside the provider chain, never as fallbacks. This module holds what every
//! adapter shares: the source names, the response reader, text cleanup and result merging.

pub mod arxiv;
pub mod gate;
pub mod github;
pub mod hackernews;
pub mod openalex;
pub mod stackexchange;
pub mod wikipedia;

use std::collections::HashSet;
use std::time::Duration;

use chrono::NaiveDate;
use reqwest::StatusCode;
use reqwest::header::{HeaderMap, RETRY_AFTER};
use serde::{Deserialize, Serialize};

pub use gate::{GatePermit, RateGate};

use super::{ProviderError, ProviderSearch, WebResult, web_result};
use crate::config::SpecialistsConfig;
use crate::fetch::parse_retry_after;
use crate::filters::{Category, SearchFilters};
use crate::research::sanitize;
use crate::urlnorm;

/// The longest a search waits for a specialist's gate; a longer wait is `RateLimited`.
pub(crate) const MAX_GATE_WAIT: Duration = Duration::from_secs(2);
/// Largest response any adapter reads.
pub(crate) const MAX_BODY: usize = 2 * 1024 * 1024;
const TIMEOUT: Duration = Duration::from_secs(10);
/// No specialist may park its gate longer than this, whatever a header claims.
pub(crate) const MAX_RETRY: Duration = Duration::from_secs(3600);
const DEFAULT_RETRY: Duration = Duration::from_secs(60);
/// Longest query any adapter sends, in characters.
pub(crate) const MAX_QUERY_CHARS: usize = 256;
pub(crate) const TITLE_MAX: usize = 300;
pub(crate) const SNIPPET_MAX: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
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

/// `Retry-After` as seconds or an HTTP-date, `default` when absent or unreadable, at most [`MAX_RETRY`].
pub(crate) fn retry_delay(headers: &HeaderMap, default: Duration) -> Duration {
    headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(parse_retry_after)
        .unwrap_or(default)
        .min(MAX_RETRY)
}

/// Parks the gate for a rate-limit error, so the next request waits it out too.
pub(crate) fn note_limit<T>(
    gate: &RateGate,
    result: Result<T, ProviderError>,
) -> Result<T, ProviderError> {
    if let Err(ProviderError::RateLimited { retry_after }) = &result {
        gate.back_off((*retry_after).min(MAX_RETRY));
    }
    result
}

/// A client for the specialist APIs: fixed public hosts, so no redirects are followed (a
/// 3xx is an error) and no proxy from the environment is used, 10 s timeout, `Furrowly/0.1`
/// agent.
pub fn specialist_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent("Furrowly/0.1")
        .timeout(TIMEOUT)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        // Only fails when the TLS backend cannot initialise (`Client::default()` would panic too,
        // and would read proxy variables).
        .expect("TLS backend initialises")
}

/// The query as every adapter sends it: trimmed, at most [`MAX_QUERY_CHARS`] characters
/// (cut on a char boundary); `None` when nothing is left, which means no request at all.
pub(crate) fn prepare_query(query: &str) -> Option<String> {
    let query = query.trim();
    (!query.is_empty()).then(|| query.chars().take(MAX_QUERY_CHARS).collect())
}

pub(crate) fn empty_search() -> ProviderSearch {
    ProviderSearch {
        results: Vec::new(),
        unapplied: Vec::new(),
        notes: Vec::new(),
    }
}

pub(crate) fn status_error(status: StatusCode, headers: &HeaderMap) -> Result<(), ProviderError> {
    match status.as_u16() {
        200..=299 => Ok(()),
        429 | 503 => Err(ProviderError::RateLimited {
            retry_after: retry_delay(headers, DEFAULT_RETRY),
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

/// One configured specialist source. Built once per engine, so each adapter's rate gate
/// holds across calls.
pub enum Specialist {
    Arxiv(arxiv::Arxiv),
    Openalex(openalex::Openalex),
    Github(github::Github),
    Hackernews(hackernews::Hackernews),
    Wikipedia(wikipedia::Wikipedia),
    Stackexchange(stackexchange::Stackexchange),
}

impl Specialist {
    pub fn name(&self) -> SourceName {
        match self {
            Specialist::Arxiv(_) => SourceName::Arxiv,
            Specialist::Openalex(_) => SourceName::Openalex,
            Specialist::Github(_) => SourceName::Github,
            Specialist::Hackernews(_) => SourceName::Hackernews,
            Specialist::Wikipedia(_) => SourceName::Wikipedia,
            Specialist::Stackexchange(_) => SourceName::Stackexchange,
        }
    }

    pub async fn search_with(
        &self,
        query: &str,
        limit: usize,
        f: &SearchFilters,
    ) -> Result<ProviderSearch, ProviderError> {
        match self {
            Specialist::Arxiv(s) => s.search_with(query, limit, f).await,
            Specialist::Openalex(s) => s.search_with(query, limit, f).await,
            Specialist::Github(s) => s.search_with(query, limit, f).await,
            Specialist::Hackernews(s) => s.search_with(query, limit, f).await,
            Specialist::Wikipedia(s) => s.search_with(query, limit, f).await,
            Specialist::Stackexchange(s) => s.search_with(query, limit, f).await,
        }
    }
}

/// The sources `[specialists]` leaves on (none when `enabled = false`), each on its own gate.
/// `[specialists].bases` overrides an endpoint; the keys come from the secrets file and
/// `specialists.stackexchange_key` and appear in no log or notice.
pub fn build(
    cfg: &SpecialistsConfig,
    github_token: Option<String>,
    openalex_key: Option<String>,
) -> Vec<Specialist> {
    if !cfg.enabled {
        return Vec::new();
    }
    let client = specialist_client();
    let base = |name: SourceName, default: &str| {
        cfg.bases
            .get(name.as_str())
            .map_or_else(|| default.to_owned(), Clone::clone)
    };
    let mut out = Vec::new();
    if cfg.arxiv {
        let b = base(SourceName::Arxiv, arxiv::DEFAULT_BASE);
        out.push(Specialist::Arxiv(arxiv::Arxiv::new(client.clone(), b)));
    }
    if cfg.openalex {
        let b = base(SourceName::Openalex, openalex::DEFAULT_BASE);
        let s = openalex::Openalex::new(client.clone(), b, openalex_key);
        out.push(Specialist::Openalex(s));
    }
    if cfg.github {
        let b = base(SourceName::Github, github::DEFAULT_BASE);
        let s = github::Github::new(client.clone(), b, github_token);
        out.push(Specialist::Github(s));
    }
    if cfg.hackernews {
        let b = base(SourceName::Hackernews, hackernews::DEFAULT_BASE);
        out.push(Specialist::Hackernews(hackernews::Hackernews::new(
            client.clone(),
            b,
        )));
    }
    if cfg.wikipedia {
        let b = base(SourceName::Wikipedia, wikipedia::DEFAULT_BASE);
        let s = wikipedia::Wikipedia::new(client.clone(), b, cfg.contact.clone());
        out.push(Specialist::Wikipedia(s));
    }
    if cfg.stackexchange {
        let b = base(SourceName::Stackexchange, stackexchange::DEFAULT_BASE);
        let s = stackexchange::Stackexchange::new(client, b, cfg.stackexchange_key.clone());
        out.push(Specialist::Stackexchange(s));
    }
    out
}

#[cfg(test)]
pub(crate) mod test_util {
    /// The query pairs of a received request, decoded, in order.
    pub fn pairs(req: &wiremock::Request) -> Vec<(String, String)> {
        req.url
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }

    pub fn names(pairs: &[(String, String)]) -> Vec<&str> {
        pairs.iter().map(|(k, _)| k.as_str()).collect()
    }

    pub fn value<'a>(pairs: &'a [(String, String)], key: &str) -> &'a str {
        pairs
            .iter()
            .find(|(k, _)| k == key)
            .map_or("", |(_, v)| v.as_str())
    }

    /// A query full of URL syntax: it must stay inside one parameter.
    pub const HOSTILE: &str = "a&b=c#d é";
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

    #[test]
    fn retry_delay_reads_seconds_and_dates_and_clamps() {
        let with = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert(RETRY_AFTER, value.parse().unwrap());
            headers
        };
        let default = Duration::from_secs(60);
        assert_eq!(retry_delay(&with("7"), default), Duration::from_secs(7));
        assert_eq!(
            retry_delay(&with(&u64::MAX.to_string()), default),
            MAX_RETRY
        );
        assert_eq!(retry_delay(&with("soon"), default), default);
        assert_eq!(retry_delay(&HeaderMap::new(), default), default);
        let at = httpdate::fmt_http_date(std::time::SystemTime::now() + Duration::from_secs(120));
        let d = retry_delay(&with(&at), default);
        assert!((110..=120).contains(&d.as_secs()), "{d:?}");
        let far = httpdate::fmt_http_date(
            std::time::SystemTime::now() + Duration::from_secs(10 * 24 * 3600),
        );
        assert_eq!(retry_delay(&with(&far), default), MAX_RETRY);
        assert_eq!(
            retry_delay(&with("Thu, 01 Jan 1970 00:00:01 GMT"), default),
            Duration::ZERO
        );
    }

    #[tokio::test(start_paused = true)]
    async fn rate_limit_parks_the_gate() {
        let gate = RateGate::new(Duration::from_secs(1), None);
        let start = tokio::time::Instant::now();
        drop(gate.acquire().await.unwrap());
        let limited: Result<(), _> = Err(ProviderError::RateLimited {
            retry_after: Duration::from_secs(20),
        });
        assert!(note_limit(&gate, limited).is_err());
        drop(gate.acquire().await.unwrap());
        assert_eq!(start.elapsed().as_secs(), 20);
        // Other errors and successes leave the gate alone; huge values are clamped.
        assert!(note_limit(&gate, Err::<(), _>(ProviderError::Http(500))).is_err());
        let huge: Result<(), _> = Err(ProviderError::RateLimited {
            retry_after: Duration::from_secs(u64::MAX / 4),
        });
        let _ = note_limit(&gate, huge);
        drop(gate.acquire().await.unwrap());
        assert_eq!(start.elapsed().as_secs(), 20 + 3600);
    }

    #[test]
    fn prepare_query_trims_and_cuts_on_a_char_boundary() {
        assert_eq!(prepare_query("   \n\t "), None);
        assert_eq!(prepare_query("  rust  ").as_deref(), Some("rust"));
        let long = "é".repeat(MAX_QUERY_CHARS + 50);
        let cut = prepare_query(&long).unwrap();
        assert_eq!(cut.chars().count(), MAX_QUERY_CHARS);
        assert!(cut.chars().all(|c| c == 'é'));
    }

    #[test]
    fn limit_clamps() {
        assert_eq!(
            (clamp_limit(0), clamp_limit(7), clamp_limit(999)),
            (1, 7, 50)
        );
    }

    #[tokio::test]
    async fn redirects_are_not_followed() {
        let target = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&target)
            .await;
        let origin = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(302).insert_header("location", target.uri().as_str()),
            )
            .mount(&origin)
            .await;
        let client = specialist_client();
        assert!(matches!(
            get_capped(client.get(origin.uri()), 1024).await,
            Err(ProviderError::Http(302))
        ));
        assert!(target.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn streamed_body_without_length_is_capped() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let mut buf = [0u8; 1024];
            let _ = socket.read(&mut buf).await;
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n")
                .await;
            let chunk = vec![b'x'; 64 * 1024];
            // 3 MiB in total; the reader must stop at 2 MiB (writes fail once it hangs up).
            for _ in 0..48 {
                let head = format!("{:x}\r\n", chunk.len());
                if socket.write_all(head.as_bytes()).await.is_err()
                    || socket.write_all(&chunk).await.is_err()
                    || socket.write_all(b"\r\n").await.is_err()
                {
                    return;
                }
            }
            let _ = socket.write_all(b"0\r\n\r\n").await;
        });
        let rb = reqwest::Client::new().get(format!("http://{addr}/"));
        match get_capped_raw(rb, MAX_BODY).await {
            Err(ProviderError::Parse(message)) => assert_eq!(message, "response too large"),
            other => panic!("expected too large, got {:?}", other.map(|r| r.2.len())),
        }
    }
}
