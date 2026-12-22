//! The monitor runner and the checks it drives.
//!
//! One runner per data dir (`monitors.lock`, an OS advisory lock released when the runner
//! ends). A check scrapes a page without indexing it (a monitor never grows the index or the
//! snapshot history) or runs a search, compares the result with what the monitor remembers
//! (see `normalize`), stores an event when something is worth saying and delivers it to the
//! desktop and the webhook. Delivery failures never fail a check.

use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use regex::Regex;
use serde::Serialize;
use serde_json::json;
use tokio::sync::{Notify, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use super::MonitorError;
use super::normalize::{
    MonitorState, Verdict, WARMUP, advance, advance_results, assess, assess_results,
    compile_ignores, normalize, unified_diff,
};
use super::store::{
    CheckUpdate, EventKind, Monitor, MonitorEvent, MonitorKind, MonitorSpec, NewEvent, Owner,
    Snapshot,
};
use crate::budget::{fetch_allowance, utc_day};
use crate::engine::{Engine, EngineError, Mode};
use crate::extract::{MAX_SHAPE_INPUT_BYTES, Shape};
use crate::governor::{PauseReason, should_pause};
use crate::jobs::webhook::{WebhookEvent, WebhookSender};
use crate::notify::desktop_notify;
use crate::research::sanitize;
use crate::schedule::url_failure_backoff;
use crate::scrape::ScrapeOptions;

/// Longest the runner sleeps when nothing wakes it.
const TICK: Duration = Duration::from_secs(30);
/// Monitors taken from the store per pass.
const DUE_BATCH: usize = 8;
/// Most monitors one `check_due_once` pass takes.
const MAX_DUE_ONCE: usize = 1_000;
/// Delay before a paused or over-allowance monitor is looked at again.
const SKIP_RETRY_SECS: i64 = 900;
/// The error event comes at this many failures in a row.
const FAILURES_BEFORE_ERROR: u32 = 3;
/// Longest retry delay a failing monitor adds to its interval (`url_failure_backoff` starts
/// at an hour, so the third failure arrives within hours rather than a day).
const MAX_FAILURE_DELAY_SECS: i64 = 3_600;
/// Three reverted changes within a day are a flap; the monitor then mutes for a day.
const FLAP_REVERTS: usize = 3;
const FLAP_WINDOW_SECS: i64 = 86_400;
const MUTE_SECS: i64 = 86_400;
const MAX_DIFF_BYTES: usize = 16_384;
const QUERY_SUMMARY_CHARS: usize = 80;
/// A search monitor watches the top ten results: ranks below that churn without news.
const SEARCH_RESULTS: usize = 10;
/// Events this recent and still undelivered are sent when a runner starts, at most this many.
const REPLAY_WINDOW_SECS: i64 = 86_400;
const REPLAY_MAX: usize = 50;
/// A remote key may check a monitor on demand at most this often.
const REMOTE_CHECK_GAP_SECS: i64 = 900;
/// Hosts remembered for pacing before idle ones are dropped.
const MAX_HOSTS: usize = 1_024;
const WEBHOOK_TIMEOUT: Duration = Duration::from_secs(30);

/// What one check did.
#[derive(Debug, Clone, Serialize)]
pub struct CheckReport {
    pub monitor_id: String,
    /// `baseline`, `warmup`, `no_change`, `change`, `error` or `skipped`.
    pub verdict: &'static str,
    pub event_id: Option<i64>,
    pub reason: Option<String>,
}

/// Engine-wide monitor state: the runner's wake-up, per-host pacing and the webhook sender.
#[derive(Default)]
pub(crate) struct MonitorShared {
    notify: Notify,
    /// Host to the start time (ms) of the last check slot handed out for it.
    hosts: Mutex<HashMap<String, i64>>,
    sender: Mutex<Option<Arc<WebhookSender>>>,
    /// Ids being checked now, so the runner and a manual check never overlap.
    in_flight: Mutex<HashSet<String>>,
}

/// Holds a monitor's check slot until dropped.
struct Claim<'a> {
    shared: &'a MonitorShared,
    id: String,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.shared
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id);
    }
}

