//! Feed and sitemap polling: conditional fetches, entries into the frontier, and the `feeds`
//! table. Every network byte (robots.txt included) goes through the daily allowance and is
//! charged to the ledger, even when the allowance is unlimited.

use std::collections::HashMap;
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use rusqlite::{OptionalExtension, TransactionBehavior, params};

use crate::budget::{fetch_allowance, utc_day};
use crate::engine::EngineError;
use crate::feeds::{FeedEntry, Sitemap, parse_feed, parse_sitemap};
use crate::fetch::{
    Accept, Body, FEED_MAX_BYTES, FetchError, FetchOptions, FetchOutcome, Fetcher, Validators,
};
use crate::frontier::{ApprovedDomain, Candidate, EnqueueResult, FrontierCaps};
use crate::prefs::Prefs;
use crate::robots::{RobotsCache, RobotsPolicy};
use crate::schedule::{
    Clock, DAY, INITIAL_FEED_INTERVAL, SITEMAP_INTERVAL, host_backoff, host_delay,
    next_feed_interval, priority, url_failure_backoff,
};
use crate::store::{DocSource, Store, StoreError};
use crate::urlnorm::{Url, canonicalize, host_key};
use crate::urlpolicy::{host_in_domain, is_crawlable};

/// Longest `title_hint` taken from an untrusted feed, in characters.
pub const MAX_TITLE_HINT: usize = 200;
/// Feeds one host may have registered by sitemap indexes and robots.txt.
pub const MAX_FEEDS_PER_HOST: usize = 1_000;
/// Feeds in total that sitemap indexes and robots.txt may register.
pub const MAX_FEEDS_TOTAL: usize = 10_000;
/// A politeness wait up to this long is slept out; a longer one defers the feed.
const MAX_WAIT_MS: i64 = 5_000;
/// Feed retry after a transient robots.txt failure is at most this far out.
const ROBOTS_RETRY_SECS: i64 = 3_600;
/// `interval_secs` of a sitemap registered by a sitemap index. One second over
/// [`SITEMAP_INTERVAL`] is how a row remembers it is a child, so a child that is itself an index
/// registers nothing (index depth is capped at one level, with no schema change). Polls always
/// reschedule at `SITEMAP_INTERVAL`; the stored value is only that marker.
const CHILD_SITEMAP_INTERVAL: i64 = SITEMAP_INTERVAL + 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FeedKind {
    Rss,
    Sitemap,
}

