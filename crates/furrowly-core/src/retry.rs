//! Bounded retries for one fetch: transient failures only, exponential backoff with jitter,
//! a cap on attempts and on total time, `Retry-After` honored inside that time, and a wait that
//! cancellation (or dropping the future) ends at once. Time comes from the engine's [`Clock`],
//! so tests wait on a manual clock, not on a timer.
//!
//! Callers that hold a scarce slot (job workers) call with [`RetryPolicy::once`] and release the
//! slot themselves while they wait, using [`RetryPolicy::delay`] for how long.

use std::future::Future;
use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::engine::EngineError;
use crate::fetch::FetchError;
use crate::observability::Counters;
use crate::schedule::Clock;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Tries in all, the first included.
    pub max_attempts: u32,
    /// Backoff before the second try; it doubles each time.
    pub base: Duration,
    pub max_backoff: Duration,
    /// Time from the first try that no wait may pass.
    pub deadline: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            max_attempts: 3,
            base: Duration::from_millis(500),
            max_backoff: Duration::from_secs(8),
            deadline: Duration::from_secs(60),
        }
    }
}

impl RetryPolicy {
    /// One try, no waiting.
    pub fn once() -> RetryPolicy {
        RetryPolicy {
            max_attempts: 1,
            ..RetryPolicy::default()
        }
    }

    /// The wait after failure number `failed` (1 for the first), or `None` when the request
    /// must not wait: the attempts are used up, or the wait does not fit in `remaining` (a
    /// `Retry-After` past the deadline is reported to the caller, not slept through).
    /// `jitter` is in `[0, 1)`: a backoff is scaled to between half and all of itself.
    pub fn delay(
        &self,
        failed: u32,
        retry_after: Option<Duration>,
        remaining: Duration,
        jitter: f64,
    ) -> Option<Duration> {
        if failed >= self.max_attempts {
            return None;
        }
        let wait = match retry_after {
            Some(ra) => ra,
            None => {
                let doubled = self
                    .base
                    .saturating_mul(2u32.saturating_pow(failed.saturating_sub(1)));
                doubled.min(self.max_backoff).mul_f64(0.5 + 0.5 * jitter)
            }
        };
        (wait <= remaining).then_some(wait)
    }
}

/// Whether a failure is worth another try: timeouts, connection errors, 429 and 408/502/503/504.
/// Never 401/403, robots or policy refusals, size caps, unsupported types or other statuses.
pub fn is_transient(error: &FetchError) -> bool {
    match error {
        FetchError::Interrupted { cause, .. } => is_transient(cause),
        FetchError::Timeout | FetchError::Network(_) | FetchError::RateLimited { .. } => true,
        FetchError::Http(status) => matches!(status, 408 | 502 | 503 | 504),
        FetchError::Blocked(_)
        | FetchError::TooLarge { .. }
        | FetchError::AllowanceExhausted { .. }
        | FetchError::TooManyRedirects
        | FetchError::UnsupportedType(_) => false,
    }
}

fn retry_after_of(error: &FetchError) -> Option<Duration> {
    match error {
        FetchError::RateLimited { retry_after } => *retry_after,
        FetchError::Interrupted { cause, .. } => retry_after_of(cause),
        _ => None,
    }
}

/// A random number in `[0, 1)` for backoff jitter (0.5 without OS randomness).
pub fn jitter() -> f64 {
    let mut b = [0u8; 4];
    if getrandom::fill(&mut b).is_err() {
        return 0.5;
    }
    f64::from(u32::from_le_bytes(b)) / (f64::from(u32::MAX) + 1.0)
}

