//! Feed and sitemap polling: conditional fetches, entries into the frontier, and the `feeds`
//! table. Every network byte (robots.txt included) goes through the daily allowance and is
//! charged to the ledger, even when the allowance is unlimited.

use std::sync::{Arc, Mutex};

use rusqlite::params;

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
    Clock, DAY, INITIAL_FEED_INTERVAL, SITEMAP_INTERVAL, host_backoff, next_feed_interval,
    priority, url_failure_backoff,
};
use crate::store::{DocSource, Store, StoreError};
use crate::urlnorm::{Url, canonicalize, host_key};
use crate::urlpolicy::{host_in_domain, is_crawlable};

/// Longest `title_hint` taken from an untrusted feed, in characters.
pub const MAX_TITLE_HINT: usize = 200;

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

    /// Makes a stored document due for refresh now (a feed or sitemap says it changed).
    fn mark_refresh_due(&mut self, url: &Url, now: i64) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE documents SET next_refresh_at = ?2 WHERE url = ?1 AND next_refresh_at > ?2",
            params![url.as_str(), now],
        )?;
        Ok(())
    }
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
async fn blocking<T, F>(store: &Arc<Mutex<Store>>, f: F) -> Result<T, EngineError>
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

async fn poll_one(
    ctx: &PollCtx<'_>,
    feed: &FeedRow,
    report: &mut PollReport,
) -> Result<(), EngineError> {
    let url = feed.url.clone();
    let host = host_key(&url);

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
    if !policy.allowed {
        report.robots_blocked += 1;
        let (url, next) = (url, ctx.clock.now() + feed.interval_secs);
        return blocking(ctx.store, move |store| store.defer_feed(&url, next)).await;
    }
    apply_robots(ctx, report, &host, &policy).await?;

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
    };
    let result = ctx.fetcher.fetch_with(&url, &opts).await;
    let now = ctx.clock.now();
    let finished_ms = ctx.clock.now_ms();

    match result {
        Ok(FetchOutcome::NotModified { validators, .. }) => {
            report.not_modified += 1;
            let interval = next_feed_interval(feed.interval_secs, 0);
            let kept = Validators {
                etag: validators.etag.or_else(|| feed.etag.clone()),
                last_modified: validators
                    .last_modified
                    .or_else(|| feed.last_modified.clone()),
            };
            blocking(ctx.store, move |store| {
                store.host_done(&host, finished_ms, true, None)?;
                store.update_feed(&url, &kept, interval, now + interval, true)
            })
            .await
        }
        Ok(FetchOutcome::Fetched(page)) => {
            charge(ctx, report, page.bytes_read).await?;
            let Body::Xml(bytes) = page.body else {
                return fail(ctx, report, feed, now, finished_ms, true, None).await;
            };
            let ingest = Ingest {
                base: page.final_url,
                kind: feed.kind,
                prefs: ctx.prefs.clone(),
                caps: ctx.caps,
                now,
            };
            let parsed = blocking(ctx.store, move |store| Ok(ingest.run(store, &bytes))).await?;
            match parsed {
                Ok(tally) => {
                    let interval = match feed.kind {
                        FeedKind::Rss => {
                            next_feed_interval(feed.interval_secs, tally.enqueued as usize)
                        }
                        FeedKind::Sitemap => SITEMAP_INTERVAL,
                    };
                    report.enqueued += tally.enqueued;
                    report.ignored_off_host += tally.ignored_off_host;
                    report.feeds_added += tally.feeds_added;
                    let validators = page.validators;
                    blocking(ctx.store, move |store| {
                        store.host_done(&host, finished_ms, true, None)?;
                        store.update_feed(&url, &validators, interval, now + interval, true)
                    })
                    .await
                }
                Err(Failure::Store(error)) => Err(error.into()),
                Err(Failure::Parse) => fail(ctx, report, feed, now, finished_ms, true, None).await,
            }
        }
        Err(FetchError::AllowanceExhausted { bytes_read }) => {
            charge(ctx, report, bytes_read).await?;
            defer(ctx, report, feed, next_day(now)).await
        }
        Err(error) => {
            charge(ctx, report, error.bytes_read()).await?;
            let (host_ok, retry_after) = match &error {
                FetchError::RateLimited { retry_after } => (false, Some(*retry_after)),
                FetchError::Interrupted { .. }
                | FetchError::Timeout
                | FetchError::Network(_)
                | FetchError::Blocked(_) => (false, None),
                FetchError::Http(status) => (*status < 500, None),
                _ => (true, None),
            };
            fail(ctx, report, feed, now, finished_ms, host_ok, retry_after).await
        }
    }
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

