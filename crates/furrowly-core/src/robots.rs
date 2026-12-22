//! robots.txt policy: per-origin cache, fetched through the guarded [`Fetcher`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use texting_robots::Robot;

use crate::fetch::{Accept, Body, FetchError, FetchOptions, FetchOutcome, Fetcher};
use crate::urlnorm::{Url, host_key};

const AGENT: &str = "Furrowly";
const TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Failure-derived verdicts are retried soon, so a blip does not block a site for a day.
const FAILURE_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_BYTES: usize = 512 * 1024;
/// Origins kept in the cache at once.
const MAX_ENTRIES: usize = 4096;
/// Longest `Crawl-delay` we honour. Deliberately below "as given": a hostile or typo'd value
/// (`1e18`) must not park a host for years. Negative, NaN and unparseable values count as none.
pub const MAX_CRAWL_DELAY: Duration = Duration::from_secs(600);

enum Policy {
    AllowAll,
    DisallowAll(Option<String>),
    Rules(Robot),
}

/// When the verdict was cached, how long it stays valid, and the verdict.
type Entry = (Instant, Duration, Arc<Policy>);

/// What robots.txt says about one URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RobotsPolicy {
    pub allowed: bool,
    /// `Crawl-delay` from the site, capped at [`MAX_CRAWL_DELAY`].
    pub crawl_delay: Option<Duration>,
    /// `Sitemap:` lines, kept only when they sit on the robots.txt host.
    pub sitemaps: Vec<Url>,
    /// The verdict comes from a robots.txt failure (5xx, 429, network error, unusable body), so it
    /// is likely transient and worth retrying soon.
    pub unreachable: bool,
    /// Specific fetch/block reason when `unreachable` is true (e.g. blocked private address or
    /// network error). `None` for generic/HTTP 429/5xx robots failures.
    pub reason: Option<String>,
}

/// A metered robots lookup: the policy (`None` when the daily allowance deferred the fetch, so
/// nothing was decided or cached) and the body bytes downloaded for it (0 on a cache hit).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RobotsFetch {
    pub policy: Option<RobotsPolicy>,
    pub bytes_read: u64,
    /// robots.txt was requested from the network (not served from the cache).
    pub network: bool,
}

/// Caches each origin's robots.txt verdict for 24 hours (5 minutes when it came from a failure).
#[derive(Default)]
pub struct RobotsCache {
    entries: Mutex<HashMap<String, Entry>>,
}

