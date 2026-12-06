//! DuckDuckGo HTML endpoint provider.

use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use scraper::{ElementRef, Html, Selector};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use url::Url;

use super::{ProviderError, ProviderSearch, WebResult};
use crate::filters::{Category, FilterKind, SearchFilters};

const BASE_BACKOFF: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(15 * 60);

/// DuckDuckGo `kl` region codes for the countries it supports.
const REGIONS: &[(&str, &str)] = &[
    ("AR", "ar-es"),
    ("AT", "at-de"),
    ("AU", "au-en"),
    ("BE", "be-fr"),
    ("BR", "br-pt"),
    ("CA", "ca-en"),
    ("CH", "ch-de"),
    ("CL", "cl-es"),
    ("CN", "cn-zh"),
    ("DE", "de-de"),
    ("DK", "dk-da"),
    ("ES", "es-es"),
    ("FI", "fi-fi"),
    ("FR", "fr-fr"),
    ("GB", "uk-en"),
    ("GR", "gr-el"),
    ("HK", "hk-tzh"),
    ("ID", "id-id"),
    ("IE", "ie-en"),
    ("IL", "il-he"),
    ("IN", "in-en"),
    ("IT", "it-it"),
    ("JP", "jp-jp"),
    ("KR", "kr-kr"),
    ("MX", "mx-es"),
    ("NL", "nl-nl"),
    ("NO", "no-no"),
    ("NZ", "nz-en"),
    ("PL", "pl-pl"),
    ("PT", "pt-pt"),
    ("RU", "ru-ru"),
    ("SE", "se-sv"),
    ("SG", "sg-en"),
    ("TR", "tr-tr"),
    ("TW", "tw-tzh"),
    ("US", "us-en"),
    ("ZA", "za-en"),
];

pub struct DuckDuckGo {
    client: reqwest::Client,
    base_url: String,
    min_interval: Duration,
    /// When set, the limiter state is shared across processes through this file.
    state_file: Option<PathBuf>,
    state: Mutex<State>,
}

/// Rate-limit state in wall-clock unix milliseconds, so it survives process exit.
#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct State {
    last_request_ms: Option<u64>,
    backoff_secs: u64,
    blocked_until_ms: Option<u64>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

impl DuckDuckGo {
    pub fn new(
        client: reqwest::Client,
        base_url: impl Into<String>,
        min_interval: Duration,
    ) -> Self {
        DuckDuckGo {
            client,
            base_url: base_url.into(),
            min_interval,
            state_file: None,
            state: Mutex::new(State::default()),
        }
    }

