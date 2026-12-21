//! Bandwidth pacing and the daily fetch ledger.

use std::time::{Duration, Instant};

use rusqlite::{OptionalExtension, params};

use crate::schedule::Clock;
use crate::store::{Store, StoreError};

/// A fetch only starts when at least this much daily allowance is left.
pub const MIN_ALLOWANCE: u64 = 65_536;

/// Spreads transfers at a fixed rate; idle time is not banked.
pub struct Pacer {
    bytes_per_sec: u64,
    #[allow(dead_code)] // Used by budget unit tests.
    next_free: Option<Instant>,
    next_free_ms: i64,
}

impl Pacer {
    pub fn new(bytes_per_sec: u64) -> Self {
        Self {
            bytes_per_sec,
            next_free: None,
            next_free_ms: 0,
        }
    }

    /// Records `bytes` and returns how long the caller must wait before the next transfer.
    #[allow(dead_code)] // Used by budget unit tests.
    pub fn delay_after(&mut self, bytes: u64, now: Instant) -> Duration {
        let base = self.next_free.map_or(now, |next_free| next_free.max(now));
        let next_free = base
            .checked_add(paced(bytes, self.bytes_per_sec))
            .unwrap_or(base);
        self.next_free = Some(next_free);
        next_free.saturating_duration_since(now)
    }

    /// Waits out the pacing delay on `clock`. Pacing state follows `clock.now_ms()`, so a
    /// `ManualClock` (whose `sleep` advances it) paces exactly instead of drifting.
    pub async fn pace(&mut self, bytes: u64, clock: &dyn Clock) {
        let now = clock.now_ms();
        let cost = i64::try_from(paced(bytes, self.bytes_per_sec).as_millis()).unwrap_or(i64::MAX);
        // A wall clock that stepped back leaves `next_free_ms` in the future; the previous
        // caller has finished waiting, so it can be at most one cost ahead.
        let next_free = self
            .next_free_ms
            .clamp(now, now.saturating_add(cost))
            .saturating_add(cost);
        self.next_free_ms = next_free;
        let delay = u64::try_from(next_free.saturating_sub(now)).unwrap_or(0);
        if delay > 0 {
            clock.sleep(Duration::from_millis(delay)).await;
        }
    }
}

/// A zero rate would divide by zero; one byte per second is the slowest sane pace.
fn paced(bytes: u64, bytes_per_sec: u64) -> Duration {
    Duration::from_nanos(bytes.saturating_mul(1_000_000_000) / bytes_per_sec.max(1))
}