impl FeedKind {
    fn as_str(self) -> &'static str {
        match self {
            FeedKind::Rss => "rss",
            FeedKind::Sitemap => "sitemap",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedRow {
    pub url: Url,
    pub kind: FeedKind,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub interval_secs: i64,
    pub fail_count: u32,
}

impl Store {
    /// Registers a feed, due now. Returns false when it was already registered.
    pub fn add_feed(&mut self, url: &Url, kind: FeedKind, now: i64) -> Result<bool, StoreError> {
        let interval = match kind {
            FeedKind::Rss => INITIAL_FEED_INTERVAL,
            FeedKind::Sitemap => SITEMAP_INTERVAL,
        };
        let added = self.conn().execute(
            "INSERT OR IGNORE INTO feeds (url, kind, interval_secs, next_poll_at)
             VALUES (?1, ?2, ?3, ?4)",
            params![url.as_str(), kind.as_str(), interval, now],
        )?;
        Ok(added > 0)
    }

    pub fn remove_feed(&mut self, url: &Url) -> Result<bool, StoreError> {
        let removed = self
            .conn()
            .execute("DELETE FROM feeds WHERE url = ?1", [url.as_str()])?;
        Ok(removed > 0)
    }

    /// Feeds whose `next_poll_at` has passed, earliest first.
    pub fn due_feeds(&self, now: i64, limit: usize) -> Result<Vec<FeedRow>, StoreError> {
        let mut stmt = self.conn().prepare(
            "SELECT url, kind, etag, last_modified, interval_secs, fail_count FROM feeds
             WHERE next_poll_at <= ?1 ORDER BY next_poll_at, url LIMIT ?2",
        )?;
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let rows = stmt
            .query_map(params![now, limit], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(
                |(url, kind, etag, last_modified, interval_secs, fail_count)| {
                    Ok(FeedRow {
                        url: Url::parse(&url)?,
                        kind: if kind == "sitemap" {
                            FeedKind::Sitemap
                        } else {
                            FeedKind::Rss
                        },
                        etag,
                        last_modified,
                        interval_secs,
                        fail_count,
                    })
                },
            )
            .collect()
    }

    /// Records a poll. `ok` stores the validators and interval and clears the failure count;
    /// otherwise the failure count goes up and the validators and interval stay.
    // shortcut: `last_ok_at` is derived as `next_poll_at - interval_secs` (the poll time, since
    // callers schedule `now + interval`); upgrade by passing `now` if that contract changes.
    pub fn update_feed(
        &mut self,
        url: &Url,
        v: &Validators,
        interval_secs: i64,
        next_poll_at: i64,
        ok: bool,
    ) -> Result<(), StoreError> {
        if ok {
            self.conn().execute(
                "UPDATE feeds SET etag = ?2, last_modified = ?3, interval_secs = ?4,
                   next_poll_at = ?5, fail_count = 0, last_ok_at = ?5 - ?4 WHERE url = ?1",
                params![
                    url.as_str(),
                    v.etag,
                    v.last_modified,
                    interval_secs,
                    next_poll_at
                ],
            )?;
        } else {
            self.conn().execute(
                "UPDATE feeds SET fail_count = fail_count + 1, next_poll_at = ?2 WHERE url = ?1",
                params![url.as_str(), next_poll_at],
            )?;
        }
        Ok(())
    }

    /// Moves the next poll without counting a failure (allowance deferral, robots skip).
    pub fn defer_feed(&mut self, url: &Url, next_poll_at: i64) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE feeds SET next_poll_at = ?2 WHERE url = ?1",
            params![url.as_str(), next_poll_at],
        )?;
        Ok(())
    }

    /// Makes a stored document due for refresh now (a feed or sitemap says it changed). Documents
    /// whose last fetch failed or that are gone/dead keep their own back-off schedule.
    fn mark_refresh_due(&mut self, url: &Url, now: i64) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE documents SET next_refresh_at = ?2
             WHERE url = ?1 AND next_refresh_at > ?2 AND crawl_status = 'ok' AND fail_count = 0",
            params![url.as_str(), now],
        )?;
        Ok(())
    }

    /// Registers sitemap feeds found by a sitemap index (`child`) or robots.txt, in one
    /// transaction, within [`MAX_FEEDS_PER_HOST`] and [`MAX_FEEDS_TOTAL`]. Known feeds are not
    /// counted as skipped.
    pub fn register_sitemaps(
        &mut self,
        urls: &[Url],
        child: bool,
        now: i64,
    ) -> Result<Registration, StoreError> {
        let interval = if child {
            CHILD_SITEMAP_INTERVAL
        } else {
            SITEMAP_INTERVAL
        };
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut per_host: HashMap<String, usize> = HashMap::new();
        let mut total = 0;
        {
            let mut stmt = tx.prepare("SELECT url FROM feeds")?;
            for existing in stmt.query_map([], |row| row.get::<_, String>(0))? {
                total += 1;
                if let Ok(existing) = Url::parse(&existing?) {
                    *per_host.entry(host_key(&existing)).or_default() += 1;
                }
            }
        }
        let mut out = Registration::default();
        for url in urls {
            let known = tx
                .query_row("SELECT 1 FROM feeds WHERE url = ?1", [url.as_str()], |_| {
                    Ok(())
                })
                .optional()?
                .is_some();
            if known {
                continue;
            }
            let host = per_host.entry(host_key(url)).or_default();
            if total >= MAX_FEEDS_TOTAL {
                out.total_full += 1;
            } else if *host >= MAX_FEEDS_PER_HOST {
                out.host_full += 1;
            } else {
                tx.execute(
                    "INSERT INTO feeds (url, kind, interval_secs, next_poll_at)
                     VALUES (?1, 'sitemap', ?2, ?3)",
                    params![url.as_str(), interval, now],
                )?;
                *host += 1;
                total += 1;
                out.added += 1;
            }
        }
        tx.commit()?;
        Ok(out)
    }

    /// `(backoff_until seconds, next_allowed_ms)` of a host row; zeros when it has none.
    pub(crate) fn host_state(&self, host: &str) -> Result<(i64, i64), StoreError> {
        Ok(self
            .conn()
            .query_row(
                "SELECT backoff_until, next_allowed_ms FROM hosts WHERE host = ?1",
                [host],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .unwrap_or((0, 0)))
    }

    /// Politeness only: the host's next request waits its `delay_ms` after `finished_ms`. Leaves
    /// failure counts and any back-off alone.
    fn host_touch(&mut self, host: &str, finished_ms: i64) -> Result<(), StoreError> {
        self.conn()
            .execute("INSERT OR IGNORE INTO hosts (host) VALUES (?1)", [host])?;
        self.conn().execute(
            "UPDATE hosts SET next_allowed_ms = CASE WHEN delay_ms > 9223372036854775807 - ?2
               THEN 9223372036854775807 ELSE ?2 + delay_ms END WHERE host = ?1",
            params![host, finished_ms],
        )?;
        Ok(())
    }
}

