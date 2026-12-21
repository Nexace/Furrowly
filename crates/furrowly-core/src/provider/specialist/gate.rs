//! Per-source request spacing: one request in flight, a minimum gap between request
//! starts, and an optional daily cap (UTC day, kept in memory).

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::time::Instant;

use crate::provider::ProviderError;

const DAY_SECS: u64 = 86_400;

struct State {
    next_start: Option<Instant>,
    day: u64,
    used: u32,
}

pub struct RateGate {
    min_interval: Duration,
    daily_cap: Option<u32>,
    slot: tokio::sync::Mutex<()>,
    state: Mutex<State>,
    /// Unix seconds; injectable so tests can cross midnight.
    clock: Arc<dyn Fn() -> u64 + Send + Sync>,
}

/// Held while one request is in flight; dropping it lets the next caller wait out the interval.
pub struct GatePermit<'a> {
    _slot: tokio::sync::MutexGuard<'a, ()>,
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Seconds from `unix` to the next UTC midnight (at least 1).
fn secs_to_midnight(unix: u64) -> u64 {
    DAY_SECS - unix % DAY_SECS
}

impl RateGate {
    pub fn new(min_interval: Duration, daily_cap: Option<u32>) -> RateGate {
        Self::with_clock(min_interval, daily_cap, Arc::new(unix_now))
    }

    pub(crate) fn with_clock(
        min_interval: Duration,
        daily_cap: Option<u32>,
        clock: Arc<dyn Fn() -> u64 + Send + Sync>,
    ) -> RateGate {
        RateGate {
            clock,
            min_interval,
            daily_cap,
            slot: tokio::sync::Mutex::new(()),
            state: Mutex::new(State {
                next_start: None,
                day: 0,
                used: 0,
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Rolls the day counter over and fails when the daily cap is used up.
    fn check_day(&self, state: &mut State) -> Result<(), ProviderError> {
        let now = (self.clock)();
        let day = now / DAY_SECS;
        if state.day != day {
            state.day = day;
            state.used = 0;
        }
        if self.daily_cap.is_some_and(|cap| state.used >= cap) {
            return Err(ProviderError::RateLimited {
                retry_after: Duration::from_secs(secs_to_midnight(now)),
            });
        }
        Ok(())
    }

    /// Waits for the slot and the interval, then counts one request against the daily cap.
    /// The count lands on the day the request actually starts, after any sleep.
    #[allow(dead_code)] // Used by rate gate unit tests.
    pub async fn acquire(&self) -> Result<GatePermit<'_>, ProviderError> {
        let slot = self.slot.lock().await;
        self.start(slot, None).await
    }

    /// Like [`RateGate::acquire`], but never waits longer than `max` in all: a longer wait
    /// (a busy slot, an interval or a back-off that far away) is `RateLimited` at once, so a
    /// search is never held up by a slow source.
    pub async fn acquire_within(&self, max: Duration) -> Result<GatePermit<'_>, ProviderError> {
        let slot = tokio::time::timeout(max, self.slot.lock())
            .await
            .map_err(|_| ProviderError::RateLimited { retry_after: max })?;
        self.start(slot, Some(max)).await
    }

    async fn start<'a>(
        &'a self,
        slot: tokio::sync::MutexGuard<'a, ()>,
        max: Option<Duration>,
    ) -> Result<GatePermit<'a>, ProviderError> {
        self.check_day(&mut self.state())?;
        // `back_off` can move the start while we sleep, so re-read until it has passed.
        loop {
            let next = self.state().next_start;
            match next {
                Some(at) if at > Instant::now() => {
                    let wait = at - Instant::now();
                    if max.is_some_and(|max| wait > max) {
                        return Err(ProviderError::RateLimited {
                            retry_after: Duration::from_secs(
                                wait.as_secs() + u64::from(wait.subsec_nanos() > 0),
                            ),
                        });
                    }
                    tokio::time::sleep_until(at).await;
                }
                _ => break,
            }
        }
        let mut state = self.state();
        self.check_day(&mut state)?;
        state.next_start = Some(Instant::now() + self.min_interval);
        state.used = state.used.saturating_add(1);
        drop(state);
        Ok(GatePermit { _slot: slot })
    }

