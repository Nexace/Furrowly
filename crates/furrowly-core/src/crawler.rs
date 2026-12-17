//! Polite incremental crawler: leases due URLs from the frontier, fetches them conditionally
//! within robots.txt, per-host politeness, the bandwidth pacer and (in the background) the daily
//! allowance, parses untrusted bytes only through the [`WorkerPool`], and indexes the result.

use std::collections::{HashSet, VecDeque};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use rusqlite::OptionalExtension;
use serde::Serialize;
use tokio::task::JoinSet;

use crate::budget::{Pacer, fetch_allowance, utc_day};
use crate::chunk::chunk;
use crate::config::Config;
use crate::engine::EngineError;
use crate::evict::EvictPolicy;
use crate::extract::{Extracted, MAX_LINKS_PER_PAGE, PageSignals};
use crate::fetch::{
    Accept, Body, FetchError, FetchOptions, FetchOutcome, Fetcher, PDF_MAX_BYTES, RawPage,
    Validators,
};
use crate::frontier::{Candidate, EnqueueResult, FrontierCaps, Lease};
use crate::governor::{Governor, PauseReason, PowerProbe, ProcessSampler, should_pause};
use crate::poller::{Allowance, FeedKind, PollCtx, blocking, poll_due_feeds};
use crate::prefs::Prefs;
use crate::robots::RobotsCache;
use crate::schedule::{
    Clock, DAY, DEAD_AFTER_FAILURES, GONE_AFTER_404, INITIAL_PAGE_INTERVAL, RefreshOutcome,
    host_backoff, host_delay, next_page_interval, priority, url_failure_backoff,
};
use crate::snapshots::record_snapshot;
use crate::store::{
    Change, ContentKind, CrawlStatus, DocSource, EvictionReport, FetchMeta, NewDocument, Store,
};
use crate::urlnorm::{Url, canonicalize, content_hash, host_key};
use crate::urlpolicy::{host_in_domain, is_crawlable};
use crate::worker::{Isolation, Job, JobOutput, WorkerPool};

/// Held for the whole run, so two crawlers never share a data directory.
const LOCK_FILE: &str = "crawl.lock";
/// UTC day (`YYYY-MM-DD`) of the last snapshot-retention pass; a file, so no schema change.
const PRUNE_FILE: &str = "crawl.prune-day";
const MAX_FEEDS_POLLED: usize = 20;
const MAX_REFRESHES: usize = 500;
/// `wait_for_due`: sleep for the next due URL when it is at most this far off.
const WAIT_FOR_DUE_MS: i64 = 120_000;
/// Otherwise only politeness gaps this short are waited out before the run ends.
const POLITE_WAIT_MS: i64 = 5_000;
const MIN_WAIT_MS: i64 = 10;
/// Consecutive idle wake-ups with a past due time before giving up (guards a busy loop).
const MAX_IDLE_SPINS: u32 = 100;
const GOVERNOR_EVERY_MS: i64 = 2_000;
const POWER_EVERY_MS: i64 = 30_000;
/// robots.txt is read up to 512 KiB (robots.rs), so that is what its fetch reserves.
const ROBOTS_MAX_BYTES: usize = 512 * 1024;
const MAX_FEEDS_PER_PAGE: usize = 5;
/// Wait before a URL is tried again after its origin's robots.txt could not be read.
const ROBOTS_RETRY_SECS: i64 = 300;
const MAX_ERRORS: usize = 20;
const MAX_ERROR_CHARS: usize = 200;
/// A scoped run fetches at most this many URLs per page it may index.
const SCOPED_FETCHES_PER_PAGE: u32 = 4;
const MAX_SCOPED_QUEUE: usize = 10_000;
/// `title_hint` of a row queued as another page's canonical URL. Feed title hints have control
/// characters stripped, so this cannot collide; it lets a canonical hop end there (no loops).
const CANONICAL_HOP: &str = "\u{1}canonical-hop";
/// CPU samples averaged for the governor (every 2 s, so about 10 s).
const CPU_WINDOW: usize = 5;

pub enum RunMode {
    Foreground {
        wait_for_due: bool,
        max_pages: Option<u32>,
    },
    Background {
        max_runtime: Duration,
    },
    Scoped(CrawlScope),
}

/// A one-off URL-prefix crawl from `seed` with an in-memory queue; never writes `frontier`,
/// `domains` or `feeds`. `prefix` and `exclude` entries match the start of the URL, or of its
/// path when they start with `/`.
#[derive(Debug, Clone)]
pub struct CrawlScope {
    pub seed: Url,
    pub prefix: String,
    pub exclude: Vec<String>,
    pub max_pages: u32,
    pub max_depth: u8,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct CrawlReport {
    /// Page requests sent (robots.txt and feeds not counted).
    pub fetched: u32,
    /// Documents written (new, changed or refetched unchanged).
    pub indexed: u32,
    pub not_modified: u32,
    pub changed: u32,
    pub failed: u32,
    /// Robots-disallowed, noindex, empty, duplicate, canonical elsewhere or unsupported.
    pub skipped: u32,
    /// Put off without a failure: rate limits and the daily allowance.
    pub deferred: u32,
    /// Bytes downloaded and charged to the ledger: pages, robots.txt and feeds.
    pub bytes: u64,
    pub paused: Option<PauseReason>,
    pub budget_exhausted: bool,
    pub eviction: Option<EvictionReport>,
    /// Another crawler holds `crawl.lock`; nothing was done.
    pub another_crawler_active: bool,
    /// The first few failures as `url: reason`, control characters stripped, 200 chars each.
    pub errors: Vec<String>,
}

impl CrawlReport {
    fn absorb(&mut self, other: CrawlReport) {
        self.fetched += other.fetched;
        self.indexed += other.indexed;
        self.not_modified += other.not_modified;
        self.changed += other.changed;
        self.failed += other.failed;
        self.skipped += other.skipped;
        self.deferred += other.deferred;
        self.bytes += other.bytes;
        self.budget_exhausted |= other.budget_exhausted;
        for error in other.errors {
            if self.errors.len() < MAX_ERRORS {
                self.errors.push(error);
            }
        }
    }

    fn error(&mut self, url: &Url, reason: &str) {
        self.failed += 1;
        self.note(&format!("{url}: {reason}"));
    }

    /// Records a problem that is not a URL failure.
    fn note(&mut self, text: &str) {
        if self.errors.len() < MAX_ERRORS {
            self.errors.push(sanitize(text));
        }
    }
}

/// Untrusted text (worker and server messages) for reports and logs.
fn sanitize(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control())
        .take(MAX_ERROR_CHARS)
        .collect()
}