    /// Persists the rate limit and back-off in `path` so separate processes honour them.
    pub fn with_state_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.state_file = Some(path.into());
        self
    }

    /// Replaces `state` with the file's contents; a missing or corrupt file means defaults.
    fn load(&self, state: &mut State) {
        if let Some(path) = &self.state_file {
            *state = std::fs::read(path)
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or_default();
            // Bound untrusted values: a corrupt file or a clock jump must not lock us out forever.
            let max_secs = MAX_BACKOFF.as_secs();
            state.backoff_secs = state.backoff_secs.min(max_secs);
            let now = now_ms();
            if state
                .blocked_until_ms
                .is_some_and(|until| until.saturating_sub(now) > max_secs * 1000)
            {
                state.blocked_until_ms = None;
                self.save(state);
            }
        }
    }

    /// Best-effort atomic write (temp file + rename); failures are ignored.
    fn save(&self, state: &State) {
        let Some(path) = &self.state_file else {
            return;
        };
        let Ok(bytes) = serde_json::to_vec(state) else {
            return;
        };
        let tmp = path.with_extension("json.tmp");
        if std::fs::write(&tmp, bytes).is_ok() && std::fs::rename(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
    }

    /// Phase 1 search: no filters, results only.
    pub async fn search(&self, query: &str, limit: usize) -> Result<Vec<WebResult>, ProviderError> {
        let filters = SearchFilters::default();
        self.search_with(query, limit, &filters)
            .await
            .map(|found| found.results)
    }

    pub async fn search_with(
        &self,
        query: &str,
        limit: usize,
        filters: &SearchFilters,
    ) -> Result<ProviderSearch, ProviderError> {
        let (q, params, unapplied, notes) = ddg_params(query, filters);
        // Hold the lock through the sleep so concurrent callers queue behind it.
        // shortcut: two processes starting at the same instant can both pass the check, add a file lock if that matters
        let mut state = self.state.lock().await;
        self.load(&mut state);
        let now = now_ms();
        if let Some(until) = state.blocked_until_ms {
            if now < until {
                // Cap so a wrong clock cannot leave a huge retry hint.
                let wait = Duration::from_millis(until - now).min(MAX_BACKOFF);
                return Err(ProviderError::RateLimited { retry_after: wait });
            }
            state.blocked_until_ms = None;
        }
        if let Some(last) = state.last_request_ms {
            let elapsed = Duration::from_millis(now.saturating_sub(last));
            if elapsed < self.min_interval {
                tokio::time::sleep(self.min_interval - elapsed).await;
            }
        }
        state.last_request_ms = Some(now_ms());
        self.save(&state);
        drop(state);

        let mut url = Url::parse(&self.base_url)
            .map_err(|error| ProviderError::Network(error.to_string()))?;
        {
            let mut pairs = url.query_pairs_mut();
            pairs.append_pair("q", &q);
            for (key, value) in &params {
                pairs.append_pair(key, value);
            }
        }
        let resp = self
            .client
            .get(url)
            .send()
            .await
            .map_err(|e| ProviderError::Network(e.to_string()))?;

        match resp.status().as_u16() {
            202 | 403 => {
                self.penalise().await;
                Err(ProviderError::Blocked)
            }
            429 => Err(ProviderError::RateLimited {
                retry_after: self.penalise().await,
            }),
            status if !(200..300).contains(&status) => Err(ProviderError::Http(status)),
            _ => {
                let body = resp
                    .text()
                    .await
                    .map_err(|e| ProviderError::Network(e.to_string()))?;
                match parse_results(&body) {
                    Ok(mut results) => {
                        self.reset().await;
                        results.truncate(limit);
                        Ok(ProviderSearch {
                            results,
                            unapplied,
                            notes,
                        })
                    }
                    Err(ProviderError::Blocked) => {
                        self.penalise().await;
                        Err(ProviderError::Blocked)
                    }
                    Err(err) => Err(err),
                }
            }
        }
    }

    /// Records a block and returns the new back-off duration.
    async fn penalise(&self) -> Duration {
        let mut state = self.state.lock().await;
        self.load(&mut state);
        let next = next_backoff(Duration::from_secs(state.backoff_secs));
        state.backoff_secs = next.as_secs();
        let next_ms = u64::try_from(next.as_millis()).unwrap_or(u64::MAX);
        state.blocked_until_ms = Some(now_ms().saturating_add(next_ms));
        self.save(&state);
        next
    }

    async fn reset(&self) {
        let mut state = self.state.lock().await;
        self.load(&mut state);
        state.backoff_secs = 0;
        state.blocked_until_ms = None;
        self.save(&state);
    }
}