    /// Pushes the next allowed start at least `d` from now.
    pub fn back_off(&self, d: Duration) {
        let until = Instant::now() + d;
        let mut state = self.state();
        if state.next_start.is_none_or(|at| at < until) {
            state.next_start = Some(until);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn gate_spaces_requests() {
        let gate = RateGate::new(Duration::from_secs(3), None);
        let start = Instant::now();
        let mut at = Vec::new();
        for _ in 0..3 {
            let permit = gate.acquire().await.unwrap();
            at.push(start.elapsed().as_secs());
            drop(permit);
        }
        assert_eq!(at, [0, 3, 6]);
    }

    #[tokio::test(start_paused = true)]
    async fn gate_daily_cap() {
        let gate = RateGate::new(Duration::from_secs(1), Some(2));
        drop(gate.acquire().await.unwrap());
        drop(gate.acquire().await.unwrap());
        match gate.acquire().await {
            Err(ProviderError::RateLimited { retry_after }) => {
                assert!(retry_after.as_secs() >= 1 && retry_after.as_secs() <= DAY_SECS);
            }
            other => panic!("expected RateLimited, got {:?}", other.map(|_| ())),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn acquire_within_refuses_long_waits_at_once() {
        let gate = RateGate::new(Duration::from_secs(1), None);
        gate.back_off(Duration::from_secs(30));
        let start = Instant::now();
        match gate.acquire_within(Duration::from_secs(2)).await {
            Err(ProviderError::RateLimited { retry_after }) => {
                assert_eq!(retry_after, Duration::from_secs(30));
            }
            other => panic!("expected RateLimited, got {:?}", other.map(|_| ())),
        }
        assert_eq!(start.elapsed(), Duration::ZERO);
        // A short wait is still served, and a busy slot gives up after `max`.
        let gate = RateGate::new(Duration::from_secs(1), None);
        let held = gate.acquire_within(Duration::from_secs(2)).await.unwrap();
        let start = Instant::now();
        assert!(matches!(
            gate.acquire_within(Duration::from_secs(2)).await,
            Err(ProviderError::RateLimited { .. })
        ));
        assert_eq!(start.elapsed(), Duration::from_secs(2));
        drop(held);
        let permit = gate.acquire_within(Duration::from_secs(2)).await.unwrap();
        assert_eq!(start.elapsed(), Duration::from_secs(2));
        drop(permit);
    }

    #[tokio::test(start_paused = true)]
    async fn back_off_delays_next() {
        let gate = RateGate::new(Duration::from_secs(1), None);
        let start = Instant::now();
        drop(gate.acquire().await.unwrap());
        gate.back_off(Duration::from_secs(10));
        drop(gate.acquire().await.unwrap());
        assert_eq!(start.elapsed().as_secs(), 10);
        // A shorter back-off never pulls the start earlier.
        gate.back_off(Duration::from_millis(1));
        drop(gate.acquire().await.unwrap());
        assert_eq!(start.elapsed().as_secs(), 11);
    }

    #[test]
    fn midnight_math() {
        assert_eq!(secs_to_midnight(0), DAY_SECS);
        assert_eq!(secs_to_midnight(DAY_SECS - 5), 5);
        assert_eq!(secs_to_midnight(DAY_SECS * 3 + 86_399), 1);
    }

    fn day_used(gate: &RateGate) -> (u64, u32) {
        let state = gate.state();
        (state.day, state.used)
    }

    fn clock_from(start: Instant, base: u64) -> Arc<dyn Fn() -> u64 + Send + Sync> {
        Arc::new(move || base + start.elapsed().as_secs())
    }

    #[tokio::test(start_paused = true)]
    async fn dropped_acquire_mid_sleep_costs_nothing() {
        let gate = RateGate::new(Duration::from_secs(3), Some(2));
        let start = Instant::now();
        drop(gate.acquire().await.unwrap());
        // Gives up after 1 s of the 3 s wait; the slot must come back and nothing is counted.
        assert!(
            tokio::time::timeout(Duration::from_secs(1), gate.acquire())
                .await
                .is_err()
        );
        drop(gate.acquire().await.unwrap());
        assert_eq!(start.elapsed().as_secs(), 3);
        assert!(matches!(
            gate.acquire().await,
            Err(ProviderError::RateLimited { .. })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn day_rollover_resets_the_cap() {
        let now = Arc::new(std::sync::atomic::AtomicU64::new(DAY_SECS - 1));
        let clock = {
            let now = Arc::clone(&now);
            Arc::new(move || now.load(std::sync::atomic::Ordering::SeqCst))
        };
        let gate = RateGate::with_clock(Duration::from_secs(1), Some(1), clock);
        drop(gate.acquire().await.unwrap());
        match gate.acquire().await {
            Err(ProviderError::RateLimited { retry_after }) => {
                assert_eq!(retry_after, Duration::from_secs(1));
            }
            other => panic!("expected RateLimited, got {:?}", other.map(|_| ())),
        }
        now.store(DAY_SECS, std::sync::atomic::Ordering::SeqCst);
        drop(gate.acquire().await.unwrap());
        assert_eq!(gate.state().day, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn request_after_a_sleep_counts_on_the_new_day() {
        let start = Instant::now();
        let gate = RateGate::with_clock(
            Duration::from_secs(10),
            Some(2),
            clock_from(start, DAY_SECS - 5),
        );
        drop(gate.acquire().await.unwrap());
        assert_eq!(day_used(&gate), (0, 1));
        // The 10 s wait crosses midnight: this request belongs to day 1.
        drop(gate.acquire().await.unwrap());
        assert_eq!(day_used(&gate), (1, 1));
    }
}
