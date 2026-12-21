//! The job runner: one per data dir, it runs queued crawl, batch-scrape, extract and dataset
//! jobs and picks up where a stopped process left off.
//!
//! Rules that hold for every job:
//! * One runner per data dir (`jobs.lock`, an OS advisory lock released when the runner ends).
//! * At most one request in flight per host and the politeness delay between same-host starts,
//!   across all running jobs; the item slots (`crawl.concurrency`) are shared too.
//! * A bad job row, a panic in an item or in a job task fails that item or job with a generic
//!   message and never reaches another job.
//! * Webhooks never block progress. Event numbers are deterministic: `started` is 0, the page
//!   event of item `seq` is `seq + 1`, and the final event is `max_items + 1`. Page events go out
//!   in item order. The store records the highest delivered number (`webhook_seq`), and a
//!   restarted runner sends only numbers above it. That makes delivery at most once per number:
//!   an event that was given up on, or was still queued when the process died, is not retried
//!   under a number a later event has already passed. Events the target never saw are re-sent
//!   after a restart; events it did see are not. That holds for finished jobs too: at start the
//!   runner replays the closing event (and unseen page events) of completed and failed jobs
//!   whose closing number was never recorded. Cancelled jobs have no closing event.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{File, OpenOptions, TryLockError};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::{Notify, Semaphore};
use tokio::task::{Id, JoinHandle, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::spec::{CrawlSpec, JobsError, Scope, sitemap_options};
use super::webhook::{WebhookEvent, WebhookQueue, WebhookSender, WebhookTarget};
use super::{BatchSpec, ExtractJobSpec, ItemStatus, JobItem, JobKind, JobRow, JobStatus};
use crate::dataset::listpage::{MAX_LIST_LINKS, page_rows};
use crate::dataset::{
    DEFAULT_MAX_FETCHES, DEFAULT_MAX_ROWS, DEFAULT_MAX_SECONDS, DatasetSpec, PageRows,
    RowCandidate, STOP_MAX_FETCHES, STOP_MAX_ROWS, STOP_MAX_SECONDS, normalize_key, row_candidate,
};
use crate::engine::{Engine, EngineError, Mode, SearchRequest};
use crate::map::SitemapMode;
use crate::robots::MAX_CRAWL_DELAY;
use crate::schedule::host_delay;
use crate::scrape::{Formats, ScrapeOptions, ScrapeOutput};
use crate::status::StatusInfo;
use crate::store::{Store, StoreError};
use crate::structured::extract::{ExtractRequest, ExtractTargets, MAX_EXTRACT_URLS};
use crate::structured::jschema::ExtractSchema;
use crate::team::Caller;
use crate::urlnorm::{Url, canonicalize, host_key};
use crate::urlpolicy::has_credentials;

/// Longest wait between runner passes when nothing wakes it.
const POLL: Duration = Duration::from_secs(5);
/// How often a job checks for a cancel or shutdown while items run.
const JOB_TICK: Duration = Duration::from_millis(250);
const EXPIRE_EVERY_SECS: i64 = 60;
/// Results kept per job.
const RESULT_CAP: u64 = 50_000_000;
const CAP_ERROR: &str = "result size cap reached";
/// Pause before an item that found every browser session taken goes back to the queue.
const BUSY_BACKOFF: Duration = Duration::from_secs(2);
/// Tries an item gets while the browser is busy before it fails with [`BUSY_ERROR`].
const BUSY_ATTEMPTS: u32 = 20;
const BUSY_ERROR: &str = "browser busy";
/// How a transient fetch failure (timeout, 429, 502-504) is retried: up to three more tries,
/// exponential backoff with jitter, `Retry-After` honored while it fits in the window counted
/// from the item's first failure. Past the window the item fails with the server's advice.
fn item_retry() -> crate::retry::RetryPolicy {
    crate::retry::RetryPolicy {
        max_attempts: 4,
        base: Duration::from_secs(2),
        max_backoff: Duration::from_secs(60),
        deadline: Duration::from_secs(300),
    }
}
/// Most time a shutdown spends delivering webhook events that are still queued.
const WEBHOOK_DRAIN: Duration = Duration::from_secs(10);
/// Time one scrape or extraction may take, counted from when it starts.
const ITEM_TIMEOUT: Duration = Duration::from_secs(180);
/// Longest an item waits for its host and a slot; past it the lease goes back to the queue.
const GATE_WAIT_MAX: Duration = Duration::from_secs(15 * 60);
/// Retries of a job that hit a store error, with a doubling pause.
const STORE_RETRIES: u32 = 3;
const RETRY_PAUSE: Duration = Duration::from_millis(500);
/// Tries to record a clean stop's `interrupted` pause before warning that the job may be
/// counted as a crash recovery at the next start; busy/locked writes are retried.
const INTERRUPT_RETRIES: u32 = 4;
const INTERRUPT_BACKOFF: Duration = Duration::from_millis(100);
/// Links taken from one page; the rest are dropped.
const MAX_LINKS_PER_PAGE: usize = 2_000;
/// Jobs looked at per pass (at most 20 are active).
const RUNNABLE_PEEK: usize = 32;
/// Host entries kept before idle ones are dropped.
const MAX_HOSTS: usize = 1_024;
/// Key in a dataset's stored request holding when it first ran.
const STARTED_AT: &str = "started_at";
/// Search results a dataset takes per query.
const DATASET_RESULTS_PER_QUERY: usize = 20;
/// Items one dataset job queues for a single host.
const DATASET_PER_HOST: usize = 50;

/// Test hook: called with the URL of every item before it runs.
pub type ItemHook = Arc<dyn Fn(&Url) + Send + Sync>;

/// Test hook: called with an item's URL after its crawl links are stored and before the item
/// is marked done. Returning true makes the job task stop there, like a crash; a panic in it is
/// a panic of the job task.
pub type StepHook = Arc<dyn Fn(&Url) -> bool + Send + Sync>;

#[derive(Clone, Default)]
pub struct RunnerOptions {
    item_hook: Option<ItemHook>,
    step_hook: Option<StepHook>,
    item_timeout: Option<Duration>,
    busy_backoff: Option<Duration>,
}

impl RunnerOptions {
    #[doc(hidden)]
    pub fn with_item_hook(hook: ItemHook) -> Self {
        RunnerOptions {
            item_hook: Some(hook),
            ..Self::default()
        }
    }

    #[doc(hidden)]
    pub fn step_hook(mut self, hook: StepHook) -> Self {
        self.step_hook = Some(hook);
        self
    }

    /// Replaces the pause before a browser-busy item is retried (tests).
    #[doc(hidden)]
    pub fn busy_backoff(mut self, pause: Duration) -> Self {
        self.busy_backoff = Some(pause);
        self
    }

    /// Replaces the time one scrape or extraction may take (tests).
    #[doc(hidden)]
    pub fn item_timeout(mut self, timeout: Duration) -> Self {
        self.item_timeout = Some(timeout);
        self
    }
}

/// One request per host at a time, and the delay between starts, shared by every job.
struct HostGate {
    hosts: Mutex<HashMap<String, HostSlot>>,
    tickets: AtomicU64,
}

struct HostSlot {
    busy: bool,
    next_start: Instant,
    /// Items waiting for the host, lowest (item `seq`, ticket) first, so a job's pages go in order.
    waiting: BTreeSet<(i64, u64)>,
}

/// An item's place in the queue for a host; leaving the queue (also by abort) frees the place.
struct Waiting<'a> {
    gate: &'a HostGate,
    key: &'a str,
    place: (i64, u64),
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut hosts = self
            .gate
            .hosts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = hosts.get_mut(self.key) {
            slot.waiting.remove(&self.place);
        }
    }
}

/// Held while a request to the host runs; dropping it (also on a panic or abort) frees the host.
struct HostPermit {
    gate: Arc<HostGate>,
    key: String,
}