#[derive(Clone)]
pub struct CrawlDeps {
    pub store: Arc<Mutex<Store>>,
    pub fetcher: Arc<Fetcher>,
    pub robots: Arc<RobotsCache>,
    pub workers: Arc<WorkerPool>,
    pub power: Arc<dyn PowerProbe>,
    pub clock: Arc<dyn Clock>,
    pub config: Arc<Config>,
    /// Parse PDF and Office files in this process when the pool is not isolated (tests only).
    pub allow_in_process_pdf: bool,
}

/// Worker isolation for the crawl path: a `program __worker` child when
/// `resources.isolate_workers` (abort-class PDF failures must not take the crawler down).
pub fn worker_isolation(config: &Config, program: PathBuf) -> Isolation {
    if config.resources.isolate_workers {
        Isolation::Process {
            program,
            args: vec!["__worker".into()],
            memory_mb: config.resources.worker_memory_mb,
            env: Vec::new(),
        }
    } else {
        Isolation::InProcess
    }
}

type Sampler = Box<dyn FnMut() -> (f64, u64) + Send>;

pub struct Crawler {
    deps: CrawlDeps,
    sampler: Mutex<Sampler>,
}

/// What a run shares with its lease tasks.
struct Ctx {
    deps: CrawlDeps,
    prefs: Arc<Prefs>,
    caps: FrontierCaps,
    /// Background runs fetch within the daily allowance.
    background: bool,
    /// Allowance granted to fetches in flight, not yet charged to the ledger.
    reserved: Arc<Mutex<u64>>,
    /// Signalled whenever a reservation is released.
    released: tokio::sync::Notify,
    pacer: tokio::sync::Mutex<Pacer>,
}

/// One URL to fetch, from a lease or a scoped queue.
struct Target {
    url: Url,
    host: String,
    priority: i32,
    source: DocSource,
    depth: u8,
    doc_id: Option<i64>,
    validators: Validators,
    pinned: bool,
    interval: Option<i64>,
    /// Consecutive failures so far.
    failures: u32,
    /// Queued as another page's canonical URL: index it even if it names yet another.
    via_canonical: bool,
}

impl From<Lease> for Target {
    fn from(l: Lease) -> Self {
        Target {
            url: l.url,
            host: l.host,
            priority: l.priority,
            source: l.source,
            depth: l.depth,
            doc_id: l.doc_id,
            validators: Validators {
                etag: l.etag,
                last_modified: l.last_modified,
            },
            pinned: l.pinned,
            interval: l.refresh_interval_secs,
            // A URL without a document keeps its failures only in the frontier row's attempts.
            failures: l.fail_count.max(l.attempts),
            via_canonical: l.title_hint.as_deref() == Some(CANONICAL_HOP),
        }
    }
}

enum Next {
    Complete,
    /// Retry at this second; `failure` counts it toward `gone`/`dead`.
    Defer {
        at: i64,
        failure: bool,
    },
    /// Skipped for its same-host canonical URL, which is crawled instead.
    Canonical(Url),
}

struct Processed {
    next: Next,
    /// Links and feeds of a parsed HTML page, with the URL it was stored under.
    signals: Option<(Url, PageSignals)>,
    report: CrawlReport,
    /// The target's own document was written (indexed or restamped by a 304).
    wrote: bool,
}

enum Grant {
    /// Fetch, reading at most this many bytes (`None`: uncapped foreground run).
    Go(Option<usize>),
    Exhausted,
}

impl Crawler {
    pub fn new(deps: CrawlDeps) -> Self {
        let mut sampler = ProcessSampler::new();
        Crawler {
            deps,
            sampler: Mutex::new(Box::new(move || sampler.sample())),
        }
    }

    /// Replaces the CPU %/RSS MB source that drives the governor (tests).
    pub fn with_sampler(mut self, sampler: impl FnMut() -> (f64, u64) + Send + 'static) -> Self {
        self.sampler = Mutex::new(Box::new(sampler));
        self
    }

    pub async fn run(&self, mode: RunMode) -> Result<CrawlReport, EngineError> {
        let Some(_lock) = self.lock()? else {
            return Ok(CrawlReport {
                another_crawler_active: true,
                ..CrawlReport::default()
            });
        };
        let deps = &self.deps;
        let config = &deps.config;
        let mut report = CrawlReport::default();
        let background = matches!(mode, RunMode::Background { .. });
        if background
            && let Some(reason) =
                should_pause(&deps.power.sample(), config.resources.pause_on_battery)
        {
            report.paused = Some(reason);
            return Ok(report);
        }
        let personalize = config.ranking.personalize;
        let prefs = blocking(&deps.store, move |s| s.load_prefs(personalize)).await?;
        deps.fetcher.set_exclusions(prefs.excluded.clone());
        let ctx = Arc::new(Ctx {
            deps: deps.clone(),
            prefs: Arc::new(prefs),
            caps: FrontierCaps {
                max_total: config.crawl.max_frontier,
                max_per_host: config.crawl.max_frontier_per_host,
            },
            background,
            reserved: Arc::new(Mutex::new(0)),
            released: tokio::sync::Notify::new(),
            pacer: tokio::sync::Mutex::new(Pacer::new(config.resources.bandwidth_bytes_per_sec)),
        });
        match mode {
            RunMode::Scoped(scope) => run_scoped(&ctx, &scope, &mut report).await?,
            mode => self.run_frontier(&ctx, &mode, &mut report).await?,
        }
        report.eviction = enforce(&ctx, &mut report).await?;
        Ok(report)
    }

    /// `Ok(None)` when another crawler holds the lock; dropping the file releases it.
    fn lock(&self) -> Result<Option<File>, EngineError> {
        let dir = &self.deps.config.data_dir;
        fs::create_dir_all(dir)?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(dir.join(LOCK_FILE))?;
        match file.try_lock() {
            Ok(()) => Ok(Some(file)),
            Err(TryLockError::WouldBlock) => Ok(None),
            Err(TryLockError::Error(error)) => Err(error.into()),
        }
    }

    fn sample(&self) -> (f64, u64) {
        let mut sampler = self.sampler.lock().unwrap_or_else(PoisonError::into_inner);
        sampler()
    }