impl MonitorShared {
    /// `None` when `id` is already being checked.
    fn claim(&self, id: &str) -> Option<Claim<'_>> {
        let fresh = self
            .in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.to_owned());
        fresh.then(|| Claim {
            shared: self,
            id: id.to_owned(),
        })
    }

    /// Reserves the next slot for `host`, at least `delay_ms` after the previous one, and
    /// returns how long to wait for it.
    fn reserve(&self, host: &str, now_ms: i64, delay_ms: i64) -> Duration {
        let mut hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
        if hosts.len() >= MAX_HOSTS {
            hosts.retain(|_, last| last.saturating_add(delay_ms) > now_ms);
        }
        let start = hosts
            .get(host)
            .map_or(now_ms, |last| last.saturating_add(delay_ms).max(now_ms));
        hosts.insert(host.to_owned(), start);
        Duration::from_millis(u64::try_from(start - now_ms).unwrap_or(0))
    }

    /// Built like the job runner's: the guarded, redirect-free client and the allow-list.
    fn sender(&self, engine: &Engine) -> Option<Arc<WebhookSender>> {
        let mut slot = self.sender.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.is_none() {
            *slot = WebhookSender::new(
                engine.fetcher.no_redirect_client().clone(),
                engine.config.api.webhook_allow_local.clone(),
            )
            .ok()
            .map(Arc::new);
        }
        slot.clone()
    }
}

fn monitor_err(e: MonitorError) -> EngineError {
    match e {
        MonitorError::Store(e) => EngineError::Store(e),
        limit @ (MonitorError::KeyLimit | MonitorError::RemoteLimit) => {
            EngineError::LimitReached(limit.to_string())
        }
        other => EngineError::InvalidInput(other.to_string()),
    }
}

/// `interval` seconds, spread by up to 10 % either way.
fn jittered(interval: u64) -> i64 {
    let interval = i64::try_from(interval).unwrap_or(i64::MAX);
    let span = u64::try_from(interval / 10).unwrap_or(0);
    let mut bytes = [0u8; 8];
    if span == 0 || getrandom::fill(&mut bytes).is_err() {
        return interval;
    }
    let offset = i64::try_from(u64::from_le_bytes(bytes) % (2 * span + 1)).unwrap_or(0);
    interval - i64::try_from(span).unwrap_or(0) + offset
}

/// A muted monitor still stores its events but tells nobody.
fn is_muted(monitor: &Monitor, now: i64) -> bool {
    monitor.muted_until.is_some_and(|until| until > now)
}

fn host_of(monitor: &Monitor) -> Option<String> {
    monitor
        .url
        .as_ref()
        .and_then(|u| u.host_str())
        .map(str::to_owned)
}

/// The monitor's own text: host for pages, query for searches. Page-derived or user text,
/// so it is sanitized and cut before it goes into a summary.
fn label(text: &str, max: usize) -> String {
    sanitize(text).chars().take(max).collect()
}

/// Said when a monitor's stored state could not be read and it starts over.
const STATE_LOST: &str = "the stored state could not be read; starting a new baseline";

/// Who asked for a check.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Origin {
    /// The runner or `check --due`.
    Scheduled,
    /// The local user or an operator.
    Manual,
    /// A team key.
    Remote,
}

fn conflict(monitor: &Monitor) -> CheckReport {
    CheckReport {
        monitor_id: monitor.id.clone(),
        verdict: "skipped",
        event_id: None,
        reason: Some("concurrent check".to_owned()),
    }
}

/// What one fetch saw.
enum Observed {
    Page { lines: Vec<String>, bytes: u64 },
    Results { urls: Vec<String> },
}

impl Engine {
    pub async fn add_monitor(
        &self,
        spec: MonitorSpec,
        owner: Option<&str>,
    ) -> Result<Monitor, EngineError> {
        let mut spec = spec;
        if let Some(url) = spec.url.as_deref()
            && let Ok(url) = crate::urlnorm::canonicalize(url)
            && self.prefs().await?.is_excluded_url(&url)
        {
            return Err(EngineError::Refused(crate::engine::EXCLUDED_TEXT.into()));
        }
        if let Some(target) = &mut spec.webhook {
            // A key's webhook never uses the operator's local allow-list.
            target.remote = owner.is_some();
            target
                .validate(&self.config.api.webhook_allow_local)
                .map_err(|e| EngineError::InvalidInput(format!("webhook: {e}")))?;
        }
        let notify_default = self.config.monitors.desktop_notifications && owner.is_none();
        let (max, now) = (self.config.monitors.max_monitors, self.clock.now());
        let owner = owner.map(str::to_owned);
        let added = self
            .with_store(move |s| {
                Ok(s.add_monitor(&spec, owner.as_deref(), notify_default, max, now))
            })
            .await?
            .map_err(monitor_err)?;
        self.monitor.notify.notify_one();
        Ok(added)
    }