impl HostPermit {
    /// The request starts now: the next one to this host may start `delay` from here. Called
    /// once the item holds everything else it needs, so waiting for a slot never eats the delay.
    fn started(&self, delay: Duration) {
        let mut hosts = self
            .gate
            .hosts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = hosts.get_mut(&self.key) {
            slot.next_start = Instant::now() + delay;
        }
    }
}

impl Drop for HostPermit {
    fn drop(&mut self) {
        let mut hosts = self
            .gate
            .hosts
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = hosts.get_mut(&self.key) {
            slot.busy = false;
        }
    }
}

impl HostGate {
    async fn acquire(self: &Arc<Self>, key: String, rank: i64) -> HostPermit {
        let place = (rank, self.tickets.fetch_add(1, Ordering::Relaxed));
        {
            let mut hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
            let now = Instant::now();
            if hosts.len() > MAX_HOSTS {
                hosts.retain(|_, s| s.busy || s.next_start > now || !s.waiting.is_empty());
            }
            hosts
                .entry(key.clone())
                .or_insert(HostSlot {
                    busy: false,
                    next_start: now,
                    waiting: BTreeSet::new(),
                })
                .waiting
                .insert(place);
        }
        let _place = Waiting {
            gate: self,
            key: &key,
            place,
        };
        loop {
            let wait = {
                let mut hosts = self.hosts.lock().unwrap_or_else(PoisonError::into_inner);
                let now = Instant::now();
                let Some(slot) = hosts.get_mut(&key) else {
                    return HostPermit {
                        gate: Arc::clone(self),
                        key: key.clone(),
                    };
                };
                if slot.busy || slot.waiting.first() != Some(&place) {
                    Duration::from_millis(50)
                } else if slot.next_start > now {
                    slot.next_start - now
                } else {
                    slot.busy = true;
                    return HostPermit {
                        gate: Arc::clone(self),
                        key: key.clone(),
                    };
                }
            };
            tokio::time::sleep(wait).await;
        }
    }
}

struct Ctx {
    engine: Arc<Engine>,
    sender: Arc<WebhookSender>,
    hosts: Arc<HostGate>,
    slots: Arc<Semaphore>,
    shutdown: CancellationToken,
    hook: Option<ItemHook>,
    step_hook: Option<StepHook>,
    item_timeout: Duration,
    busy_backoff: Duration,
    /// Wakes the main loop when a job task ends, so the next queued job starts at once.
    wake: Arc<Notify>,
    /// Ids of the jobs with a live task; a task removes its id just before it wakes the loop.
    active: Mutex<HashSet<String>>,
    /// Jobs a test step hook stopped "like a crash": a requested shutdown leaves them `running`
    /// so the next start recovers (and counts) them as it would after a real crash.
    crashed: Mutex<HashSet<String>>,
}

impl Ctx {
    fn active_count(&self) -> usize {
        self.active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// Marks a job as running here; false when it already is.
    fn activate(&self, id: &str) -> bool {
        self.active
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id.to_owned())
    }

    fn retention(&self) -> i64 {
        i64::from(self.engine.config.api.job_retention_hours) * 3600
    }

    async fn set_status(
        &self,
        id: &str,
        status: JobStatus,
        error: Option<String>,
    ) -> Result<(), JobsError> {
        let (id, now, keep) = (id.to_owned(), self.engine.clock.now(), self.retention());
        self.engine
            .with_store(move |s| s.set_job_status(&id, status, error.as_deref(), now, keep))
            .await?;
        Ok(())
    }

    /// Fails a job with a fixed, generic message; never panics, never returns an error.
    async fn fail(&self, id: &str, message: &str) {
        let _ = self
            .set_status(id, JobStatus::Failed, Some(message.to_owned()))
            .await;
    }

    async fn finish(
        &self,
        id: &str,
        seq: i64,
        status: ItemStatus,
        doc: Option<Value>,
        error: Option<String>,
    ) -> Result<(), JobsError> {
        let id = id.to_owned();
        self.engine
            .with_store(move |s| s.finish_item(&id, seq, status, doc.as_ref(), error.as_deref()))
            .await?;
        Ok(())
    }
}

/// Runs queued jobs until `shutdown` fires. Dropping it does not stop the runner.
pub struct JobRunner {
    task: JoinHandle<()>,
    ctx: Arc<Ctx>,
}

/// A cheap probe of a runner's work, for a process that exits when idle.
#[derive(Clone)]
pub struct RunnerActivity(Arc<Ctx>);

impl RunnerActivity {
    /// True while a job runs here or a webhook delivery is still queued.
    pub fn busy(&self) -> bool {
        self.0.active_count() > 0 || self.0.sender.delivering()
    }
}

impl JobRunner {
    /// Takes `<data_dir>/jobs.lock`. When another runner holds it the error is
    /// `Invalid("job runner already running")` and the caller serves the API without one.
    pub fn start(
        engine: Arc<Engine>,
        notify: Arc<Notify>,
        shutdown: CancellationToken,
    ) -> Result<JobRunner, JobsError> {
        Self::start_with(engine, notify, shutdown, RunnerOptions::default())
    }

    pub fn start_with(
        engine: Arc<Engine>,
        notify: Arc<Notify>,
        shutdown: CancellationToken,
        options: RunnerOptions,
    ) -> Result<JobRunner, JobsError> {
        let lock = take_lock(&engine)?;
        // The guarded client is the only SSRF protection for webhook targets.
        let sender = WebhookSender::new(
            engine.fetcher.no_redirect_client().clone(),
            engine.config.api.webhook_allow_local.clone(),
        )
        .map_err(|_| JobsError::Invalid("webhook setup failed".into()))?;
        let ctx = Arc::new(Ctx {
            slots: Arc::new(Semaphore::new(engine.config.crawl.concurrency.max(1))),
            engine,
            sender: Arc::new(sender),
            hosts: Arc::new(HostGate {
                hosts: Mutex::new(HashMap::new()),
                tickets: AtomicU64::new(0),
            }),
            shutdown,
            hook: options.item_hook,
            step_hook: options.step_hook,
            item_timeout: options.item_timeout.unwrap_or(ITEM_TIMEOUT),
            busy_backoff: options.busy_backoff.unwrap_or(BUSY_BACKOFF),
            wake: Arc::clone(&notify),
            active: Mutex::new(HashSet::new()),
            crashed: Mutex::new(HashSet::new()),
        });
        Ok(JobRunner {
            task: tokio::spawn(main_loop(Arc::clone(&ctx), notify, lock)),
            ctx,
        })
    }

    pub fn activity(&self) -> RunnerActivity {
        RunnerActivity(Arc::clone(&self.ctx))
    }

    /// Waits until the runner has stopped and released its lock.
    pub async fn join(self) {
        let _ = self.task.await;
    }
}

fn take_lock(engine: &Engine) -> Result<File, JobsError> {
    let path = engine.config.data_dir.join("jobs.lock");
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)
        .map_err(|_| JobsError::Invalid("cannot open the job runner lock".into()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(TryLockError::WouldBlock) => {
            Err(JobsError::Invalid("job runner already running".into()))
        }
        Err(TryLockError::Error(_)) => {
            Err(JobsError::Invalid("cannot take the job runner lock".into()))
        }
    }
}

