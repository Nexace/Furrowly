//! The one result status every scrape path reports (CLI, MCP, HTTP, RPC, compat routes).
//!
//! Additive only: surfaces add `status` and `retryable` (and `retry_after_secs`) next to their
//! existing fields and never rename or drop one. Reasons are fixed phrases or
//! [`EngineError::public_message`] text, which never carries a URL with a query or a secret.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::browser::BrowserError;
use crate::engine::EngineError;
use crate::fetch::FetchError;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrapeStatus {
    Success,
    /// A conditional request returned 304: the stored document is still current.
    Unchanged,
    /// Refused before or during the request by URL policy, robots.txt, size or input rules.
    SkippedPolicy,
    /// 401, 403, a login wall or a bot check: never worked around.
    AccessDenied,
    RateLimited,
    NetworkError,
    /// The page arrived but holds no usable content (empty, soft-404, unextractable).
    ExtractionFailed,
    BudgetExhausted,
    Cancelled,
}

impl ScrapeStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ScrapeStatus::Success => "success",
            ScrapeStatus::Unchanged => "unchanged",
            ScrapeStatus::SkippedPolicy => "skipped_policy",
            ScrapeStatus::AccessDenied => "access_denied",
            ScrapeStatus::RateLimited => "rate_limited",
            ScrapeStatus::NetworkError => "network_error",
            ScrapeStatus::ExtractionFailed => "extraction_failed",
            ScrapeStatus::BudgetExhausted => "budget_exhausted",
            ScrapeStatus::Cancelled => "cancelled",
        }
    }

    /// Whether trying the same request later can work. A `network_error` that is a permanent
    /// HTTP status says otherwise in its [`StatusInfo`].
    pub fn retryable(self) -> bool {
        matches!(
            self,
            ScrapeStatus::RateLimited | ScrapeStatus::NetworkError | ScrapeStatus::BudgetExhausted
        )
    }

    /// Whether the result counts as a usable page (never true for a blocked or empty one).
    pub fn is_success(self) -> bool {
        matches!(self, ScrapeStatus::Success | ScrapeStatus::Unchanged)
    }
}

/// Shortest and longest end-to-end deadline a caller may ask for (MCP/native `deadline_ms`,
/// Firecrawl `timeout`); values outside are clamped, never refused.
pub const MIN_DEADLINE: Duration = Duration::from_millis(100);
pub const MAX_DEADLINE: Duration = Duration::from_secs(120);

/// The notice every surface adds when a caller's deadline cut a multi-step call short. The
/// results that finished in time are still returned.
pub const DEADLINE_NOTICE: &str = "deadline reached: partial results (budget_exhausted)";

/// A caller's deadline in milliseconds, clamped to [`MIN_DEADLINE`]..=[`MAX_DEADLINE`].
pub fn deadline_from_ms(ms: u64) -> Duration {
    Duration::from_millis(ms).clamp(MIN_DEADLINE, MAX_DEADLINE)
}

tokio::task_local! {
    /// The deadline of the innermost [`within`] this task runs under, so a scrape that the
    /// deadline drops can still be counted as `budget_exhausted` (M4).
    static DEADLINE: tokio::time::Instant;
}

/// The deadline [`within`] set for the current task, if any. Not inherited by spawned tasks.
pub(crate) fn current_deadline() -> Option<tokio::time::Instant> {
    DEADLINE.try_with(|at| *at).ok()
}

/// Runs `work` to the end, or until `deadline`; `None` means the deadline passed and `work`
/// was dropped (cancelled). `work` can read the (earliest) deadline it runs under.
pub async fn within<F: Future>(
    deadline: Option<tokio::time::Instant>,
    work: F,
) -> Option<F::Output> {
    match deadline {
        Some(at) => {
            let at = current_deadline().map_or(at, |outer| outer.min(at));
            tokio::time::timeout_at(at, DEADLINE.scope(at, work))
                .await
                .ok()
        }
        None => Some(work.await),
    }
}

/// A status with its retry advice, as a surface reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct StatusInfo {
    pub status: ScrapeStatus,
    pub retryable: bool,
    /// The server's `Retry-After`, when it gave one.
    pub retry_after_secs: Option<u64>,
}

impl StatusInfo {
    pub fn of(status: ScrapeStatus) -> StatusInfo {
        StatusInfo {
            status,
            retryable: status.retryable(),
            retry_after_secs: None,
        }
    }

    fn permanent(status: ScrapeStatus) -> StatusInfo {
        StatusInfo {
            retryable: false,
            ..StatusInfo::of(status)
        }
    }

    pub fn retry_after(&self) -> Option<Duration> {
        self.retry_after_secs.map(Duration::from_secs)
    }

    /// The additive fields: `status`, `retryable` and, when known, `retry_after_secs`.
    pub fn json(&self) -> Value {
        let mut v = json!({"status": self.status.as_str(), "retryable": self.retryable});
        if let Some(secs) = self.retry_after_secs {
            v["retry_after_secs"] = json!(secs);
        }
        v
    }
}