    pub async fn monitors(&self, owner: Owner<'_>) -> Result<Vec<Monitor>, EngineError> {
        let owner = OwnedOwner::from(owner);
        self.with_store(move |s| s.monitors(owner.as_owner())).await
    }

    pub async fn remove_monitor(&self, id: &str, owner: Owner<'_>) -> Result<bool, EngineError> {
        let (id, owner) = (id.to_owned(), OwnedOwner::from(owner));
        self.with_store(move |s| s.remove_monitor(&id, owner.as_owner()))
            .await
    }

    pub async fn monitor_events(
        &self,
        id: Option<&str>,
        owner: Owner<'_>,
        since: Option<i64>,
        limit: usize,
    ) -> Result<Vec<MonitorEvent>, EngineError> {
        let (id, owner) = (id.map(str::to_owned), OwnedOwner::from(owner));
        self.with_store(move |s| s.events(id.as_deref(), owner.as_owner(), since, limit))
            .await
    }

    /// `check_monitor` for the monitors `owner` may see: another owner's id fails exactly as an
    /// unknown one does (before the claim, so "already checking" cannot tell them apart).
    /// A key's check is rate limited ([`REMOTE_CHECK_GAP_SECS`]): on-demand checks skip
    /// robots.txt, so a remote key must not be able to drive fetches of public URLs.
    pub async fn check_monitor_for(
        &self,
        id: &str,
        owner: Owner<'_>,
    ) -> Result<CheckReport, EngineError> {
        let remote = matches!(owner, Owner::Key(_));
        let (lookup, owner) = (id.to_owned(), OwnedOwner::from(owner));
        if !self
            .with_store(move |s| s.monitor_visible(&lookup, owner.as_owner()))
            .await?
        {
            return Err(EngineError::InvalidInput("monitor not found".into()));
        }
        let origin = if remote {
            Origin::Remote
        } else {
            Origin::Manual
        };
        self.check_with(id, origin).await
    }

    /// Runs one check now, whatever `next_check_at` and a mute say. It still obeys the power
    /// governor, the daily bandwidth allowance and the per-host delay.
    pub async fn check_monitor(&self, id: &str) -> Result<CheckReport, EngineError> {
        self.check_with(id, Origin::Manual).await
    }

    /// A check the schedule asked for (the runner, `furrowly monitor check --due`).
    pub(crate) async fn check_scheduled(&self, id: &str) -> Result<CheckReport, EngineError> {
        self.check_with(id, Origin::Scheduled).await
    }

    async fn check_with(&self, id: &str, origin: Origin) -> Result<CheckReport, EngineError> {
        let Some(_claim) = self.monitor.claim(id) else {
            return Ok(CheckReport {
                monitor_id: id.to_owned(),
                verdict: "skipped",
                event_id: None,
                reason: Some("already checking".to_owned()),
            });
        };
        let lookup = id.to_owned();
        let Some((monitor, spec, state)) = self.with_store(move |s| s.monitor(&lookup)).await?
        else {
            return Err(EngineError::InvalidInput("monitor not found".into()));
        };
        let now = self.clock.now();
        if origin == Origin::Remote
            && monitor.last_check_at.is_some_and(|last| {
                let gap = i64::try_from(monitor.interval_secs).unwrap_or(i64::MAX);
                now < last.saturating_add(gap.min(REMOTE_CHECK_GAP_SECS))
            })
        {
            // Not a skipped check: nothing about the schedule changes.
            return Ok(CheckReport {
                monitor_id: monitor.id.clone(),
                verdict: "skipped",
                event_id: None,
                reason: Some("checked recently".to_owned()),
            });
        }
        if let Some(reason) = self.skip_reason(now).await? {
            return self.skipped(&monitor, now, reason).await;
        }
        if let Some(host) = host_of(&monitor) {
            let delay = i64::try_from(self.config.crawl.per_host_delay_ms).unwrap_or(i64::MAX);
            let wait = self.monitor.reserve(&host, self.clock.now_ms(), delay);
            if !wait.is_zero() {
                self.clock.sleep(wait).await;
            }
        }
        let now = self.clock.now();
        let seen = match compile_ignores(&spec.ignore) {
            Ok(ignore) => self.observe(&monitor, &spec, &ignore).await,
            Err(e) => Err(EngineError::InvalidInput(e.to_string())),
        };
        match seen {
            Ok(observed) => {
                self.record_success(&monitor, &spec, state, observed, now)
                    .await
            }
            Err(e) if e.is_browser_busy() => {
                self.skipped(&monitor, now, "browser busy".into()).await
            }
            Err(e) => self.record_failure(&monitor, &spec, &e, now).await,
        }
    }

