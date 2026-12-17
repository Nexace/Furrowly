//! Refresh intervals, back-off math and the clock abstraction.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const DAY: i64 = 86_400;
pub const INITIAL_PAGE_INTERVAL: i64 = 7 * DAY;
pub const INITIAL_FEED_INTERVAL: i64 = 6 * 3600;
pub const SITEMAP_INTERVAL: i64 = DAY;
pub const DEAD_AFTER_FAILURES: u32 = 5;
pub const GONE_AFTER_404: u32 = 2;
pub const LEASE_SECS: i64 = 600;

const MAX_PAGE_INTERVAL: i64 = 90 * DAY;
const MAX_PINNED_PAGE_INTERVAL: i64 = 30 * DAY;
const MIN_PAGE_INTERVAL: i64 = DAY;
const MIN_FEED_INTERVAL: i64 = 3600;
const MAX_FEED_INTERVAL: i64 = 7 * DAY;
const MAX_URL_BACKOFF: i64 = 30 * DAY;
const MAX_RETRY_AFTER: Duration = Duration::from_secs(24 * 3600);
const MAX_HOST_BACKOFF: u64 = 6 * 3600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefreshOutcome {
    Changed,
    Unchanged,
}

/// Next refresh interval for a page: changed halves (floor one day), unchanged
/// doubles (ceiling 90 days, or 30 days for pinned pages).
pub fn next_page_interval(prev_secs: i64, outcome: RefreshOutcome, pinned: bool) -> i64 {
    let max = if pinned {
        MAX_PINNED_PAGE_INTERVAL
    } else {
        MAX_PAGE_INTERVAL
    };
    match outcome {
        RefreshOutcome::Changed => (prev_secs / 2).max(MIN_PAGE_INTERVAL),
        RefreshOutcome::Unchanged => prev_secs.saturating_mul(2).min(max),
    }
}

/// Next feed poll interval: new entries halve (floor one hour), none doubles
/// (ceiling seven days).
pub fn next_feed_interval(prev_secs: i64, new_entries: usize) -> i64 {
    if new_entries == 0 {
        prev_secs.saturating_mul(2).min(MAX_FEED_INTERVAL)
    } else {
        (prev_secs / 2).max(MIN_FEED_INTERVAL)
    }
}

/// Per-URL retry delay in seconds: 1 h × 4^(consecutive − 1), capped at 30 days.
pub fn url_failure_backoff(consecutive: u32) -> i64 {
    let exponent = consecutive.saturating_sub(1);
    let factor = 4i64.saturating_pow(exponent);
    3600i64.saturating_mul(factor).min(MAX_URL_BACKOFF)
}

/// Per-host delay after a 429/503: `Retry-After` capped at 24 h when given,
/// otherwise 5 min × 2^(consecutive − 1) capped at 6 h.
pub fn host_backoff(consecutive: u32, retry_after: Option<Duration>) -> Duration {
    if let Some(retry_after) = retry_after {
        return retry_after.min(MAX_RETRY_AFTER);
    }
    let exponent = consecutive.saturating_sub(1);
    let secs = 300u64
        .saturating_mul(2u64.saturating_pow(exponent))
        .min(MAX_HOST_BACKOFF);
    Duration::from_secs(secs)
}

/// Politeness delay for a host: the larger of the configured delay and robots.txt.
pub fn host_delay(config_ms: u64, robots_delay: Option<Duration>) -> Duration {
    let config = Duration::from_millis(config_ms);
    robots_delay.map_or(config, |robots| robots.max(config))
}

pub mod priority {
    pub const EXPLICIT: i32 = 100;
    pub const IMPORT: i32 = 80;
    pub const FEED: i32 = 60;
    pub const SITEMAP: i32 = 50;
    pub const REFRESH: i32 = 40;
    pub const LINK: i32 = 20;
    pub const SEARCH: i32 = 10;
}

pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;

    fn now(&self) -> i64 {
        self.now_ms() / 1000
    }

    fn sleep(&self, d: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
            .unwrap_or_default()
    }

    fn sleep(&self, d: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(tokio::time::sleep(d))
    }
}