/// Time limits: `deadline` bounds the waits between tries, not the tries themselves, so a
/// request can run one fetch timeout past it; a render is outside it.
///
/// Runs `op` until it succeeds, fails for good, runs out of attempts or time, or `cancel`
/// fires. The last failure is returned as it came (so its `Retry-After` survives).
pub async fn run<T, F, Fut>(
    policy: &RetryPolicy,
    clock: &dyn Clock,
    cancel: &CancellationToken,
    counters: Option<&Counters>,
    mut op: F,
) -> Result<T, EngineError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, EngineError>>,
{
    let start = clock.now_ms();
    let mut failed = 0u32;
    loop {
        let result = tokio::select! {
            () = cancel.cancelled() => return Err(EngineError::Cancelled),
            r = op() => r,
        };
        let error = match result {
            Ok(v) => return Ok(v),
            Err(e) => e,
        };
        let EngineError::Fetch(fetch) = &error else {
            return Err(error);
        };
        if !is_transient(fetch) {
            return Err(error);
        }
        failed += 1;
        let spent = u64::try_from(clock.now_ms().saturating_sub(start)).unwrap_or(0);
        let remaining = policy.deadline.saturating_sub(Duration::from_millis(spent));
        let Some(wait) = policy.delay(failed, retry_after_of(fetch), remaining, jitter()) else {
            return Err(error);
        };
        if let Some(counters) = counters {
            counters.record_retry();
        }
        tokio::select! {
            () = cancel.cancelled() => return Err(EngineError::Cancelled),
            () = clock.sleep(wait) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use super::*;
    use crate::schedule::ManualClock;

    const S: fn(u64) -> Duration = Duration::from_secs;

    #[test]
    fn transient_failures_only() {
        assert!(is_transient(&FetchError::Timeout));
        assert!(is_transient(&FetchError::Network("x".into())));
        assert!(is_transient(&FetchError::RateLimited { retry_after: None }));
        for s in [408, 502, 503, 504] {
            assert!(is_transient(&FetchError::Http(s)), "{s}");
        }
        for s in [400, 401, 403, 404, 410, 500] {
            assert!(!is_transient(&FetchError::Http(s)), "{s}");
        }
        assert!(!is_transient(&FetchError::Blocked("robots".into())));
        assert!(!is_transient(&FetchError::TooLarge { bytes_read: 1 }));
        assert!(!is_transient(&FetchError::UnsupportedType("x".into())));
        assert!(is_transient(&FetchError::Interrupted {
            bytes_read: 1,
            cause: Box::new(FetchError::Timeout)
        }));
    }

    #[test]
    fn backoff_doubles_with_jitter_and_caps() {
        let p = RetryPolicy {
            max_attempts: 6,
            base: S(1),
            max_backoff: S(5),
            deadline: S(100),
        };
        // jitter 1.0-ish gives the full backoff, 0 gives half.
        assert_eq!(
            p.delay(1, None, S(100), 0.0),
            Some(Duration::from_millis(500))
        );
        assert_eq!(p.delay(2, None, S(100), 0.0), Some(S(1)));
        let third = p.delay(3, None, S(100), 0.999_999).unwrap();
        assert!(third > S(3) && third <= S(4), "{third:?}");
        // Capped at max_backoff.
        assert!(p.delay(5, None, S(100), 0.999_999).unwrap() <= S(5));
        // Out of attempts.
        assert_eq!(p.delay(6, None, S(100), 0.5), None);
    }

    #[test]
    fn retry_after_is_honored_within_the_deadline_only() {
        let p = RetryPolicy::default();
        assert_eq!(p.delay(1, Some(S(10)), S(60), 0.0), Some(S(10)));
        assert_eq!(p.delay(1, Some(S(0)), S(60), 0.0), Some(S(0)));
        // Longer than what is left: do not sleep, report it.
        assert_eq!(p.delay(1, Some(S(120)), S(60), 0.0), None);
        assert_eq!(p.delay(1, Some(S(10)), S(5), 0.0), None);
    }

    fn rate_limited(secs: u64) -> EngineError {
        EngineError::Fetch(FetchError::RateLimited {
            retry_after: Some(S(secs)),
        })
    }

    #[tokio::test]
    async fn retries_a_transient_failure_on_the_manual_clock() {
        let clock = ManualClock::new(1_000);
        let calls = Arc::new(AtomicU32::new(0));
        let c = Arc::clone(&calls);
        let counters = Counters::new();
        let out = run(
            &RetryPolicy::default(),
            &clock,
            &CancellationToken::new(),
            Some(&counters),
            || {
                let n = c.fetch_add(1, Ordering::SeqCst);
                async move { if n < 2 { Err(rate_limited(10)) } else { Ok(n) } }
            },
        )
        .await
        .unwrap();
        assert_eq!(out, 2);
        assert_eq!(counters.snapshot().retries, Some(2));
        // Two waits of Retry-After 10 s, taken on the manual clock.
        assert_eq!(clock.now(), 1_020);
    }

    #[tokio::test]
    async fn gives_up_after_the_attempt_cap() {
        let clock = ManualClock::new(0);
        let calls = AtomicU32::new(0);
        let err = run(
            &RetryPolicy::default(),
            &clock,
            &CancellationToken::new(),
            None,
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err::<(), _>(EngineError::Fetch(FetchError::Timeout)) }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert!(matches!(err, EngineError::Fetch(FetchError::Timeout)));
    }

    #[tokio::test]
    async fn permanent_failures_try_once() {
        let clock = ManualClock::new(0);
        let calls = AtomicU32::new(0);
        for status in [401, 403, 404] {
            calls.store(0, Ordering::SeqCst);
            let err = run(
                &RetryPolicy::default(),
                &clock,
                &CancellationToken::new(),
                None,
                || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    async move { Err::<(), _>(EngineError::Fetch(FetchError::Http(status))) }
                },
            )
            .await
            .unwrap_err();
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{status}");
            assert!(matches!(err, EngineError::Fetch(FetchError::Http(_))));
        }
        assert_eq!(clock.now(), 0, "no wait for a permanent failure");
    }

    #[tokio::test]
    async fn retry_after_past_the_deadline_is_not_slept() {
        let clock = ManualClock::new(0);
        let calls = AtomicU32::new(0);
        let counters = Counters::new();
        let err = run(
            &RetryPolicy::default(),
            &clock,
            &CancellationToken::new(),
            Some(&counters),
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err::<(), _>(rate_limited(3_600)) }
            },
        )
        .await
        .unwrap_err();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(counters.snapshot().retries, Some(0));
        assert_eq!(clock.now(), 0);
        // The caller still sees the server's advice.
        let EngineError::Fetch(FetchError::RateLimited { retry_after }) = err else {
            panic!("wrong error");
        };
        assert_eq!(retry_after, Some(S(3_600)));
    }

    #[tokio::test]
    async fn once_never_waits() {
        let clock = ManualClock::new(0);
        let calls = AtomicU32::new(0);
        let counters = Counters::new();
        let _ = run(
            &RetryPolicy::once(),
            &clock,
            &CancellationToken::new(),
            Some(&counters),
            || {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err::<(), _>(EngineError::Fetch(FetchError::Timeout)) }
            },
        )
        .await;
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(counters.snapshot().retries, Some(0));
    }

    /// A clock whose `sleep` never ends, to prove cancellation ends the wait.
    struct Stuck;
    impl Clock for Stuck {
        fn now_ms(&self) -> i64 {
            0
        }
        fn sleep(&self, _: Duration) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + '_>> {
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test]
    async fn cancellation_interrupts_the_wait() {
        let cancel = CancellationToken::new();
        let c = cancel.clone();
        let task = tokio::spawn(async move {
            run(&RetryPolicy::default(), &Stuck, &c, None, || async {
                Err::<(), _>(EngineError::Fetch(FetchError::Timeout))
            })
            .await
        });
        tokio::task::yield_now().await;
        cancel.cancel();
        let err = task.await.unwrap().unwrap_err();
        assert!(matches!(err, EngineError::Cancelled));
    }
}