/// Counts a feed failure and backs the feed off (and the host, on a 429/503).
/// `retry_after`: `Some(header)` for a rate-limited response.
async fn fail(
    ctx: &PollCtx<'_>,
    report: &mut PollReport,
    feed: &FeedRow,
    now: i64,
    finished_ms: i64,
    host_ok: bool,
    retry_after: Option<Option<std::time::Duration>>,
) -> Result<(), EngineError> {
    report.failed += 1;
    let consecutive = feed.fail_count + 1;
    let mut delay = url_failure_backoff(consecutive);
    let mut host_backoff_until = None;
    if let Some(retry_after) = retry_after {
        let host_delay =
            i64::try_from(host_backoff(consecutive, retry_after).as_secs()).unwrap_or(i64::MAX);
        delay = delay.max(host_delay);
        host_backoff_until = Some(now.saturating_add(host_delay));
    }
    let (url, host) = (feed.url.clone(), host_key(&feed.url));
    blocking(ctx.store, move |store| {
        store.host_done(&host, finished_ms, host_ok, host_backoff_until)?;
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

/// Writes robots' crawl delay to the host row and registers its sitemaps for approved hosts.
async fn apply_robots(
    ctx: &PollCtx<'_>,
    report: &mut PollReport,
    host: &str,
    policy: &RobotsPolicy,
) -> Result<(), EngineError> {
    let delay_ms = policy
        .crawl_delay
        .map(|delay| u64::try_from(delay.as_millis()).unwrap_or(u64::MAX));
    let (host, sitemaps, now) = (host.to_owned(), policy.sitemaps.clone(), ctx.clock.now());
    let added = blocking(ctx.store, move |store| {
        if let Some(delay_ms) = delay_ms {
            store.set_host_delay(&host, delay_ms)?;
        }
        let mut added = 0;
        for sitemap in sitemaps {
            let approved = sitemap
                .host_str()
                .map(|host| store.approved_domain_for(host))
                .transpose()?
                .flatten();
            if approved.is_some() && store.add_feed(&sitemap, FeedKind::Sitemap, now)? {
                added += 1;
            }
        }
        Ok(added)
    })
    .await?;
    report.feeds_added += added;
    Ok(())
}

#[derive(Debug, Default)]
struct Tally {
    enqueued: u32,
    ignored_off_host: u32,
    feeds_added: u32,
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

/// Everything needed to turn a fetched feed or sitemap body into frontier rows.
struct Ingest {
    base: Url,
    kind: FeedKind,
    prefs: Prefs,
    caps: FrontierCaps,
    now: i64,
}

impl Ingest {
    /// Parses first (no lock held), then writes.
    fn run(&self, store: &mut Store, bytes: &[u8]) -> Result<Tally, Failure> {
        match self.kind {
            FeedKind::Rss => {
                let entries = parse_feed(bytes, &self.base).map_err(|_| Failure::Parse)?;
                Ok(self.feed_entries(store, entries)?)
            }
            FeedKind::Sitemap => {
                let sitemap = parse_sitemap(bytes).map_err(|_| Failure::Parse)?;
                Ok(self.sitemap(store, sitemap)?)
            }
        }
    }

    fn feed_entries(
        &self,
        store: &mut Store,
        entries: Vec<FeedEntry>,
    ) -> Result<Tally, StoreError> {
        let mut tally = Tally::default();
        for entry in entries {
            let ts = entry.updated.or(entry.published);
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
        let approved = match self.base.host_str() {
            Some(host) => store.approved_domain_for(host)?,
            None => None,
        };
        match sitemap {
            Sitemap::Index(children) => {
                for child in children {
                    let Ok(child) = canonicalize(child.as_str()) else {
                        continue;
                    };
                    if !same_site(&self.base, &child, approved.as_ref()) {
                        tally.ignored_off_host += 1;
                    } else if is_crawlable(&child)
                        && !child.host_str().is_some_and(|h| self.prefs.is_blocked(h))
                        && store.add_feed(&child, FeedKind::Sitemap, self.now)?
                    {
                        tally.feeds_added += 1;
                    }
                }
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
                    if !same_site(&self.base, &url, Some(&domain)) {
                        tally.ignored_off_host += 1;
                        continue;
                    }
                    let known = store.doc_by_url(&url)?;
                    let fresh = match &known {
                        None => true,
                        Some(doc) => entry.lastmod.is_some_and(|m| m > doc.fetched_at),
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
}
