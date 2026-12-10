//! Per-key limits on the team listener: a token bucket per scope class and a cap on
//! requests in flight.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

/// Search-class calls: 60 a minute (or the key's `rate_per_min`), bursts of 20.
const SEARCH_PER_MIN: u32 = 60;
const SEARCH_BURST: u32 = 20;
/// Index-class calls (and calls that use the language model): 20 a minute, bursts of 5.
const INDEX_PER_MIN: u32 = 20;
const INDEX_BURST: u32 = 5;
const MAX_IN_FLIGHT_PER_KEY: usize = 4;
/// A key's 429s, and separately its 404s, are audited at most this often.
const AUDIT_429_EVERY: Duration = Duration::from_secs(10);
/// Keys tracked at once before idle ones are forgotten (only verified keys get here).
const MAX_KEYS: usize = 10_000;
const IDLE: Duration = Duration::from_secs(600);

struct Bucket {
    tokens: f64,
    at: Instant,
}

impl Bucket {
    fn full(burst: u32, now: Instant) -> Bucket {
        Bucket {
            tokens: f64::from(burst),
            at: now,
        }
    }

    /// Takes a token, or returns the whole seconds until one is there.
    fn take(&mut self, per_min: u32, burst: u32, now: Instant) -> Result<(), u64> {
        let per_sec = f64::from(per_min) / 60.0;
        let elapsed = now.saturating_duration_since(self.at).as_secs_f64();
        self.tokens = (self.tokens + elapsed * per_sec).min(f64::from(burst));
        self.at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Ok(())
        } else {
            // Bounded: per_sec >= 1/60, so this is at most 60.
            Err(((1.0 - self.tokens) / per_sec).ceil().max(1.0) as u64)
        }
    }
}

struct Key {
    search: Bucket,
    index: Bucket,
    in_flight: Arc<Semaphore>,
    seen: Instant,
    last_429_audit: Option<Instant>,
    last_404_audit: Option<Instant>,
}

/// The outcome of [`KeyLimiter::admit`].
pub(crate) enum Admit {
    /// Hold the permit until the response is built.
    Go(OwnedSemaphorePermit),
    Limited {
        retry_after: u64,
        audit: bool,
    },
}

/// Per-key buckets and in-flight caps, keyed by key id.
#[derive(Default)]
pub struct KeyLimiter {
    keys: Mutex<HashMap<String, Key>>,
}

impl KeyLimiter {
    /// Admits one call for `key_id`. `index` picks the index bucket; `rate_per_min`
    /// overrides the search rate (its burst is capped at the rate).
    pub(crate) fn admit(
        &self,
        key_id: &str,
        rate_per_min: Option<u32>,
        index: bool,
        now: Instant,
    ) -> Admit {
        let search_rate = rate_per_min.unwrap_or(SEARCH_PER_MIN).max(1);
        let search_burst = SEARCH_BURST.min(search_rate);
        let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        if !keys.contains_key(key_id) && keys.len() >= MAX_KEYS {
            keys.retain(|_, k| {
                now.saturating_duration_since(k.seen) < IDLE
                    || k.in_flight.available_permits() < MAX_IN_FLIGHT_PER_KEY
            });
        }
        let key = keys.entry(key_id.to_owned()).or_insert_with(|| Key {
            search: Bucket::full(search_burst, now),
            index: Bucket::full(INDEX_BURST, now),
            in_flight: Arc::new(Semaphore::new(MAX_IN_FLIGHT_PER_KEY)),
            seen: now,
            last_429_audit: None,
            last_404_audit: None,
        });
        key.seen = now;
        let retry_after = match Arc::clone(&key.in_flight).try_acquire_owned() {
            Err(_) => 1,
            Ok(permit) => {
                let taken = if index {
                    key.index.take(INDEX_PER_MIN, INDEX_BURST, now)
                } else {
                    key.search.take(search_rate, search_burst, now)
                };
                match taken {
                    Ok(()) => return Admit::Go(permit),
                    Err(secs) => secs,
                }
            }
        };
        let audit = key
            .last_429_audit
            .is_none_or(|t| now.saturating_duration_since(t) >= AUDIT_429_EVERY);
        if audit {
            key.last_429_audit = Some(now);
        }
        Admit::Limited { retry_after, audit }
    }

    /// Whether to audit a 404 for `key_id` now: at most one every 10 s per key, so probing
    /// unmounted paths cannot fill the log.
    pub(crate) fn audit_404(&self, key_id: &str, now: Instant) -> bool {
        let mut keys = self.keys.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(key) = keys.get_mut(key_id) else {
            return true;
        };
        let audit = key
            .last_404_audit
            .is_none_or(|t| now.saturating_duration_since(t) >= AUDIT_429_EVERY);
        if audit {
            key.last_404_audit = Some(now);
        }
        audit
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn retry(a: Admit) -> Option<u64> {
        match a {
            Admit::Go(_) => None,
            Admit::Limited { retry_after, .. } => Some(retry_after),
        }
    }

    #[test]
    fn buckets_refill_and_report_retry_after() {
        let l = KeyLimiter::default();
        let t = Instant::now();
        for _ in 0..SEARCH_BURST {
            assert_eq!(retry(l.admit("k", None, false, t)), None);
        }
        assert_eq!(retry(l.admit("k", None, false, t)), Some(1));
        assert_eq!(
            retry(l.admit("k", None, false, t + Duration::from_secs(1))),
            None
        );
        for _ in 0..INDEX_BURST {
            assert_eq!(retry(l.admit("k", None, true, t)), None);
        }
        assert_eq!(retry(l.admit("k", None, true, t)), Some(3));
        // An override of 6 a minute: burst 6, then one every 10 s.
        for _ in 0..6 {
            assert_eq!(retry(l.admit("slow", Some(6), false, t)), None);
        }
        assert_eq!(retry(l.admit("slow", Some(6), false, t)), Some(10));
        // 0 would never refill: treated as 1 a minute.
        assert_eq!(retry(l.admit("zero", Some(0), false, t)), None);
        assert_eq!(retry(l.admit("zero", Some(0), false, t)), Some(60));
    }

    #[test]
    fn in_flight_cap_and_audit_throttle() {
        let l = KeyLimiter::default();
        let t = Instant::now();
        let held: Vec<_> = (0..MAX_IN_FLIGHT_PER_KEY)
            .map(|_| match l.admit("k", None, false, t) {
                Admit::Go(p) => p,
                Admit::Limited { .. } => panic!("limited early"),
            })
            .collect();
        let Admit::Limited { retry_after, audit } = l.admit("k", None, false, t) else {
            panic!("fifth in flight admitted");
        };
        assert_eq!((retry_after, audit), (1, true));
        let Admit::Limited { audit, .. } = l.admit("k", None, false, t) else {
            panic!();
        };
        assert!(!audit, "429s audited at most every 10 s");
        drop(held);
        assert_eq!(retry(l.admit("k", None, false, t)), None);
    }
}
