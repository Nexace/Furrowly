//! DuckDuckGo HTML endpoint provider.

use std::time::{Duration, Instant};

use scraper::{ElementRef, Html, Selector};
use tokio::sync::Mutex;
use url::Url;

use super::{ProviderError, WebResult};

const BASE_BACKOFF: Duration = Duration::from_secs(60);
const MAX_BACKOFF: Duration = Duration::from_secs(15 * 60);

pub struct DuckDuckGo {
    client: reqwest::Client,
    base_url: String,
    min_interval: Duration,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    last: Option<Instant>,
    backoff: Duration,
    blocked_until: Option<Instant>,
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
            state: Mutex::new(State::default()),
        }
    }

    pub async fn search(&self, query: &str, limit: usize) -> Result<Vec<WebResult>, ProviderError> {
        // Hold the lock through the sleep so concurrent callers queue behind it.
        let mut state = self.state.lock().await;
        if let Some(until) = state.blocked_until {
            let now = Instant::now();
            if now < until {
                return Err(ProviderError::RateLimited {
                    retry_after: until.saturating_duration_since(now),
                });
            }
            state.blocked_until = None;
        }
        if let Some(last) = state.last {
            let elapsed = last.elapsed();
            if elapsed < self.min_interval {
                tokio::time::sleep(self.min_interval - elapsed).await;
            }
        }
        state.last = Some(Instant::now());
        drop(state);

        let mut url = Url::parse(&self.base_url)
            .map_err(|error| ProviderError::Network(error.to_string()))?;
        url.query_pairs_mut().append_pair("q", query);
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
                        Ok(results)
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
        let next = next_backoff(state.backoff);
        state.backoff = next;
        state.blocked_until = Instant::now().checked_add(next);
        next
    }

    async fn reset(&self) {
        let mut state = self.state.lock().await;
        state.backoff = Duration::ZERO;
        state.blocked_until = None;
    }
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
        (current * 2).min(MAX_BACKOFF)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::{FetchLimits, Fetcher};
    use std::sync::{Arc, Mutex as StdMutex};
    use wiremock::matchers::method;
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
        assert!(
            starts[1] - starts[0] >= Duration::from_millis(200),
            "{:?}",
            starts[1] - starts[0]
        );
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
}