    /// Why no check may run now: the power governor or the daily bandwidth allowance.
    async fn skip_reason(&self, now: i64) -> Result<Option<String>, EngineError> {
        if let Some(reason) =
            should_pause(&self.power.sample(), self.config.resources.pause_on_battery)
        {
            let why = match reason {
                PauseReason::OnBattery => "on battery",
                PauseReason::Thermal => "thermal pressure",
                PauseReason::MemoryPressure => "memory pressure",
            };
            return Ok(Some(format!("paused: {why}")));
        }
        let day = utc_day(now);
        let used = self.with_store(move |s| s.bandwidth_used(&day)).await?;
        let cap = self.config.resources.daily_bandwidth_bytes;
        Ok(fetch_allowance(cap, used, MAX_SHAPE_INPUT_BYTES)
            .is_none()
            .then(|| "daily bandwidth allowance used up".to_owned()))
    }

    async fn skipped(
        &self,
        monitor: &Monitor,
        now: i64,
        reason: String,
    ) -> Result<CheckReport, EngineError> {
        let id = monitor.id.clone();
        let retry = now + SKIP_RETRY_SECS;
        self.with_store(move |s| s.defer_monitor(&id, retry))
            .await?;
        Ok(CheckReport {
            monitor_id: monitor.id.clone(),
            verdict: "skipped",
            event_id: None,
            reason: Some(reason),
        })
    }

    async fn observe(
        &self,
        monitor: &Monitor,
        spec: &MonitorSpec,
        ignore: &[Regex],
    ) -> Result<Observed, EngineError> {
        match (&monitor.url, &monitor.query) {
            (Some(url), _) => {
                let shape = match &monitor.selector {
                    Some(selector) => Shape {
                        only_main_content: false,
                        include_tags: vec![selector.clone()],
                        ..Shape::default()
                    },
                    None => Shape::default(),
                };
                let opts = ScrapeOptions {
                    shape,
                    render: spec.render,
                    // No cache read (a check must see the live page) and nothing is stored.
                    max_age: None,
                    index: false,
                    ..ScrapeOptions::default()
                };
                let page = self.scrape(url.as_str(), &opts).await?;
                // A selector that matches nothing shapes the page down to nothing.
                if monitor.selector.is_some() && page.markdown.trim().is_empty() {
                    return Err(EngineError::Extract("selector matched nothing".into()));
                }
                let bytes = page.markdown.len() as u64;
                // The ignore patterns run over the whole page: off the async workers.
                let (markdown, ignore) = (page.markdown, ignore.to_vec());
                let lines = tokio::task::spawn_blocking(move || normalize(&markdown, &ignore))
                    .await
                    .map_err(|e| EngineError::Join(e.to_string()))?;
                Ok(Observed::Page {
                    lines,
                    // shortcut: the extracted text stands in for the bytes transferred,
                    // which a scrape does not report; charge the real size if it does.
                    bytes,
                })
            }
            (None, Some(query)) => {
                // Untracked: a scheduled search is no reading, and must not queue crawls.
                let found = self
                    .search_untracked(query, Mode::Hybrid, SEARCH_RESULTS, &spec.filters)
                    .await?;
                // A fallback's results or the index alone are not this search's results:
                // comparing them would report them as new when the provider comes back.
                if found.degraded {
                    return Err(EngineError::Unsupported("search providers degraded".into()));
                }
                Ok(Observed::Results {
                    urls: found
                        .results
                        .iter()
                        .take(SEARCH_RESULTS)
                        .map(|r| r.url.as_str().to_owned())
                        .collect(),
                })
            }
            (None, None) => Err(EngineError::InvalidInput(
                "monitor has no url or query".into(),
            )),
        }
    }

