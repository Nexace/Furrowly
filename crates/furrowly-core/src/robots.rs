//! robots.txt policy: per-origin cache, fetched through the guarded [`Fetcher`].

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use texting_robots::Robot;

use crate::fetch::{FetchError, Fetcher};
use crate::urlnorm::Url;

const AGENT: &str = "Furrowly";
const TTL: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_BYTES: usize = 512 * 1024;

enum Policy {
    AllowAll,
    DisallowAll,
    Rules(Robot),
}

/// Caches each origin's robots.txt verdict for 24 hours.
#[derive(Default)]
pub struct RobotsCache {
    entries: Mutex<HashMap<String, (Instant, Arc<Policy>)>>,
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
                .filter(|(at, _)| at.elapsed() < TTL)
                .map(|(_, policy)| Arc::clone(policy))
        });
        let policy = match cached {
            Some(policy) => policy,
            None => {
                let policy = Arc::new(load(fetcher, url).await);
                if let Ok(mut map) = self.entries.lock() {
                    map.insert(origin, (Instant::now(), Arc::clone(&policy)));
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

async fn load(fetcher: &Fetcher, url: &Url) -> Policy {
    let Ok(robots_url) = url.join("/robots.txt") else {
        return Policy::DisallowAll;
    };
    match fetcher.fetch(&robots_url).await {
        Ok(page) => {
            let mut end = page.body.len().min(MAX_BYTES);
            while !page.body.is_char_boundary(end) {
                end -= 1;
            }
            Robot::new(AGENT, &page.body.as_bytes()[..end]).map_or(Policy::AllowAll, Policy::Rules)
        }
        // 429 counts as unreachable (RFC 9309), like 5xx.
        Err(FetchError::Http(status)) if status != 429 && (400..500).contains(&status) => {
            Policy::AllowAll
        }
        Err(_) => Policy::DisallowAll,
    }
}