/// What [`Store::register_sitemaps`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Registration {
    pub added: u32,
    /// Refused because the host already has [`MAX_FEEDS_PER_HOST`] feeds.
    pub host_full: u32,
    /// Refused because [`MAX_FEEDS_TOTAL`] feeds exist.
    pub total_full: u32,
}

/// How many bytes feed polling may download today.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Allowance {
    /// Foreground runs: no cap, bytes still counted.
    Unlimited,
    /// Background runs: the daily cap in bytes, shared with the page crawler through the ledger.
    Daily(u64),
}

pub struct PollCtx<'a> {
    pub store: &'a Arc<Mutex<Store>>,
    pub fetcher: &'a Fetcher,
    pub robots: &'a RobotsCache,
    pub prefs: &'a Prefs,
    pub caps: FrontierCaps,
    pub clock: &'a dyn Clock,
    pub allowance: Allowance,
    /// The configured per-host delay in ms; robots.txt can only raise it.
    pub host_delay_ms: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PollReport {
    /// Feed fetches attempted.
    pub polled: u32,
    /// URLs newly added to the frontier.
    pub enqueued: u32,
    pub not_modified: u32,
    pub failed: u32,
    /// Body bytes downloaded and charged to the ledger, robots.txt included.
    pub bytes: u64,
    /// Feeds put off to the next UTC day (deferred: allowance); not failures.
    pub deferred: u32,
    /// Feeds skipped because robots.txt disallows them.
    pub robots_blocked: u32,
    /// Sitemap children and URLs on another host, ignored.
    pub ignored_off_host: u32,
    /// Feeds registered from sitemap indexes and robots.txt.
    pub feeds_added: u32,
    /// Sitemaps not registered because the host already has [`MAX_FEEDS_PER_HOST`] feeds.
    pub feeds_skipped_host_cap: u32,
    /// Sitemaps not registered because [`MAX_FEEDS_TOTAL`] feeds exist.
    pub feeds_skipped_total_cap: u32,
    /// Sitemap indexes found inside a child sitemap, whose children are not followed.
    pub nested_index_ignored: u32,
}

/// Polls up to `max_feeds` due feeds.
pub async fn poll_due_feeds(
    ctx: &PollCtx<'_>,
    max_feeds: usize,
) -> Result<PollReport, EngineError> {
    let now = ctx.clock.now();
    let due = blocking(ctx.store, move |store| store.due_feeds(now, max_feeds)).await?;
    let mut report = PollReport::default();
    for feed in &due {
        poll_one(ctx, feed, &mut report).await?;
    }
    Ok(report)
}

enum Cap {
    /// May fetch, reading at most this many bytes (`None`: no cap).
    Open(Option<usize>),
    Exhausted,
}

async fn cap(ctx: &PollCtx<'_>) -> Result<Cap, EngineError> {
    let Allowance::Daily(daily) = ctx.allowance else {
        return Ok(Cap::Open(None));
    };
    let day = utc_day(ctx.clock.now());
    let used = blocking(ctx.store, move |store| store.bandwidth_used(&day)).await?;
    Ok(fetch_allowance(daily, used, FEED_MAX_BYTES).map_or(Cap::Exhausted, |n| Cap::Open(Some(n))))
}

async fn charge(ctx: &PollCtx<'_>, report: &mut PollReport, bytes: u64) -> Result<(), EngineError> {
    if bytes == 0 {
        return Ok(());
    }
    report.bytes += bytes;
    let day = utc_day(ctx.clock.now());
    blocking(ctx.store, move |store| {
        store.add_bandwidth(&day, bytes).map(drop)
    })
    .await
}

/// Runs `f` on the blocking pool with the store locked.
pub(crate) async fn blocking<T, F>(store: &Arc<Mutex<Store>>, f: F) -> Result<T, EngineError>
where
    T: Send + 'static,
    F: FnOnce(&mut Store) -> Result<T, StoreError> + Send + 'static,
{
    let store = Arc::clone(store);
    tokio::task::spawn_blocking(move || {
        let mut guard = store.lock().map_err(|_| EngineError::Poisoned)?;
        Ok(f(&mut guard)?)
    })
    .await
    .map_err(|error| EngineError::Join(error.to_string()))?
}