    async fn record_failure(
        &self,
        monitor: &Monitor,
        spec: &MonitorSpec,
        error: &EngineError,
        now: i64,
    ) -> Result<CheckReport, EngineError> {
        let failures = monitor.fail_count.saturating_add(1);
        // A key's monitor reads, and delivers to its webhook, only what the key may read.
        let message = error.public_message_for(monitor.owner.is_some());
        let delay = i64::try_from(monitor.interval_secs)
            .unwrap_or(i64::MAX)
            .max(url_failure_backoff(failures).min(MAX_FAILURE_DELAY_SECS));
        let next = now.saturating_add(delay);
        let event = (failures == FAILURES_BEFORE_ERROR).then(|| NewEvent {
            monitor_id: monitor.id.clone(),
            at: now,
            kind: EventKind::Error,
            summary: format!("{failures} checks failed in a row: {message}"),
            added: 0,
            removed: 0,
            diff: None,
        });
        let (id, text, snap) = (monitor.id.clone(), message.clone(), Snapshot::from(monitor));
        let stored: Vec<NewEvent> = event.iter().cloned().collect();
        let Some(ids) = self
            .with_store(move |s| {
                let update = CheckUpdate::Failed {
                    next_check_at: next,
                    fail_count: failures,
                    last_error: &text,
                };
                s.record_check(&id, snap, update, &stored, now)
            })
            .await?
        else {
            return Ok(conflict(monitor));
        };
        let event_id = ids.first().copied();
        if let (Some(event), Some(event_id)) = (event, event_id)
            && !is_muted(monitor, now)
        {
            self.deliver(monitor, spec, event_id, &event).await;
        }
        Ok(CheckReport {
            monitor_id: monitor.id.clone(),
            verdict: "error",
            event_id,
            reason: Some(message),
        })
    }

    async fn record_success(
        &self,
        monitor: &Monitor,
        spec: &MonitorSpec,
        mut state: MonitorState,
        observed: Observed,
        now: i64,
    ) -> Result<CheckReport, EngineError> {
        let mut events: Vec<NewEvent> = Vec::new();
        let event = |kind, summary: String, added: usize, removed: usize, diff| NewEvent {
            monitor_id: monitor.id.clone(),
            at: now,
            kind,
            summary,
            added: u32::try_from(added).unwrap_or(u32::MAX),
            removed: u32::try_from(removed).unwrap_or(u32::MAX),
            diff,
        };
        if monitor.state_lost {
            events.push(event(EventKind::Error, STATE_LOST.to_owned(), 0, 0, None));
        }
        if monitor.fail_count >= FAILURES_BEFORE_ERROR {
            events.push(event(
                EventKind::Recovered,
                format!("reachable again after {} failed checks", monitor.fail_count),
                0,
                0,
                None,
            ));
        }
        let old_text = state.text.clone();
        let (verdict, new_lines, bytes) = match observed {
            Observed::Page { lines, bytes } => {
                let verdict = assess(&state, &lines, state.checks, monitor.min_change_chars);
                advance(&mut state, lines.clone());
                (verdict, lines, bytes)
            }
            Observed::Results { urls } => {
                let verdict = assess_results(&state, &urls, state.checks);
                advance_results(&mut state, urls);
                // `advance_results` does not count the check.
                state.checks = state.checks.saturating_add(1);
                (verdict, Vec::new(), 0)
            }
        };
        let mut muted_until = monitor.muted_until.filter(|&until| until > now);
        let name = match verdict {
            Verdict::Baseline => {
                let what = match monitor.kind {
                    MonitorKind::Page => {
                        format!("{} lines on {}", new_lines.len(), self.host_label(monitor))
                    }
                    MonitorKind::Search => {
                        format!("{} results", state.urls.back().map_or(0, Vec::len))
                    }
                };
                events.push(event(
                    EventKind::Baseline,
                    format!("baseline stored: {what}"),
                    0,
                    0,
                    None,
                ));
                "baseline"
            }
            Verdict::Warmup => "warmup",
            Verdict::NoChange => "no_change",
            Verdict::Change {
                added,
                removed,
                reverted,
                ..
            } => {
                let mut flapping = false;
                if reverted {
                    state.reverts.retain(|&at| at >= now - FLAP_WINDOW_SECS);
                    if state.reverts.len() + 1 >= FLAP_REVERTS {
                        flapping = true;
                        state.reverts.clear();
                    } else {
                        state.reverts.push_back(now);
                    }
                }
                if flapping {
                    muted_until = Some(now + MUTE_SECS);
                    events.push(event(
                        EventKind::Flapping,
                        format!(
                            "{} keeps flipping between versions; muted for 24 hours",
                            self.host_label(monitor)
                        ),
                        added.len(),
                        removed.len(),
                        None,
                    ));
                } else if monitor.kind == MonitorKind::Search {
                    let query = monitor.query.as_deref().unwrap_or_default();
                    let diff = added.iter().map(|u| format!("+ {u}\n")).collect::<String>();
                    events.push(event(
                        EventKind::Change,
                        format!(
                            "{} new results for \"{}\"",
                            added.len(),
                            label(query, QUERY_SUMMARY_CHARS)
                        ),
                        added.len(),
                        0,
                        Some(diff.chars().take(MAX_DIFF_BYTES).collect()),
                    ));
                } else {
                    // The diff is quadratic in the worst case: off the async workers.
                    let (old, new) = (old_text, new_lines);
                    let diff = tokio::task::spawn_blocking(move || {
                        unified_diff(&old, &new, MAX_DIFF_BYTES)
                    })
                    .await
                    .map_err(|e| EngineError::Join(e.to_string()))?;
                    events.push(event(
                        EventKind::Change,
                        format!(
                            "{} lines added, {} removed on {}",
                            added.len(),
                            removed.len(),
                            self.host_label(monitor)
                        ),
                        added.len(),
                        removed.len(),
                        Some(diff),
                    ));
                }
                "change"
            }
        };
        let interval = monitor.interval_secs;
        let wait = if state.checks <= WARMUP {
            i64::try_from(interval.min(900)).unwrap_or(900)
        } else {
            jittered(interval)
        };
        let mut next = now.saturating_add(wait);
        if let Some(until) = muted_until {
            next = next.max(until);
        }
        let (id, day, stored) = (monitor.id.clone(), utc_day(now), events.clone());
        let (snap, lost) = (Snapshot::from(monitor), monitor.state_lost);
        let Some(ids) = self
            .with_store(move |s| {
                let update = CheckUpdate::Done {
                    state: &state,
                    next_check_at: next,
                    muted_until,
                    last_error: lost.then_some(STATE_LOST),
                };
                let ids = s.record_check(&id, snap, update, &stored, now)?;
                if ids.is_some() && bytes > 0 {
                    s.add_bandwidth(&day, bytes)?;
                }
                Ok(ids)
            })
            .await?
        else {
            return Ok(conflict(monitor));
        };
        if !is_muted(monitor, now) {
            for (event_id, event) in ids.iter().zip(&events) {
                if event.kind != EventKind::Baseline {
                    self.deliver(monitor, spec, *event_id, event).await;
                }
            }
        }
        Ok(CheckReport {
            monitor_id: monitor.id.clone(),
            verdict: name,
            event_id: ids.last().copied(),
            reason: events
                .iter()
                .find(|e| e.kind == EventKind::Flapping)
                .map(|_| "flapping".to_owned()),
        })
    }

