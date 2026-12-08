//! Per-source request spacing: one request in flight, a minimum gap between request
//! starts, and an optional daily cap (UTC day, kept in memory).

use std::sync::{Mutex, MutexGuard, PoisonError};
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
        RateGate {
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

    /// Waits for the slot and the interval, then counts one request against the daily cap.
    pub async fn acquire(&self) -> Result<GatePermit<'_>, ProviderError> {
        let slot = self.slot.lock().await;
        let now_unix = unix_now();
        {
            let mut state = self.state();
            let day = now_unix / DAY_SECS;
            if state.day != day {
                state.day = day;
                state.used = 0;
            }
            if self.daily_cap.is_some_and(|cap| state.used >= cap) {
                return Err(ProviderError::RateLimited {
                    retry_after: Duration::from_secs(secs_to_midnight(now_unix)),
                });
            }
        }
        // `back_off` can move the start while we sleep, so re-read until it has passed.
        loop {
            let next = self.state().next_start;
            match next {
                Some(at) if at > Instant::now() => tokio::time::sleep_until(at).await,
                _ => break,
            }
        }
        let mut state = self.state();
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
}