async fn main_loop(ctx: Arc<Ctx>, notify: Arc<Notify>, _lock: File) {
    // First, so work of a key that expired while no runner ran is cancelled, not recovered
    // (or failed by the recovery limit, with a webhook event) and replayed.
    // A failed sweep (the store busy) leaves recovery to the per-key checks: the replay
    // below skips inactive keys' jobs by itself.
    if ctx.engine.expire_api_keys().await.is_err() {
        eprintln!("furrowly: job runner start: the key expiry sweep failed; retrying later");
    }
    let _ = ctx.engine.with_store(|s| s.recover_jobs()).await;
    let now = ctx.engine.clock.now();
    if let Ok(rows) = ctx
        .engine
        .with_store(move |s| s.unsent_final_events(now))
        .await
    {
        for row in rows {
            let _ = replay_final(&ctx, &row).await;
        }
    }
    let max_running = ctx.engine.config.api.max_running_jobs.max(1);
    let mut tasks: Vec<JoinHandle<()>> = Vec::new();
    let mut last_expire = i64::MIN;
    while !ctx.shutdown.is_cancelled() {
        tasks.retain(|handle| !handle.is_finished());
        let now = ctx.engine.clock.now();
        if now.saturating_sub(last_expire) >= EXPIRE_EVERY_SECS {
            last_expire = now;
            let _ = ctx.engine.with_store(move |s| s.expire_jobs(now)).await;
        }
        // A key that has expired loses its jobs, running ones included, like a revoked key.
        let _ = ctx.engine.expire_api_keys().await;
        if ctx.active_count() < max_running
            && let Ok(rows) = ctx
                .engine
                .with_store(move |s| s.runnable_jobs(RUNNABLE_PEEK, now))
                .await
        {
            for row in rows {
                if ctx.active_count() >= max_running {
                    break;
                }
                if ctx.activate(&row.id) {
                    tasks.push(tokio::spawn(supervise(Arc::clone(&ctx), row)));
                }
            }
        }
        tokio::select! {
            () = ctx.shutdown.cancelled() => {}
            () = notify.notified() => {}
            () = tokio::time::sleep(POLL) => {}
        }
    }
    for handle in tasks {
        let _ = handle.await;
    }
    // The jobs are done; give the webhook deliveries still queued a moment to go out.
    ctx.sender.drain(WEBHOOK_DRAIN).await;
}

/// Runs one job in its own task so that a panic, or a store error, fails only that job. A
/// store error (the database may be busy) is retried a few times before it fails the job.
async fn supervise(ctx: Arc<Ctx>, row: JobRow) {
    let id = row.id.clone();
    supervise_inner(&ctx, row).await;
    // A requested stop is not a crash: pause the job without counting a recovery, so quitting
    // the app any number of times never fails a job (ruling R19). Only a job still `running`
    // at the next start (crash, kill, power loss) counts towards MAX_RECOVERIES.
    let crashed = ctx
        .crashed
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(&id);
    if ctx.shutdown.is_cancelled() && !crashed {
        interrupt_on_shutdown(&ctx, &id).await;
    }
    ctx.active
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&id);
    ctx.wake.notify_one();
}

/// Records a clean shutdown's pause for a job, retrying a busy or locked index a few times.
/// A drain that still cannot write the pause is reported: the job stays `running` and the next
/// start would count a crash recovery (and may fail a job at its recovery limit).
async fn interrupt_on_shutdown(ctx: &Ctx, id: &str) {
    interrupt_with_retries(
        id,
        || {
            let paused = id.to_owned();
            let engine = Arc::clone(&ctx.engine);
            async move { engine.with_store(move |s| s.interrupt_job(&paused)).await }
        },
        INTERRUPT_BACKOFF,
    )
    .await;
}