    async fn run_frontier(
        &self,
        ctx: &Arc<Ctx>,
        mode: &RunMode,
        report: &mut CrawlReport,
    ) -> Result<(), EngineError> {
        let deps = &ctx.deps;
        let (config, clock) = (&deps.config, &*deps.clock);

        let poll_ctx = PollCtx {
            store: &deps.store,
            fetcher: &deps.fetcher,
            robots: &deps.robots,
            prefs: &ctx.prefs,
            caps: ctx.caps,
            clock,
            allowance: if ctx.background {
                Allowance::Daily(config.resources.daily_bandwidth_bytes)
            } else {
                Allowance::Unlimited
            },
            host_delay_ms: config.crawl.per_host_delay_ms,
        };
        report.bytes += poll_due_feeds(&poll_ctx, MAX_FEEDS_POLLED).await?.bytes;
        let (now, caps) = (clock.now(), ctx.caps);
        blocking(&deps.store, move |s| {
            s.enqueue_due_refreshes(now, MAX_REFRESHES, &caps)
        })
        .await?;

        let start_ms = clock.now_ms();
        let (wait_limit, max_pages, deadline_ms) = match mode {
            RunMode::Foreground {
                wait_for_due,
                max_pages,
            } => (
                if *wait_for_due {
                    WAIT_FOR_DUE_MS
                } else {
                    POLITE_WAIT_MS
                },
                *max_pages,
                None,
            ),
            RunMode::Background { max_runtime } => {
                let mut runtime = *max_runtime;
                if config.crawl.background_max_runtime_mins > 0 {
                    let cap = u64::from(config.crawl.background_max_runtime_mins) * 60;
                    runtime = runtime.min(Duration::from_secs(cap));
                }
                let ms = i64::try_from(runtime.as_millis()).unwrap_or(i64::MAX);
                (POLITE_WAIT_MS, None, Some(start_ms.saturating_add(ms)))
            }
            RunMode::Scoped(_) => return Ok(()),
        };
        let mut governor = Governor::new(
            config.crawl.concurrency,
            config.resources.cpu_target_percent,
            config.resources.memory_target_mb,
        );
        let mut allowed = config.crawl.concurrency.max(1);
        let (mut last_governor, mut last_power) = (start_ms, start_ms);
        // Owned by this future: aborting the run aborts every lease task with it.
        let mut tasks: JoinSet<Result<CrawlReport, EngineError>> = JoinSet::new();
        let (mut started, mut stop, mut idle_spins) = (0_u32, false, 0_u32);
        let mut cpu_window = VecDeque::with_capacity(CPU_WINDOW);

        loop {
            let now_ms = clock.now_ms();
            if now_ms.saturating_sub(last_governor) >= GOVERNOR_EVERY_MS {
                // The governor wants CPU averaged over ~10 s, not one 2 s sample.
                let (cpu, rss) = self.sample();
                if cpu_window.len() == CPU_WINDOW {
                    cpu_window.pop_front();
                }
                cpu_window.push_back(cpu);
                let mean = cpu_window.iter().sum::<f64>() / cpu_window.len() as f64;
                allowed = governor.update(mean, rss);
                last_governor = now_ms;
            }
            if ctx.background && !stop {
                if now_ms.saturating_sub(last_power) >= POWER_EVERY_MS {
                    last_power = now_ms;
                    let pause_on_battery = config.resources.pause_on_battery;
                    if let Some(reason) = should_pause(&deps.power.sample(), pause_on_battery) {
                        report.paused = Some(reason);
                        stop = true;
                    }
                }
                stop |= deadline_ms.is_some_and(|d| now_ms >= d);
            }
            stop |= report.budget_exhausted || max_pages.is_some_and(|m| started >= m);

            let mut room = if stop {
                0
            } else {
                allowed.saturating_sub(tasks.len())
            };
            if let Some(m) = max_pages {
                room = room.min(usize::try_from(m.saturating_sub(started)).unwrap_or(0));
            }
            if room > 0 {
                let leases = blocking(&deps.store, move |s| s.lease_due(now_ms, room)).await?;
                if !leases.is_empty() {
                    idle_spins = 0;
                    for lease in leases {
                        started += 1;
                        tasks.spawn(crawl_lease(Arc::clone(ctx), lease));
                    }
                    continue;
                }
            }
            if stop && tasks.is_empty() {
                break;
            }

            // Nothing to start now: how long until something could be.
            let mut wait = None;
            if room > 0 {
                let due = blocking(&deps.store, |s| s.next_due_ms()).await?;
                if let Some(due) = due {
                    let ms = due.saturating_sub(now_ms).max(MIN_WAIT_MS);
                    let in_time = deadline_ms.is_none_or(|d| now_ms.saturating_add(ms) < d);
                    if ms <= wait_limit && in_time {
                        wait = Some(Duration::from_millis(ms.unsigned_abs()));
                    }
                    if due <= now_ms && tasks.is_empty() {
                        idle_spins += 1;
                        if idle_spins > MAX_IDLE_SPINS {
                            break;
                        }
                    }
                }
            }
            match (tasks.is_empty(), wait) {
                (true, None) => break,
                (true, Some(wait)) => clock.sleep(wait).await,
                (false, None) => absorb(report, tasks.join_next().await)?,
                (false, Some(wait)) => {
                    tokio::select! {
                        done = tasks.join_next() => absorb(report, done)?,
                        () = clock.sleep(wait) => {}
                    }
                }
            }
        }
        Ok(())
    }
}

type Joined = Option<Result<Result<CrawlReport, EngineError>, tokio::task::JoinError>>;

fn absorb(report: &mut CrawlReport, done: Joined) -> Result<(), EngineError> {
    match done {
        Some(Ok(Ok(part))) => report.absorb(part),
        Some(Ok(Err(error))) => return Err(error),
        Some(Err(error)) => return Err(EngineError::Join(error.to_string())),
        None => {}
    }
    Ok(())
}

/// One leased URL, start to finish: fetch and index, follow links, then release the lease.
async fn crawl_lease(ctx: Arc<Ctx>, lease: Lease) -> Result<CrawlReport, EngineError> {
    let target = Target::from(lease);
    let processed = process(&ctx, &target, None).await?;
    let now = ctx.deps.clock.now();
    if let Some((page, signals)) = processed.signals {
        follow(&ctx, &target, page, signals, now).await?;
    }
    let url = target.url.clone();
    let (canonical, defer) = match processed.next {
        Next::Complete => (None, None),
        Next::Defer { at, failure } => (None, Some((at, failure))),
        Next::Canonical(c) => {
            let candidate = Candidate {
                url: c,
                priority: target.priority,
                source: target.source,
                depth: target.depth,
                not_before: now,
                title_hint: Some(CANONICAL_HOP.into()),
            };
            (Some(candidate), None)
        }
    };
    let ctx2 = Arc::clone(&ctx);
    blocking(&ctx.deps.store, move |s| {
        if let Some(c) = canonical {
            s.enqueue(&c, &ctx2.prefs, &ctx2.caps, now)?;
        }
        match defer {
            Some((at, failure)) => s.defer_with(&url, at, failure),
            None => s.complete(&url),
        }
    })
    .await?;
    Ok(processed.report)
}