/// Start of the next UTC day, when the daily allowance resets.
fn next_day(now: i64) -> i64 {
    (now.div_euclid(DAY) + 1) * DAY
}

enum Gate {
    Go,
    /// Try again at this Unix second.
    Wait(i64),
}

/// Host back-off and politeness: defers while the host is backed off or far from its next
/// allowed request, sleeps out a short wait on the injected clock.
async fn gate(ctx: &PollCtx<'_>, host: &str) -> Result<Gate, EngineError> {
    let key = host.to_owned();
    let (backoff_until, next_allowed_ms) =
        blocking(ctx.store, move |store| store.host_state(&key)).await?;
    let now_ms = ctx.clock.now_ms();
    if backoff_until > now_ms.div_euclid(1000) {
        return Ok(Gate::Wait(backoff_until));
    }
    let wait = next_allowed_ms.saturating_sub(now_ms);
    if wait > MAX_WAIT_MS {
        return Ok(Gate::Wait(
            next_allowed_ms.saturating_add(999).div_euclid(1000),
        ));
    }
    if wait > 0 {
        ctx.clock
            .sleep(Duration::from_millis(wait.unsigned_abs()))
            .await;
    }
    Ok(Gate::Go)
}

async fn poll_one(
    ctx: &PollCtx<'_>,
    feed: &FeedRow,
    report: &mut PollReport,
) -> Result<(), EngineError> {
    let url = feed.url.clone();
    let host = host_key(&url);

    // The row may predate a block rule or an unsafe-URL fix; never fetch it then.
    if !is_crawlable(&url) || url.host_str().is_some_and(|h| ctx.prefs.is_blocked(h)) {
        return fail(ctx, report, feed, ctx.clock.now(), None).await;
    }
    if let Gate::Wait(until) = gate(ctx, &host).await? {
        return defer(ctx, report, feed, until).await;
    }

    // robots.txt first, through the allowance like every other fetch.
    let Cap::Open(max_bytes) = cap(ctx).await? else {
        return defer(ctx, report, feed, next_day(ctx.clock.now())).await;
    };
    let robots = ctx
        .robots
        .policy_metered(ctx.fetcher, &url, max_bytes)
        .await;
    charge(ctx, report, robots.bytes_read).await?;
    let Some(policy) = robots.policy else {
        return defer(ctx, report, feed, next_day(ctx.clock.now())).await;
    };
    apply_robots(ctx, report, &host, &policy).await?;
    if robots.network {
        let (host, ms) = (host.clone(), ctx.clock.now_ms());
        blocking(ctx.store, move |store| store.host_touch(&host, ms)).await?;
    }
    if !policy.allowed {
        report.robots_blocked += 1;
        // A robots.txt that could not be read is probably a blip: look again within the hour.
        let wait = if policy.unreachable {
            feed.interval_secs.min(ROBOTS_RETRY_SECS)
        } else {
            feed.interval_secs
        };
        let next = ctx.clock.now().saturating_add(wait);
        return blocking(ctx.store, move |store| store.defer_feed(&url, next)).await;
    }
    if let Gate::Wait(until) = gate(ctx, &host).await? {
        return defer(ctx, report, feed, until).await;
    }

    let Cap::Open(max_bytes) = cap(ctx).await? else {
        return defer(ctx, report, feed, next_day(ctx.clock.now())).await;
    };
    report.polled += 1;
    let opts = FetchOptions {
        accept: Accept::Feed,
        validators: Validators {
            etag: feed.etag.clone(),
            last_modified: feed.last_modified.clone(),
        },
        max_bytes,
        ..FetchOptions::default()
    };
    let result = ctx.fetcher.fetch_with(&url, &opts).await;
    let now = ctx.clock.now();
    let finished_ms = ctx.clock.now_ms();
    let is_child = feed.kind == FeedKind::Sitemap && feed.interval_secs > SITEMAP_INTERVAL;
    // What the row stores, and when the next poll is due. Sitemaps always poll daily; a child's
    // stored value keeps its marker.
    let (stored_interval, interval) = match feed.kind {
        FeedKind::Rss => (feed.interval_secs, feed.interval_secs),
        FeedKind::Sitemap if is_child => (CHILD_SITEMAP_INTERVAL, SITEMAP_INTERVAL),
        FeedKind::Sitemap => (SITEMAP_INTERVAL, SITEMAP_INTERVAL),
    };
    let touch = {
        let (host, store) = (host.clone(), ctx.store);
        move || blocking(store, move |s| s.host_touch(&host, finished_ms))
    };

    match result {
        Ok(FetchOutcome::NotModified { validators, .. }) => {
            report.not_modified += 1;
            let (stored, next) = match feed.kind {
                FeedKind::Rss => {
                    let next = next_feed_interval(feed.interval_secs, 0);
                    (next, next)
                }
                FeedKind::Sitemap => (stored_interval, interval),
            };
            let kept = Validators {
                etag: validators.etag.or_else(|| feed.etag.clone()),
                last_modified: validators
                    .last_modified
                    .or_else(|| feed.last_modified.clone()),
            };
            touch().await?;
            blocking(ctx.store, move |store| {
                store.update_feed(&url, &kept, stored, now.saturating_add(next), true)
            })
            .await
        }
        Ok(FetchOutcome::Fetched(page)) => {
            charge(ctx, report, page.bytes_read).await?;
            touch().await?;
            let Body::Xml(bytes) = page.body else {
                return fail(ctx, report, feed, now, None).await;
            };
            let ingest = Ingest {
                base: page.final_url,
                site: url.clone(),
                kind: feed.kind,
                child: is_child,
                prefs: ctx.prefs.clone(),
                caps: ctx.caps,
                now,
            };
            match ingest_body(ctx.store, ingest, bytes).await? {
                Ok(tally) => {
                    let (stored, next) = match feed.kind {
                        FeedKind::Rss => {
                            let next =
                                next_feed_interval(feed.interval_secs, tally.enqueued as usize);
                            (next, next)
                        }
                        FeedKind::Sitemap => (stored_interval, interval),
                    };
                    report.enqueued += tally.enqueued;
                    report.ignored_off_host += tally.ignored_off_host;
                    report.feeds_added += tally.registration.added;
                    report.feeds_skipped_host_cap += tally.registration.host_full;
                    report.feeds_skipped_total_cap += tally.registration.total_full;
                    report.nested_index_ignored += tally.nested_index_ignored;
                    let validators = page.validators;
                    blocking(ctx.store, move |store| {
                        store.update_feed(&url, &validators, stored, now.saturating_add(next), true)
                    })
                    .await
                }
                Err(Failure::Store(error)) => Err(error.into()),
                Err(Failure::Parse) => fail(ctx, report, feed, now, None).await,
            }
        }
        // With no Content-Length the type's own cap is larger than FEED_MAX_BYTES, so a clip at
        // the full per-fetch cap is an oversize feed, not a spent allowance: count a failure
        // instead of deferring it to every tomorrow.
        Err(FetchError::AllowanceExhausted { bytes_read })
            if max_bytes.is_some_and(|n| n >= FEED_MAX_BYTES) =>
        {
            charge(ctx, report, bytes_read).await?;
            touch().await?;
            fail(ctx, report, feed, now, None).await
        }
        Err(FetchError::AllowanceExhausted { bytes_read }) => {
            charge(ctx, report, bytes_read).await?;
            touch().await?;
            defer(ctx, report, feed, next_day(now)).await
        }
        Err(error) => {
            charge(ctx, report, error.bytes_read()).await?;
            let limited = match &error {
                FetchError::RateLimited { retry_after } => Some(*retry_after),
                _ => None,
            };
            if limited.is_none() {
                touch().await?;
            }
            fail(ctx, report, feed, now, limited.map(|r| (r, finished_ms))).await
        }
    }
}