/// The status of a fetch failure. The single mapping for HTTP and network errors.
pub fn status_of_fetch(error: &FetchError) -> StatusInfo {
    match error {
        FetchError::Interrupted { cause, .. } => status_of_fetch(cause),
        FetchError::Blocked(_) | FetchError::TooLarge { .. } => {
            StatusInfo::permanent(ScrapeStatus::SkippedPolicy)
        }
        FetchError::AllowanceExhausted { .. } => StatusInfo::of(ScrapeStatus::BudgetExhausted),
        FetchError::RateLimited { retry_after } => StatusInfo {
            retry_after_secs: retry_after.map(|d| d.as_secs()),
            ..StatusInfo::of(ScrapeStatus::RateLimited)
        },
        FetchError::Timeout | FetchError::Network(_) => StatusInfo::of(ScrapeStatus::NetworkError),
        FetchError::UnsupportedType(_) => StatusInfo::permanent(ScrapeStatus::ExtractionFailed),
        FetchError::TooManyRedirects => StatusInfo::permanent(ScrapeStatus::NetworkError),
        FetchError::Http(401 | 403 | 407 | 451) => {
            StatusInfo::permanent(ScrapeStatus::AccessDenied)
        }
        // The host's side, and worth another try.
        FetchError::Http(408 | 502 | 503 | 504) => StatusInfo::of(ScrapeStatus::NetworkError),
        // Other 5xx: the host failed, but retrying blindly is not advised.
        FetchError::Http(500..=599) => StatusInfo::permanent(ScrapeStatus::NetworkError),
        // 404, 410 and other 4xx: the page is not there.
        FetchError::Http(_) => StatusInfo::permanent(ScrapeStatus::ExtractionFailed),
    }
}

