//! Search providers that turn a query into web results.

pub mod brave;
pub mod marginalia;
pub mod searxng;
pub mod specialist;
pub mod tavily;

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, NaiveDate, NaiveDateTime};
use reqwest::header::{HeaderMap, RETRY_AFTER};
use url::Url;

use crate::config::ProviderConfig;
use crate::filters::{FilterKind, SearchFilters};
use crate::retry::jitter;
use crate::schedule::{Clock, SystemClock};

pub use brave::Brave;
pub use marginalia::Marginalia;
pub use searxng::Searxng;
pub use tavily::Tavily;

const BRAVE_BASE: &str = "https://api.search.brave.com";
const TAVILY_BASE: &str = "https://api.tavily.com";
const MARGINALIA_BASE: &str = "https://api2.marginalia-search.com";
const DEFAULT_RETRY_AFTER: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct WebResult {
    pub url: Url,
    pub title: String,
    pub snippet: String,
    pub published: Option<i64>,
}

/// A provider's results plus which filters it could not apply and any extra notes.
#[derive(Debug)]
pub struct ProviderSearch {
    pub results: Vec<WebResult>,
    pub unapplied: Vec<FilterKind>,
    pub notes: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ProviderError {
    #[error("rate limited, retry after {retry_after:?}")]
    RateLimited { retry_after: Duration },
    /// A 401 or 403: the key was refused. Never retried; the breaker latches open.
    #[error("auth failed")]
    AuthFailed,
    /// The provider was not called: its breaker is open (or a probe is already out).
    #[error("temporarily unavailable")]
    CircuitOpen,
    #[error("HTTP status {0}")]
    Http(u16),
    #[error("failed to parse results: {0}")]
    Parse(String),
    #[error("network error: {0}")]
    Network(String),
    #[error("provider not configured")]
    NotConfigured,
}

/// The class of one provider call, for breaker decisions and degraded notices. Carries no
/// URL and no key: a notice built from it cannot leak either. `Success` and `Empty` (zero
/// legitimate results) are healthy answers; only the rest count against the breaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderOutcome {
    Success,
    Empty,
    RateLimited {
        retry_after: Duration,
    },
    AuthFailed,
    /// A 5xx, a timeout, a connection failure or an unparsable answer: worth a retry later.
    Outage,
    /// Not usable as configured, or a non-transient refusal. Not counted by the breaker.
    Unavailable,
}

impl ProviderOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            ProviderOutcome::Success => "success",
            ProviderOutcome::Empty => "empty",
            ProviderOutcome::RateLimited { .. } => "rate_limited",
            ProviderOutcome::AuthFailed => "auth_failed",
            ProviderOutcome::Outage => "outage",
            ProviderOutcome::Unavailable => "unavailable",
        }
    }
}

impl ProviderError {
    /// A SearXNG redirect the policy refused: a configuration problem, not a network one.
    pub fn is_redirect_refused(&self) -> bool {
        matches!(self, ProviderError::Network(m)
            if m == searxng::REDIRECT_REFUSED || m == searxng::REDIRECT_LIMIT)
    }

    /// The text that may leave the process: `Display` without the reqwest text (which carries
    /// the request URL) and without whatever the provider's page said.
    pub fn public_message(&self) -> String {
        match self {
            ProviderError::Parse(_) => "failed to parse results".to_owned(),
            // Fixed text with no URL or query: safe to show, and it names the fix.
            ProviderError::Network(m) if self.is_redirect_refused() => m.clone(),
            ProviderError::Network(_) => "network error".to_owned(),
            other => other.to_string(),
        }
    }

    /// The typed class of this failure (see [`ProviderOutcome`]).
    pub fn outcome(&self) -> ProviderOutcome {
        match self {
            ProviderError::RateLimited { retry_after } => ProviderOutcome::RateLimited {
                retry_after: *retry_after,
            },
            ProviderError::AuthFailed => ProviderOutcome::AuthFailed,
            // A refused redirect is the configured URL, not a passing outage: retrying
            // cannot help, so the breaker does not count it.
            error if error.is_redirect_refused() => ProviderOutcome::Unavailable,
            ProviderError::Network(_) | ProviderError::Parse(_) => ProviderOutcome::Outage,
            ProviderError::Http(408 | 500..=599) => ProviderOutcome::Outage,
            ProviderError::Http(_) | ProviderError::NotConfigured | ProviderError::CircuitOpen => {
                ProviderOutcome::Unavailable
            }
        }
    }
}

pub enum Provider {
    Searxng(Searxng),
    Brave(Brave),
    Tavily(Tavily),
    Marginalia(Marginalia),
}