/// Parses outside the store lock, then takes it once to write.
async fn ingest_body(
    store: &Arc<Mutex<Store>>,
    ingest: Ingest,
    bytes: Vec<u8>,
) -> Result<Result<Tally, Failure>, EngineError> {
    let store = Arc::clone(store);
    tokio::task::spawn_blocking(move || {
        let parsed = match ingest.parse(&bytes) {
            Ok(parsed) => parsed,
            Err(failure) => return Ok(Err(failure)),
        };
        drop(bytes);
        let mut guard = store.lock().map_err(|_| EngineError::Poisoned)?;
        Ok(ingest.write(&mut guard, parsed))
    })
    .await
    // A failed blocking task fails this feed only; it must not abort the run.
    .unwrap_or(Ok(Err(Failure::Parse)))
}

async fn defer(
    ctx: &PollCtx<'_>,
    report: &mut PollReport,
    feed: &FeedRow,
    next_poll_at: i64,
) -> Result<(), EngineError> {
    report.deferred += 1;
    let url = feed.url.clone();
    blocking(ctx.store, move |store| store.defer_feed(&url, next_poll_at)).await
}

/// Counts a feed failure and backs the feed off. `rate_limited` is `(Retry-After, finished_ms)`
/// for a 429/503, which also backs the host off; no other failure touches the host's back-off.
async fn fail(
    ctx: &PollCtx<'_>,
    report: &mut PollReport,
    feed: &FeedRow,
    now: i64,
    rate_limited: Option<(Option<Duration>, i64)>,
) -> Result<(), EngineError> {
    report.failed += 1;
    let consecutive = feed.fail_count + 1;
    let mut delay = url_failure_backoff(consecutive);
    let mut host_back_off = None;
    if let Some((retry_after, finished_ms)) = rate_limited {
        let wait =
            i64::try_from(host_backoff(consecutive, retry_after).as_secs()).unwrap_or(i64::MAX);
        delay = delay.max(wait);
        host_back_off = Some((finished_ms, now.saturating_add(wait)));
    }
    let (url, host) = (feed.url.clone(), host_key(&feed.url));
    blocking(ctx.store, move |store| {
        if let Some((finished_ms, until)) = host_back_off {
            store.host_done(&host, finished_ms, false, Some(until))?;
        }
        store.update_feed(
            &url,
            &Validators::default(),
            0,
            now.saturating_add(delay),
            false,
        )
    })
    .await
}

