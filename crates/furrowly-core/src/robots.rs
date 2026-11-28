//! robots.txt policy: per-origin cache, fetched through the guarded [`Fetcher`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use texting_robots::Robot;

use crate::fetch::{FetchError, Fetcher};
use crate::urlnorm::Url;

const AGENT: &str = "Furrowly";
const TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Failure-derived verdicts are retried soon, so a blip does not block a site for a day.
const FAILURE_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_BYTES: usize = 512 * 1024;

enum Policy {
    AllowAll,
    DisallowAll,
    Rules(Robot),
}

/// When the verdict was cached, how long it stays valid, and the verdict.
type Entry = (Instant, Duration, Arc<Policy>);

/// Caches each origin's robots.txt verdict for 24 hours (5 minutes when it came from a failure).
#[derive(Default)]
pub struct RobotsCache {
    entries: Mutex<HashMap<String, Entry>>,
}

impl RobotsCache {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether `url` may be indexed. 4xx (except 429) on robots.txt allows everything; 429, 5xx, a
    /// network failure or a blocked fetch disallows everything.
    pub async fn allowed(&self, fetcher: &Fetcher, url: &Url) -> bool {
        let origin = url.origin().ascii_serialization();
        let cached = self.entries.lock().ok().and_then(|map| {
            map.get(&origin)
                .filter(|(at, ttl, _)| at.elapsed() < *ttl)
                .map(|(_, _, policy)| Arc::clone(policy))
        });
        let policy = match cached {
            Some(policy) => policy,
            None => {
                let (policy, ttl) = load(fetcher, url).await;
                let policy = Arc::new(policy);
                if let Ok(mut map) = self.entries.lock() {
                    map.insert(origin, (Instant::now(), ttl, Arc::clone(&policy)));
                }
                policy
            }
        };
        match &*policy {
            Policy::AllowAll => true,
            Policy::DisallowAll => false,
            Policy::Rules(robot) => robot.allowed(url.as_str()),
        }
    }
}

/// The policy and how long to cache it.
async fn load(fetcher: &Fetcher, url: &Url) -> (Policy, Duration) {
    let Ok(robots_url) = url.join("/robots.txt") else {
        return (Policy::DisallowAll, FAILURE_TTL);
    };
    match fetcher.fetch(&robots_url).await {
        Ok(page) => {
            let mut end = page.body.len().min(MAX_BYTES);
            while !page.body.is_char_boundary(end) {
                end -= 1;
            }
            let policy = Robot::new(AGENT, &page.body.as_bytes()[..end])
                .map_or(Policy::AllowAll, Policy::Rules);
            (policy, TTL)
        }
        // 429 counts as unreachable (RFC 9309), like 5xx.
        Err(FetchError::Http(status)) if status != 429 && (400..500).contains(&status) => {
            (Policy::AllowAll, TTL)
        }
        Err(_) => (Policy::DisallowAll, FAILURE_TTL),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fetch::FetchLimits;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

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

        let unsupported = ResponseTemplate::new(200).set_body_raw("x", "application/pdf");
        let (allowed, ttl) = cached_ttl(unsupported).await;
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
}