impl RobotsCache {
    /// Stores a verdict, first dropping expired entries and, past [`MAX_ENTRIES`], everything:
    /// a long-running engine that meets many origins must not keep every parsed file forever.
    fn remember(&self, origin: String, ttl: Duration, policy: Arc<Policy>) {
        if let Ok(mut map) = self.entries.lock() {
            map.retain(|_, (at, ttl, _)| at.elapsed() < *ttl);
            if map.len() >= MAX_ENTRIES {
                map.clear();
            }
            map.insert(origin, (Instant::now(), ttl, policy));
        }
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `url` may be indexed. 4xx (except 429) or a JSON, PDF, image or archive 2xx on
    /// robots.txt allows everything; 429, 5xx, a network failure or a blocked fetch disallows
    /// everything. Any other 2xx body is parsed as rules, whatever Content-Type it carries.
    pub async fn allowed(&self, fetcher: &Fetcher, url: &Url) -> bool {
        self.policy(fetcher, url).await.allowed
    }

    /// Caches an allow-everything verdict for `url`'s origin, as a crawl of it would have
    /// (tests that need a robots-cache window without a network).
    #[cfg(test)]
    pub(crate) fn allow_all_for_test(&self, url: &Url) {
        if let Ok(mut map) = self.entries.lock() {
            let origin = url.origin().ascii_serialization();
            map.insert(origin, (Instant::now(), TTL, Arc::new(Policy::AllowAll)));
        }
    }

    /// Same cache and failure rules as [`allowed`](Self::allowed), plus crawl delay and sitemaps.
    pub async fn policy(&self, fetcher: &Fetcher, url: &Url) -> RobotsPolicy {
        self.policy_metered(fetcher, url, None)
            .await
            .policy
            .unwrap_or_else(|| verdict(&Policy::DisallowAll(None), url))
    }

    /// Like [`policy`](Self::policy), but the robots.txt fetch reads at most `max_bytes` (the
    /// daily allowance) and reports the bytes it read. Hitting the cap defers: no policy, no
    /// caching.
    pub async fn policy_metered(
        &self,
        fetcher: &Fetcher,
        url: &Url,
        max_bytes: Option<usize>,
    ) -> RobotsFetch {
        let origin = url.origin().ascii_serialization();
        let cached = self.entries.lock().ok().and_then(|map| {
            map.get(&origin)
                .filter(|(at, ttl, _)| at.elapsed() < *ttl)
                .map(|(_, _, policy)| Arc::clone(policy))
        });
        let network = cached.is_none();
        let (policy, bytes_read) = match cached {
            Some(policy) => (Some(policy), 0),
            None => {
                let (loaded, bytes_read) = load(fetcher, url, max_bytes).await;
                let policy = loaded.map(|(policy, ttl)| {
                    let policy = Arc::new(policy);
                    self.remember(origin, ttl, Arc::clone(&policy));
                    policy
                });
                (policy, bytes_read)
            }
        };
        RobotsFetch {
            policy: policy.map(|policy| verdict(&policy, url)),
            bytes_read,
            network,
        }
    }
}

fn verdict(policy: &Policy, url: &Url) -> RobotsPolicy {
    match policy {
        Policy::AllowAll => RobotsPolicy {
            allowed: true,
            crawl_delay: None,
            sitemaps: Vec::new(),
            unreachable: false,
            reason: None,
        },
        // Only failures produce DisallowAll.
        Policy::DisallowAll(reason) => RobotsPolicy {
            allowed: false,
            crawl_delay: None,
            sitemaps: Vec::new(),
            unreachable: true,
            reason: reason.clone(),
        },
        Policy::Rules(robot) => {
            let host = host_key(url);
            RobotsPolicy {
                allowed: robot.allowed(url.as_str()),
                crawl_delay: robot
                    .delay
                    .and_then(|secs| Duration::try_from_secs_f32(secs).ok())
                    .map(|delay| delay.min(MAX_CRAWL_DELAY)),
                sitemaps: robot
                    .sitemaps
                    .iter()
                    .filter_map(|text| Url::parse(text).ok())
                    .filter(|sitemap| {
                        matches!(sitemap.scheme(), "http" | "https") && host_key(sitemap) == host
                    })
                    .collect(),
                unreachable: false,
                reason: None,
            }
        }
    }
}

/// The policy and how long to cache it (`None` when the allowance deferred the fetch), plus the
/// body bytes downloaded.
async fn load(
    fetcher: &Fetcher,
    url: &Url,
    max_bytes: Option<usize>,
) -> (Option<(Policy, Duration)>, u64) {
    let Ok(robots_url) = url.join("/robots.txt") else {
        return (Some((Policy::DisallowAll(None), FAILURE_TTL)), 0);
    };
    let opts = FetchOptions {
        accept: Accept::Robots,
        max_bytes,
        ..FetchOptions::default()
    };
    match fetcher.fetch_with(&robots_url, &opts).await {
        Ok(FetchOutcome::Fetched(page)) => {
            let bytes_read = page.bytes_read;
            let loaded = match page.body {
                Body::Text(body) | Body::Html(body) => {
                    let mut end = body.len().min(MAX_BYTES);
                    while !body.is_char_boundary(end) {
                        end -= 1;
                    }
                    let policy = Robot::new(AGENT, &body.as_bytes()[..end])
                        .map_or(Policy::AllowAll, Policy::Rules);
                    (policy, TTL)
                }
                _ => (Policy::DisallowAll(None), FAILURE_TTL),
            };
            (Some(loaded), bytes_read)
        }
        Ok(FetchOutcome::NotModified { .. }) => (Some((Policy::DisallowAll(None), FAILURE_TTL)), 0),
        Err(error) => {
            let bytes_read = error.bytes_read();
            let cause = match error {
                FetchError::Interrupted { cause, .. } => *cause,
                other => other,
            };
            let loaded = match cause {
                FetchError::AllowanceExhausted { .. } => None,
                // A 2xx JSON, PDF, image or archive in its place (see `Accept::Robots`) holds no
                // rules, so nothing is disallowed.
                FetchError::UnsupportedType(_) => Some((Policy::AllowAll, TTL)),
                // 429 counts as unreachable (RFC 9309), like 5xx.
                FetchError::Http(status) if status != 429 && (400..500).contains(&status) => {
                    Some((Policy::AllowAll, TTL))
                }
                FetchError::Http(429)
                | FetchError::Http(500..=599)
                | FetchError::RateLimited { .. } => Some((Policy::DisallowAll(None), FAILURE_TTL)),
                other => Some((Policy::DisallowAll(Some(other.to_string())), FAILURE_TTL)),
            };
            (loaded, bytes_read)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::FetchLimits;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn a_robots_txt_over_the_reservation_is_cut_not_refused() {
        let server = MockServer::start().await;
        let body = format!(
            "User-agent: *\nDisallow: /private\n#{}\n",
            "x".repeat(600 * 1024)
        );
        Mock::given(path("/robots.txt"))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(&server)
            .await;
        let fetcher = Fetcher::new(FetchLimits {
            allow_private: true,
            ..FetchLimits::default()
        })
        .unwrap();
        let cache = RobotsCache::new();
        let url = Url::parse(&format!("{}/private", server.uri())).unwrap();
        let got = cache.policy_metered(&fetcher, &url, Some(MAX_BYTES)).await;
        let policy = got
            .policy
            .expect("a cut file still gives a verdict, not a deferral");
        assert!(
            !policy.allowed && !policy.unreachable,
            "the rule in the first lines applies"
        );
        assert_eq!(got.bytes_read, MAX_BYTES as u64);
    }

    #[test]
    fn the_cache_drops_expired_entries_and_stays_bounded() {
        let cache = RobotsCache::new();
        for n in 0..(MAX_ENTRIES + 10) {
            cache.remember(
                format!("https://h{n}.example"),
                Duration::ZERO,
                Arc::new(Policy::AllowAll),
            );
        }
        assert!(
            cache.entries.lock().unwrap().len() <= 1,
            "expired entries are dropped on insert"
        );
        for n in 0..(MAX_ENTRIES + 10) {
            cache.remember(
                format!("https://k{n}.example"),
                TTL,
                Arc::new(Policy::AllowAll),
            );
        }
        assert!(cache.entries.lock().unwrap().len() <= MAX_ENTRIES);
    }

    /// Which of `paths` the robots.txt answering with `response` allows.
    async fn allowed_paths(response: ResponseTemplate, paths: &[&str]) -> Vec<bool> {
        let server = MockServer::start().await;
        Mock::given(path("/robots.txt"))
            .respond_with(response)
            .mount(&server)
            .await;
        let fetcher = Fetcher::new(FetchLimits {
            allow_private: true,
            ..FetchLimits::default()
        })
        .unwrap();
        let cache = RobotsCache::new();
        let mut allowed = Vec::new();
        for p in paths {
            let url = Url::parse(&format!("{}{p}", server.uri())).unwrap();
            allowed.push(cache.allowed(&fetcher, &url).await);
        }
        allowed
    }

    async fn cached_ttl(response: ResponseTemplate) -> (bool, Duration) {
        let server = MockServer::start().await;
        Mock::given(path("/robots.txt"))
            .respond_with(response)
            .mount(&server)
            .await;
        let fetcher = Fetcher::new(FetchLimits {
            allow_private: true,
            ..FetchLimits::default()
        })
        .unwrap();
        let url = Url::parse(&format!("{}/page", server.uri())).unwrap();
        let cache = RobotsCache::new();
        let allowed = cache.allowed(&fetcher, &url).await;
        let ttl = cache.entries.lock().unwrap().values().next().unwrap().1;
        (allowed, ttl)
    }

    #[tokio::test]
    async fn failures_cache_briefly_and_successes_for_a_day() {
        let (allowed, ttl) = cached_ttl(ResponseTemplate::new(500)).await;
        assert!(!allowed);
        assert_eq!(ttl, FAILURE_TTL);

        // 429 and 503 (now `RateLimited`) stay "unreachable": disallow, short cache.
        for status in [429, 503] {
            let (allowed, ttl) = cached_ttl(ResponseTemplate::new(status)).await;
            assert!(!allowed, "{status}");
            assert_eq!(ttl, FAILURE_TTL, "{status}");
        }

        let (allowed, ttl) = cached_ttl(ResponseTemplate::new(404)).await;
        assert!(allowed);
        assert_eq!(ttl, TTL);

        let ok = ResponseTemplate::new(200).set_body_raw("User-agent: *\nAllow: /\n", "text/plain");
        let (allowed, ttl) = cached_ttl(ok).await;
        assert!(allowed);
        assert_eq!(ttl, TTL);
    }

    #[tokio::test]
    async fn structured_or_binary_robots_txt_has_no_rules_and_allows() {
        // registry.npmjs.org/robots.txt is a real npm package served as JSON.
        for (body, content_type) in [
            (r#"{"name":"robots.txt"}"#, "application/json"),
            ("x", "application/pdf"),
            ("x", "image/png"),
            ("x", "application/zip"),
        ] {
            let response = ResponseTemplate::new(200).set_body_raw(body, content_type);
            let (allowed, ttl) = cached_ttl(response).await;
            assert!(allowed, "{content_type}");
            assert_eq!(ttl, TTL, "{content_type}");
        }
    }

    /// RFC 9309: a downloaded file is parsed as rules whatever type it claims, so a sloppy
    /// Content-Type must not turn `Disallow:` into allow-everything.
    #[tokio::test]
    async fn rules_are_honoured_under_an_unknown_or_missing_content_type() {
        const RULES: &str = "User-agent: *\nDisallow: /private\n";
        let cases = [
            (
                "octet-stream",
                ResponseTemplate::new(200).set_body_raw(RULES, "application/octet-stream"),
            ),
            (
                "unknown",
                ResponseTemplate::new(200).set_body_raw(RULES, "application/x-robots"),
            ),
            ("missing", ResponseTemplate::new(200).set_body_bytes(RULES)),
        ];
        for (name, response) in cases {
            let allowed = allowed_paths(response, &["/private/x", "/public"]).await;
            assert_eq!(allowed, [false, true], "{name}");
        }
    }
}