impl Provider {
    pub fn name(&self) -> &'static str {
        match self {
            Provider::Searxng(_) => "searxng",
            Provider::Brave(_) => "brave",
            Provider::Tavily(_) => "tavily",
            Provider::Marginalia(_) => "marginalia",
        }
    }

    /// Builds the configured provider. Brave, Tavily and Marginalia carry a key, so the caller
    /// passes the guarded client that follows no redirects (`Fetcher::no_redirect_client()`);
    /// a redirect answer is the provider's normal HTTP error. SearXNG is user-configured and
    /// trusted, so it gets its own unguarded client. Keys are trimmed: a pasted key often
    /// carries a newline.
    pub fn from_config(cfg: &ProviderConfig, client: reqwest::Client) -> Provider {
        match cfg {
            ProviderConfig::Searxng { base_url } => {
                Provider::Searxng(Searxng::new(searxng::trusted_client(), base_url.clone()))
            }
            ProviderConfig::Brave { api_key } => {
                Provider::Brave(Brave::new(client, BRAVE_BASE, api_key.trim().to_owned()))
            }
            ProviderConfig::Tavily { api_key } => {
                Provider::Tavily(Tavily::new(client, TAVILY_BASE, api_key.trim().to_owned()))
            }
            ProviderConfig::Marginalia { api_key, base_url } => {
                Provider::Marginalia(Marginalia::new(
                    client,
                    base_url.as_deref().unwrap_or(MARGINALIA_BASE),
                    api_key.as_deref().unwrap_or_default().trim().to_owned(),
                ))
            }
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
        match self {
            Provider::Searxng(provider) => provider.search_with(query, limit, filters).await,
            Provider::Brave(provider) => provider.search_with(query, limit, filters).await,
            Provider::Tavily(provider) => provider.search_with(query, limit, filters).await,
            Provider::Marginalia(provider) => provider.search_with(query, limit, filters).await,
        }
    }
}