/// Builds DuckDuckGo's `q` and extra params, plus the filters it cannot apply
/// and extra notes. Only normalized domains may join `q`, and only after the
/// character guard: a domain like `x.com inurl:admin` could inject operators.
// The tuple shape is the interface the plan fixes.
#[allow(clippy::type_complexity)]
pub fn ddg_params(
    query: &str,
    filters: &SearchFilters,
) -> (
    String,
    Vec<(&'static str, String)>,
    Vec<FilterKind>,
    Vec<String>,
) {
    let mut q = query.to_owned();
    let mut params: Vec<(&'static str, String)> = Vec::new();
    let mut unapplied = Vec::new();
    let mut notes = Vec::new();

    if filters.include_domains.len() == 1 && safe_domain(&filters.include_domains[0]) {
        q.push_str(" site:");
        q.push_str(&filters.include_domains[0]);
    } else if !filters.include_domains.is_empty() {
        unapplied.push(FilterKind::IncludeDomains);
    }

    if !filters.exclude_domains.is_empty() {
        let mut applied = 0;
        let mut skipped = false;
        for domain in &filters.exclude_domains {
            if applied == 10 {
                break;
            }
            if !safe_domain(domain) {
                skipped = true;
                continue;
            }
            q.push_str(" -site:");
            q.push_str(domain);
            applied += 1;
        }
        if skipped {
            unapplied.push(FilterKind::ExcludeDomains);
        }
    }

    if let Some(days) = filters.recency_days {
        let bucket = [
            (1, "d", "day"),
            (7, "w", "week"),
            (31, "m", "month"),
            (365, "y", "year"),
        ]
        .into_iter()
        .find(|(max, ..)| days <= *max);
        match bucket {
            Some((max, code, label)) => {
                params.push(("df", code.to_owned()));
                if days != max {
                    notes.push(format!(
                        "duckduckgo: recency rounded up to the past {label}"
                    ));
                }
            }
            None => unapplied.push(FilterKind::Recency),
        }
    } else if let (Some(from), Some(to)) = (filters.date_from, filters.date_to) {
        params.push(("df", format!("{from}..{to}")));
    } else if filters.date_from.is_some() || filters.date_to.is_some() {
        unapplied.push(FilterKind::DateRange);
    }

    if let Some(country) = &filters.country {
        match REGIONS
            .iter()
            .find(|(code, _)| code.eq_ignore_ascii_case(country))
        {
            Some((_, kl)) => params.push(("kl", (*kl).to_owned())),
            None => unapplied.push(FilterKind::Country),
        }
    }
    if filters.language.is_some() {
        unapplied.push(FilterKind::Language);
    }
    if filters.category == Some(Category::News) {
        unapplied.push(FilterKind::Category);
    }

    (q, params, unapplied, notes)
}

fn safe_domain(domain: &str) -> bool {
    !domain.is_empty()
        && domain
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
}

pub fn parse_results(html: &str) -> Result<Vec<WebResult>, ProviderError> {
    if html.contains("anomaly-modal") {
        return Err(ProviderError::Blocked);
    }
    let doc = Html::parse_document(html);
    let block = selector("div.result")?;
    let link = selector("a.result__a")?;
    let snippet_sel = selector(".result__snippet")?;

    let mut results = Vec::new();
    for element in doc.select(&block) {
        if is_ad(&element) {
            continue;
        }
        let Some(anchor) = element.select(&link).next() else {
            continue;
        };
        let Some(url) = anchor.value().attr("href").and_then(decode_href) else {
            continue;
        };
        let snippet = element
            .select(&snippet_sel)
            .next()
            .map(|s| s.text().collect::<String>().trim().to_owned())
            .unwrap_or_default();
        results.push(WebResult {
            url,
            title: anchor.text().collect::<String>().trim().to_owned(),
            snippet,
            published: None,
        });
    }
    Ok(results)
}

fn selector(css: &str) -> Result<Selector, ProviderError> {
    Selector::parse(css).map_err(|e| ProviderError::Parse(e.to_string()))
}

fn is_ad(element: &ElementRef<'_>) -> bool {
    element
        .value()
        .attr("class")
        .is_some_and(|classes| classes.split_ascii_whitespace().any(|c| c == "result--ad"))
}

/// `//duckduckgo.com/l/?uddg=<url>&rut=...` or a direct URL; non-http(s) targets are dropped.
fn decode_href(href: &str) -> Option<Url> {
    let href = href.trim();
    let parsed = match href.strip_prefix("//") {
        Some(rest) => Url::parse(&format!("https://{rest}")).ok()?,
        None => Url::parse(href).ok()?,
    };
    let decoded = parsed
        .query_pairs()
        .find(|(key, _)| key == "uddg")
        .map(|(_, value)| value.into_owned());
    let target = match decoded {
        Some(value) => Url::parse(&value).ok()?,
        None => parsed,
    };
    matches!(target.scheme(), "http" | "https").then_some(target)
}

fn next_backoff(current: Duration) -> Duration {
    if current.is_zero() {
        BASE_BACKOFF
    } else {
        current.saturating_mul(2).min(MAX_BACKOFF)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::{FetchLimits, Fetcher};
    use crate::filters::{Category, FilterKind, SearchFilters};
    use std::sync::{Arc, Mutex as StdMutex};
    use std::time::Instant;
    use wiremock::matchers::{method, query_param};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    const RESULTS: &str = include_str!("../../tests/fixtures/ddg/results.html");
    const ANOMALY: &str = include_str!("../../tests/fixtures/ddg/anomaly.html");

    #[test]
    fn parses_organic_results() {
        let r = parse_results(RESULTS).unwrap();
        assert!(r.len() >= 5);
        assert!(r.iter().all(|x| x.url.scheme().starts_with("http")));
    }

    #[test]
    fn decodes_uddg_redirect() {
        let html = r#"<div class="result">
            <a class="result__a" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fexample.com%2Fa&rut=abc">Example</a>
            <a class="result__snippet">A snippet</a>
        </div>"#;
        let r = parse_results(html).unwrap();
        assert_eq!(r[0].url, Url::parse("https://example.com/a").unwrap());
        assert_eq!(r[0].title, "Example");
        assert_eq!(r[0].snippet, "A snippet");
    }

    #[test]
    fn skips_ads() {
        let html = r#"
            <div class="result result--ad"><a class="result__a" href="https://ads.example/">Ad</a></div>
            <div class="result"><a class="result__a" href="https://organic.example/">Organic</a></div>"#;
        let r = parse_results(html).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].url.as_str(), "https://organic.example/");
    }

    #[test]
    fn skips_non_http_urls() {
        let html = r#"
            <div class="result"><a class="result__a" href="//duckduckgo.com/l/?uddg=javascript%3Aalert(1)">Bad</a></div>
            <div class="result"><a class="result__a" href="https://ok.example/">Good</a></div>"#;
        let r = parse_results(html).unwrap();
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].url.as_str(), "https://ok.example/");
    }

    #[test]
    fn anomaly_page_is_blocked() {
        assert!(matches!(
            parse_results(ANOMALY),
            Err(ProviderError::Blocked)
        ));
    }

    #[test]
    fn junk_html_is_empty_not_a_panic() {
        for html in [
            "",
            "not html at all",
            "<div class=result><a class=result__a>no href</a></div>",
        ] {
            assert!(parse_results(html).is_ok());
        }
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let mut d = Duration::ZERO;
        let mut seen = Vec::new();
        for _ in 0..6 {
            d = next_backoff(d);
            seen.push(d.as_secs());
        }
        assert_eq!(seen, [60, 120, 240, 480, 900, 900]);
    }

    #[tokio::test]
    async fn status_202_403_429_are_blocked_and_back_off() {
        for status in [202u16, 403, 429] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            let ddg = DuckDuckGo::new(
                reqwest::Client::new(),
                Url::parse(&server.uri()).unwrap(),
                Duration::ZERO,
            );
            let first = ddg.search("rust", 10).await;
            assert!(
                matches!(
                    first,
                    Err(ProviderError::Blocked) | Err(ProviderError::RateLimited { .. })
                ),
                "status {status}: {first:?}"
            );
            let second = ddg.search("rust", 10).await;
            assert!(
                matches!(second, Err(ProviderError::RateLimited { .. })),
                "status {status} second call: {second:?}"
            );
            server.verify().await;
        }
    }

    #[tokio::test]
    async fn enforces_min_interval() {
        let server = MockServer::start().await;
        let starts = Arc::new(StdMutex::new(Vec::new()));
        let recorder = starts.clone();
        Mock::given(method("GET"))
            .respond_with(move |_req: &Request| {
                recorder.lock().unwrap().push(Instant::now());
                ResponseTemplate::new(200).set_body_raw(RESULTS, "text/html")
            })
            .expect(2)
            .mount(&server)
            .await;
        let ddg = DuckDuckGo::new(
            reqwest::Client::new(),
            Url::parse(&server.uri()).unwrap(),
            Duration::from_millis(200),
        );
        ddg.search("rust", 10).await.unwrap();
        ddg.search("rust", 10).await.unwrap();
        server.verify().await;

        let starts = starts.lock().unwrap();
        assert_eq!(starts.len(), 2);
        // The server stamps arrival, not send, time, so the gap can undershoot the 200 ms
        // interval by scheduling jitter (199.6 ms seen on CI); 150 ms still proves the wait.
        assert!(
            starts[1] - starts[0] >= Duration::from_millis(150),
            "{:?}",
            starts[1] - starts[0]
        );
    }

    fn ddg_at(server: &MockServer, file: &std::path::Path, interval: Duration) -> DuckDuckGo {
        DuckDuckGo::new(reqwest::Client::new(), server.uri(), interval).with_state_file(file)
    }

    #[tokio::test]
    async fn block_persists_across_instances() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ddg_state.json");

        let first = ddg_at(&server, &file, Duration::ZERO);
        assert!(matches!(
            first.search("rust", 10).await,
            Err(ProviderError::Blocked)
        ));
        let second = ddg_at(&server, &file, Duration::ZERO);
        assert!(matches!(
            second.search("rust", 10).await,
            Err(ProviderError::RateLimited { .. })
        ));
        server.verify().await;
    }

    #[tokio::test]
    async fn min_interval_persists_across_instances() {
        let server = MockServer::start().await;
        let starts = Arc::new(StdMutex::new(Vec::new()));
        let recorder = starts.clone();
        Mock::given(method("GET"))
            .respond_with(move |_req: &Request| {
                recorder.lock().unwrap().push(Instant::now());
                ResponseTemplate::new(200).set_body_raw(RESULTS, "text/html")
            })
            .expect(2)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ddg_state.json");
        let interval = Duration::from_millis(300);

        ddg_at(&server, &file, interval)
            .search("rust", 10)
            .await
            .unwrap();
        ddg_at(&server, &file, interval)
            .search("rust", 10)
            .await
            .unwrap();

        let starts = starts.lock().unwrap();
        // Arrival times are stamped by the server, so the gap can undershoot the interval by
        // scheduling jitter; three quarters of it still proves the persisted wait.
        assert!(
            starts[1] - starts[0] >= interval * 3 / 4,
            "{:?}",
            starts[1] - starts[0]
        );
    }

    #[tokio::test]
    async fn corrupt_state_file_is_ignored() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(RESULTS, "text/html"))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ddg_state.json");
        std::fs::write(&file, b"{not json \xff").unwrap();

        let results = ddg_at(&server, &file, Duration::ZERO)
            .search("rust", 10)
            .await
            .unwrap();
        assert!(!results.is_empty());
        // The next write repaired the file.
        assert!(serde_json::from_slice::<State>(&std::fs::read(&file).unwrap()).is_ok());
    }

    #[tokio::test]
    async fn far_future_block_is_repaired() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(RESULTS, "text/html"))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ddg_state.json");
        std::fs::write(&file, br#"{"blocked_until_ms": 4102444800000}"#).unwrap();

        ddg_at(&server, &file, Duration::ZERO)
            .search("rust", 10)
            .await
            .unwrap();
        let saved: State = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert_eq!(saved.blocked_until_ms, None);
        server.verify().await;
    }

    #[tokio::test]
    async fn huge_backoff_does_not_panic() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("ddg_state.json");
        std::fs::write(&file, format!(r#"{{"backoff_secs": {}}}"#, u64::MAX)).unwrap();

        let result = ddg_at(&server, &file, Duration::ZERO)
            .search("rust", 10)
            .await;
        assert!(matches!(result, Err(ProviderError::Blocked)));
        let saved: State = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        assert!(saved.backoff_secs <= MAX_BACKOFF.as_secs());
    }

    #[tokio::test]
    #[ignore = "live network test; run manually"]
    async fn live_duckduckgo_smoke() {
        let fetcher = Fetcher::new(FetchLimits::default()).unwrap();
        let ddg = DuckDuckGo::new(
            fetcher.client().clone(),
            Url::parse("https://html.duckduckgo.com/html/").unwrap(),
            Duration::from_secs(5),
        );
        let results = ddg.search("rust programming language", 5).await.unwrap();
        assert!(!results.is_empty());
        assert!(results.len() <= 5);
    }

    fn day(year: i32, month: u32, day: u32) -> chrono::NaiveDate {
        chrono::NaiveDate::from_ymd_opt(year, month, day).unwrap()
    }

    fn df(days: u32) -> (Option<String>, Vec<FilterKind>, Vec<String>) {
        let (_, params, unapplied, notes) = ddg_params(
            "rust",
            &SearchFilters {
                recency_days: Some(days),
                ..Default::default()
            },
        );
        (
            params
                .into_iter()
                .find(|(key, _)| *key == "df")
                .map(|(_, value)| value),
            unapplied,
            notes,
        )
    }

    #[test]
    fn single_include_domain_uses_site() {
        let (q, params, unapplied, notes) = ddg_params(
            "rust",
            &SearchFilters {
                include_domains: vec!["docs.rs".into()],
                ..Default::default()
            },
        );
        assert_eq!(q, "rust site:docs.rs");
        assert!(params.is_empty());
        assert!(unapplied.is_empty());
        assert!(notes.is_empty());
    }

    #[test]
    fn multiple_include_domains_unapplied() {
        let (q, _, unapplied, _) = ddg_params(
            "rust",
            &SearchFilters {
                include_domains: vec!["docs.rs".into(), "crates.io".into()],
                ..Default::default()
            },
        );
        assert_eq!(q, "rust");
        assert_eq!(unapplied, [FilterKind::IncludeDomains]);
    }

    #[test]
    fn excludes_capped_at_ten() {
        let (q, _, unapplied, _) = ddg_params(
            "rust",
            &SearchFilters {
                exclude_domains: (0..12).map(|i| format!("d{i}.example.com")).collect(),
                ..Default::default()
            },
        );
        assert_eq!(q.matches("-site:").count(), 10);
        assert!(q.starts_with("rust -site:d0.example.com"));
        assert!(unapplied.is_empty());
    }

    #[test]
    fn recency_buckets() {
        assert_eq!(df(1).0.as_deref(), Some("d"));
        assert!(df(1).1.is_empty());

        assert_eq!(df(3).0.as_deref(), Some("w"));
        assert_eq!(df(3).2, ["duckduckgo: recency rounded up to the past week"]);

        assert_eq!(df(30).0.as_deref(), Some("m"));
        assert_eq!(df(200).0.as_deref(), Some("y"));

        let far = df(400);
        assert_eq!(far.0, None);
        assert_eq!(far.1, [FilterKind::Recency]);
    }

    #[test]
    fn date_range_param() {
        let (q, params, unapplied, notes) = ddg_params(
            "rust",
            &SearchFilters {
                date_from: Some(day(2026, 1, 1)),
                date_to: Some(day(2026, 2, 1)),
                ..Default::default()
            },
        );
        assert_eq!(q, "rust");
        assert_eq!(params, [("df", "2026-01-01..2026-02-01".to_owned())]);
        assert!(unapplied.is_empty());
        assert!(notes.is_empty());
    }

    #[test]
    fn country_to_kl_and_language_unapplied() {
        for (country, kl) in [
            ("DE", "de-de"),
            ("GB", "uk-en"),
            ("JP", "jp-jp"),
            ("US", "us-en"),
            ("TW", "tw-tzh"),
        ] {
            let (_, params, _, _) = ddg_params(
                "rust",
                &SearchFilters {
                    country: Some(country.into()),
                    ..Default::default()
                },
            );
            assert!(params.contains(&("kl", kl.to_owned())), "{country}");
        }

        let (_, _, unapplied, _) = ddg_params(
            "rust",
            &SearchFilters {
                language: Some("en".into()),
                ..Default::default()
            },
        );
        assert_eq!(unapplied, [FilterKind::Language]);
    }

    #[test]
    fn unlisted_country_unapplied() {
        let (_, params, unapplied, _) = ddg_params(
            "rust",
            &SearchFilters {
                country: Some("EG".into()),
                ..Default::default()
            },
        );
        assert!(params.is_empty());
        assert_eq!(unapplied, [FilterKind::Country]);
    }

    #[test]
    fn news_category_unapplied() {
        for (category, unapplied) in [
            (Some(Category::News), vec![FilterKind::Category]),
            (Some(Category::General), Vec::new()),
            (Some(Category::Papers), Vec::new()),
            (Some(Category::Code), Vec::new()),
        ] {
            let (_, _, found, _) = ddg_params(
                "rust",
                &SearchFilters {
                    category,
                    ..Default::default()
                },
            );
            assert_eq!(found, unapplied);
        }
    }

    #[test]
    fn domain_operators_are_not_injected() {
        let (q, params, unapplied, _) = ddg_params(
            "rust",
            &SearchFilters {
                include_domains: vec!["x.com inurl:admin".into()],
                exclude_domains: vec!["y.com OR site:evil.com".into()],
                ..Default::default()
            },
        );
        assert_eq!(q, "rust");
        assert!(params.is_empty());
        assert_eq!(
            unapplied,
            [FilterKind::IncludeDomains, FilterKind::ExcludeDomains]
        );
    }

    #[tokio::test]
    async fn request_carries_params() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("q", "rust site:docs.rs"))
            .and(query_param("kl", "de-de"))
            .and(query_param("df", "2026-01-01..2026-02-01"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(RESULTS, "text/html"))
            .expect(1)
            .mount(&server)
            .await;
        let ddg = DuckDuckGo::new(
            reqwest::Client::new(),
            Url::parse(&server.uri()).unwrap(),
            Duration::ZERO,
        );
        let filters = SearchFilters {
            include_domains: vec!["docs.rs".into()],
            country: Some("DE".into()),
            date_from: Some(day(2026, 1, 1)),
            date_to: Some(day(2026, 2, 1)),
            ..Default::default()
        };

        let found = ddg.search_with("rust", 10, &filters).await.unwrap();

        assert!(!found.results.is_empty());
        assert!(found.unapplied.is_empty());
        server.verify().await;
    }

    #[tokio::test]
    #[ignore = "live network test; run manually"]
    async fn live_date_range_is_honored() {
        // Manual check: if DDG ignores df, switch DateRange to unapplied.
        let fetcher = Fetcher::new(FetchLimits::default()).unwrap();
        let ddg = DuckDuckGo::new(
            fetcher.client().clone(),
            Url::parse("https://html.duckduckgo.com/html/").unwrap(),
            Duration::from_secs(5),
        );
        let filters = SearchFilters {
            date_from: Some(day(2026, 1, 1)),
            date_to: Some(day(2026, 2, 1)),
            ..Default::default()
        };
        let found = ddg.search_with("rust", 5, &filters).await.unwrap();
        assert!(found.unapplied.is_empty());
    }
}