    /// Sends the change and error events of the last day that never went out (the process
    /// died, or the target was down) once, when a runner starts. Muted monitors keep quiet.
    async fn replay_unsent(&self, shutdown: &CancellationToken) {
        let now = self.clock.now();
        let since = now - REPLAY_WINDOW_SECS;
        let Ok(unsent) = self
            .with_store(move |s| s.unsent_events(since, now, REPLAY_MAX))
            .await
        else {
            return;
        };
        for sent in unsent {
            if shutdown.is_cancelled() {
                return;
            }
            let id = sent.monitor_id.clone();
            let Ok(Some((monitor, spec, _))) = self.with_store(move |s| s.monitor(&id)).await
            else {
                continue;
            };
            if spec.webhook.is_none() || is_muted(&monitor, now) {
                continue;
            }
            let event = NewEvent {
                monitor_id: sent.monitor_id,
                at: sent.at,
                kind: sent.kind,
                summary: sent.summary,
                added: sent.added,
                removed: sent.removed,
                diff: sent.diff,
            };
            self.deliver(&monitor, &spec, sent.id, &event).await;
        }
    }

    fn host_label(&self, monitor: &Monitor) -> String {
        host_of(monitor).map_or_else(|| "the page".to_owned(), |h| label(&h, 100))
    }