/// Sets the host's delay (the configured one, raised by robots' capped Crawl-delay; with none,
/// back to the configured one) and registers robots.txt sitemaps for approved hosts.
async fn apply_robots(
    ctx: &PollCtx<'_>,
    report: &mut PollReport,
    host: &str,
    policy: &RobotsPolicy,
) -> Result<(), EngineError> {
    let delay = host_delay(ctx.host_delay_ms, policy.crawl_delay);
    let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
    let host = host.to_owned();
    let (now, prefs) = (ctx.clock.now(), ctx.prefs.clone());
    let sitemaps: Vec<Url> = policy
        .sitemaps
        .iter()
        .filter(|s| is_crawlable(s) && !s.host_str().is_some_and(|h| prefs.is_blocked(h)))
        .cloned()
        .collect();
    let registration = blocking(ctx.store, move |store| {
        store.set_host_delay(&host, delay_ms)?;
        let mut approved = Vec::new();
        for sitemap in sitemaps {
            let host = sitemap.host_str().unwrap_or_default();
            if store.approved_domain_for(host)?.is_some() {
                approved.push(sitemap);
            }
        }
        store.register_sitemaps(&approved, false, now)
    })
    .await?;
    report.feeds_added += registration.added;
    report.feeds_skipped_host_cap += registration.host_full;
    report.feeds_skipped_total_cap += registration.total_full;
    Ok(())
}

#[derive(Debug, Default)]
struct Tally {
    enqueued: u32,
    ignored_off_host: u32,
    registration: Registration,
    nested_index_ignored: u32,
}

enum Failure {
    Parse,
    Store(StoreError),
}

impl From<StoreError> for Failure {
    fn from(error: StoreError) -> Self {
        Failure::Store(error)
    }
}

/// A parsed feed or sitemap body.
enum Parsed {
    Feed(Vec<FeedEntry>),
    Sitemap(Sitemap),
}

/// Everything needed to turn a fetched feed or sitemap body into frontier rows.
struct Ingest {
    /// The fetched URL after redirects: resolves relative links.
    base: Url,
    /// The registered feed URL: same-site and approved-domain decisions use its host, so a
    /// redirect to another host cannot widen what the feed may enqueue.
    site: Url,
    kind: FeedKind,
    /// A sitemap registered by an index, which must not register further children.
    child: bool,
    prefs: Prefs,
    caps: FrontierCaps,
    now: i64,
}

impl Ingest {
    /// Pure parsing: runs without the store lock. A parser panic on a hostile body fails this
    /// feed (back-off applies) instead of aborting the crawl run.
    fn parse(&self, bytes: &[u8]) -> Result<Parsed, Failure> {
        std::panic::catch_unwind(AssertUnwindSafe(|| {
            #[cfg(test)]
            assert!(!bytes.starts_with(b"<!--panic-->"), "test parser panic");
            match self.kind {
                FeedKind::Rss => parse_feed(bytes, &self.base)
                    .map(Parsed::Feed)
                    .map_err(|_| Failure::Parse),
                FeedKind::Sitemap => parse_sitemap(bytes)
                    .map(Parsed::Sitemap)
                    .map_err(|_| Failure::Parse),
            }
        }))
        .unwrap_or(Err(Failure::Parse))
    }