/// The status of a failed scrape: one mapping for every `EngineError`.
pub fn status_of_error(error: &EngineError) -> StatusInfo {
    match error {
        EngineError::Fetch(f) => status_of_fetch(f),
        EngineError::Cancelled => StatusInfo::permanent(ScrapeStatus::Cancelled),
        EngineError::Unusable(u) => StatusInfo::permanent(u.status()),
        EngineError::LimitReached(_) => StatusInfo::of(ScrapeStatus::BudgetExhausted),
        EngineError::Browser(b) => match b {
            BrowserError::LimitReached("browser sessions" | "sessions") => {
                StatusInfo::of(ScrapeStatus::BudgetExhausted)
            }
            BrowserError::LimitReached(_) => StatusInfo::permanent(ScrapeStatus::BudgetExhausted),
            BrowserError::Timeout => StatusInfo::of(ScrapeStatus::NetworkError),
            BrowserError::Blocked(_)
            | BrowserError::Refused(_)
            | BrowserError::Disabled
            | BrowserError::BadProfileName
            | BrowserError::NamedProfileDevToolsRefused
            | BrowserError::UnknownProfile
            | BrowserError::ProfileInUse(_)
            | BrowserError::NamedProfileDevToolsRefused => {
                StatusInfo::permanent(ScrapeStatus::SkippedPolicy)
            }
            BrowserError::NotFound
            | BrowserError::Launch(_)
            | BrowserError::SessionNotFound
            | BrowserError::Cdp(_) => StatusInfo::permanent(ScrapeStatus::ExtractionFailed),
        },
        EngineError::Url(_)
        | EngineError::Refused(_)
        | EngineError::Unsupported(_)
        | EngineError::InvalidInput(_)
        | EngineError::InvalidFilter(_)
        | EngineError::Domain(_)
        | EngineError::Docs(_)
        | EngineError::Settings(_)
        | EngineError::HistoryDisabled => StatusInfo::permanent(ScrapeStatus::SkippedPolicy),
        EngineError::Shape(_)
        | EngineError::Extract(_)
        | EngineError::Worker(_)
        | EngineError::Config(_)
        | EngineError::Store(_)
        | EngineError::Io(_)
        | EngineError::Join(_)
        | EngineError::Poisoned
        | EngineError::Semantic(_)
        | EngineError::Secrets(_)
        | EngineError::Import(_)
        | EngineError::Pack(_) => StatusInfo::permanent(ScrapeStatus::ExtractionFailed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quality::Unusable;

    fn fetch(e: FetchError) -> (ScrapeStatus, bool) {
        let i = status_of_fetch(&e);
        (i.status, i.retryable)
    }

    #[test]
    fn every_status_has_a_stable_name_and_retry_default() {
        use ScrapeStatus::*;
        let all = [
            (Success, "success", false),
            (Unchanged, "unchanged", false),
            (SkippedPolicy, "skipped_policy", false),
            (AccessDenied, "access_denied", false),
            (RateLimited, "rate_limited", true),
            (NetworkError, "network_error", true),
            (ExtractionFailed, "extraction_failed", false),
            (BudgetExhausted, "budget_exhausted", true),
            (Cancelled, "cancelled", false),
        ];
        for (status, name, retry) in all {
            assert_eq!(status.as_str(), name);
            assert_eq!(status.retryable(), retry, "{name}");
            assert_eq!(serde_json::to_value(status).unwrap(), json!(name));
        }
        assert!(Success.is_success() && Unchanged.is_success() && !AccessDenied.is_success());
    }

    #[test]
    fn fetch_failures_map_once() {
        use ScrapeStatus::*;
        assert_eq!(
            fetch(FetchError::Blocked("x".into())),
            (SkippedPolicy, false)
        );
        assert_eq!(
            fetch(FetchError::TooLarge { bytes_read: 1 }),
            (SkippedPolicy, false)
        );
        assert_eq!(
            fetch(FetchError::AllowanceExhausted { bytes_read: 0 }),
            (BudgetExhausted, true)
        );
        assert_eq!(
            fetch(FetchError::RateLimited { retry_after: None }),
            (RateLimited, true)
        );
        assert_eq!(fetch(FetchError::Timeout), (NetworkError, true));
        assert_eq!(fetch(FetchError::Network("x".into())), (NetworkError, true));
        assert_eq!(
            fetch(FetchError::UnsupportedType("x".into())),
            (ExtractionFailed, false)
        );
        for code in [401, 403, 451] {
            assert_eq!(
                fetch(FetchError::Http(code)),
                (AccessDenied, false),
                "{code}"
            );
        }
        for code in [408, 502, 503, 504] {
            assert_eq!(
                fetch(FetchError::Http(code)),
                (NetworkError, true),
                "{code}"
            );
        }
        assert_eq!(fetch(FetchError::Http(500)), (NetworkError, false));
        for code in [400, 404, 410] {
            assert_eq!(
                fetch(FetchError::Http(code)),
                (ExtractionFailed, false),
                "{code}"
            );
        }
        let wrapped = FetchError::Interrupted {
            bytes_read: 9,
            cause: Box::new(FetchError::Timeout),
        };
        assert_eq!(fetch(wrapped), (NetworkError, true));
    }

    #[test]
    fn retry_after_is_reported_in_seconds() {
        let info = status_of_fetch(&FetchError::RateLimited {
            retry_after: Some(Duration::from_secs(10)),
        });
        assert_eq!(info.retry_after(), Some(Duration::from_secs(10)));
        assert_eq!(
            info.json(),
            json!({"status": "rate_limited", "retryable": true, "retry_after_secs": 10})
        );
        assert_eq!(
            StatusInfo::of(ScrapeStatus::Success).json(),
            json!({"status": "success", "retryable": false})
        );
    }

    #[test]
    fn engine_errors_map_once() {
        use ScrapeStatus::*;
        let of = |e: EngineError| {
            let i = status_of_error(&e);
            (i.status, i.retryable)
        };
        assert_eq!(of(EngineError::Cancelled), (Cancelled, false));
        assert_eq!(of(EngineError::Refused("x".into())), (SkippedPolicy, false));
        assert_eq!(
            of(EngineError::Unsupported("x".into())),
            (SkippedPolicy, false)
        );
        assert_eq!(
            of(EngineError::InvalidInput("x".into())),
            (SkippedPolicy, false)
        );
        assert_eq!(
            of(EngineError::Extract("x".into())),
            (ExtractionFailed, false)
        );
        assert_eq!(
            of(EngineError::LimitReached("x".into())),
            (BudgetExhausted, true)
        );
        assert_eq!(of(EngineError::Poisoned), (ExtractionFailed, false));
        assert_eq!(
            of(EngineError::Fetch(FetchError::Http(403))),
            (AccessDenied, false)
        );
        assert_eq!(
            of(EngineError::Browser(BrowserError::LimitReached(
                "browser sessions"
            ))),
            (BudgetExhausted, true)
        );
        assert_eq!(
            of(EngineError::Browser(BrowserError::LimitReached("actions"))),
            (BudgetExhausted, false)
        );
        assert_eq!(
            of(EngineError::Browser(BrowserError::Timeout)),
            (NetworkError, true)
        );
        assert_eq!(
            of(EngineError::Browser(BrowserError::Blocked("x".into()))),
            (SkippedPolicy, false)
        );
        assert_eq!(
            of(EngineError::Browser(
                BrowserError::NamedProfileDevToolsRefused
            )),
            (SkippedPolicy, false)
        );
        assert_eq!(
            of(EngineError::Browser(BrowserError::NotFound)),
            (ExtractionFailed, false)
        );
        assert_eq!(
            of(EngineError::Unusable(Unusable::LoginWall)),
            (AccessDenied, false)
        );
        assert_eq!(
            of(EngineError::Unusable(Unusable::Interstitial)),
            (AccessDenied, false)
        );
        assert_eq!(
            of(EngineError::Unusable(Unusable::SoftNotFound)),
            (ExtractionFailed, false)
        );
        assert_eq!(
            of(EngineError::Unusable(Unusable::Empty)),
            (ExtractionFailed, false)
        );
    }
}