/// Hands-driven clock for tests; `sleep` advances it instead of waiting.
pub struct ManualClock {
    ms: AtomicI64,
}

impl ManualClock {
    pub fn new(now_secs: i64) -> Self {
        Self {
            ms: AtomicI64::new(now_secs.saturating_mul(1000)),
        }
    }

    pub fn set(&self, secs: i64) {
        self.ms.store(secs.saturating_mul(1000), Ordering::SeqCst);
    }

    pub fn advance(&self, secs: i64) {
        self.advance_ms(secs.saturating_mul(1000));
    }

    fn advance_ms(&self, ms: i64) {
        self.ms.fetch_add(ms, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now_ms(&self) -> i64 {
        self.ms.load(Ordering::SeqCst)
    }

    fn sleep(&self, d: Duration) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        self.advance_ms(d.as_millis().min(i64::MAX as u128) as i64);
        Box::pin(std::future::ready(()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_intervals() {
        assert_eq!(
            next_page_interval(7 * DAY, RefreshOutcome::Changed, false),
            (7 * DAY) / 2
        );
        assert_eq!(next_page_interval(DAY, RefreshOutcome::Changed, false), DAY);
        assert_eq!(
            next_page_interval(60 * DAY, RefreshOutcome::Unchanged, false),
            90 * DAY
        );
        assert_eq!(
            next_page_interval(20 * DAY, RefreshOutcome::Unchanged, true),
            30 * DAY
        );
    }

    #[test]
    fn feed_intervals() {
        assert_eq!(next_feed_interval(6 * 3600, 3), 3 * 3600);
        assert_eq!(next_feed_interval(3600, 1), 3600);
        assert_eq!(next_feed_interval(5 * DAY, 0), 7 * DAY);
    }

    #[test]
    fn url_backoff() {
        assert_eq!(url_failure_backoff(1), 3600);
        assert_eq!(url_failure_backoff(2), 14_400);
        assert_eq!(url_failure_backoff(9), 30 * DAY);
    }

    #[test]
    fn url_backoff_saturates() {
        assert_eq!(url_failure_backoff(u32::MAX), 30 * DAY);
    }

    #[test]
    fn host_backoff_values() {
        assert_eq!(host_backoff(1, None), Duration::from_secs(300));
        assert_eq!(host_backoff(3, None), Duration::from_secs(1200));
        assert_eq!(host_backoff(20, None), Duration::from_secs(6 * 3600));
        assert_eq!(
            host_backoff(1, Some(Duration::from_secs(90))),
            Duration::from_secs(90)
        );
        assert_eq!(
            host_backoff(1, Some(Duration::from_secs(999_999))),
            Duration::from_secs(86_400)
        );
    }

    #[test]
    fn host_delay_takes_larger() {
        assert_eq!(
            host_delay(2000, Some(Duration::from_secs(5))),
            Duration::from_secs(5)
        );
        assert_eq!(host_delay(2000, None), Duration::from_millis(2000));
    }

    #[test]
    fn manual_clock_advances() {
        let clock = ManualClock::new(1_000);
        let object_safe: &dyn Clock = &clock;
        assert_eq!(object_safe.now(), 1_000);
        assert_eq!(object_safe.now_ms(), 1_000_000);
        clock.advance(60);
        assert_eq!(clock.now(), 1_060);
        clock.set(5);
        assert_eq!(clock.now(), 5);
    }

    #[tokio::test]
    async fn manual_clock_sleep_advances_without_waiting() {
        let clock = ManualClock::new(1_000);
        clock.sleep(Duration::from_secs(42)).await;
        assert_eq!(clock.now(), 1_042);
    }

    #[tokio::test]
    async fn manual_clock_sleep_keeps_sub_second_time() {
        let clock = ManualClock::new(10);
        clock.sleep(Duration::from_millis(250)).await;
        assert_eq!(clock.now_ms(), 10_250);
    }

    #[tokio::test]
    async fn system_clock_sleep_completes() {
        SystemClock.sleep(Duration::from_millis(10)).await;
    }
}