/// Queues a page's links (approved domain, depth and page caps) and feeds.
async fn follow(
    ctx: &Arc<Ctx>,
    target: &Target,
    page: Url,
    signals: PageSignals,
    now: i64,
) -> Result<(), EngineError> {
    let ctx2 = Arc::clone(ctx);
    let (depth, source) = (target.depth, target.source);
    blocking(&ctx.deps.store, move |s| {
        let host = page.host_str().unwrap_or_default();
        let approved = s.approved_domain_for(host)?;
        if let Some(domain) = &approved
            && depth < domain.max_depth
            && !signals.nofollow
        {
            let count = s.domain_page_count(&domain.domain)?;
            let mut room = u64::from(domain.max_pages).saturating_sub(count);
            for link in signals.links.iter().take(MAX_LINKS_PER_PAGE) {
                if room == 0 {
                    break;
                }
                if !link
                    .host_str()
                    .is_some_and(|h| host_in_domain(h, &domain.domain))
                {
                    continue;
                }
                let candidate = Candidate {
                    url: link.clone(),
                    priority: priority::LINK,
                    source: DocSource::Link,
                    depth: depth.saturating_add(1),
                    not_before: now,
                    title_hint: None,
                };
                if s.enqueue(&candidate, &ctx2.prefs, &ctx2.caps, now)? == EnqueueResult::Added {
                    room -= 1;
                }
            }
        }
        let trusted = matches!(
            source,
            DocSource::Bookmark | DocSource::Starred | DocSource::Explicit
        );
        if approved.is_some() || trusted {
            for feed in signals.feeds.iter().take(MAX_FEEDS_PER_PAGE) {
                if is_crawlable(feed) && !blocked(&ctx2.prefs, feed) {
                    s.add_feed(feed, FeedKind::Rss, now)?;
                }
            }
        }
        Ok(())
    })
    .await
}

fn blocked(prefs: &Prefs, url: &Url) -> bool {
    url.host_str().is_some_and(|h| prefs.is_blocked(h))
}

/// Same origin (scheme, host, port) and a path under the pattern's path, on a segment
/// boundary; a pattern starting with `/` matches on the seed's origin, path only.
fn matches_scope(url: &Url, pattern: &str, seed: &Url) -> bool {
    if pattern.starts_with('/') {
        return url.origin() == seed.origin() && path_under(url.path(), pattern);
    }
    Url::parse(pattern)
        .is_ok_and(|p| p.origin() == url.origin() && path_under(url.path(), p.path()))
}

fn path_under(path: &str, prefix: &str) -> bool {
    path == prefix
        || (path.starts_with(prefix)
            && (prefix.ends_with('/') || path.as_bytes().get(prefix.len()) == Some(&b'/')))
}

fn in_scope(scope: &CrawlScope, url: &Url) -> bool {
    matches_scope(url, &scope.prefix, &scope.seed)
        && !scope
            .exclude
            .iter()
            .any(|e| matches_scope(url, e, &scope.seed))
}

/// Breadth-first crawl under a URL prefix, without touching the frontier.
async fn run_scoped(
    ctx: &Arc<Ctx>,
    scope: &CrawlScope,
    report: &mut CrawlReport,
) -> Result<(), EngineError> {
    let (store, clock) = (&ctx.deps.store, &*ctx.deps.clock);
    let seed = canonicalize(scope.seed.as_str()).unwrap_or_else(|_| scope.seed.clone());
    let mut seen = HashSet::from([seed.to_string()]);
    let mut queue = VecDeque::from([(seed, 0_u8, false)]);
    let max_fetches = scope.max_pages.saturating_mul(SCOPED_FETCHES_PER_PAGE);
    while let Some((url, depth, via_canonical)) = queue.pop_front() {
        if report.indexed >= scope.max_pages || report.fetched >= max_fetches {
            break;
        }
        if !in_scope(scope, &url) || !is_crawlable(&url) || blocked(&ctx.prefs, &url) {
            report.skipped += 1;
            continue;
        }
        let host = host_key(&url);
        let key = host.clone();
        let (backoff_until, next_allowed_ms) = blocking(store, move |s| s.host_state(&key)).await?;
        if backoff_until > clock.now() {
            report.skipped += 1;
            continue;
        }
        let wait = next_allowed_ms.saturating_sub(clock.now_ms());
        if wait > 0 {
            clock
                .sleep(Duration::from_millis(wait.unsigned_abs()))
                .await;
        }
        let lookup = url.clone();
        let doc = blocking(store, move |s| s.doc_by_url(&lookup)).await?;
        let target = Target {
            url,
            host,
            priority: priority::EXPLICIT,
            source: DocSource::Explicit,
            depth,
            doc_id: doc.as_ref().map(|d| d.id),
            validators: Validators {
                etag: doc.as_ref().and_then(|d| d.etag.clone()),
                last_modified: doc.as_ref().and_then(|d| d.last_modified.clone()),
            },
            pinned: doc.as_ref().is_some_and(|d| d.pinned),
            interval: doc.as_ref().map(|d| d.refresh_interval_secs),
            failures: doc.as_ref().map_or(0, |d| d.fail_count),
            via_canonical,
        };
        let processed = process(ctx, &target, Some(scope)).await?;
        report.absorb(processed.report);
        let mut push = |url: Url, depth: u8, hop: bool| {
            if queue.len() < MAX_SCOPED_QUEUE
                && in_scope(scope, &url)
                && seen.insert(url.to_string())
            {
                queue.push_back((url, depth, hop));
            }
        };
        if let Next::Canonical(c) = processed.next {
            push(c, depth, true);
        }
        if let Some((_, signals)) = processed.signals
            && depth < scope.max_depth
            && !signals.nofollow
        {
            for link in signals.links.into_iter().take(MAX_LINKS_PER_PAGE) {
                push(link, depth.saturating_add(1), false);
            }
        }
    }
    Ok(())
}

/// Start of the next UTC day, when the daily allowance resets.
fn next_day(now: i64) -> i64 {
    (now.div_euclid(DAY) + 1) * DAY
}