    /// Desktop notification, then webhook; each failure is dropped and the sent flags record
    /// what went out. Page-derived text is sanitized here, at output time.
    async fn deliver(
        &self,
        monitor: &Monitor,
        spec: &MonitorSpec,
        event_id: i64,
        event: &NewEvent,
    ) {
        let mut desktop = false;
        if spec.notify_desktop == Some(true) && monitor.owner.is_none() {
            let title = match event.kind {
                EventKind::Change => "Furrowly: page changed",
                EventKind::Flapping => "Furrowly: page keeps changing",
                EventKind::Error => "Furrowly: monitor failing",
                EventKind::Recovered => "Furrowly: monitor recovered",
                EventKind::Baseline => "Furrowly",
            };
            desktop = desktop_notify(title, &event.summary).await.is_ok();
        }
        let mut webhook = false;
        if let Some(target) = &spec.webhook
            && let Some(sender) = self.monitor.sender(self)
        {
            let mut target = target.clone();
            target.remote = monitor.owner.is_some();
            let payload = json!({
                "id": event_id,
                "monitor_id": monitor.id,
                "kind": event.kind.as_str(),
                "at": event.at,
                "summary": sanitize(&event.summary),
                "added": event.added,
                "removed": event.removed,
                "diff": event.diff.as_deref().map(sanitize),
                "url": monitor.url.as_ref().map(|u| u.as_str().to_owned()),
                "query": monitor.query.as_deref().map(sanitize),
            });
            let send = sender.send(
                &target,
                "monitor",
                &monitor.id,
                WebhookEvent::Change,
                vec![payload],
                None,
            );
            webhook = matches!(
                tokio::time::timeout(WEBHOOK_TIMEOUT, send).await,
                Ok(Ok(()))
            );
        }
        if desktop || webhook {
            let _ = self
                .with_store(move |s| s.mark_event_sent(event_id, desktop, webhook))
                .await;
        }
    }
}

/// [`Owner`] borrows its key; a store closure needs it owned.
enum OwnedOwner {
    All,
    Key(String),
    Local,
}

impl From<Owner<'_>> for OwnedOwner {
    fn from(owner: Owner<'_>) -> Self {
        match owner {
            Owner::All => OwnedOwner::All,
            Owner::Key(k) => OwnedOwner::Key(k.to_owned()),
            Owner::Local => OwnedOwner::Local,
        }
    }
}

impl OwnedOwner {
    fn as_owner(&self) -> Owner<'_> {
        match self {
            OwnedOwner::All => Owner::All,
            OwnedOwner::Key(k) => Owner::Key(k),
            OwnedOwner::Local => Owner::Local,
        }
    }
}

/// Runs due monitors until `shutdown` fires. Dropping it does not stop the runner.
pub struct MonitorRunner {
    task: JoinHandle<()>,
    active: Arc<AtomicBool>,
}

impl MonitorRunner {
    /// Takes `<data_dir>/monitors.lock`. When another runner holds it the error is
    /// `AlreadyRunning`.
    pub fn start(
        engine: Arc<Engine>,
        shutdown: CancellationToken,
    ) -> Result<MonitorRunner, MonitorError> {
        let lock = take_lock(&engine)?;
        let active = Arc::new(AtomicBool::new(true));
        let task = tokio::spawn(main_loop(engine, shutdown, Arc::clone(&active), lock));
        Ok(MonitorRunner { task, active })
    }

    /// True while an enabled monitor exists; refreshed on every pass of the loop.
    pub fn active(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.active)
    }

    /// Waits until the runner has stopped and released its lock.
    pub async fn join(self) {
        let _ = self.task.await;
    }
}

/// Runs every monitor that is due now, once, and returns the reports. Takes the runner lock
/// for the duration, so it refuses (`AlreadyRunning`) while a
/// core's runner holds it.
pub async fn check_due_once(engine: &Engine) -> Result<Vec<CheckReport>, MonitorError> {
    let _lock = take_lock(engine)?;
    let _ = engine.expire_api_keys().await;
    let now = engine.clock.now();
    let due = engine
        .with_store(move |s| s.due_monitors(now, MAX_DUE_ONCE))
        .await
        .map_err(|e| match e {
            EngineError::Store(e) => MonitorError::Store(e),
            other => MonitorError::BadSpec(other.public_message()),
        })?;
    let mut reports = Vec::new();
    for id in due {
        match engine.check_scheduled(&id).await {
            Ok(report) => reports.push(report),
            Err(_) => {
                let retry = engine.clock.now() + SKIP_RETRY_SECS;
                let _ = engine
                    .with_store({
                        let id = id.clone();
                        move |s| s.defer_monitor(&id, retry)
                    })
                    .await;
                reports.push(CheckReport {
                    monitor_id: id,
                    verdict: "error",
                    event_id: None,
                    reason: Some("the check could not run".to_owned()),
                });
            }
        }
    }
    Ok(reports)
}

fn take_lock(engine: &Engine) -> Result<File, MonitorError> {
    let path = engine.config.data_dir.join("monitors.lock");
    let bad = |msg: &str| MonitorError::BadSpec(msg.to_owned());
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|_| bad("cannot open the monitor runner lock"))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => Err(MonitorError::AlreadyRunning),
        Err(TryLockError::Error(_)) => Err(bad("cannot take the monitor runner lock")),
    }
}