    fn write(&self, store: &mut Store, parsed: Parsed) -> Result<Tally, Failure> {
        Ok(match parsed {
            Parsed::Feed(entries) => self.feed_entries(store, entries)?,
            Parsed::Sitemap(sitemap) => self.sitemap(store, sitemap)?,
        })
    }

    fn feed_entries(
        &self,
        store: &mut Store,
        entries: Vec<FeedEntry>,
    ) -> Result<Tally, StoreError> {
        let mut tally = Tally::default();
        for entry in entries {
            // A date in the future cannot be compared to a fetch time; ignore it.
            let ts = entry
                .updated
                .or(entry.published)
                .filter(|ts| *ts <= self.now);
            let Ok(url) = canonicalize(entry.url.as_str()) else {
                continue;
            };
            let known = store.doc_by_url(&url)?;
            let fresh = match &known {
                None => true,
                Some(doc) => ts.is_some_and(|ts| ts > doc.fetched_at),
            };
            if fresh {
                let hint = title_hint(&entry.title);
                self.enqueue(
                    store,
                    &mut tally,
                    url,
                    DocSource::Feed,
                    priority::FEED,
                    hint,
                    known.is_some(),
                )?;
            }
        }
        Ok(tally)
    }

    fn sitemap(&self, store: &mut Store, sitemap: Sitemap) -> Result<Tally, StoreError> {
        let mut tally = Tally::default();
        let approved = match self.site.host_str() {
            Some(host) => store.approved_domain_for(host)?,
            None => None,
        };
        match sitemap {
            Sitemap::Index(children) => {
                if self.child {
                    tally.nested_index_ignored += 1;
                    return Ok(tally);
                }
                let mut wanted = Vec::new();
                for child in children {
                    let Ok(child) = canonicalize(child.as_str()) else {
                        continue;
                    };
                    if !same_site(&self.site, &child, approved.as_ref()) {
                        tally.ignored_off_host += 1;
                    } else if is_crawlable(&child)
                        && !child.host_str().is_some_and(|h| self.prefs.is_blocked(h))
                    {
                        wanted.push(child);
                    }
                }
                tally.registration = store.register_sitemaps(&wanted, true, self.now)?;
            }
            Sitemap::UrlSet(entries) => {
                // Sitemaps of unapproved hosts enqueue nothing.
                let Some(domain) = approved else {
                    return Ok(tally);
                };
                let mut pages = store.domain_page_count(&domain.domain)?;
                for entry in entries {
                    let Ok(url) = canonicalize(entry.url.as_str()) else {
                        continue;
                    };
                    if !same_site(&self.site, &url, Some(&domain)) {
                        tally.ignored_off_host += 1;
                        continue;
                    }
                    let known = store.doc_by_url(&url)?;
                    let fresh = match &known {
                        None => true,
                        Some(doc) => entry
                            .lastmod
                            .filter(|m| *m <= self.now)
                            .is_some_and(|m| m > doc.fetched_at),
                    };
                    if !fresh || (known.is_none() && pages >= u64::from(domain.max_pages)) {
                        continue;
                    }
                    let before = tally.enqueued;
                    self.enqueue(
                        store,
                        &mut tally,
                        url,
                        DocSource::Sitemap,
                        priority::SITEMAP,
                        None,
                        known.is_some(),
                    )?;
                    if known.is_none() && tally.enqueued > before {
                        pages += 1;
                    }
                }
            }
        }
        Ok(tally)
    }

    #[allow(clippy::too_many_arguments)]
    fn enqueue(
        &self,
        store: &mut Store,
        tally: &mut Tally,
        url: Url,
        source: DocSource,
        priority: i32,
        title_hint: Option<String>,
        stored: bool,
    ) -> Result<(), StoreError> {
        if stored {
            // Otherwise `enqueue` answers `Known` until the document's own refresh comes due.
            store.mark_refresh_due(&url, self.now)?;
        }
        let candidate = Candidate {
            url,
            priority,
            source,
            depth: 0,
            not_before: self.now,
            title_hint,
        };
        if store.enqueue(&candidate, &self.prefs, &self.caps, self.now)? == EnqueueResult::Added {
            tally.enqueued += 1;
        }
        Ok(())
    }
}