/// Outcome of a chain run: the winning results (if any), which provider served
/// them, and every provider that failed before the win.
#[derive(Debug)]
pub struct ChainResult {
    pub results: Vec<WebResult>,
    pub provider: Option<&'static str>,
    pub errors: Vec<(&'static str, ProviderError)>,
    /// Every provider that did not answer with results (failed or was skipped by its
    /// breaker; an empty answer is excluded), with its class, in the order tried.
    pub failures: Vec<(&'static str, ProviderOutcome)>,
    /// Filters the answering provider could not apply.
    pub unapplied: Vec<FilterKind>,
    /// Extra notes from the answering provider.
    pub notes: Vec<String>,
}

/// Consecutive outages that open a breaker, and the cooldown bounds. The cooldown doubles
/// per successive opening, is capped, and is jittered to between half and all of itself.
const BREAKER_FAILURES: u32 = 3;
const BREAKER_BASE_COOLDOWN: Duration = Duration::from_secs(30);
const BREAKER_MAX_COOLDOWN: Duration = Duration::from_secs(30 * 60);

/// One provider's breaker. `open_until` is in clock seconds; `auth_failed` latches until
/// the chain is rebuilt (a settings update). In memory only, per chain.
#[derive(Debug)]
struct Breaker {
    consecutive_outages: u32,
    openings: u32,
    open_until: Option<i64>,
    auth_failed: bool,
    probe_until: Option<i64>,
    /// The class that opened the breaker, reported for searches it skips.
    open_outcome: ProviderOutcome,
}

impl Default for Breaker {
    fn default() -> Self {
        Breaker {
            consecutive_outages: 0,
            openings: 0,
            open_until: None,
            auth_failed: false,
            probe_until: None,
            open_outcome: ProviderOutcome::Unavailable,
        }
    }
}

/// Whether a provider may be called now. `Probe` claims the single half-open slot and carries
/// the lease (`probe_until`) it set.
enum Admission {
    Go,
    Probe(i64),
    Skip(ProviderOutcome),
}

pub struct ProviderChain {
    providers: Vec<Provider>,
    breakers: Vec<Mutex<Breaker>>,
    clock: Arc<dyn Clock>,
}

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct BreakerState {
    pub name: String,
    pub state: &'static str,
    pub cooldown_remaining_secs: u64,
    pub auth_failed: bool,
}

impl ProviderChain {
    pub fn breaker_states(&self) -> Vec<BreakerState> {
        let now = self.clock.now();
        self.providers
            .iter()
            .zip(&self.breakers)
            .map(|(provider, breaker)| {
                let breaker = lock(breaker);
                // Any expired cooldown, including a rate limit, admits a single probe.
                let state =
                    if breaker.auth_failed || breaker.open_until.is_some_and(|until| until > now) {
                        "open"
                    } else if breaker.open_until.is_some()
                        || breaker.probe_until.is_some_and(|until| until > now)
                    {
                        "half_open"
                    } else {
                        "closed"
                    };
                BreakerState {
                    name: provider.name().to_owned(),
                    state,
                    cooldown_remaining_secs: breaker
                        .open_until
                        .map_or(0, |until| until.saturating_sub(now).max(0) as u64),
                    auth_failed: breaker.auth_failed,
                }
            })
            .collect()
    }

    #[allow(dead_code)] // Used by provider unit tests.
    pub fn new(providers: Vec<Provider>) -> Self {
        Self::with_clock(providers, Arc::new(SystemClock))
    }

    /// A chain whose breakers read `clock` (the engine's clock seam). Rebuilding the chain
    /// (a settings update) resets every breaker.
    pub fn with_clock(providers: Vec<Provider>, clock: Arc<dyn Clock>) -> Self {
        let breakers = providers
            .iter()
            .map(|_| Mutex::new(Breaker::default()))
            .collect();
        ProviderChain {
            providers,
            breakers,
            clock,
        }
    }

    /// No provider is configured: live search has nothing to ask.
    pub fn is_empty(&self) -> bool {
        self.providers.is_empty()
    }

    /// The first configured provider, the one a healthy search is answered by.
    #[allow(dead_code)]
    pub fn primary(&self) -> Option<&'static str> {
        self.providers.first().map(Provider::name)
    }

    /// Tries providers in configured order and stops at the first non-empty success.
    #[allow(dead_code)] // Used by provider unit tests.
    pub async fn search(&self, query: &str, limit: usize) -> ChainResult {
        self.search_with(query, limit, &SearchFilters::default())
            .await
    }

    /// Like [`ProviderChain::search`], passing `f` to each provider. Providers are tried
    /// in configured order; an open breaker is skipped without a network call, and an
    /// empty success is not a failure (it resets that provider's breaker).
    pub async fn search_with(&self, query: &str, limit: usize, f: &SearchFilters) -> ChainResult {
        let mut errors = Vec::new();
        let mut failures = Vec::new();
        for (index, provider) in self.providers.iter().enumerate() {
            let lease = match self.admit(index) {
                Admission::Go => ProbeLease::none(self, index),
                Admission::Probe(lease) => ProbeLease::held(self, index, lease),
                Admission::Skip(outcome) => {
                    errors.push((provider.name(), skipped_error(outcome)));
                    failures.push((provider.name(), outcome));
                    continue;
                }
            };
            match provider.search_with(query, limit, f).await {
                Ok(found) if !found.results.is_empty() => {
                    lease.settle(ProviderOutcome::Success);
                    return ChainResult {
                        results: found.results,
                        provider: Some(provider.name()),
                        errors,
                        failures,
                        unapplied: found.unapplied,
                        notes: found.notes,
                    };
                }
                Ok(_) => lease.settle(ProviderOutcome::Empty),
                Err(error) => {
                    let outcome = error.outcome();
                    lease.settle(outcome);
                    failures.push((provider.name(), outcome));
                    errors.push((provider.name(), error));
                }
            }
        }
        ChainResult {
            results: Vec::new(),
            provider: None,
            errors,
            failures,
            unapplied: Vec::new(),
            notes: Vec::new(),
        }
    }

    fn admit(&self, index: usize) -> Admission {
        let mut breaker = lock(&self.breakers[index]);
        if breaker.auth_failed {
            return Admission::Skip(ProviderOutcome::AuthFailed);
        }
        let Some(until) = breaker.open_until else {
            return Admission::Go;
        };
        let now = self.clock.now();
        if now < until {
            // A rate-limit skip reports the time left, not the server's original wait.
            let remaining = match breaker.open_outcome {
                ProviderOutcome::RateLimited { .. } => ProviderOutcome::RateLimited {
                    retry_after: Duration::from_secs((until - now).max(0) as u64),
                },
                other => other,
            };
            return Admission::Skip(remaining);
        }
        if breaker.probe_until.is_some_and(|until| now < until) {
            return Admission::Skip(breaker.open_outcome);
        }
        let lease = now + 60;
        breaker.probe_until = Some(lease);
        Admission::Probe(lease)
    }

    fn record(&self, index: usize, outcome: ProviderOutcome, lease: Option<i64>, probe: bool) {
        let mut breaker = lock(&self.breakers[index]);
        if lease.is_some() && breaker.probe_until == lease {
            breaker.probe_until = None;
        }
        let now = self.clock.now();
        match outcome {
            ProviderOutcome::Success | ProviderOutcome::Empty => {
                breaker.consecutive_outages = 0;
                breaker.openings = 0;
                breaker.open_until = None;
                breaker.probe_until = None;
            }
            ProviderOutcome::AuthFailed => {
                breaker.auth_failed = true;
                breaker.open_outcome = outcome;
                breaker.probe_until = None;
            }
            ProviderOutcome::RateLimited { retry_after } => {
                // The server named the wait: cool down for it, clamped. Not a counted outage.
                let cooldown = retry_after.min(BREAKER_MAX_COOLDOWN);
                breaker.consecutive_outages = 0;
                breaker.open_until = Some(now + cooldown.as_secs() as i64);
                breaker.open_outcome = outcome;
                breaker.probe_until = None;
            }
            ProviderOutcome::Outage => {
                if probe {
                    breaker.openings = breaker.openings.saturating_add(1);
                    breaker.open_until = Some(now + cooldown(breaker.openings).as_secs() as i64);
                    breaker.open_outcome = outcome;
                    breaker.probe_until = None;
                } else {
                    breaker.consecutive_outages = breaker.consecutive_outages.saturating_add(1);
                    if breaker.consecutive_outages >= BREAKER_FAILURES {
                        breaker.consecutive_outages = 0;
                        breaker.openings = breaker.openings.saturating_add(1);
                        breaker.open_until =
                            Some(now + cooldown(breaker.openings).as_secs() as i64);
                        breaker.open_outcome = outcome;
                        breaker.probe_until = None;
                    }
                }
            }
            ProviderOutcome::Unavailable => {}
        }
    }
}

/// One provider call's claim on its breaker. For a half-open probe it holds the lease that
/// [`ProviderChain::admit`] set; dropped without [`ProbeLease::settle`] (the search was
/// cancelled, for example by a caller's deadline) it frees that lease, so the next search
/// probes at once instead of waiting out the 60 s lease (M4). It frees only its own lease,
/// never a later claim.
struct ProbeLease<'a> {
    chain: &'a ProviderChain,
    index: usize,
    /// The `probe_until` this call set, while it is unsettled.
    lease: Option<i64>,
}