impl Ctx {
    /// Reserves up to `cap` bytes of today's allowance (background runs only). While fetches
    /// in flight hold the rest, waits for one of them to release its reservation.
    async fn reserve(&self, cap: usize) -> Result<Grant, EngineError> {
        if !self.background {
            return Ok(Grant::Go(None));
        }
        loop {
            // Registered before looking, so a release in between is not missed.
            let released = self.released.notified();
            tokio::pin!(released);
            released.as_mut().enable();
            match self.try_reserve(cap).await? {
                Some(grant) => return Ok(grant),
                None => released.await,
            }
        }
    }

    /// `None` while reservations in flight hold what is left today.
    async fn try_reserve(&self, cap: usize) -> Result<Option<Grant>, EngineError> {
        let daily = self.deps.config.resources.daily_bandwidth_bytes;
        let day = utc_day(self.deps.clock.now());
        let reserved = Arc::clone(&self.reserved);
        blocking(&self.deps.store, move |s| {
            // Read the ledger under the reservation lock, so a fetch that charges and releases
            // in between cannot be counted as neither used nor reserved.
            let mut reserved = reserved.lock().unwrap_or_else(PoisonError::into_inner);
            let used = s.bandwidth_used(&day)?.saturating_add(*reserved);
            Ok(match fetch_allowance(daily, used, cap) {
                Some(n) => {
                    *reserved += n as u64;
                    Some(Grant::Go(Some(n)))
                }
                None if *reserved > 0 => None,
                None => Some(Grant::Exhausted),
            })
        })
        .await
    }

    /// Charges `bytes` to the ledger and the report, then frees the reservation.
    async fn charge(
        &self,
        report: &mut CrawlReport,
        bytes: u64,
        grant: Option<usize>,
    ) -> Result<(), EngineError> {
        report.bytes += bytes;
        if bytes == 0 && grant.is_none() {
            return Ok(());
        }
        let day = utc_day(self.deps.clock.now());
        let reserved = Arc::clone(&self.reserved);
        blocking(&self.deps.store, move |s| {
            let mut reserved = reserved.lock().unwrap_or_else(PoisonError::into_inner);
            if bytes > 0 {
                s.add_bandwidth(&day, bytes)?;
            }
            if let Some(n) = grant {
                *reserved = reserved.saturating_sub(n as u64);
            }
            Ok(())
        })
        .await?;
        if grant.is_some() {
            self.released.notify_waiters();
        }
        Ok(())
    }
}

impl Processed {
    fn new() -> Self {
        Processed {
            next: Next::Complete,
            signals: None,
            report: CrawlReport::default(),
            wrote: false,
        }
    }

    fn skip(&mut self) {
        self.report.skipped += 1;
    }

    fn defer(&mut self, at: i64, exhausted: bool) {
        self.report.deferred += 1;
        self.report.budget_exhausted |= exhausted;
        self.next = Next::Defer { at, failure: false };
    }

    /// The byte cap to fetch with, or `None` after deferring the URL.
    fn grant(&mut self, grant: Grant, now: i64) -> Option<Option<usize>> {
        match grant {
            Grant::Go(cap) => Some(cap),
            Grant::Exhausted => {
                self.defer(next_day(now), true);
                None
            }
        }
    }
}

/// Robots, allowance, conditional fetch, parse and index for one URL. Frontier bookkeeping
/// (complete, defer, link enqueues) is the caller's. A finished URL whose own document was
/// not written (redirected, canonical elsewhere, noindex, duplicate, skipped) has that
/// document's refresh pushed out as if unchanged, so it is not queued again every run.
async fn process(
    ctx: &Ctx,
    t: &Target,
    scope: Option<&CrawlScope>,
) -> Result<Processed, EngineError> {
    let out = fetch_and_index(ctx, t, scope).await?;
    let finished = matches!(out.next, Next::Complete | Next::Canonical(_));
    if let Some(doc_id) = t.doc_id
        && finished
        && !out.wrote
        && out.report.failed == 0
    {
        let now = ctx.deps.clock.now();
        let prev = t.interval.unwrap_or(INITIAL_PAGE_INTERVAL);
        let interval = next_page_interval(prev, RefreshOutcome::Unchanged, t.pinned);
        blocking(&ctx.deps.store, move |s| {
            s.set_refresh(doc_id, interval, now.saturating_add(interval))
        })
        .await?;
    }
    Ok(out)
}