async fn main_loop(
    engine: Arc<Engine>,
    shutdown: CancellationToken,
    active: Arc<AtomicBool>,
    _lock: File,
) {
    let slots = Arc::new(Semaphore::new(
        engine.config.monitors.max_concurrent_checks.max(1),
    ));
    // First, so a key that expired while no runner ran has its monitors disabled before any
    // of their events is replayed (the replay also skips inactive keys by itself).
    if engine.expire_api_keys().await.is_err() {
        eprintln!("furrowly: monitor runner start: the key expiry sweep failed; retrying later");
    }
    engine.replay_unsent(&shutdown).await;
    while !shutdown.is_cancelled() {
        let _ = engine.expire_api_keys().await;
        let now = engine.clock.now();
        if let Ok(any) = engine.with_store(|s| s.has_enabled_monitor()).await {
            active.store(any, Ordering::Relaxed);
        }
        let due = engine
            .with_store(move |s| s.due_monitors(now, DUE_BATCH))
            .await
            .unwrap_or_default();
        let full_batch = due.len() >= DUE_BATCH;
        let mut checks = JoinSet::new();
        for id in due {
            let (engine, slots) = (Arc::clone(&engine), Arc::clone(&slots));
            checks.spawn(async move {
                let Ok(_slot) = slots.acquire_owned().await else {
                    return;
                };
                if engine.check_scheduled(&id).await.is_err() {
                    // A store or setup error: look again later instead of every pass.
                    let retry = engine.clock.now() + SKIP_RETRY_SECS;
                    let _ = engine
                        .with_store(move |s| s.defer_monitor(&id, retry))
                        .await;
                }
            });
        }
        loop {
            tokio::select! {
                () = shutdown.cancelled() => {
                    checks.abort_all();
                    return;
                }
                next = checks.join_next() => {
                    if next.is_none() {
                        break;
                    }
                }
            }
        }
        // A full batch means more may be due: go again without waiting.
        if full_batch {
            continue;
        }
        tokio::select! {
            () = shutdown.cancelled() => {}
            () = engine.monitor.notify.notified() => {}
            () = tokio::time::sleep(TICK) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jitter_stays_within_ten_percent() {
        for _ in 0..200 {
            let wait = jittered(3_600);
            assert!((3_240..=3_960).contains(&wait), "{wait}");
        }
        assert_eq!(jittered(5), 5);
    }

    #[test]
    fn host_slots_are_spaced() {
        let shared = MonitorShared::default();
        assert_eq!(shared.reserve("a.test", 1_000, 2_000), Duration::ZERO);
        assert_eq!(
            shared.reserve("a.test", 1_000, 2_000),
            Duration::from_millis(2_000)
        );
        assert_eq!(
            shared.reserve("a.test", 1_500, 2_000),
            Duration::from_millis(3_500)
        );
        assert_eq!(shared.reserve("b.test", 1_500, 2_000), Duration::ZERO);
        assert_eq!(shared.reserve("a.test", 60_000, 2_000), Duration::ZERO);
    }

    #[test]
    fn claim_deduplicates_concurrent_checks_and_releases_on_drop() {
        let shared = MonitorShared::default();
        let first = shared.claim("mon-1");
        assert!(first.is_some());
        assert!(shared.claim("mon-1").is_none());
        assert!(shared.claim("mon-2").is_some());
        drop(first);
        assert!(shared.claim("mon-1").is_some());
    }

    #[test]
    fn label_sanitizes_control_and_bidi_chars_and_truncates() {
        let raw = format!("host\u{202E}.ex\u{0007}ample{}", "x".repeat(50));
        let cleaned = label(&raw, 12);
        assert_eq!(cleaned, "host.example");
        assert!(!cleaned.contains('\u{202E}') && !cleaned.contains('\u{0007}'));
    }

    #[test]
    fn is_muted_respects_until_timestamp() {
        let mut monitor = Monitor {
            id: "m1".into(),
            kind: MonitorKind::Page,
            url: None,
            selector: None,
            query: None,
            interval_secs: 3600,
            owner: None,
            enabled: true,
            last_check_at: None,
            next_check_at: 0,
            fail_count: 0,
            last_error: None,
            muted_until: Some(1_000),
            state_lost: false,
            min_change_chars: 1,
            checks: 0,
        };
        assert!(is_muted(&monitor, 999));
        assert!(!is_muted(&monitor, 1_000));
        assert!(!is_muted(&monitor, 1_001));
        monitor.muted_until = None;
        assert!(!is_muted(&monitor, 500));
    }
}