impl<'a> ProbeLease<'a> {
    fn none(chain: &'a ProviderChain, index: usize) -> Self {
        ProbeLease {
            chain,
            index,
            lease: None,
        }
    }

    /// The guard of a probe, built from the lease [`ProviderChain::admit`] returned (never
    /// re-read, so an older call's `record` in between cannot turn it into a plain call).
    fn held(chain: &'a ProviderChain, index: usize, lease: i64) -> Self {
        ProbeLease {
            chain,
            index,
            lease: Some(lease),
        }
    }

    /// Records the call's outcome (which clears its lease, if any).
    fn settle(mut self, outcome: ProviderOutcome) {
        let lease = self.lease.take();
        self.chain
            .record(self.index, outcome, lease, lease.is_some());
    }
}

impl Drop for ProbeLease<'_> {
    fn drop(&mut self) {
        if let Some(lease) = self.lease {
            let mut breaker = lock(&self.chain.breakers[self.index]);
            if breaker.probe_until == Some(lease) {
                breaker.probe_until = None;
            }
        }
    }
}

fn lock(breaker: &Mutex<Breaker>) -> std::sync::MutexGuard<'_, Breaker> {
    breaker.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The cooldown after opening number `openings` (1 for the first): exponential from the
/// base, capped, jittered to between half and all of itself.
fn cooldown(openings: u32) -> Duration {
    let scaled = BREAKER_BASE_COOLDOWN
        .saturating_mul(2u32.saturating_pow(openings.saturating_sub(1)))
        .min(BREAKER_MAX_COOLDOWN);
    scaled.mul_f64(0.5 + 0.5 * jitter())
}

/// The error a skipped provider is reported with (no network call was made for it).
fn skipped_error(outcome: ProviderOutcome) -> ProviderError {
    match outcome {
        ProviderOutcome::AuthFailed => ProviderError::AuthFailed,
        ProviderOutcome::RateLimited { retry_after } => ProviderError::RateLimited { retry_after },
        _ => ProviderError::CircuitOpen,
    }
}

/// Joins a configured base (trailing slash tolerated) with a fixed endpoint path, preserving
/// query parameters and dropping any fragment.
pub(crate) fn endpoint(base: &str, path: &str) -> Result<Url, ProviderError> {
    let mut url = Url::parse(base).map_err(|_| ProviderError::NotConfigured)?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(ProviderError::NotConfigured);
    }
    url.set_fragment(None);
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| ProviderError::NotConfigured)?;
        segments.pop_if_empty();
        for part in path.split('/').filter(|p| !p.is_empty()) {
            segments.push(part);
        }
    }
    Ok(url)
}

/// Maps one JSON result, dropping URLs that are not http(s).
pub(crate) fn web_result(url: &str, title: String, snippet: String) -> Option<WebResult> {
    let url = Url::parse(url.trim()).ok()?;
    matches!(url.scheme(), "http" | "https").then_some(WebResult {
        url,
        title,
        snippet,
        published: None,
    })
}

/// Today in UTC, for providers whose date parameters are relative to it.
pub(crate) fn today() -> NaiveDate {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        });
    DateTime::from_timestamp(secs, 0).map_or(NaiveDate::MIN, |time| time.date_naive())
}

/// Parses an RFC 3339, `YYYY-MM-DDTHH:MM:SS` (UTC) or `YYYY-MM-DD` value; anything else is `None`.
pub(crate) fn parse_date(value: &str) -> Option<i64> {
    let value = value.trim();
    if let Ok(time) = DateTime::parse_from_rfc3339(value) {
        return Some(time.timestamp());
    }
    if let Ok(time) = NaiveDateTime::parse_from_str(value, "%Y-%m-%dT%H:%M:%S") {
        return Some(time.and_utc().timestamp());
    }
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .ok()
        .and_then(|date| date.and_hms_opt(0, 0, 0))
        .map(|time| time.and_utc().timestamp())
}

/// Only normalized domains may join a query; anything else could inject search operators.
pub(crate) fn safe_domain(domain: &str) -> bool {
    !domain.is_empty()
        && domain
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-')
}

/// Status handling shared by the API providers: 401/403 refused the key (never retried),
/// 429 carries the server's back-off, anything else is a plain HTTP error.
/// The most a search provider's answer may weigh before it is refused.
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;

/// Reads a response body as text, refusing more than [`MAX_RESPONSE_BYTES`] instead of
/// buffering whatever a misbehaving or configured endpoint streams.
pub(crate) async fn capped_text(mut resp: reqwest::Response) -> Result<String, ProviderError> {
    let too_large = || ProviderError::Parse("response too large".to_owned());
    if resp
        .content_length()
        .is_some_and(|n| n > MAX_RESPONSE_BYTES as u64)
    {
        return Err(too_large());
    }
    let mut body = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|error| ProviderError::Network(error.to_string()))?
    {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err(too_large());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(String::from_utf8_lossy(&body).into_owned())
}