/// Same host and port, or a subdomain of the approved domain on the same port.
fn same_site(base: &Url, target: &Url, approved: Option<&ApprovedDomain>) -> bool {
    host_key(base) == host_key(target)
        || approved.is_some_and(|domain| {
            base.port() == target.port()
                && target
                    .host_str()
                    .is_some_and(|host| host_in_domain(host, &domain.domain))
        })
}

/// A feed title made safe to keep: whitespace runs of control characters become spaces, other
/// control and bidi/zero-width characters go, capped at [`MAX_TITLE_HINT`] characters.
fn title_hint(raw: &str) -> Option<String> {
    let text: String = raw
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{FEFF}')
        })
        .take(MAX_TITLE_HINT)
        .collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_hint_strips_controls_and_caps_length() {
        assert_eq!(title_hint("a\u{0}b\nc\u{202E}d"), Some("ab cd".to_owned()));
        assert_eq!(title_hint(" \u{7} "), None);
        assert_eq!(title_hint(&"x".repeat(500)).map(|t| t.len()), Some(200));
        assert_eq!(
            title_hint(&"é".repeat(500)).map(|t| t.chars().count()),
            Some(200)
        );
    }

    #[test]
    fn same_site_requires_matching_host_and_port() {
        let base = Url::parse("https://a.test/sitemap.xml").unwrap();
        let sub = Url::parse("https://blog.a.test/x").unwrap();
        let other = Url::parse("https://b.test/x").unwrap();
        let port = Url::parse("https://a.test:8443/x").unwrap();
        let domain = ApprovedDomain {
            domain: "a.test".to_owned(),
            max_pages: 10,
            max_depth: 1,
        };
        assert!(same_site(&base, &base, None));
        assert!(!same_site(&base, &sub, None));
        assert!(same_site(&base, &sub, Some(&domain)));
        assert!(!same_site(&base, &other, Some(&domain)));
        assert!(!same_site(&base, &port, Some(&domain)));
    }

    #[tokio::test]
    async fn parser_panic_fails_that_feed_and_the_run_continues() {
        use crate::fetch::{FetchLimits, Fetcher};
        use crate::schedule::ManualClock;
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const NOW: i64 = 1_700_000_000;
        let rss = |link: &str| {
            format!(
                "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>f</title>\
                 <link>http://x.test/</link><description>d</description><item><title>t</title>\
                 <link>{link}</link></item></channel></rss>"
            )
        };
        let server = MockServer::start().await;
        for (p, body) in [
            ("/a.xml", format!("<!--panic-->{}", rss("http://x.test/1"))),
            ("/b.xml", rss("http://x.test/2")),
        ] {
            Mock::given(method("GET"))
                .and(path(p))
                .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/xml"))
                .mount(&server)
                .await;
        }
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db.sqlite")).unwrap();
        let prefs = store.load_prefs(false).unwrap();
        let store = Arc::new(Mutex::new(store));
        let urls: Vec<Url> = ["/a.xml", "/b.xml"]
            .iter()
            .map(|p| Url::parse(&format!("{}{p}", server.uri())).unwrap())
            .collect();
        for url in &urls {
            store
                .lock()
                .unwrap()
                .add_feed(url, FeedKind::Rss, NOW)
                .unwrap();
        }
        let fetcher = Fetcher::new(FetchLimits {
            allow_private: true,
            timeout: Duration::from_secs(5),
            ..FetchLimits::default()
        })
        .unwrap();
        let robots = RobotsCache::new();
        let clock = ManualClock::new(NOW);
        let ctx = PollCtx {
            store: &store,
            fetcher: &fetcher,
            robots: &robots,
            prefs: &prefs,
            caps: FrontierCaps::default(),
            clock: &clock,
            allowance: Allowance::Unlimited,
            host_delay_ms: 0,
        };
        let report = poll_due_feeds(&ctx, 10).await.unwrap();
        assert_eq!((report.polled, report.failed, report.enqueued), (2, 1, 1));
        let fail_counts: Vec<u32> = {
            let guard = store.lock().unwrap();
            let due = guard.due_feeds(NOW + 365 * DAY, 10).unwrap();
            urls.iter()
                .map(|u| due.iter().find(|f| &f.url == u).unwrap().fail_count)
                .collect()
        };
        assert_eq!(fail_counts, [1, 0]);
    }
}