/// UTC date as `YYYY-MM-DD` from Unix seconds (days-from-civil inverse, no date crate).
pub fn utc_day(ts: i64) -> String {
    let z = ts.div_euclid(86_400) + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// Bytes a fetch may read, or `None` when less than `MIN_ALLOWANCE` is left today.
pub fn fetch_allowance(daily_cap: u64, used: u64, per_fetch_cap: usize) -> Option<usize> {
    let left = daily_cap.saturating_sub(used);
    if left < MIN_ALLOWANCE {
        return None;
    }
    Some(per_fetch_cap.min(usize::try_from(left).unwrap_or(usize::MAX)))
}

impl Store {
    pub fn bandwidth_used(&self, day: &str) -> Result<u64, StoreError> {
        let bytes: Option<i64> = self
            .conn()
            .query_row("SELECT bytes FROM bandwidth WHERE day = ?1", [day], |row| {
                row.get(0)
            })
            .optional()?;
        Ok(bytes.map_or(0, |bytes| u64::try_from(bytes).unwrap_or(0)))
    }

    /// Adds to the day's total atomically and returns the new total.
    pub fn add_bandwidth(&mut self, day: &str, bytes: u64) -> Result<u64, StoreError> {
        let bytes = i64::try_from(bytes).unwrap_or(i64::MAX);
        self.conn().execute(
            "INSERT INTO bandwidth (day, bytes) VALUES (?1, ?2)
             ON CONFLICT(day) DO UPDATE SET bytes = bytes + ?2",
            params![day, bytes],
        )?;
        self.bandwidth_used(day)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::{Duration, Instant};

    use tempfile::TempDir;

    use crate::schedule::{Clock, ManualClock};

    #[tokio::test]
    async fn a_clock_that_steps_back_does_not_stall_the_pacer() {
        let clock = ManualClock::new(1_000_000);
        let mut pacer = Pacer::new(1_000);
        pacer.pace(500, &clock).await;
        clock.set(1_000_000 - 3_600); // an hour back
        let before = clock.now_ms();
        pacer.pace(500, &clock).await;
        let waited = clock.now_ms() - before;
        assert!(
            waited <= 1_000,
            "waited {waited} ms after a clock step back"
        );
    }

    #[test]
    fn pacing_matches_rate() {
        let mut pacer = Pacer::new(1_000);
        let start = Instant::now();
        assert_eq!(pacer.delay_after(500, start), Duration::from_millis(500));
        assert_eq!(pacer.delay_after(500, start), Duration::from_millis(1_000));
    }

    #[test]
    fn idle_time_not_banked() {
        let mut pacer = Pacer::new(1_000);
        let start = Instant::now();
        pacer.delay_after(500, start);
        let later = start + Duration::from_secs(10);
        assert_eq!(pacer.delay_after(500, later), Duration::from_millis(500));
    }

    #[tokio::test]
    async fn pace_with_manual_clock_does_not_drift() {
        let clock = crate::schedule::ManualClock::new(100);
        let mut pacer = Pacer::new(1000);
        pacer.pace(500, &clock).await;
        assert_eq!(clock.now_ms(), 100_500);
        pacer.pace(500, &clock).await;
        assert_eq!(clock.now_ms(), 101_000);
    }

    #[test]
    fn utc_days() {
        assert_eq!(utc_day(0), "1970-01-01");
        assert_eq!(utc_day(86_399), "1970-01-01");
        assert_eq!(utc_day(86_400), "1970-01-02");
        assert_eq!(utc_day(-1), "1969-12-31");
        assert_eq!(utc_day(1_700_000_000), "2023-11-14");
    }

    #[test]
    fn allowance() {
        assert_eq!(MIN_ALLOWANCE, 65_536);
        assert_eq!(
            fetch_allowance(1_000_000, 900_000, 5_242_880),
            Some(100_000)
        );
        assert_eq!(fetch_allowance(1_000_000, 950_000, 5_242_880), None);
        assert_eq!(fetch_allowance(1_000_000, 0, 5_242_880), Some(1_000_000));
        assert_eq!(
            fetch_allowance(1_000_000, 1_000_000 - MIN_ALLOWANCE, 5_242_880),
            Some(MIN_ALLOWANCE as usize)
        );
        assert_eq!(fetch_allowance(1_000_000, u64::MAX, 5_242_880), None);
    }

    #[test]
    fn ledger_accumulates_per_day() {
        let dir = TempDir::new().unwrap();
        let mut store = Store::open(&dir.path().join("store.db")).unwrap();

        assert_eq!(store.bandwidth_used("2023-11-14").unwrap(), 0);
        assert_eq!(store.add_bandwidth("2023-11-14", 1_000).unwrap(), 1_000);
        assert_eq!(store.add_bandwidth("2023-11-14", 250).unwrap(), 1_250);
        assert_eq!(store.bandwidth_used("2023-11-14").unwrap(), 1_250);
        assert_eq!(store.bandwidth_used("2023-11-15").unwrap(), 0);
        store.add_bandwidth("2023-11-15", 7).unwrap();
        assert_eq!(store.bandwidth_used("2023-11-14").unwrap(), 1_250);
    }

    #[tokio::test]
    async fn manual_clock_pacing_does_not_wait() {
        let clock = ManualClock::new(0);
        let mut pacer = Pacer::new(1_000);
        pacer.pace(500, &clock).await;
        assert_eq!(clock.now_ms(), 500);
    }
}