async fn fetch_and_index(
    ctx: &Ctx,
    t: &Target,
    scope: Option<&CrawlScope>,
) -> Result<Processed, EngineError> {
    let deps = &ctx.deps;
    let clock = &*deps.clock;
    let mut out = Processed::new();

    // The row may predate a block rule or a URL policy change: never contact the host then.
    if !is_crawlable(&t.url) || blocked(&ctx.prefs, &t.url) {
        out.skip();
        return Ok(out);
    }

    // 3.1 robots.txt, through the allowance like every other fetch.
    let Some(cap) = out.grant(ctx.reserve(ROBOTS_MAX_BYTES).await?, clock.now()) else {
        return Ok(out);
    };
    let robots = deps.robots.policy_metered(&deps.fetcher, &t.url, cap).await;
    ctx.charge(&mut out.report, robots.bytes_read, cap).await?;
    let Some(policy) = robots.policy else {
        out.defer(next_day(clock.now()), true);
        return Ok(out);
    };
    if !policy.allowed {
        if policy.unreachable {
            // A robots.txt that could not be read is a blip, not a rule: keep the row and
            // look again once the cached failure has expired.
            out.defer(clock.now() + ROBOTS_RETRY_SECS, false);
        } else {
            out.skip();
        }
        return Ok(out);
    }
    let delay = host_delay(deps.config.crawl.per_host_delay_ms, policy.crawl_delay);
    let delay_ms = u64::try_from(delay.as_millis()).unwrap_or(u64::MAX);
    let host = t.host.clone();
    blocking(&deps.store, move |s| s.set_host_delay(&host, delay_ms)).await?;

    // 3.2 the page's share of the allowance.
    let Some(cap) = out.grant(ctx.reserve(PDF_MAX_BYTES).await?, clock.now()) else {
        return Ok(out);
    };

    // 3.3 conditional fetch.
    out.report.fetched += 1;
    let options = FetchOptions {
        accept: Accept::Page,
        validators: t.validators.clone(),
        max_bytes: cap,
        crawl_prefs: Some(Arc::clone(&ctx.prefs)),
        ..FetchOptions::default()
    };
    let result = deps.fetcher.fetch_with(&t.url, &options).await;
    let bytes = match &result {
        Ok(FetchOutcome::Fetched(page)) => page.bytes_read,
        Ok(FetchOutcome::NotModified { .. }) => 0,
        Err(error) => error.bytes_read(),
    };
    ctx.charge(&mut out.report, bytes, cap).await?;
    let (now, now_ms) = (clock.now(), clock.now_ms());

    let (mut host_ok, mut backoff) = (true, None);
    let out = match result {
        Ok(FetchOutcome::NotModified { final_url, .. }) => {
            let mut out = out;
            match check_destination(ctx, t, &mut out, &final_url, scope, now).await? {
                Destination::Allowed => not_modified(ctx, t, out, now).await?,
                Destination::Skipped => {
                    out.skip();
                    out
                }
                Destination::Deferred => out,
            }
        }
        Ok(FetchOutcome::Fetched(page)) => {
            // Politeness counts from the response; parsing happens after.
            host_done(ctx, &t.host, now_ms, true, None).await?;
            let mut out = out;
            let out = match check_destination(ctx, t, &mut out, &page.final_url, scope, now).await?
            {
                Destination::Allowed => index(ctx, t, page, out, now).await?,
                Destination::Skipped => {
                    out.skip();
                    out
                }
                Destination::Deferred => out,
            };
            pace(ctx, bytes).await;
            return Ok(out);
        }
        Err(error) => {
            let reason = error.public_message();
            let cause = match error {
                FetchError::Interrupted { cause, .. } => *cause,
                other => other,
            };
            match cause {
                FetchError::AllowanceExhausted { .. } => {
                    out.defer(next_day(now), true);
                    out
                }
                FetchError::RateLimited { retry_after } => {
                    let failures = host_failures(ctx, &t.host).await?;
                    let wait = host_backoff(failures.saturating_add(1), retry_after);
                    let wait = i64::try_from(wait.as_secs()).unwrap_or(i64::MAX);
                    let until = now.saturating_add(wait);
                    (host_ok, backoff) = (false, Some(until));
                    out.defer(until, false);
                    out
                }
                FetchError::UnsupportedType(_)
                | FetchError::Blocked(_)
                | FetchError::TooLarge { .. }
                | FetchError::TooManyRedirects => {
                    out.skip();
                    out
                }
                FetchError::Http(status @ (404 | 410)) => {
                    fail(ctx, t, out, &format!("HTTP {status}"), true, now).await?
                }
                cause => {
                    // A 4xx is the page's problem; 5xx, timeouts and network errors the host's.
                    host_ok = matches!(cause, FetchError::Http(status) if status < 500);
                    fail(ctx, t, out, &reason, false, now).await?
                }
            }
        }
    };
    host_done(ctx, &t.host, now_ms, host_ok, backoff).await?;
    pace(ctx, bytes).await;
    Ok(out)
}

enum Destination {
    Allowed,
    Skipped,
    Deferred,
}

/// A redirect can land on a path robots.txt forbids, outside a scoped crawl, or on a URL
/// policy refuses: check the final URL as the requested URL was checked.
async fn check_destination(
    ctx: &Ctx,
    t: &Target,
    out: &mut Processed,
    final_url: &Url,
    scope: Option<&CrawlScope>,
    now: i64,
) -> Result<Destination, EngineError> {
    if final_url == &t.url {
        return Ok(Destination::Allowed);
    }
    if !is_crawlable(final_url)
        || blocked(&ctx.prefs, final_url)
        || scope.is_some_and(|scope| !in_scope(scope, final_url))
    {
        return Ok(Destination::Skipped);
    }
    let Some(cap) = out.grant(ctx.reserve(ROBOTS_MAX_BYTES).await?, now) else {
        return Ok(Destination::Deferred);
    };
    let robots = ctx
        .deps
        .robots
        .policy_metered(&ctx.deps.fetcher, final_url, cap)
        .await;
    ctx.charge(&mut out.report, robots.bytes_read, cap).await?;
    Ok(match robots.policy {
        Some(policy) if policy.allowed => Destination::Allowed,
        // A transient failure on the redirect target is a blip, not a permanent skip.
        Some(policy) if policy.unreachable => {
            out.defer(now.saturating_add(ROBOTS_RETRY_SECS), false);
            Destination::Deferred
        }
        Some(_) => Destination::Skipped,
        None => {
            out.defer(next_day(now), true);
            Destination::Deferred
        }
    })
}

async fn host_failures(ctx: &Ctx, host: &str) -> Result<u32, EngineError> {
    let host = host.to_owned();
    blocking(&ctx.deps.store, move |s| {
        Ok(s.conn()
            .query_row(
                "SELECT consecutive_failures FROM hosts WHERE host = ?1",
                [&host],
                |row| row.get::<_, u32>(0),
            )
            .optional()?
            .unwrap_or(0))
    })
    .await
}

async fn host_done(
    ctx: &Ctx,
    host: &str,
    now_ms: i64,
    ok: bool,
    backoff: Option<i64>,
) -> Result<(), EngineError> {
    let host = host.to_owned();
    blocking(&ctx.deps.store, move |s| {
        s.host_done(&host, now_ms, ok, backoff).map(drop)
    })
    .await
}

async fn pace(ctx: &Ctx, bytes: u64) {
    ctx.pacer.lock().await.pace(bytes, &*ctx.deps.clock).await;
}

async fn not_modified(
    ctx: &Ctx,
    t: &Target,
    out: Processed,
    now: i64,
) -> Result<Processed, EngineError> {
    let mut out = out;
    let Some(doc_id) = t.doc_id else {
        out.skip();
        return Ok(out);
    };
    let prev = t.interval.unwrap_or(INITIAL_PAGE_INTERVAL);
    let interval = next_page_interval(prev, RefreshOutcome::Unchanged, t.pinned);
    blocking(&ctx.deps.store, move |s| {
        s.record_not_modified(doc_id, now, interval, now.saturating_add(interval))
    })
    .await?;
    out.report.not_modified += 1;
    out.wrote = true;
    Ok(out)
}