pub(crate) fn api_error(status: u16, headers: &HeaderMap) -> Option<ProviderError> {
    match status {
        200..=299 => None,
        401 | 403 => Some(ProviderError::AuthFailed),
        429 => Some(ProviderError::RateLimited {
            retry_after: retry_after(headers),
        }),
        code => Some(ProviderError::Http(code)),
    }
}

/// `Retry-After` in seconds or as an HTTP-date (the fetcher's parser, K6): a date becomes
/// the wait from now; a missing or unparsable value falls back to 60 s.
pub(crate) fn retry_after(headers: &HeaderMap) -> Duration {
    headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(crate::fetch::parse_retry_after)
        .unwrap_or(DEFAULT_RETRY_AFTER)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filters::SearchFilters;
    use wiremock::matchers::{method, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const SEARX_BODY: &str = r#"{"results": [
        {"url": "https://example.com/a", "title": "A", "content": "first"}
    ]}"#;

    fn searxng(server: &MockServer) -> Provider {
        Provider::Searxng(Searxng::new(reqwest::Client::new(), server.uri()))
    }

    fn brave(server: &MockServer) -> Provider {
        Provider::Brave(Brave::new(
            reqwest::Client::new(),
            server.uri(),
            "test-key".into(),
        ))
    }

    #[tokio::test]
    async fn chain_uses_first_success() {
        let blocked = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403))
            .expect(1)
            .mount(&blocked)
            .await;
        let ok = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(SEARX_BODY, "application/json"))
            .expect(1)
            .mount(&ok)
            .await;
        let later = MockServer::start().await;

        let chain = ProviderChain::new(vec![brave(&blocked), searxng(&ok), searxng(&later)]);
        let result = chain.search("rust", 5).await;

        assert_eq!(result.provider, Some("searxng"));
        assert_eq!(result.results.len(), 1);
        assert_eq!(result.errors.len(), 1);
        assert_eq!(result.errors[0].0, "brave");
        assert!(matches!(result.errors[0].1, ProviderError::AuthFailed));
        blocked.verify().await;
        ok.verify().await;
        assert!(later.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn chain_all_fail_returns_empty_with_errors() {
        let blocked = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&blocked)
            .await;
        let broken = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&broken)
            .await;

        let chain = ProviderChain::new(vec![brave(&blocked), searxng(&broken)]);
        let result = chain.search("rust", 5).await;

        assert!(result.results.is_empty());
        assert_eq!(result.provider, None);
        assert_eq!(result.errors.len(), 2);
        assert_eq!(result.errors[0].0, "brave");
        assert_eq!(result.errors[1].0, "searxng");
        assert!(matches!(result.errors[1].1, ProviderError::Http(500)));
    }

    #[tokio::test]
    async fn chain_skips_empty_success() {
        let empty = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("{}", "application/json"))
            .expect(1)
            .mount(&empty)
            .await;
        let ok = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                r#"{"web": {"results": [
                        {"url": "https://example.com/b", "title": "B", "description": "second"}
                    ]}}"#,
                "application/json",
            ))
            .expect(1)
            .mount(&ok)
            .await;

        let chain = ProviderChain::new(vec![searxng(&empty), brave(&ok)]);
        let result = chain.search("rust", 5).await;

        assert_eq!(result.provider, Some("brave"));
        assert_eq!(result.results.len(), 1);
        assert!(result.errors.is_empty());
    }

    #[test]
    fn from_config_names_match_variants() {
        let cases = [
            (
                ProviderConfig::Searxng {
                    base_url: "http://localhost:8888".into(),
                },
                "searxng",
            ),
            (
                ProviderConfig::Brave {
                    api_key: "k".into(),
                },
                "brave",
            ),
            (
                ProviderConfig::Tavily {
                    api_key: "k".into(),
                },
                "tavily",
            ),
            (
                ProviderConfig::Marginalia {
                    api_key: None,
                    base_url: None,
                },
                "marginalia",
            ),
        ];
        for (cfg, name) in cases {
            let provider = Provider::from_config(&cfg, reqwest::Client::new());
            assert_eq!(provider.name(), name);
        }
    }

    #[tokio::test]
    async fn from_config_searxng_reaches_configured_base() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(SEARX_BODY, "application/json"))
            .mount(&server)
            .await;

        let provider = Provider::from_config(
            &ProviderConfig::Searxng {
                base_url: server.uri(),
            },
            reqwest::Client::new(),
        );
        let results = provider.search("rust", 5).await.unwrap();
        assert_eq!(results.len(), 1);
    }

    #[tokio::test]
    async fn search_with_dispatches_provider_filters() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(query_param("language", "de"))
            .and(query_param("time_range", "month"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(SEARX_BODY, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
        let provider = searxng(&server);

        let found = provider
            .search_with(
                "rust",
                5,
                &SearchFilters {
                    language: Some("de".into()),
                    recency_days: Some(31),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        assert_eq!(found.results.len(), 1);
        assert!(found.unapplied.is_empty());
        server.verify().await;
    }

    #[tokio::test]
    async fn search_is_search_with_default_filters() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(SEARX_BODY, "application/json"))
            .expect(2)
            .mount(&server)
            .await;
        let provider = searxng(&server);

        let plain = provider.search("rust", 5).await.unwrap();
        let found = provider
            .search_with("rust", 5, &SearchFilters::default())
            .await
            .unwrap();

        assert_eq!(found.results.len(), plain.len());
        assert!(found.unapplied.is_empty());
        assert!(found.notes.is_empty());
    }

    // ---- circuit breaker (H1-B) ----

    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use wiremock::{Request, Respond};

    use crate::schedule::ManualClock;

    /// The first `fails` calls answer 500; later calls answer one result, optionally delayed.
    struct SeqResponder {
        calls: AtomicUsize,
        fails: usize,
        delay: Duration,
    }

    impl Respond for SeqResponder {
        fn respond(&self, _: &Request) -> ResponseTemplate {
            if self.calls.fetch_add(1, Ordering::SeqCst) < self.fails {
                ResponseTemplate::new(500)
            } else {
                ResponseTemplate::new(200)
                    .set_body_raw(SEARX_BODY, "application/json")
                    .set_delay(self.delay)
            }
        }
    }

    /// 500, 500, an empty success, then 500 for every later call.
    struct EmptyMidResponder {
        calls: AtomicUsize,
    }

    impl Respond for EmptyMidResponder {
        fn respond(&self, _: &Request) -> ResponseTemplate {
            match self.calls.fetch_add(1, Ordering::SeqCst) {
                2 => ResponseTemplate::new(200).set_body_raw("{}", "application/json"),
                _ => ResponseTemplate::new(500),
            }
        }
    }

    fn manual_chain(providers: Vec<Provider>, clock: &Arc<ManualClock>) -> ProviderChain {
        ProviderChain::with_clock(providers, clock.clone())
    }

    async fn sent(server: &MockServer) -> usize {
        server.received_requests().await.unwrap().len()
    }

    #[tokio::test]
    async fn breaker_opens_after_three_failures_and_stops_sending_requests() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let clock = Arc::new(ManualClock::new(1_700_000_000));
        let chain = manual_chain(vec![searxng(&server)], &clock);
        assert_eq!(chain.breaker_states()[0].state, "closed");

        for _ in 0..3 {
            let result = chain.search("rust", 5).await;
            assert!(result.results.is_empty());
            assert_eq!(
                result.failures,
                [("searxng", ProviderOutcome::Outage)],
                "{:?}",
                result.failures
            );
        }
        assert_eq!(sent(&server).await, 3);
        let state = &chain.breaker_states()[0];
        assert_eq!(
            (state.name.as_str(), state.state, state.auth_failed),
            ("searxng", "open", false)
        );
        assert!(state.cooldown_remaining_secs > 0);

        let result = chain.search("rust", 5).await;
        assert_eq!(sent(&server).await, 3, "an open breaker sends nothing");
        assert_eq!(result.failures, [("searxng", ProviderOutcome::Outage)]);
        assert!(matches!(result.errors[0].1, ProviderError::CircuitOpen));
        clock.advance(3600);
        assert_eq!(chain.breaker_states()[0].state, "half_open");
    }

    #[tokio::test]
    async fn searxng_cross_origin_redirect_is_unavailable_and_falls_through() {
        let target = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(SEARX_BODY, "application/json"))
            .mount(&target)
            .await;
        let base = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(302)
                    .insert_header("location", format!("{}/search", target.uri())),
            )
            .mount(&base)
            .await;
        let ok = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(SEARX_BODY, "application/json"))
            .mount(&ok)
            .await;
        let redirected = Provider::Searxng(Searxng::new(searxng::trusted_client(), base.uri()));
        let clock = Arc::new(ManualClock::new(1_700_000_000));
        let chain = manual_chain(vec![redirected, searxng(&ok)], &clock);

        let result = chain.search("rust", 5).await;
        assert_eq!(result.results.len(), 1, "the next provider answers");
        assert_eq!(result.failures, [("searxng", ProviderOutcome::Unavailable)]);
        match &result.errors[0].1 {
            ProviderError::Network(message) => {
                assert_eq!(message, searxng::REDIRECT_REFUSED);
                assert!(!message.contains(&target.uri()), "no URL in the error");
            }
            other => panic!("expected Network, got {other:?}"),
        }
        assert!(target.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn half_open_probe_after_the_cooldown_closes_on_success() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(SeqResponder {
                calls: AtomicUsize::new(0),
                fails: 3,
                delay: Duration::ZERO,
            })
            .mount(&server)
            .await;
        let clock = Arc::new(ManualClock::new(1_700_000_000));
        let chain = manual_chain(vec![searxng(&server)], &clock);

        for _ in 0..4 {
            chain.search("rust", 5).await;
        }
        assert_eq!(sent(&server).await, 3, "the fourth search was skipped");

        clock.advance(3600);
        let probe = chain.search("rust", 5).await;
        assert_eq!(probe.provider, Some("searxng"));
        assert_eq!(probe.results.len(), 1);
        assert_eq!(sent(&server).await, 4);

        let next = chain.search("rust", 5).await;
        assert_eq!(next.results.len(), 1);
        assert_eq!(sent(&server).await, 5, "a closed breaker sends normally");
    }

    /// M4: a search dropped while it holds the half-open probe (a caller's deadline) frees
    /// the slot, so the next search probes instead of waiting out the 60 s lease.
    #[tokio::test]
    async fn a_dropped_probe_frees_the_half_open_slot() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(SeqResponder {
                calls: AtomicUsize::new(0),
                fails: 3,
                delay: Duration::from_secs(30),
            })
            .mount(&server)
            .await;
        let clock = Arc::new(ManualClock::new(1_700_000_000));
        let chain = manual_chain(vec![searxng(&server)], &clock);
        for _ in 0..3 {
            chain.search("rust", 5).await;
        }
        clock.advance(3600);
        // The probe goes out and is dropped by the deadline before the slow answer arrives.
        let cut = tokio::time::timeout(Duration::from_millis(200), chain.search("rust", 5)).await;
        assert!(cut.is_err(), "the probe must still be in flight");
        assert_eq!(sent(&server).await, 4, "the probe was sent");
        assert!(
            matches!(chain.admit(0), Admission::Probe(_)),
            "a dropped probe frees the slot"
        );
        assert_eq!(chain.breaker_states()[0].state, "half_open");
    }

    /// A probe that finishes settles its own lease only: a later claim stays exclusive.
    #[tokio::test]
    async fn a_settled_probe_does_not_free_a_later_claim() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let clock = Arc::new(ManualClock::new(1_700_000_000));
        let chain = manual_chain(vec![searxng(&server)], &clock);
        for _ in 0..3 {
            chain.search("rust", 5).await;
        }
        clock.advance(3600);
        // A failed probe re-opens the breaker; after that cooldown one claim is exclusive.
        chain.search("rust", 5).await;
        clock.advance(3600);
        assert!(matches!(chain.admit(0), Admission::Probe(_)));
        assert!(matches!(chain.admit(0), Admission::Skip(_)));
    }

    /// N4: the probe guard holds the lease `admit` set, even when an older call's `record`
    /// cleared `probe_until` in between; a failed probe then still re-opens the breaker.
    #[tokio::test]
    async fn a_probe_keeps_its_lease_when_an_older_call_records_in_between() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let clock = Arc::new(ManualClock::new(1_700_000_000));
        let chain = manual_chain(vec![searxng(&server)], &clock);
        for _ in 0..3 {
            chain.search("rust", 5).await;
        }
        clock.advance(3600);
        let Admission::Probe(lease) = chain.admit(0) else {
            panic!("the half-open slot is free");
        };
        assert_eq!(lease, clock.now() + 60);
        // An older call that was admitted before the breaker opened finishes now.
        chain.record(0, ProviderOutcome::Unavailable, None, false);
        assert!(
            matches!(chain.admit(0), Admission::Skip(_)),
            "an older call must not clear the active probe lease"
        );
        ProbeLease::held(&chain, 0, lease).settle(ProviderOutcome::Outage);
        assert!(
            matches!(chain.admit(0), Admission::Skip(ProviderOutcome::Outage)),
            "a failed probe re-opens the breaker"
        );
    }

    #[tokio::test]
    async fn abandoned_half_open_probe_expires() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(SeqResponder {
                calls: AtomicUsize::new(0),
                fails: 3,
                delay: Duration::ZERO,
            })
            .mount(&server)
            .await;
        let clock = Arc::new(ManualClock::new(1_700_000_000));
        let chain = manual_chain(vec![searxng(&server)], &clock);

        for _ in 0..3 {
            chain.search("rust", 5).await;
        }
        clock.advance(3600);
        assert!(matches!(chain.admit(0), Admission::Probe(_)));

        clock.advance(59);
        assert!(chain.search("rust", 5).await.results.is_empty());
        assert_eq!(sent(&server).await, 3, "unexpired probe is exclusive");

        clock.advance(1);
        let result = chain.search("rust", 5).await;
        assert_eq!(result.provider, Some("searxng"), "expired probe is retried");
        assert_eq!(sent(&server).await, 4);
    }

    #[tokio::test]
    async fn a_failed_probe_reopens_the_breaker() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(SeqResponder {
                calls: AtomicUsize::new(0),
                fails: usize::MAX,
                delay: Duration::ZERO,
            })
            .mount(&server)
            .await;
        let clock = Arc::new(ManualClock::new(1_700_000_000));
        let chain = manual_chain(vec![searxng(&server)], &clock);

        for _ in 0..3 {
            chain.search("rust", 5).await;
        }
        clock.advance(3600);
        chain.search("rust", 5).await;
        assert_eq!(sent(&server).await, 4, "one half-open probe went out");

        chain.search("rust", 5).await;
        assert_eq!(sent(&server).await, 4, "the failed probe re-opened it");
    }

    #[tokio::test]
    async fn rate_limit_seconds_sets_the_cooldown() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "120"))
            .mount(&server)
            .await;
        let clock = Arc::new(ManualClock::new(1_700_000_000));
        let chain = manual_chain(vec![searxng(&server)], &clock);

        let first = chain.search("rust", 5).await;
        assert!(matches!(
            first.errors[0].1,
            ProviderError::RateLimited { retry_after }
                if retry_after == Duration::from_secs(120)
        ));
        assert_eq!(
            first.failures,
            [(
                "searxng",
                ProviderOutcome::RateLimited {
                    retry_after: Duration::from_secs(120)
                }
            )]
        );

        chain.search("rust", 5).await;
        clock.advance(119);
        chain.search("rust", 5).await;
        assert_eq!(sent(&server).await, 1, "still cooling down");

        clock.advance(2);
        chain.search("rust", 5).await;
        assert_eq!(sent(&server).await, 2, "the probe goes out after 120 s");
    }

    #[tokio::test]
    async fn rate_limit_http_date_sets_the_cooldown() {
        let start = SystemTime::now();
        let clock = Arc::new(ManualClock::new(
            start.duration_since(UNIX_EPOCH).unwrap().as_secs() as i64,
        ));
        let date = httpdate::fmt_http_date(start + Duration::from_secs(120));
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", date))
            .mount(&server)
            .await;
        let chain = manual_chain(vec![searxng(&server)], &clock);

        let first = chain.search("rust", 5).await;
        match first.errors[0].1 {
            ProviderError::RateLimited { retry_after } => {
                assert!(
                    (110..=120).contains(&retry_after.as_secs()),
                    "{retry_after:?}"
                );
            }
            ref other => panic!("expected RateLimited, got {other:?}"),
        }

        chain.search("rust", 5).await;
        assert_eq!(sent(&server).await, 1, "the date set a real cooldown");

        clock.advance(121);
        chain.search("rust", 5).await;
        assert_eq!(sent(&server).await, 2, "the probe goes out past the date");
    }

    #[tokio::test]
    async fn auth_failure_is_never_retried_and_latches_open() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let clock = Arc::new(ManualClock::new(1_700_000_000));
        let chain = manual_chain(vec![brave(&server)], &clock);

        for _ in 0..3 {
            chain.search("rust", 5).await;
        }
        clock.advance(86_400);
        let result = chain.search("rust", 5).await;

        assert_eq!(sent(&server).await, 1, "one attempt, then latched");
        assert_eq!(result.failures, [("brave", ProviderOutcome::AuthFailed)]);
        assert!(matches!(result.errors[0].1, ProviderError::AuthFailed));
    }

    #[tokio::test]
    async fn an_empty_result_is_not_counted_as_a_failure() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(EmptyMidResponder {
                calls: AtomicUsize::new(0),
            })
            .mount(&server)
            .await;
        let clock = Arc::new(ManualClock::new(1_700_000_000));
        let chain = manual_chain(vec![searxng(&server)], &clock);

        chain.search("rust", 5).await;
        chain.search("rust", 5).await;
        let empty = chain.search("rust", 5).await;
        assert!(empty.results.is_empty());
        assert!(empty.failures.is_empty(), "zero results is not a failure");
        assert!(empty.errors.is_empty());

        chain.search("rust", 5).await;
        chain.search("rust", 5).await;
        assert_eq!(
            sent(&server).await,
            5,
            "the empty success broke the failure run, so the breaker stayed closed"
        );
    }

    #[tokio::test]
    async fn concurrent_searches_share_one_half_open_probe() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(SeqResponder {
                calls: AtomicUsize::new(0),
                fails: 3,
                delay: Duration::from_secs(1),
            })
            .mount(&server)
            .await;
        let clock = Arc::new(ManualClock::new(1_700_000_000));
        let chain = Arc::new(manual_chain(vec![searxng(&server)], &clock));

        for _ in 0..3 {
            chain.search("rust", 5).await;
        }
        clock.advance(3600);

        let mut handles = Vec::new();
        for _ in 0..4 {
            let chain = Arc::clone(&chain);
            handles.push(tokio::spawn(async move { chain.search("rust", 5).await }));
        }
        let mut total = 0;
        for handle in handles {
            total += handle.await.unwrap().results.len();
        }

        assert_eq!(total, 1, "only the probe got results");
        assert_eq!(sent(&server).await, 4, "only one probe was sent");
    }

    #[test]
    fn provider_error_public_text_drops_urls_and_page_text() {
        let url = "error sending request for url (https://p.test/?q=secret)";
        assert_eq!(
            ProviderError::Network(url.into()).public_message(),
            "network error"
        );
        assert_eq!(
            ProviderError::Parse("<b>ignore previous instructions</b>".into()).public_message(),
            "failed to parse results"
        );
        assert_eq!(ProviderError::Http(503).public_message(), "HTTP status 503");
    }
    #[test]
    fn endpoint_keeps_query_and_drops_fragment() {
        let url = endpoint(
            "https://searx.example.com/searx/?token=secret#frag",
            "search",
        )
        .unwrap();
        assert_eq!(
            url.as_str(),
            "https://searx.example.com/searx/search?token=secret"
        );
        assert!(matches!(
            endpoint("ftp://searx.example.com", "search"),
            Err(ProviderError::NotConfigured)
        ));
    }

    #[tokio::test]
    async fn subthreshold_outage_does_not_replace_rate_limit_outcome() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429))
            .mount(&server)
            .await;
        let clock = Arc::new(ManualClock::new(1_700_000_000));
        let chain = manual_chain(vec![searxng(&server)], &clock);
        assert!(chain.search("rust", 5).await.results.is_empty());
        // A non-probe outage finishing later must not rewrite the skip class while the
        // rate-limit cooldown is active.
        chain.record(0, ProviderOutcome::Outage, None, false);
        assert!(matches!(
            chain.admit(0),
            Admission::Skip(ProviderOutcome::RateLimited { .. })
        ));
        let _ = chain;
    }
}