fn is_busy_store_error(error: &EngineError) -> bool {
    matches!(
        error,
        EngineError::Store(StoreError::Database(rusqlite::Error::SqliteFailure(e, _)))
            if matches!(
                e.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

async fn interrupt_with_retries<F, Fut>(id: &str, mut attempt: F, mut pause: Duration)
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<bool, EngineError>>,
{
    for attempt_no in 0..=INTERRUPT_RETRIES {
        match attempt().await {
            Ok(_) => return,
            Err(error) if is_busy_store_error(&error) && attempt_no < INTERRUPT_RETRIES => {
                tokio::time::sleep(pause).await;
                pause = pause.saturating_mul(2).min(Duration::from_secs(1));
            }
            Err(error) => {
                eprintln!(
                    "furrowly: warning: job runner shutdown could not mark job {id} interrupted ({error}); the next start may count it as a crash recovery"
                );
                return;
            }
        }
    }
}

async fn supervise_inner(ctx: &Arc<Ctx>, row: JobRow) {
    let id = row.id.clone();
    let mut row = row;
    for attempt in 0..=STORE_RETRIES {
        match tokio::spawn(run_job(Arc::clone(ctx), row.clone())).await {
            Ok(Ok(())) => return,
            Ok(Err(JobsError::Store(_))) if attempt < STORE_RETRIES => {
                tokio::select! {
                    () = ctx.shutdown.cancelled() => return,
                    () = tokio::time::sleep(RETRY_PAUSE * 2u32.pow(attempt)) => {}
                }
                let again = id.clone();
                let requeued = ctx
                    .engine
                    .with_store(move |s| set_items(s, &again, None, "running", "pending", None))
                    .await;
                match ctx.engine.job(&id, &Caller::local()).await {
                    Ok(None) => return,
                    Ok(Some(fresh)) if is_final(fresh.status) => return,
                    Ok(Some(fresh)) if requeued.is_ok() => row = fresh,
                    _ => break,
                }
            }
            _ => break,
        }
    }
    // Nothing of this job runs any more: settle its items so the counts say so.
    let failed = id.clone();
    let _ = ctx
        .engine
        .with_store(move |s| {
            set_items(
                s,
                &failed,
                None,
                "running",
                "failed",
                Some("internal error"),
            )?;
            set_items(s, &failed, None, "pending", "skipped", Some("job failed"))
        })
        .await;
    ctx.fail(&id, "internal error").await;
}

enum Plan {
    Crawl { spec: Box<CrawlSpec>, scope: Scope },
    Batch(BatchSpec),
    Extract(ExtractRequest),
    Dataset(Box<DatasetPlan>),
}

struct DatasetPlan {
    spec: DatasetSpec,
    schema: ExtractSchema,
    /// The per-page fill settings (selectors, render, `use_llm`).
    req: ExtractRequest,
}

impl Plan {
    /// Decodes and re-validates the stored request; a row that fails is not run.
    fn from_row(row: &JobRow) -> Result<Plan, JobsError> {
        let request = row.request.clone();
        let bad = |_| JobsError::Invalid("invalid job request".into());
        match row.kind {
            JobKind::Crawl => {
                let spec: CrawlSpec = serde_json::from_value(request).map_err(bad)?;
                let scope = Scope::compile(&spec)?;
                Ok(Plan::Crawl {
                    spec: Box::new(spec),
                    scope,
                })
            }
            JobKind::BatchScrape => {
                let spec: BatchSpec = serde_json::from_value(request).map_err(bad)?;
                spec.validate()?;
                Ok(Plan::Batch(spec))
            }
            JobKind::Extract => {
                let spec: ExtractJobSpec = serde_json::from_value(request).map_err(bad)?;
                match &spec.request.targets {
                    ExtractTargets::Urls(list)
                        if !list.is_empty() && list.len() <= MAX_EXTRACT_URLS =>
                    {
                        Ok(Plan::Extract(spec.request))
                    }
                    _ => Err(JobsError::Invalid("invalid job request".into())),
                }
            }
            JobKind::Dataset => {
                let spec: DatasetSpec = serde_json::from_value(request).map_err(bad)?;
                let spec = spec
                    .validated()
                    .map_err(|_| JobsError::Invalid("invalid job request".into()))?;
                let schema = ExtractSchema::parse(&spec.schema)
                    .map_err(|_| JobsError::Invalid("invalid job request".into()))?;
                let req = spec.extract_request();
                Ok(Plan::Dataset(Box::new(DatasetPlan { spec, schema, req })))
            }
        }
    }

    fn is_crawl(&self) -> bool {
        matches!(self, Plan::Crawl { .. })
    }

    fn is_dataset(&self) -> bool {
        matches!(self, Plan::Dataset(_))
    }
}

/// Orders page events by item and numbers them; see the module docs.
struct Emitter {
    queue: Option<WebhookQueue>,
    /// Item `seq` of the next page event to send.
    next: i64,
    held: BTreeMap<i64, Option<Value>>,
}

impl Emitter {
    /// Item `seq` is finished: `Some(document)` when it produced a page, `None` otherwise.
    fn resolve(&mut self, seq: i64, doc: Option<Value>) {
        let Some(queue) = &self.queue else {
            return;
        };
        if queue.is_closed() {
            self.queue = None;
            self.held.clear();
            return;
        }
        if seq < self.next {
            return;
        }
        self.held.insert(seq, doc);
        while let Some(held) = self.held.remove(&self.next) {
            if let Some(doc) = held
                && !queue.push(self.next + 1, WebhookEvent::Page, vec![doc.clone()], None)
            {
                // Queue full: keep the event held. Moving past it would record a webhook
                // number that was never sent; a later resolve or the next start retries it.
                self.held.insert(self.next, Some(doc));
                break;
            }
            self.next += 1;
        }
    }

    fn send(&self, number: i64, event: WebhookEvent, error: Option<String>) {
        if let Some(queue) = &self.queue {
            queue.push(number, event, Vec::new(), error);
        }
    }
}

impl Progress {
    /// Counts one more busy-browser try of item `seq` and returns the total.
    fn busy_attempts(&mut self, seq: i64) -> u32 {
        let tries = self.busy.entry(seq).or_insert(0);
        *tries += 1;
        *tries
    }
}

/// The per-job state that outlives one pass of the loop.
struct Progress {
    emitter: Emitter,
    /// Task id -> item `seq`, for every item leased and not yet finished.
    leased: HashMap<Id, i64>,
    used: u64,
    cap_hit: bool,
    /// Item `seq` -> times it found the browser busy.
    busy: HashMap<i64, u32>,
    /// Item `seq` -> (transient failures so far, clock time of the first one in ms).
    retries: HashMap<i64, (u32, i64)>,
    /// Item `seq` -> clock time (ms) it may run again. The row stays `running` meanwhile; no
    /// task, lease, host turn or slot is held.
    delayed: HashMap<i64, i64>,
    /// Dataset jobs: normalized keys of the rows found so far.
    keys: HashSet<String>,
    /// Dataset jobs: the first reason the job stopped or will stop early (its final `error`).
    stopped: Option<&'static str>,
    /// Dataset jobs: `max_rows` keys found. No new keys or links; queued depth-0 pages are
    /// skipped, queued depth-1 pages still run to fill the kept rows (ruling R18).
    rows_full: bool,
    /// Dataset jobs: out of time or fetches; every pending page is skipped with this reason.
    halt: Option<&'static str>,
    /// Dataset jobs: when the job first ran (Unix seconds); `max_seconds` counts from here.
    started_at: i64,
}

async fn run_job(ctx: Arc<Ctx>, row: JobRow) -> Result<(), JobsError> {
    let id = row.id.clone();
    let plan = match Plan::from_row(&row) {
        Ok(plan) => Arc::new(plan),
        Err(_) => {
            ctx.fail(&id, "invalid job request").await;
            return Ok(());
        }
    };
    ctx.set_status(&id, JobStatus::Running, None).await?;
    let counts = row.counts;
    let fresh = counts.pending + counts.running + counts.done + counts.failed + counts.skipped == 0;
    if let Plan::Crawl { spec, scope } = &*plan
        && fresh
        && !seed(&ctx, &id, spec, scope).await?
    {
        return Ok(());
    }
    // A dataset's first stop reason; it is also written to the job's `error` while it runs.
    let mut stopped = row.error.as_deref().and_then(stop_reason);
    let started_at = if plan.is_dataset() {
        dataset_started_at(&ctx, &row).await?
    } else {
        0
    };
    if let Plan::Dataset(d) = &*plan
        && fresh
    {
        match seed_dataset(&ctx, &id, &d.spec).await? {
            None => return Ok(()),
            Some(true) => note_stop(&ctx, &id, &mut stopped, STOP_MAX_FETCHES).await?,
            Some(false) => {}
        }
    }

    let mut progress = Progress {
        emitter: Emitter {
            queue: webhook_queue(&ctx, &row),
            next: row.webhook_seq.max(0),
            held: BTreeMap::new(),
        },
        leased: HashMap::new(),
        used: row.result_bytes,
        busy: HashMap::new(),
        retries: HashMap::new(),
        delayed: HashMap::new(),
        keys: HashSet::new(),
        stopped: if plan.is_dataset() { stopped } else { None },
        rows_full: false,
        halt: None,
        started_at,
        cap_hit: row.result_bytes >= RESULT_CAP
            || ctx.engine.job_bytes_used().await? >= ctx.engine.job_bytes_cap(),
    };
    if progress.emitter.queue.is_some() {
        if row.webhook_seq < 0 {
            progress.emitter.send(0, WebhookEvent::Started, None);
        }
        if !fresh {
            preload(&ctx, &id, &mut progress.emitter).await?;
        }
    }
    if let Plan::Dataset(d) = &*plan
        && !fresh
    {
        // A restarted dataset counts the rows its finished pages already found, including
        // pages finished above an item that was still pending when the job stopped.
        let mut skip = 0u64;
        loop {
            let page = ctx
                .engine
                .job_done_results(&id, skip, 100, 10 << 20)
                .await?;
            skip += page.items.len() as u64;
            for item in page.items {
                if let Some(rows) = item
                    .result
                    .and_then(|v| serde_json::from_value::<PageRows>(v).ok())
                {
                    progress.keys.extend(page_keys(&rows.rows, &d.spec.key));
                }
            }
            if page.next_skip.is_none() {
                break;
            }
        }
    }

    let concurrency = ctx.engine.config.crawl.concurrency.max(1);
    let mut inflight: JoinSet<Outcome> = JoinSet::new();
    loop {
        if ctx.shutdown.is_cancelled() {
            return Ok(());
        }
        let current = match ctx.engine.job(&id, &Caller::local()).await? {
            None => return Ok(()),
            Some(now) if is_final(now.status) => {
                if now.status == JobStatus::Cancelled {
                    drop_inflight(&ctx, &id, &mut inflight, &mut progress).await?;
                }
                return Ok(());
            }
            Some(now) => now,
        };
        if let Plan::Dataset(d) = &*plan {
            let elapsed = ctx.engine.clock.now().saturating_sub(progress.started_at);
            let (full, hard) = dataset_limits(&d.spec, &current, progress.keys.len(), elapsed);
            if progress.cap_hit {
                note_stop(&ctx, &id, &mut progress.stopped, CAP_ERROR).await?;
            }
            if full {
                progress.rows_full = true;
                note_stop(&ctx, &id, &mut progress.stopped, STOP_MAX_ROWS).await?;
            }
            if let Some(reason) = hard {
                progress.halt.get_or_insert(reason);
                note_stop(&ctx, &id, &mut progress.stopped, reason).await?;
            }
        }
        let stop = if progress.cap_hit {
            Some(CAP_ERROR)
        } else {
            progress.halt
        };
        if let Some(reason) = stop {
            skip_pending(&ctx, &id, &mut progress.emitter, reason).await?;
            // An item waiting to retry has nothing left to wait for: skip it too, or the job
            // would never end.
            let waiting: Vec<i64> = progress.delayed.drain().map(|(seq, _)| seq).collect();
            for seq in waiting {
                ctx.finish(&id, seq, ItemStatus::Skipped, None, Some(reason.into()))
                    .await?;
                progress.emitter.resolve(seq, None);
            }
        } else {
            if progress.rows_full {
                skip_pending_depth0(&ctx, &id, &mut progress.emitter).await?;
            }
            // Items whose retry time has come go back to the queue.
            let now_ms = ctx.engine.clock.now_ms();
            let due: Vec<i64> = progress
                .delayed
                .iter()
                .filter(|(_, at)| **at <= now_ms)
                .map(|(seq, _)| *seq)
                .collect();
            for seq in due {
                progress.delayed.remove(&seq);
                let want = id.clone();
                ctx.engine
                    .with_store(move |s| set_items(s, &want, Some(seq), "running", "pending", None))
                    .await?;
            }
            let room = concurrency.saturating_sub(inflight.len());
            if room > 0 {
                let want = id.clone();
                let items = ctx
                    .engine
                    .with_store(move |s| s.next_job_items(&want, room))
                    .await?;
                for item in items {
                    let seq = item.seq;
                    let handle = inflight.spawn(process(Arc::clone(&ctx), Arc::clone(&plan), item));
                    progress.leased.insert(handle.id(), seq);
                }
            }
        }
        if inflight.is_empty() {
            let Some(next) = progress.delayed.values().min().copied() else {
                break;
            };
            // Only waiting items are left: sleep on the engine clock until the first is due.
            let wait = u64::try_from(next.saturating_sub(ctx.engine.clock.now_ms())).unwrap_or(0);
            tokio::select! {
                () = ctx.shutdown.cancelled() => return Ok(()),
                () = ctx.engine.clock.sleep(Duration::from_millis(wait).min(JOB_TICK)) => {}
            }
            continue;
        }
        tokio::select! {
            () = ctx.shutdown.cancelled() => return Ok(()),
            joined = inflight.join_next_with_id() => {
                let Some(joined) = joined else { continue };
                let outcome = match joined {
                    Ok((task, outcome)) => {
                        progress.leased.remove(&task);
                        outcome
                    }
                    Err(e) => {
                        // A panic in an item fails that item only.
                        let Some(seq) = progress.leased.remove(&e.id()) else { continue };
                        Outcome { seq, depth: 0, res: Res::Failed("internal error".into()) }
                    }
                };
                if apply(&ctx, &id, &plan, &mut progress, outcome).await? {
                    return Ok(());
                }
            }
            () = tokio::time::sleep(JOB_TICK) => {}
        }
    }
    complete(&ctx, &row, &mut progress).await
}

fn is_final(status: JobStatus) -> bool {
    matches!(
        status,
        JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled
    )
}

/// The sink for webhook events, when the job has a valid target.
fn webhook_queue(ctx: &Ctx, row: &JobRow) -> Option<WebhookQueue> {
    let mut target: WebhookTarget = serde_json::from_value(row.webhook.clone()?).ok()?;
    // A key's job never reaches the operator's local allow-list, whatever is stored.
    target.remote = row.owner.is_some();
    Some(Arc::clone(&ctx.sender).spawn_queue(
        target,
        row.kind.as_str().to_owned(),
        row.id.clone(),
        Arc::clone(&ctx.engine.store),
    ))
}

/// Adds the seed and, unless sitemaps are off, the sitemap URLs. False when shut down.
async fn seed(ctx: &Ctx, id: &str, spec: &CrawlSpec, scope: &Scope) -> Result<bool, JobsError> {
    let mut items: Vec<(Url, u8)> = Vec::new();
    if spec.sitemap != SitemapMode::Only {
        items.push((spec.seed.clone(), 0));
    }
    // Sitemap URLs sit one level below the seed, so a zero depth limit leaves them out.
    let wants_sitemap = match spec.sitemap {
        SitemapMode::Skip => false,
        SitemapMode::Include => spec.max_depth >= 1,
        SitemapMode::Only => true,
    };
    if wants_sitemap {
        let opts = sitemap_options(spec);
        let map = ctx.engine.map_site(spec.seed.as_str(), &opts);
        tokio::pin!(map);
        let mapped = loop {
            tokio::select! {
                () = ctx.shutdown.cancelled() => return Ok(false),
                mapped = &mut map => break mapped,
                () = tokio::time::sleep(JOB_TICK) => {
                    // A cancel while the sitemaps are read must not hold the runner.
                    match ctx.engine.job(id, &Caller::local()).await? {
                        Some(row) if !is_final(row.status) => {}
                        _ => return Ok(false),
                    }
                }
            }
        };
        // A site without a usable sitemap is not an error: the seed alone still crawls.
        for link in mapped.into_iter().flat_map(|m| m.links) {
            if let Some(url) = scope.admit(&link.url) {
                items.push((url, 1));
            }
        }
    }
    let id = id.to_owned();
    ctx.engine
        .with_store(move |s| s.add_job_items(&id, &items))
        .await?;
    Ok(true)
}

/// Queues a dataset's depth-0 pages: the seed URLs, then each query's search results. `None`
/// when shut down or cancelled, else whether `max_fetches` cut candidates. A failed search is
/// not an error: the other sources still run.
async fn seed_dataset(ctx: &Ctx, id: &str, spec: &DatasetSpec) -> Result<Option<bool>, JobsError> {
    let mut urls: Vec<Url> = spec
        .seed_urls
        .iter()
        .filter_map(|u| Url::parse(u).ok())
        .collect();
    for q in &spec.queries {
        // Seeding is not a user access: no discovery, no access counting.
        let search = ctx.engine.search(
            SearchRequest::new(q, Mode::Hybrid, DATASET_RESULTS_PER_QUERY)
                .with_filters(&spec.filters)
                .untracked(),
        );
        tokio::pin!(search);
        let found = loop {
            tokio::select! {
                () = ctx.shutdown.cancelled() => return Ok(None),
                found = &mut search => break found,
                () = tokio::time::sleep(JOB_TICK) => {
                    // A cancel while the searches run must not hold the runner.
                    match ctx.engine.job(id, &Caller::local()).await? {
                        Some(row) if !is_final(row.status) => {}
                        _ => return Ok(None),
                    }
                }
            }
        };
        if let Ok(found) = found {
            urls.extend(
                found
                    .results
                    .into_iter()
                    .take(DATASET_RESULTS_PER_QUERY)
                    .map(|r| r.url),
            );
        }
    }
    Ok(Some(add_dataset_items(ctx, id, urls, 0).await?))
}

/// Queues `urls` at `depth`, deduped by URL normalization, at most [`DATASET_PER_HOST`] items
/// per host and `max_fetches` in all (the store enforces that). Counts come from the stored
/// items, so the per-host cap holds across restarts. True when `max_fetches` cut candidates.
async fn add_dataset_items(
    ctx: &Ctx,
    id: &str,
    urls: Vec<Url>,
    depth: u8,
) -> Result<bool, JobsError> {
    let id = id.to_owned();
    ctx.engine
        .with_store(move |s| {
            let mut seen: HashSet<String> = HashSet::new();
            let mut per_host: HashMap<String, usize> = HashMap::new();
            {
                let mut stmt = s
                    .conn()
                    .prepare("SELECT url FROM job_items WHERE job_id = ?1")?;
                let rows = stmt.query_map([&id], |r| r.get::<_, String>(0))?;
                for url in rows {
                    let url = url?;
                    if let Ok(u) = Url::parse(&url) {
                        *per_host.entry(host_bucket(&u)).or_insert(0) += 1;
                    }
                    seen.insert(url);
                }
            }
            let mut items: Vec<(Url, u8)> = Vec::new();
            for url in urls {
                let Ok(url) = canonicalize(url.as_str()) else {
                    continue;
                };
                if !matches!(url.scheme(), "http" | "https") || has_credentials(&url) {
                    continue;
                }
                let count = per_host.entry(host_bucket(&url)).or_insert(0);
                if *count >= DATASET_PER_HOST || !seen.insert(url.as_str().to_owned()) {
                    continue;
                }
                *count += 1;
                items.push((url, depth));
            }
            if items.is_empty() {
                return Ok(false);
            }
            let added = s.add_job_items(&id, &items)?;
            Ok((added as usize) < items.len())
        })
        .await
        .map_err(JobsError::from)
}

/// The per-host bucket of the dataset cap: `www.example.com` and `example.com` share one.
fn host_bucket(url: &Url) -> String {
    let key = host_key(url);
    key.strip_prefix("www.").map(str::to_owned).unwrap_or(key)
}

/// Maps a stored dataset `error` back to its stop reason.
fn stop_reason(error: &str) -> Option<&'static str> {
    [STOP_MAX_ROWS, STOP_MAX_SECONDS, STOP_MAX_FETCHES, CAP_ERROR]
        .into_iter()
        .find(|r| *r == error)
}

/// Records a dataset's first stop reason, in memory and in the job's `error` (non-final
/// status updates keep it), so a restarted job reports the same reason. Later reasons never
/// replace it.
async fn note_stop(
    ctx: &Ctx,
    id: &str,
    stopped: &mut Option<&'static str>,
    reason: &'static str,
) -> Result<(), JobsError> {
    if stopped.is_some() {
        return Ok(());
    }
    *stopped = Some(reason);
    let id = id.to_owned();
    ctx.engine
        .with_store(move |s| {
            s.conn().execute(
                "UPDATE jobs SET error = ?2
                 WHERE id = ?1 AND error IS NULL AND status IN ('queued', 'running')",
                rusqlite::params![id, reason],
            )?;
            Ok(())
        })
        .await?;
    Ok(())
}

/// Skips a dataset's pending depth-0 pages once `max_rows` keys are found: they could only add
/// rows. Depth-1 pages stay queued to fill the kept rows.
async fn skip_pending_depth0(ctx: &Ctx, id: &str, emitter: &mut Emitter) -> Result<(), JobsError> {
    let want = id.to_owned();
    let seqs: Vec<i64> = ctx
        .engine
        .with_store(move |s| {
            let mut stmt = s.conn().prepare(
                "SELECT seq FROM job_items WHERE job_id = ?1 AND status = 'pending' AND depth = 0",
            )?;
            let seqs = stmt
                .query_map([&want], |r| r.get(0))?
                .collect::<Result<Vec<i64>, _>>()?;
            Ok(seqs)
        })
        .await?;
    for seq in seqs {
        ctx.finish(
            id,
            seq,
            ItemStatus::Skipped,
            None,
            Some(STOP_MAX_ROWS.into()),
        )
        .await?;
        emitter.resolve(seq, None);
    }
    Ok(())
}

/// When a dataset job first ran: the `started_at` its stored request carries, else now, which
/// is then written there. Time queued before the first run does not count toward `max_seconds`.
/// shortcut: downtime between a stop and a restart still counts (wall time since the first
/// run); track run time per job if that matters. The key rides in `jobs.request` to avoid a
/// schema change; `DatasetSpec` ignores it when the request is read back.
async fn dataset_started_at(ctx: &Ctx, row: &JobRow) -> Result<i64, JobsError> {
    if let Some(at) = row.request.get(STARTED_AT).and_then(Value::as_i64) {
        return Ok(at);
    }
    let (id, now) = (row.id.clone(), ctx.engine.clock.now());
    ctx.engine
        .with_store(move |s| {
            s.conn().execute(
                "UPDATE jobs SET request = json_set(request, '$.started_at', ?2)
                 WHERE id = ?1 AND json_extract(request, '$.started_at') IS NULL",
                rusqlite::params![id, now],
            )?;
            Ok(())
        })
        .await?;
    Ok(now)
}

/// A dataset's limits now: whether `max_rows` keys are found, and the hard stop (time, or
/// fetches used up with pages still pending) that skips every pending page. Derived from
/// stored state, so a restarted job sees the same limits.
fn dataset_limits(
    spec: &DatasetSpec,
    row: &JobRow,
    keys: usize,
    elapsed: i64,
) -> (bool, Option<&'static str>) {
    let max_rows = spec.max_rows.unwrap_or(DEFAULT_MAX_ROWS) as usize;
    let max_seconds = spec.max_seconds.unwrap_or(DEFAULT_MAX_SECONDS);
    let max_fetches = spec.max_fetches.unwrap_or(DEFAULT_MAX_FETCHES);
    let hard = if u64::try_from(elapsed).unwrap_or(0) >= max_seconds {
        Some(STOP_MAX_SECONDS)
    } else if row.counts.done + row.counts.failed >= max_fetches && row.counts.pending > 0 {
        Some(STOP_MAX_FETCHES)
    } else {
        None
    };
    (keys >= max_rows, hard)
}

/// Normalized keys of `rows`.
fn page_keys<'a>(rows: &'a [RowCandidate], key: &'a str) -> impl Iterator<Item = String> + 'a {
    rows.iter()
        .filter_map(move |r| r.values.get(key).and_then(normalize_key))
}

/// Loads the finished items a restarted job may still owe webhook events for.
async fn preload(ctx: &Ctx, id: &str, emitter: &mut Emitter) -> Result<(), JobsError> {
    let mut skip = 0u64;
    loop {
        let page = ctx.engine.job_done_results(id, skip, 100, 10 << 20).await?;
        skip += page.items.len() as u64;
        for item in page.items {
            emitter.resolve(item.seq, item.result);
        }
        if page.next_skip.is_none() {
            break;
        }
    }
    for item in ctx.engine.job_errors(id, &Caller::local()).await? {
        emitter.resolve(item.seq, None);
    }
    Ok(())
}

/// Cancel: stop the running items and mark them skipped so the counts settle.
async fn drop_inflight(
    ctx: &Ctx,
    id: &str,
    inflight: &mut JoinSet<Outcome>,
    progress: &mut Progress,
) -> Result<(), JobsError> {
    inflight.abort_all();
    while inflight.join_next().await.is_some() {}
    let waiting: Vec<i64> = progress.delayed.drain().map(|(seq, _)| seq).collect();
    for seq in waiting {
        ctx.finish(id, seq, ItemStatus::Skipped, None, Some("cancelled".into()))
            .await?;
    }
    for (_, seq) in progress.leased.drain() {
        ctx.finish(id, seq, ItemStatus::Skipped, None, Some("cancelled".into()))
            .await?;
    }
    Ok(())
}

async fn skip_pending(
    ctx: &Ctx,
    id: &str,
    emitter: &mut Emitter,
    reason: &str,
) -> Result<(), JobsError> {
    loop {
        let want = id.to_owned();
        let items = ctx
            .engine
            .with_store(move |s| s.next_job_items(&want, 100))
            .await?;
        if items.is_empty() {
            return Ok(());
        }
        for item in items {
            ctx.finish(id, item.seq, ItemStatus::Skipped, None, Some(reason.into()))
                .await?;
            emitter.resolve(item.seq, None);
        }
    }
}

struct Outcome {
    seq: i64,
    depth: u8,
    res: Res,
}

enum Res {
    Done {
        doc: Value,
        links: Vec<Url>,
        url: Url,
    },
    Failed(String),
    Skipped(String),
    /// Never started; the lease goes back to pending.
    Requeue,
    /// Every browser session was taken: back to pending after a pause, up to [`BUSY_ATTEMPTS`].
    Busy,
    /// A transient fetch failure: the item leaves its lease, host turn and slot at once and
    /// goes back to the queue at a later time (`Progress::delayed`). Carries the failure.
    Retry(StatusInfo, String),
}

/// Records one finished item, enforces the result cap and enqueues crawl links.
async fn apply(
    ctx: &Ctx,
    id: &str,
    plan: &Plan,
    p: &mut Progress,
    o: Outcome,
) -> Result<bool, JobsError> {
    match o.res {
        Res::Done { doc, links, url } => {
            let size = serde_json::to_string(&doc).map_or(0, |t| t.len() as u64);
            if p.used.saturating_add(size) > RESULT_CAP
                || ctx.engine.job_bytes_used().await?.saturating_add(size)
                    > ctx.engine.job_bytes_cap()
            {
                p.cap_hit = true;
                ctx.finish(id, o.seq, ItemStatus::Skipped, None, Some(CAP_ERROR.into()))
                    .await?;
                p.emitter.resolve(o.seq, None);
                return Ok(false);
            }
            // The links go in before the page is marked done: a crash in between then costs a
            // re-run of this page, not its whole subtree (re-adding a link is harmless).
            if let Plan::Crawl { spec, scope } = plan
                && o.depth < spec.max_depth
                && spec.sitemap != SitemapMode::Only
            {
                let next = o.depth + 1;
                let found: Vec<(Url, u8)> = links
                    .iter()
                    .take(MAX_LINKS_PER_PAGE)
                    .filter_map(|l| scope.admit(l))
                    .map(|u| (u, next))
                    .collect();
                if !found.is_empty() {
                    let id = id.to_owned();
                    ctx.engine
                        .with_store(move |s| s.add_job_items(&id, &found))
                        .await?;
                }
            }
            if let Plan::Dataset(d) = plan {
                // `page_rows` already kept only links on the page's own (final) host.
                if o.depth == 0
                    && d.spec.follow_links
                    && p.halt.is_none()
                    && !p.rows_full
                    && !links.is_empty()
                {
                    let links = links.into_iter().take(MAX_LIST_LINKS).collect();
                    if add_dataset_items(ctx, id, links, 1).await? {
                        note_stop(ctx, id, &mut p.stopped, STOP_MAX_FETCHES).await?;
                    }
                }
                if !p.rows_full {
                    let found = doc
                        .get("rows")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|r| r.get("values")?.get(&d.spec.key).and_then(normalize_key));
                    p.keys.extend(found);
                }
            }
            if let Some(hook) = &ctx.step_hook
                && hook(&url)
            {
                ctx.crashed
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .insert(id.to_owned());
                return Ok(true);
            }
            p.used += size;
            let kept = p.emitter.queue.is_some().then(|| doc.clone());
            ctx.finish(id, o.seq, ItemStatus::Done, Some(doc), None)
                .await?;
            p.emitter.resolve(o.seq, kept);
        }
        Res::Failed(message) => {
            ctx.finish(id, o.seq, ItemStatus::Failed, None, Some(message))
                .await?;
            p.emitter.resolve(o.seq, None);
        }
        Res::Skipped(message) => {
            ctx.finish(id, o.seq, ItemStatus::Skipped, None, Some(message))
                .await?;
            p.emitter.resolve(o.seq, None);
        }
        Res::Busy if p.busy_attempts(o.seq) >= BUSY_ATTEMPTS => {
            ctx.finish(id, o.seq, ItemStatus::Failed, None, Some(BUSY_ERROR.into()))
                .await?;
            p.emitter.resolve(o.seq, None);
        }
        Res::Retry(info, why) => {
            let now = ctx.engine.clock.now_ms();
            let (tries, first) = p.retries.entry(o.seq).or_insert((0, now));
            *tries += 1;
            let policy = item_retry();
            let spent = u64::try_from(now.saturating_sub(*first)).unwrap_or(0);
            let remaining = policy.deadline.saturating_sub(Duration::from_millis(spent));
            let wait = policy.delay(
                *tries,
                info.retry_after(),
                remaining,
                crate::retry::jitter(),
            );
            if let Some(wait) = wait {
                let wait = i64::try_from(wait.as_millis()).unwrap_or(i64::MAX);
                p.delayed.insert(o.seq, now.saturating_add(wait));
            } else {
                // Out of tries or time (a Retry-After longer than the window): the item
                // fails and keeps the server's advice.
                let mut message = format!("{}: {why}", info.status.as_str());
                if let Some(secs) = info.retry_after_secs {
                    message.push_str(&format!(" (retry after {secs} s)"));
                }
                ctx.finish(id, o.seq, ItemStatus::Failed, None, Some(message))
                    .await?;
                p.emitter.resolve(o.seq, None);
            }
        }
        Res::Requeue | Res::Busy => {
            let (id, seq) = (id.to_owned(), o.seq);
            ctx.engine
                .with_store(move |s| set_items(s, &id, Some(seq), "running", "pending", None))
                .await?;
        }
    }
    Ok(false)
}

/// A job that finished in an earlier process before its closing event was delivered: send the
/// page events the target has not seen, then the closing event, under their usual numbers.
/// A job failed without that event (internal error, expiry) gets it here too.
async fn replay_final(ctx: &Ctx, row: &JobRow) -> Result<(), JobsError> {
    let event = match row.status {
        JobStatus::Completed => WebhookEvent::Completed,
        JobStatus::Failed => WebhookEvent::Failed,
        _ => return Ok(()),
    };
    let mut emitter = Emitter {
        queue: webhook_queue(ctx, row),
        next: row.webhook_seq.max(0),
        held: BTreeMap::new(),
    };
    if emitter.queue.is_none() {
        return Ok(());
    }
    preload(ctx, &row.id, &mut emitter).await?;
    if !emitter.held.is_empty() {
        // A page event did not fit the queue; the closing event must not outrun it. The next
        // start resumes from the last delivered number.
        return Ok(());
    }
    emitter.send(i64::from(row.max_items) + 1, event, row.error.clone());
    Ok(())
}

/// Every item is finished: set the final status and send the closing webhook event.
async fn complete(ctx: &Ctx, row: &JobRow, p: &mut Progress) -> Result<(), JobsError> {
    let Some(now) = ctx.engine.job(&row.id, &Caller::local()).await? else {
        return Ok(());
    };
    if is_final(now.status) {
        return Ok(());
    }
    // A dataset that stopped early still completes; the reason is its `error`.
    let ok = now.counts.done > 0 || p.stopped.is_some_and(|r| r != CAP_ERROR);
    let error = if let Some(reason) = p.stopped {
        Some(reason.to_owned())
    } else if p.cap_hit {
        Some(CAP_ERROR.to_owned())
    } else if ok {
        None
    } else {
        Some("nothing was scraped".to_owned())
    };
    let event = if ok {
        WebhookEvent::Completed
    } else {
        WebhookEvent::Failed
    };
    if p.emitter.held.is_empty() {
        p.emitter
            .send(i64::from(row.max_items) + 1, event, error.clone());
    }
    let status = if ok {
        JobStatus::Completed
    } else {
        JobStatus::Failed
    };
    ctx.set_status(&row.id, status, error).await
}

/// Moves a job's items between statuses (`seq` limits it to one item); used where the store has
/// no operation for it.
fn set_items(
    s: &mut Store,
    id: &str,
    seq: Option<i64>,
    from: &str,
    to: &str,
    error: Option<&str>,
) -> Result<(), StoreError> {
    s.conn().execute(
        "UPDATE job_items SET status = ?4, error = COALESCE(?5, error)
         WHERE job_id = ?1 AND status = ?3 AND (?2 IS NULL OR seq = ?2)",
        rusqlite::params![id, seq, from, to, error],
    )?;
    Ok(())
}

/// One item, start to finish. Never returns an error: failures are the item's result.
async fn process(ctx: Arc<Ctx>, plan: Arc<Plan>, item: JobItem) -> Outcome {
    let res = run_item(&ctx, &plan, &item).await;
    if matches!(res, Res::Busy) {
        // The host turn and slot are free again; only this task waits.
        tokio::select! {
            () = ctx.shutdown.cancelled() => {}
            () = tokio::time::sleep(ctx.busy_backoff) => {}
        }
    }
    Outcome {
        seq: item.seq,
        depth: item.depth,
        res,
    }
}

/// What an item holds once it may go ahead.
enum Ready {
    Skip(String),
    Go {
        host: HostPermit,
        slot: tokio::sync::OwnedSemaphorePermit,
        delay: Duration,
    },
}

/// Robots, the host's turn and a slot. Waiting here is queueing, not work.
async fn wait_turn(ctx: &Ctx, plan: &Plan, item: &JobItem) -> Ready {
    let engine = &ctx.engine;
    let policy = engine.robots.policy(&engine.fetcher, &item.url).await;
    if plan.is_crawl() && !policy.allowed {
        return Ready::Skip("robots.txt".into());
    }
    let extra = match plan {
        Plan::Crawl { spec, .. } => Duration::from_millis(spec.delay_ms).min(MAX_CRAWL_DELAY),
        _ => Duration::ZERO,
    };
    let delay = host_delay(engine.config.crawl.per_host_delay_ms, policy.crawl_delay).max(extra);
    let host = ctx.hosts.acquire(host_key(&item.url), item.seq).await;
    match Arc::clone(&ctx.slots).acquire_owned().await {
        Ok(slot) => Ready::Go { host, slot, delay },
        Err(_) => Ready::Skip("shutting down".into()),
    }
}

async fn run_item(ctx: &Ctx, plan: &Plan, item: &JobItem) -> Res {
    if let Some(hook) = &ctx.hook {
        hook(&item.url);
    }
    let ready = match tokio::time::timeout(GATE_WAIT_MAX, wait_turn(ctx, plan, item)).await {
        Ok(ready) => ready,
        Err(_) => return Res::Requeue,
    };
    let (_host, _slot) = match ready {
        Ready::Skip(why) => return Res::Skipped(why),
        Ready::Go { host, slot, delay } => {
            host.started(delay);
            (host, slot)
        }
    };
    let engine = &ctx.engine;
    let work = async {
        match plan {
            Plan::Crawl { spec, .. } => scrape_item(engine, &item.url, &spec.scrape).await,
            Plan::Batch(spec) => scrape_item(engine, &item.url, &spec.scrape).await,
            Plan::Extract(req) => extract_item(engine, &item.url, req).await,
            Plan::Dataset(d) => dataset_item(engine, &item.url, d).await,
        }
    };
    let deadline = Instant::now() + ctx.item_timeout;
    match crate::status::within(Some(deadline), work).await {
        Some(res) => res,
        None => Res::Failed("timed out".into()),
    }
}

/// One try, no sleeping: a transient failure is handed back as [`Res::Retry`] and the runner
/// reschedules the item without holding anything.
fn failed_or_retry(e: &EngineError) -> Res {
    let transient = matches!(e, EngineError::Fetch(f) if crate::retry::is_transient(f));
    if transient {
        Res::Retry(crate::status::status_of_error(e), e.public_message())
    } else {
        Res::Failed(e.public_message())
    }
}

async fn scrape_item(engine: &Engine, url: &Url, opts: &ScrapeOptions) -> Res {
    match engine.scrape_once(url.as_str(), opts).await {
        Ok(mut out) => {
            let links = std::mem::take(&mut out.links);
            let doc = document(&out, &opts.formats, &links);
            Res::Done {
                doc,
                links,
                url: url.clone(),
            }
        }
        Err(e) if e.is_browser_busy() => Res::Busy,
        Err(e) => failed_or_retry(&e),
    }
}

async fn extract_item(engine: &Engine, url: &Url, req: &ExtractRequest) -> Res {
    let schema = match req.schema.as_ref().map(ExtractSchema::parse).transpose() {
        Ok(schema) => schema,
        Err(_) => return Res::Failed("invalid schema".into()),
    };
    let page = engine
        .extract_page(url.as_str(), schema.as_ref(), req)
        .await;
    if page.browser_busy {
        return Res::Busy;
    }
    if let Some(error) = page.error.as_deref() {
        return Res::Failed(error.chars().take(300).collect());
    }
    match serde_json::to_value(&page) {
        Ok(doc) => Res::Done {
            doc,
            links: Vec::new(),
            url: url.clone(),
        },
        Err(_) => Res::Failed("internal error".into()),
    }
}

/// One dataset page: its list rows, or else the page itself as one entity. The result is a
/// [`PageRows`]; links are returned only for list pages.
async fn dataset_item(engine: &Engine, url: &Url, d: &DatasetPlan) -> Res {
    let opts = ScrapeOptions {
        formats: Formats {
            raw_html: true,
            ..Formats::default()
        },
        render: d.spec.render,
        index: d.req.index,
        ..ScrapeOptions::default()
    };
    let out = match engine.scrape_once(url.as_str(), &opts).await {
        Ok(out) => out,
        Err(e) if e.is_browser_busy() => return Res::Busy,
        Err(e) => return failed_or_retry(&e),
    };
    let base = &out.final_url;
    let html = out.raw_html.as_deref().unwrap_or_default();
    let mut page = page_rows(html, base, &d.schema, &d.spec.key).unwrap_or_else(|| PageRows {
        url: base.clone(),
        list_page: false,
        rows: Vec::new(),
        links: Vec::new(),
    });
    if page.rows.is_empty() {
        let ex = engine
            .extract_from_html(base, html, &out.markdown, Some(&d.schema), &d.req)
            .await;
        if let Some(error) = ex.error.as_deref() {
            return Res::Failed(error.chars().take(300).collect());
        }
        page.rows.push(row_candidate(ex));
    }
    let links = if page.list_page {
        page.links.clone()
    } else {
        Vec::new()
    };
    match serde_json::to_value(&page) {
        Ok(doc) => Res::Done {
            doc,
            links,
            url: url.clone(),
        },
        Err(_) => Res::Failed("internal error".into()),
    }
}

/// A Firecrawl-shaped document with the requested formats.
fn document(out: &ScrapeOutput, formats: &Formats, links: &[Url]) -> Value {
    let mut doc = Map::new();
    if formats.markdown {
        doc.insert("markdown".into(), json!(out.markdown));
    }
    if formats.html
        && let Some(html) = &out.html
    {
        doc.insert("html".into(), json!(html));
    }
    if formats.raw_html
        && let Some(raw) = &out.raw_html
    {
        doc.insert("rawHtml".into(), json!(raw));
    }
    if formats.links {
        doc.insert(
            "links".into(),
            json!(links.iter().map(Url::as_str).collect::<Vec<_>>()),
        );
    }
    let (shot, actions) = out.screenshot_and_actions(formats.screenshot.is_some());
    if let Some(shot) = shot {
        doc.insert("screenshot".into(), json!(shot));
    }
    if let Some(actions) = actions {
        doc.insert("actions".into(), actions);
    }
    let mut meta = Map::new();
    meta.insert("title".into(), json!(out.title));
    if let Some(d) = &out.description {
        meta.insert("description".into(), json!(d));
    }
    if let Some(l) = &out.language {
        meta.insert("language".into(), json!(l));
    }
    meta.insert("sourceURL".into(), json!(out.url.as_str()));
    meta.insert("url".into(), json!(out.final_url.as_str()));
    meta.insert("statusCode".into(), json!(out.status));
    meta.insert("contentType".into(), json!(out.content_type));
    doc.insert("metadata".into(), Value::Object(meta));
    if !out.notices.is_empty() {
        doc.insert(
            "warning".into(),
            json!(
                out.notices
                    .iter()
                    .map(|n| crate::engine::public_notice(n))
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        );
    }
    Value::Object(doc)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scrape::test_output;

    fn sqlite_error(code: i32) -> EngineError {
        EngineError::Store(StoreError::Database(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(code),
            None,
        )))
    }

    #[tokio::test]
    async fn shutdown_interrupt_retries_busy_and_locked_writes_then_succeeds() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        interrupt_with_retries(
            "job-1",
            || {
                let seen = Arc::clone(&seen);
                async move {
                    match seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) {
                        0 => Err(sqlite_error(rusqlite::ffi::SQLITE_BUSY)),
                        1 => Err(sqlite_error(rusqlite::ffi::SQLITE_LOCKED)),
                        _ => Ok(true),
                    }
                }
            },
            Duration::from_millis(1),
        )
        .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn shutdown_interrupt_gives_up_with_a_warning_after_busy_retries() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        interrupt_with_retries(
            "job-2",
            || {
                let seen = Arc::clone(&seen);
                async move {
                    seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Err(sqlite_error(rusqlite::ffi::SQLITE_BUSY))
                }
            },
            Duration::from_millis(1),
        )
        .await;
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            INTERRUPT_RETRIES as usize + 1
        );
    }

    #[tokio::test]
    async fn shutdown_interrupt_does_not_retry_other_store_errors() {
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        interrupt_with_retries(
            "job-3",
            || {
                let seen = Arc::clone(&seen);
                async move {
                    seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Err(sqlite_error(rusqlite::ffi::SQLITE_IOERR))
                }
            },
            Duration::from_millis(1),
        )
        .await;
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn document_maps_screenshots_like_a_sync_scrape() {
        let out = test_output(2, 0);
        let formats = Formats {
            screenshot: Some(Default::default()),
            ..Formats::default()
        };
        let doc = document(&out, &formats, &[]);
        // The format's own capture is the last one; the first belongs to the actions.
        assert_eq!(doc["screenshot"], "data:image/jpeg;base64,AQ==");
        assert_eq!(
            doc["actions"]["screenshots"],
            json!(["data:image/jpeg;base64,AA=="])
        );
        let doc = document(&out, &Formats::default(), &[]);
        assert!(doc.get("screenshot").is_none());
        assert_eq!(doc["actions"]["screenshots"].as_array().unwrap().len(), 2);
    }
}