/// Counts a failure: `gone` after [`GONE_AFTER_404`] 404/410s, `dead` after
/// [`DEAD_AFTER_FAILURES`], otherwise a retry after the URL back-off.
async fn fail(
    ctx: &Ctx,
    t: &Target,
    mut out: Processed,
    reason: &str,
    not_found: bool,
    now: i64,
) -> Result<Processed, EngineError> {
    let n = t.failures.saturating_add(1);
    let terminal = n
        >= if not_found {
            GONE_AFTER_404
        } else {
            DEAD_AFTER_FAILURES
        };
    let status = match (terminal, not_found) {
        (false, _) => CrawlStatus::Ok,
        (true, true) => CrawlStatus::Gone,
        (true, false) => CrawlStatus::Dead,
    };
    let retry = now.saturating_add(url_failure_backoff(n));
    if let Some(doc_id) = t.doc_id {
        blocking(&ctx.deps.store, move |s| {
            s.record_failure(doc_id, status, n, retry)
        })
        .await?;
    }
    out.report.error(&t.url, reason);
    out.next = if terminal {
        Next::Complete
    } else {
        Next::Defer {
            at: retry,
            failure: true,
        }
    };
    Ok(out)
}

enum Stored {
    Duplicate,
    Written { changed: bool },
}

/// 3.5/3.6: parse in the worker, apply page signals, then store.
async fn index(
    ctx: &Ctx,
    t: &Target,
    page: RawPage,
    mut out: Processed,
    now: i64,
) -> Result<Processed, EngineError> {
    let url = canonicalize(page.final_url.as_str()).unwrap_or_else(|_| page.final_url.clone());
    let own = url == t.url;
    if !is_crawlable(&url) || blocked(&ctx.prefs, &url) {
        out.skip();
        return Ok(out);
    }
    // robots.txt was checked for the URL we asked for; a redirect can land on a path or
    // origin it forbids (scrape.rs does the same check).
    if !own && !ctx.deps.robots.allowed(&ctx.deps.fetcher, &url).await {
        out.skip();
        return Ok(out);
    }
    let mut quality = crate::quality::HtmlSignals::default();
    let job = match page.body {
        Body::Html(html) => {
            let (html, signals) = crate::quality::signals_off_thread(html)
                .await
                .map_err(|e| EngineError::Join(e.to_string()))?;
            quality = signals;
            Job::ExtractHtml {
                html,
                base: url.clone(),
            }
        }
        // A hostile PDF can overflow the parser's stack: never parse one in this process.
        Body::Pdf(_) if !ctx.deps.workers.is_isolated() && !ctx.deps.allow_in_process_pdf => {
            out.skip();
            out.report
                .note(&format!("{url}: PDF requires isolated worker"));
            return Ok(out);
        }
        Body::Pdf(bytes) => Job::ExtractPdf {
            bytes,
            base: url.clone(),
        },
        Body::Office { .. }
            if !ctx.deps.workers.is_isolated() && !ctx.deps.allow_in_process_pdf =>
        {
            out.skip();
            out.report
                .note(&format!("{url}: Office files require isolated worker"));
            return Ok(out);
        }
        Body::Office { bytes, .. } => Job::ExtractOffice {
            bytes,
            base: url.clone(),
        },
        Body::Text(text) => {
            let extracted = Extracted {
                title: url.to_string(),
                markdown: text.clone(),
                text,
            };
            return store(
                ctx,
                t,
                url,
                extracted,
                ContentKind::Text,
                page.validators,
                (None, None),
                crate::quality::HtmlSignals::default(),
                out,
                now,
            )
            .await
            .map(|out| written(out, own));
        }
        Body::Xml(_) => {
            out.skip();
            return Ok(out);
        }
    };
    let mut doc_meta = (None, None);
    let (extracted, kind) = match ctx.deps.workers.run(job).await {
        Ok(JobOutput::Html { extracted, signals }) => {
            // Followed only once per hop and never to the same page under another scheme or
            // trailing slash, so mutual canonicals cannot loop.
            let canonical = signals.canonical.clone().filter(|c| {
                !t.via_canonical && host_key(c) == host_key(&url) && !same_page(c, &url)
            });
            if let Some(c) = canonical {
                out.next = Next::Canonical(c);
                out.skip();
                return Ok(out);
            }
            let noindex = signals.noindex;
            doc_meta = (signals.lang.clone(), signals.published_at);
            // noindex pages are not stored, but their links are followed unless nofollow.
            out.signals = Some((url.clone(), signals));
            if noindex {
                out.skip();
                return Ok(out);
            }
            (extracted, ContentKind::Html)
        }
        Ok(JobOutput::Pdf { extracted }) => (extracted, ContentKind::Pdf),
        Ok(JobOutput::Office {
            extracted,
            kind,
            notices,
        }) => {
            for notice in notices {
                out.report.note(&format!("{url}: {notice}"));
            }
            (extracted, kind.content_kind())
        }
        Err(error) => return fail(ctx, t, out, &error.to_string(), false, now).await,
    };
    store(
        ctx,
        t,
        url,
        extracted,
        kind,
        page.validators,
        doc_meta,
        quality,
        out,
        now,
    )
    .await
    .map(|out| written(out, own))
}

/// Marks the target's document written when `store` indexed it under the target's own URL.
fn written(mut out: Processed, own: bool) -> Processed {
    out.wrote = own && out.report.indexed > 0;
    out
}

/// The same page apart from scheme, default port and a trailing slash.
fn same_page(a: &Url, b: &Url) -> bool {
    host_key(a) == host_key(b)
        && a.path().trim_end_matches('/') == b.path().trim_end_matches('/')
        && a.query() == b.query()
}

#[allow(clippy::too_many_arguments)]
async fn store(
    ctx: &Ctx,
    t: &Target,
    url: Url,
    extracted: Extracted,
    kind: ContentKind,
    validators: Validators,
    (lang, published_at): (Option<String>, Option<i64>),
    signals: crate::quality::HtmlSignals,
    mut out: Processed,
    now: i64,
) -> Result<Processed, EngineError> {
    // An empty page, soft 404, login wall or bot check never replaces a good stored copy.
    if crate::quality::assess(&extracted.title, &extracted.text, kind, &signals)
        .unusable()
        .is_some()
    {
        out.skip();
        return Ok(out);
    }
    let doc = NewDocument {
        passages: chunk(&extracted.text),
        url,
        title: extracted.title,
        markdown: extracted.markdown,
        text: extracted.text,
        fetched_at: now,
        source: t.source,
    };
    let meta = FetchMeta {
        etag: validators.etag,
        last_modified: validators.last_modified,
        content_kind: kind,
        refresh_interval_secs: INITIAL_PAGE_INTERVAL,
        next_refresh_at: now.saturating_add(INITIAL_PAGE_INTERVAL),
    };
    let snapshots = ctx.deps.config.snapshots.clone();
    let stored = blocking(&ctx.deps.store, move |s| {
        if let Some((_, other)) = s.doc_id_by_hash(&content_hash(&doc.text))?
            && other != doc.url
        {
            return Ok(Stored::Duplicate);
        }
        let prev = s.doc_by_url(&doc.url)?;
        let (prev_interval, pinned) = prev.map_or((INITIAL_PAGE_INTERVAL, false), |d| {
            (d.refresh_interval_secs, d.pinned)
        });
        let outcome = s.upsert_tracked(&doc, &meta)?;
        s.set_doc_meta(outcome.doc_id, lang.as_deref(), published_at)?;
        let (interval, changed) = match &outcome.change {
            Change::New => (INITIAL_PAGE_INTERVAL, false),
            Change::Changed {
                prev_hash,
                prev_markdown,
                prev_fetched_at,
            } => {
                record_snapshot(
                    s,
                    outcome.doc_id,
                    prev_markdown,
                    prev_hash,
                    *prev_fetched_at,
                    &snapshots,
                    now,
                )?;
                let next = next_page_interval(prev_interval, RefreshOutcome::Changed, pinned);
                (next, true)
            }
            Change::Unchanged => (
                next_page_interval(prev_interval, RefreshOutcome::Unchanged, pinned),
                false,
            ),
        };
        s.set_refresh(outcome.doc_id, interval, now.saturating_add(interval))?;
        Ok(Stored::Written { changed })
    })
    .await?;
    match stored {
        Stored::Duplicate => out.report.skipped += 1,
        Stored::Written { changed } => {
            out.report.indexed += 1;
            out.report.changed += u32::from(changed);
        }
    }
    Ok(out)
}

/// Step 5: the storage budget, skipped when the run wrote nothing, the database fits and
/// snapshots were already pruned today.
async fn enforce(
    ctx: &Ctx,
    report: &mut CrawlReport,
) -> Result<Option<EvictionReport>, EngineError> {
    let config = &ctx.deps.config;
    let now = ctx.deps.clock.now();
    let today = utc_day(now);
    let prune_path = config.data_dir.join(PRUNE_FILE);
    let prune_due = fs::read_to_string(&prune_path).map_or(true, |day| day.trim() != today);
    let wrote = report.indexed > 0;
    let budget = config.storage_budget_bytes;
    let policy = EvictPolicy {
        topics: ctx.prefs.topics.clone(),
        personalize: config.ranking.personalize,
        snapshots: config.snapshots.clone(),
        retention: config.retention.clone(),
        prune_snapshots: prune_due,
    };
    let eviction = blocking(&ctx.deps.store, move |s| {
        if !wrote && !prune_due && s.index_bytes_cached()? <= budget {
            return Ok(None);
        }
        s.enforce_budget_with(budget, &policy, now).map(Some)
    })
    .await?;
    // Losing the marker only means pruning again next run; it must not fail this one.
    if prune_due
        && eviction.is_some()
        && let Err(error) = fs::write(&prune_path, &today)
    {
        report.note(&format!("could not record the snapshot prune day: {error}"));
    }
    Ok(eviction)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_control_chars_and_caps() {
        let s = sanitize(&format!("a\u{1b}[31mb\n\u{7}{}", "x".repeat(500)));
        assert!(s.starts_with("a[31mb"));
        assert!(!s.chars().any(char::is_control));
        assert_eq!(s.chars().count(), MAX_ERROR_CHARS);
    }

    #[test]
    fn scope_matches_urls_and_paths() {
        let scope = CrawlScope {
            seed: Url::parse("https://d.example/a/1.0/").unwrap(),
            prefix: "https://d.example/a/1.0/".into(),
            exclude: vec!["/a/1.0/src/".into()],
            max_pages: 1,
            max_depth: 1,
        };
        let u = |s: &str| Url::parse(s).unwrap();
        assert!(in_scope(&scope, &u("https://d.example/a/1.0/x")));
        assert!(!in_scope(&scope, &u("https://d.example/a/1.0/src/y")));
        assert!(!in_scope(&scope, &u("https://d.example/b/")));
        assert!(!in_scope(&scope, &u("https://other.example/a/1.0/x")));
        // Path-only prefixes and excludes apply to the seed's origin only.
        let path_only = CrawlScope {
            seed: Url::parse("https://docs.example/v1/").unwrap(),
            prefix: "/v1/".into(),
            exclude: vec!["/v1/private/".into()],
            max_pages: 1,
            max_depth: 1,
        };
        assert!(in_scope(&path_only, &u("https://docs.example/v1/page")));
        assert!(!in_scope(&path_only, &u("https://evil.other/v1/page")));
        assert!(!in_scope(
            &path_only,
            &u("https://docs.example/v1/private/x")
        ));
    }

    #[test]
    fn scope_compares_origin_and_segments() {
        let scope = CrawlScope {
            seed: Url::parse("https://docs.example/").unwrap(),
            prefix: "https://docs.example".into(),
            exclude: vec!["https://docs.example/v1".into()],
            max_pages: 1,
            max_depth: 1,
        };
        let u = |s: &str| Url::parse(s).unwrap();
        assert!(in_scope(&scope, &u("https://docs.example/guide")));
        assert!(!in_scope(&scope, &u("https://docs.example.evil.net/guide")));
        assert!(!in_scope(&scope, &u("http://docs.example/guide")));
        assert!(!in_scope(&scope, &u("https://docs.example:8443/guide")));
        assert!(!in_scope(&scope, &u("https://docs.example/v1/a")));
        assert!(
            in_scope(&scope, &u("https://docs.example/v10/a")),
            "segment boundary"
        );
    }

    #[test]
    fn same_page_ignores_scheme_and_trailing_slash() {
        let u = |s: &str| Url::parse(s).unwrap();
        assert!(same_page(
            &u("http://a.example/p"),
            &u("https://a.example/p/")
        ));
        assert!(!same_page(
            &u("http://a.example/p"),
            &u("http://a.example/q")
        ));
        assert!(!same_page(
            &u("http://a.example/p?x=1"),
            &u("http://a.example/p")
        ));
    }

    #[test]
    fn worker_isolation_follows_config() {
        let mut config = Config::default();
        assert!(matches!(
            worker_isolation(&config, PathBuf::from("furrowly")),
            Isolation::Process { memory_mb: 512, .. }
        ));
        config.resources.isolate_workers = false;
        assert!(matches!(
            worker_isolation(&config, PathBuf::from("furrowly")),
            Isolation::InProcess
        ));
    }
}
