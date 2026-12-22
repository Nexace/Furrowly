//! The engine: hybrid search, robots-aware fetching, agent-fed indexing and index management.

use std::collections::{HashMap, HashSet};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, RwLock};
use std::time::{Duration, Instant};

use chrono::DateTime;
use futures_util::future::join_all;
use rusqlite::{OptionalExtension, params};
use serde::Serialize;

use crate::browser::proxy::EgressPolicy;
use crate::browser::{BrowserError, BrowserManager};
use crate::budget::utc_day;
use crate::chunk::chunk;
use crate::config::{Config, ConfigError, ProviderConfig, SEMANTIC_GATE_PASSED};
use crate::crawler::{CrawlDeps, CrawlReport, Crawler, RunMode, worker_isolation};
use crate::docs::{DocsEndpoints, DocsError};
use crate::evict::EvictPolicy;
use crate::extract::{Extracted, ShapeError};
use crate::feedback::{HistoryEntry, Vote, apply_feedback};
use crate::fetch::{Body, FetchError, FetchLimits, FetchOptions, FetchOutcome, Fetcher, RawPage};
use crate::filters::{self, FilterError, SearchFilters, category_boost, post_filter_web};
use crate::frontier::{
    ApprovedDomain, Candidate, DomainError, EnqueueResult, FrontierCaps, FrontierStats, QueuedUrl,
    SkipReason,
};
use crate::governor::{FixedPower, PowerProbe, PowerState, should_pause};
use crate::graph::Related;
use crate::imports::github::fetch_github_stars;
use crate::imports::raindrop_api::fetch_raindrop;
use crate::imports::{ImportError, ImportItem, ImportKind};
use crate::local::{self, LocalFilter, PassageHit};
use crate::merge::{Origin, SearchResult, rrf_fuse_local, rrf_merge};
use crate::models::{ModelState, model_state, models_dir};
use crate::observability::{self, Counters, CountersSnapshot};
use crate::pack::PackError;
use crate::poller::FeedKind;
use crate::prefs::{Prefs, RuleAction, Topic, apply_ranking_boosted};
use crate::provider::specialist::{self, SourceName, Specialist, for_category, interleave};
use crate::provider::{BreakerState, Provider, ProviderChain, ProviderError};
use crate::quality::{HtmlSignals, Unusable, Verdict, assess};
use crate::rerank::proto::MAX_DOCS;
use crate::rerank::{Reranker, RerankerSpec, RerankerState, RerankerStatus};
use crate::robots::RobotsCache;
use crate::schedule::{Clock, SystemClock, priority};
use crate::scrape::{RenderMode, ScrapeOptions};
use crate::secrets::{SecretsError, load_secrets, secrets_path};
use crate::semantic::codec::{DocFilter, VectorState, pack};
use crate::semantic::embed::{Embedder, EmbedderSpec, SemanticError, passages_for_embedding};
use crate::settings::{SettingsError, SettingsPatch, normalize_domain};
use crate::snapshots::{
    ChangedDoc, PageDiff, SnapshotInfo, changed_since, diff_since, list_snapshots, record_snapshot,
};
use crate::store::{
    Change, ClearScope, ContentKind, DocRecord, DocSource, EvictionReport, FetchMeta, IndexStatus,
    NewDocument, Store, StoreError, VectorStatus, compact_fts,
};
use crate::urlnorm::{Url, UrlError, canonicalize, host_key};
use crate::urlpolicy::{
    has_credentials, host_in_domain, is_crawlable, is_private_ip_host, redact_input,
};
use crate::worker::{Isolation, Job, JobOutput, WorkerError, WorkerPool};

/// One week, the refresh interval of a page indexed on request.
const WEEK_SECS: i64 = 604_800;
/// Largest page of any listing the engine returns.
const MAX_LIST: usize = 1_000;
/// Items imported per store lock, so searches are not stalled by a huge import.
const IMPORT_BATCH: usize = 500;
/// Documents deleted per store lock by `forget`.
const FORGET_BATCH: usize = 200;
/// Documents read per page by `export` (bounds memory).
const EXPORT_PAGE: i64 = 50;
/// Skip reason when a redirect leads somewhere that must not be stored.
pub(crate) const REDIRECT_REFUSED: &str = "redirected to a URL that cannot be indexed";
const GITHUB_API: &str = "https://api.github.com";
const RAINDROP_API: &str = "https://api.raindrop.io";

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error("config error: {0}")]
    Config(#[from] ConfigError),
    #[error("store error: {0}")]
    Store(#[from] StoreError),
    #[error("fetch error: {0}")]
    Fetch(#[from] FetchError),
    #[error("{0}")]
    Url(#[from] UrlError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("background task failed: {0}")]
    Join(String),
    #[error("store lock poisoned")]
    Poisoned,
    #[error("worker error: {0}")]
    Worker(#[from] WorkerError),
    #[error("semantic search: {0}")]
    Semantic(#[from] SemanticError),
    #[error("credentials error: {0}")]
    Secrets(#[from] SecretsError),
    #[error("import error: {0}")]
    Import(#[from] ImportError),
    #[error("domain error: {0}")]
    Domain(#[from] DomainError),
    #[error("docs error: {0}")]
    Docs(#[from] DocsError),
    #[error("pack error: {0}")]
    Pack(#[from] PackError),
    #[error("browser history import is disabled (set imports.allow_history = true)")]
    HistoryDisabled,
    #[error("settings error: {0}")]
    Settings(#[from] SettingsError),
    #[error("invalid filter: {0}")]
    InvalidFilter(#[from] FilterError),
    #[error("unsupported: {0}")]
    Unsupported(String),
    /// The URL may not be indexed (credentials, not crawlable); the message never echoes it.
    #[error("refused: {0}")]
    Refused(String),
    /// The text is exactly the browser's, so a missing browser reads the same everywhere.
    #[error("{0}")]
    Browser(#[from] BrowserError),
    #[error("{0}")]
    Shape(#[from] ShapeError),
    /// A bad schema or selector, too many URLs, or nothing to extract with.
    #[error("extract: {0}")]
    Extract(String),
    /// A request argument the caller must fix (an empty research query).
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// A per-key quota is used up (the message is safe to show a remote caller).
    #[error("{0}")]
    LimitReached(String),
    /// The caller cancelled the request.
    #[error("cancelled")]
    Cancelled,
    /// The page arrived but is empty, a soft 404, a login wall or a bot check: never stored or
    /// returned as a success.
    #[error("{}", .0.message())]
    Unusable(crate::quality::Unusable),
}

impl EngineError {
    /// Every browser session was taken: worth retrying later, not a failure of the page.
    pub fn is_browser_busy(&self) -> bool {
        matches!(
            self,
            EngineError::Browser(crate::browser::BrowserError::LimitReached(
                "browser sessions" | "sessions"
            ))
        )
    }

    /// The only text of an error that may leave the process (MCP, HTTP, job items, any
    /// `Ok` response that carries an error string). The `Display` form can carry local
    /// paths and OS text from the store, filesystem, workers, browser launch and
    /// credentials; this keeps what a caller can act on, one line, at most 300 chars.
    pub fn public_message(&self) -> String {
        use crate::browser::BrowserError as B;
        let message = match self {
            EngineError::Fetch(error) => format!("fetch error: {}", error.public_message()),
            EngineError::Url(_)
            | EngineError::Refused(_)
            | EngineError::Unsupported(_)
            | EngineError::InvalidFilter(_)
            | EngineError::Domain(_)
            | EngineError::Docs(_)
            | EngineError::Settings(
                SettingsError::InvalidBudget(_)
                | SettingsError::MissingKey(_)
                | SettingsError::InvalidDomain(_)
                | SettingsError::SemanticGate
                | SettingsError::ModelNotInstalled(_)
                | SettingsError::WorkerMissing,
            )
            | EngineError::Shape(_)
            | EngineError::Extract(_)
            | EngineError::InvalidInput(_)
            | EngineError::Semantic(
                SemanticError::Disabled
                | SemanticError::NotInstalled(_)
                | SemanticError::WorkerMissing(_)
                | SemanticError::Timeout,
            )
            | EngineError::LimitReached(_)
            | EngineError::Cancelled
            | EngineError::Unusable(_)
            | EngineError::HistoryDisabled => self.to_string(),
            EngineError::Semantic(SemanticError::Off(_)) => {
                "semantic search turned off for this process after repeated worker failures"
                    .to_owned()
            }
            // A worker's stderr can carry local paths.
            EngineError::Semantic(_) => "the embedding worker failed".to_owned(),
            // Launch and protocol messages can carry local paths and OS text.
            EngineError::Browser(B::Launch(_) | B::Cdp(_)) => {
                "the browser could not be driven".to_owned()
            }
            // The URL may carry credentials, so it is not echoed.
            EngineError::Settings(SettingsError::InvalidUrl(_)) => {
                "provider URL must be http or https".to_owned()
            }
            // A blocked navigation quotes the (possibly page-chosen) URL.
            EngineError::Browser(B::Blocked(_)) => redact_urls(&self.to_string()),
            EngineError::Browser(B::NamedProfileDevToolsRefused) => {
                B::NamedProfileDevToolsRefused.to_string()
            }
            EngineError::Browser(_) => self.to_string(),
            EngineError::Worker(_) => "the page content could not be processed".to_owned(),
            // The I/O, store and exists variants carry local paths and OS messages.
            EngineError::Pack(PackError::Io(_) | PackError::Exists(_)) => {
                "internal error".to_owned()
            }
            EngineError::Pack(PackError::Store(_)) => "index storage error".to_owned(),
            EngineError::Pack(_) => self.to_string(),
            EngineError::Store(StoreError::Upgrading) => {
                "the index is locked, possibly being upgraded by another process; try again in a moment".to_owned()
            }
            EngineError::Store(_) | EngineError::Poisoned => "index storage error".to_owned(),
            EngineError::Config(_)
            | EngineError::Io(_)
            | EngineError::Join(_)
            | EngineError::Secrets(_)
            | EngineError::Import(_) => "internal error".to_owned(),
        };
        message
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(300)
            .collect()
    }

    /// [`EngineError::public_message`] as a caller that is `remote` may read it
    /// ([`public_text_for`]).
    pub fn public_message_for(&self, remote: bool) -> String {
        public_text_for(remote, self.public_message())
    }
}

/// What a refusal for an excluded domain says to the owner; engine, fetch and index-skip texts
/// carry it.
pub const EXCLUDED_TEXT: &str = "excluded domain";
/// What a refusal for a host under a block rule says to the owner (`map_site`); a remote
/// caller reads [`REMOTE_POLICY_REFUSAL`] instead, as for an exclusion.
pub const BLOCKED_TEXT: &str = "the domain is blocked by a domain rule";
/// The text a remote (team key) caller reads instead of any text that names the exclusion
/// list: the list is the owner's private browsing exclusions, and a key must not be able to
/// probe which hosts are on it.
pub const REMOTE_POLICY_REFUSAL: &str = "the URL is refused by this server's policy";

/// `message` as `remote` may read it: unchanged for the owner, the generic policy refusal for
/// a remote caller when it names the exclusion list. The one mapping every route that shows
/// an error to a team key uses.
pub fn public_text_for(remote: bool, message: String) -> String {
    if remote && (message.contains(EXCLUDED_TEXT) || message.contains(BLOCKED_TEXT)) {
        REMOTE_POLICY_REFUSAL.to_owned()
    } else {
        message
    }
}

/// Replaces every whitespace-separated word holding `://` with `[url]`, so text that quotes
/// a page-chosen URL (and its host, path and query) can leave the process.
pub fn redact_urls(text: &str) -> String {
    text.split(' ')
        .map(|word| if word.contains("://") { "[url]" } else { word })
        .collect::<Vec<_>>()
        .join(" ")
}

/// A scrape notice made safe to leave the process: a blocked-request notice quotes a page-chosen
/// URL, so it becomes fixed text; any other URL is redacted.
pub fn public_notice(notice: &str) -> String {
    if notice.starts_with("blocked request to ") {
        "the page made a request that was blocked".to_owned()
    } else {
        redact_urls(notice)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Hybrid,
    Live,
    Local,
    /// The local index only, like [`Mode::Local`]; never makes a network call.
    Offline,
}

#[derive(Debug, Serialize)]
pub struct SearchResponse {
    pub results: Vec<SearchResult>,
    pub notices: Vec<String>,
    /// Live search ran and every provider failed with a network error.
    pub offline: bool,
    pub coverage: Coverage,
    /// A provider failed, or the answer came from a fallback or from the index alone because
    /// the providers failed: the results are not what a healthy search would give. Callers
    /// that compare searches over time (monitors) must not trust a degraded one.
    #[serde(skip)]
    pub degraded: bool,
}

/// How much of the index backs a search. Ages and `stale_results` describe the local results
/// returned; `local_matches` counts the matching documents search could return, so no document
/// on a blocked or excluded host (for every caller); `index_documents` counts every stored
/// document, hidden ones included (a total that says nothing about their text).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize)]
pub struct Coverage {
    pub local_matches: u64,
    pub index_documents: u64,
    pub newest_fetched_at: Option<i64>,
    pub oldest_fetched_at: Option<i64>,
    /// Local results whose `next_refresh_at` has passed.
    pub stale_results: u32,
}

/// Exact text of the notice added when live search failed only on the network.
pub const OFFLINE_NOTICE: &str = "Offline: showing cached results only.";
/// Live or Hybrid search with no provider configured.
pub const NO_PROVIDER_NOTICE: &str = "No search provider configured; showing local results. \
     Configure one under [[providers]] in furrowly.toml (searxng, tavily or brave), or use \
     --mode local.";
/// Live results enqueued by `crawl.discover_from_search`.
const DISCOVER_TOP: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IndexOutcome {
    Indexed,
    Skipped(String),
    Disabled,
}

#[derive(Debug, Serialize)]
pub struct FetchOutput {
    pub url: Url,
    pub title: String,
    pub markdown: String,
    pub fetched_at: i64,
    pub indexed: IndexOutcome,
    /// How the request ended; `stale` when a failed refresh returned the stored copy.
    pub scrape_status: crate::status::ScrapeStatus,
    pub retryable: bool,
    pub stale: bool,
}

/// Everything `Engine::open_with_options` can inject (tests, the CLI and the MCP server).
pub struct EngineOptions {
    pub limits: FetchLimits,
    /// Where untrusted HTML, PDF and Office bytes are parsed.
    pub isolation: Isolation,
    pub power: Arc<dyn PowerProbe>,
    pub clock: Arc<dyn Clock>,
    /// Test-only: parse PDF and Office files in this process when the pool is not isolated. PDF parsers can
    /// overflow the stack on hostile input, so production leaves this off.
    pub allow_in_process_pdf: bool,
    /// Test-only: addresses the browser's egress proxy may reach beyond the public internet.
    /// Production leaves it empty.
    pub egress_policy: EgressPolicy,
}

impl Default for EngineOptions {
    /// Phase 1 behaviour: default limits, in-process parsing, a fixed "plugged in" power state
    /// and the system clock.
    fn default() -> Self {
        EngineOptions {
            limits: FetchLimits::default(),
            isolation: Isolation::InProcess,
            power: Arc::new(FixedPower(PowerState::default())),
            clock: Arc::new(SystemClock),
            allow_in_process_pdf: false,
            egress_policy: EgressPolicy::default(),
        }
    }
}

/// What an import did, by outcome. Items skipped for credentials, blocked domains or any other
/// reason are counted but never stored.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ImportReport {
    pub seen: u32,
    pub enqueued: u32,
    pub duplicates: u32,
    pub skipped_credentials: u32,
    pub skipped_blocked: u32,
    pub skipped_other: u32,
    pub feeds_added: u32,
}

impl ImportReport {
    fn absorb(&mut self, other: &ImportReport) {
        self.enqueued += other.enqueued;
        self.duplicates += other.duplicates;
        self.skipped_credentials += other.skipped_credentials;
        self.skipped_blocked += other.skipped_blocked;
        self.skipped_other += other.skipped_other;
        self.feeds_added += other.feeds_added;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DomainSeed {
    /// Sitemap feeds newly registered (robots.txt `Sitemap:` lines plus `/sitemap.xml`).
    pub sitemaps: u32,
    pub enqueued: u32,
}

#[derive(Debug, Clone)]
pub enum ForgetTarget {
    Url(String),
    /// A domain and its subdomains; `host:port` limits it to that one origin.
    Domain(String),
    /// Every document that came from browser history.
    AllHistory,
    /// Every document with this source.
    Source(DocSource),
}

#[derive(Debug, Serialize)]
pub struct Inspection {
    pub doc: DocRecord,
    pub snapshots: Vec<SnapshotInfo>,
    pub queued: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DomainPage {
    pub url: String,
    pub title: String,
    pub fetched_at: i64,
    pub pinned: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct DomainStats {
    /// `host` or `host:port` when the port is not the scheme default.
    pub host: String,
    pub documents: u64,
    pub bytes: u64,
    pub queued: u64,
    pub approved: bool,
    pub rule: Option<RuleAction>,
    pub last_fetched: Option<i64>,
}

#[derive(Debug, Serialize)]
pub enum Changes {
    Diff(Option<PageDiff>),
    List(Vec<ChangedDoc>),
}

/// Named to stay apart from the Task 2 `CrawlStatus` enum.
#[derive(Debug, Clone, Serialize)]
pub struct CrawlSummary {
    pub frontier: FrontierStats,
    pub bandwidth_today: u64,
    pub daily_cap: u64,
    pub feeds: u64,
    pub snapshots: u64,
    pub pinned: u64,
}

pub struct Engine {
    pub(crate) config: Arc<Config>,
    pub(crate) counters: Arc<Counters>,
    pub(crate) fetcher: Arc<Fetcher>,
    pub(crate) robots: Arc<RobotsCache>,
    pub(crate) store: Arc<Mutex<Store>>,
    /// The settings an update can change while the engine runs.
    live: RwLock<Live>,
    config_path: Option<PathBuf>,
    /// Serializes `update_settings` end to end.
    settings_lock: tokio::sync::Mutex<()>,
    pub(crate) workers: Arc<WorkerPool>,
    pub(crate) power: Arc<dyn PowerProbe>,
    pub(crate) clock: Arc<dyn Clock>,
    allow_in_process_pdf: bool,
    /// The fetcher may reach private addresses (tests), so imports keep them too.
    pub(crate) allow_private: bool,
    secrets_file: PathBuf,
    /// Built once, from the immutable config, the first time a search selects a specialist
    /// (after `with_secrets_file`, so the keys come from the right file); see
    /// [`Engine::specialists`]. The flag is set when the credentials could not be read.
    specialists: OnceLock<(Vec<Specialist>, bool)>,
    pub(crate) docs_endpoints: DocsEndpoints,
    browser: BrowserManager,
    /// Present iff `rerank.enabled` and the model is installed; see [`Engine::reranker`].
    reranker: Mutex<RerankerSlot>,
    /// The embedding client; see [`Engine::embedder`].
    embedder: Mutex<EmbedderSlot>,
    /// Documents whose embedding failed in this process, with the content hash that failed; see
    /// [`Engine::embed_backlog_tick`]. An entry ends when the document changes, is deleted or is
    /// embedded, and on [`Engine::clear_vectors`].
    embed_skip: Mutex<HashMap<i64, String>>,
    /// The embedding backlog size and when it was taken (a document write does not end its
    /// life: counting is O(documents) under the store lock, so a count is reused for
    /// [`BACKLOG_COUNT_TTL`]); see [`Engine::backlog_count`].
    backlog_count: Mutex<Option<(Instant, u64)>>,
    /// The store's document-write counter when a backlog scan last found nothing to embed, and
    /// when; see [`Engine::embed_backlog_tick`].
    backlog_idle: Mutex<Option<(u64, Instant)>>,
    doc_writes: Arc<AtomicU64>,
    /// How long an empty backlog is trusted without a document write; see [`BACKLOG_RECHECK`].
    backlog_recheck: Duration,
    /// Test-only (`with_semantic_worker`): the worker and its environment, which also lets
    /// semantic search run whatever [`SEMANTIC_GATE_PASSED`] says.
    semantic_worker: Option<(PathBuf, Vec<(String, String)>)>,
    /// Monitor wake-up, per-host pacing and webhook sender; see `monitor::runner`.
    pub(crate) monitor: crate::monitor::runner::MonitorShared,
}

/// The reranker, if built, and when its construction was last tried.
struct RerankerSlot {
    reranker: Option<Arc<Reranker>>,
    tried: Instant,
}

/// The embedder (or why there is none) and when its construction was last tried.
struct EmbedderSlot {
    built: Result<Arc<Embedder>, SemanticError>,
    tried: Instant,
}

/// How often a missing model is looked for again.
const RERANK_RETRY: Duration = Duration::from_secs(30);

/// How long `Engine::status` reuses the embedding backlog size (counting scans every document).
const BACKLOG_COUNT_TTL: Duration = Duration::from_secs(30);
/// After a scan that found nothing to embed, automatic ticks skip the scan until this engine
/// stores a document or this long has passed (documents other processes store are noticed then).
const BACKLOG_RECHECK: Duration = Duration::from_secs(10 * 60);

/// Notice when reranking is on but the model is not installed.
const RERANK_MISSING: &str =
    "Reranker enabled but model not installed; run: furrowly models install minilm-l6-int8";

/// Documents the BM25 side of a hybrid search contributes: the evaluated system's depth
/// (`FUSION_DEPTH` in furrowly-eval), whatever the limit.
const HYBRID_BM25_DEPTH: usize = 50;

/// The live-mutable part of the settings; everything else in `config` needs a restart.
struct Live {
    chain: Arc<ProviderChain>,
    providers: Vec<ProviderConfig>,
    storage_budget_bytes: u64,
    record_history: bool,
    browsing_integration: bool,
    http_enabled: bool,
    semantic_enabled: bool,
}

/// Never spawns: the worker starts on the first rerank call.
fn build_reranker(config: &Config) -> Option<Arc<Reranker>> {
    if !config.rerank.enabled {
        return None;
    }
    RerankerSpec::from_config(config)
        .ok()
        .map(|spec| Arc::new(Reranker::new(spec)))
}

/// Never spawns: the worker starts on the first embed call.
fn build_embedder(
    config: &Config,
    worker: Option<&(PathBuf, Vec<(String, String)>)>,
) -> Result<Arc<Embedder>, SemanticError> {
    let mut spec = EmbedderSpec::from_config(config)?;
    let mut env = Vec::new();
    if let Some((exe, worker_env)) = worker {
        spec.exe.clone_from(exe);
        env.clone_from(worker_env);
    }
    Ok(Arc::new(Embedder::new(spec).with_env(env)))
}

fn build_providers(configs: &[ProviderConfig], client: &reqwest::Client) -> Vec<Provider> {
    configs
        .iter()
        .map(|cfg| Provider::from_config(cfg, client.clone()))
        .collect()
}

impl Engine {
    /// Production engine: parsing runs in a `__worker` child of the current executable when
    /// `resources.isolate_workers` is set, in this process otherwise.
    pub async fn open(config: Config) -> Result<Engine, EngineError> {
        let isolation = worker_isolation(&config, std::env::current_exe()?);
        Self::open_with_options(
            config,
            EngineOptions {
                isolation,
                power: Arc::new(crate::power::SystemPower),
                ..EngineOptions::default()
            },
        )
        .await
    }

    /// [`Engine::open_with_options`] with only the fetch limits changed (tests).
    pub async fn open_with(config: Config, limits: FetchLimits) -> Result<Engine, EngineError> {
        Self::open_with_options(
            config,
            EngineOptions {
                limits,
                ..EngineOptions::default()
            },
        )
        .await
    }

    pub async fn open_with_options(
        config: Config,
        opts: EngineOptions,
    ) -> Result<Engine, EngineError> {
        let EngineOptions {
            limits,
            isolation,
            power,
            clock,
            allow_in_process_pdf,
            egress_policy,
        } = opts;
        let allow_private = limits.allow_private;
        let fetcher = Fetcher::new(limits)?;
        let providers = build_providers(&config.providers, fetcher.no_redirect_client());
        let live = Live {
            chain: Arc::new(ProviderChain::with_clock(providers, Arc::clone(&clock))),
            providers: config.providers.clone(),
            storage_budget_bytes: config.storage_budget_bytes,
            record_history: config.record_history,
            browsing_integration: config.browsing_integration,
            http_enabled: config.http_enabled,
            semantic_enabled: config.semantic.enabled,
        };
        let db_path = config.db_path();
        let store = join(tokio::task::spawn_blocking(move || {
            if let Some(dir) = db_path.parent() {
                crate::store::create_private_dir(dir)?;
            }
            Ok::<_, EngineError>(Store::open(&db_path)?)
        }))
        .await??;
        let doc_writes = store.doc_writes();
        fetcher.set_exclusions(store.list_excluded_domains()?);
        let browser = BrowserManager::new(
            config.browser.clone(),
            config.data_dir.clone(),
            egress_policy,
        );
        let reranker = RerankerSlot {
            reranker: build_reranker(&config),
            tried: Instant::now(),
        };
        let embedder = EmbedderSlot {
            built: build_embedder(&config, None),
            tried: Instant::now(),
        };
        let counters = Arc::new(Counters::new());
        Ok(Engine {
            browser,
            config: Arc::new(config),
            counters,
            fetcher: Arc::new(fetcher),
            robots: Arc::new(RobotsCache::new()),
            store: Arc::new(Mutex::new(store)),
            live: RwLock::new(live),
            config_path: None,
            settings_lock: tokio::sync::Mutex::new(()),
            workers: Arc::new(WorkerPool::new(isolation)),
            power,
            clock,
            allow_in_process_pdf,
            allow_private,
            secrets_file: secrets_path(&crate::config::config_dir()),
            specialists: OnceLock::new(),
            docs_endpoints: DocsEndpoints::default(),
            reranker: Mutex::new(reranker),
            embedder: Mutex::new(embedder),
            embed_skip: Mutex::new(HashMap::new()),
            backlog_count: Mutex::new(None),
            backlog_idle: Mutex::new(None),
            doc_writes,
            backlog_recheck: BACKLOG_RECHECK,
            semantic_worker: None,
            monitor: crate::monitor::runner::MonitorShared::default(),
        })
    }

    /// Tests only: runs the reranker worker from `exe` with exactly `env`. Does nothing unless
    /// reranking is enabled and the model is installed.
    #[doc(hidden)]
    pub fn with_rerank_worker(mut self, exe: PathBuf, env: Vec<(String, String)>) -> Self {
        let slot = self
            .reranker
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        if slot.reranker.is_some()
            && let Ok(mut spec) = RerankerSpec::from_config(&self.config)
        {
            spec.exe = exe;
            slot.reranker = Some(Arc::new(Reranker::new(spec).with_env(env)));
        }
        self
    }

    /// Tests only: runs the embedding worker from `exe` with exactly `env`. It also bypasses
    /// the evaluation gate (see [`SEMANTIC_GATE_PASSED`], now true), so a test can run semantic
    /// search whatever the flag says. There is no feature flag; production code never calls
    /// this. Does nothing unless `semantic.enabled` is set and the model is installed.
    #[doc(hidden)]
    pub fn with_semantic_worker(mut self, exe: PathBuf, env: Vec<(String, String)>) -> Self {
        self.semantic_worker = Some((exe, env));
        let built = build_embedder(&self.config, self.semantic_worker.as_ref());
        let slot = self
            .embedder
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        slot.built = built;
        self
    }

    /// Tests only: how long an empty embedding backlog is trusted (default 10 minutes).
    #[doc(hidden)]
    pub fn with_backlog_recheck(mut self, every: Duration) -> Self {
        self.backlog_recheck = every;
        self
    }

    /// The specialist sources `[specialists]` leaves on, one rate gate each for the engine's
    /// life, and whether the credentials were unreadable (GitHub and OpenAlex then run
    /// keyless). Keys are fixed at first use: a changed token needs a restart.
    fn specialists(&self) -> &(Vec<Specialist>, bool) {
        self.specialists.get_or_init(|| {
            let secrets = load_secrets(&self.secrets_file);
            let unreadable = secrets.is_err();
            let secrets = secrets.unwrap_or_default();
            let built = specialist::build(
                &self.config.specialists,
                secrets.github_token,
                secrets.openalex_api_key,
            );
            (built, unreadable)
        })
    }

    /// The specialists this search asks: `f.sources` if given, else the category's. A source
    /// switched off in `[specialists]` is skipped and named in the second list, which also
    /// carries the unreadable-credentials notice.
    fn select_specialists(&self, f: &SearchFilters) -> (Vec<&Specialist>, Vec<String>) {
        let wanted: &[SourceName] = if f.sources.is_empty() {
            f.category.map(for_category).unwrap_or(&[])
        } else {
            &f.sources
        };
        if wanted.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let (built, unreadable) = self.specialists();
        let (mut selected, mut notices) = (Vec::new(), Vec::new());
        for name in wanted {
            match built.iter().find(|s| s.name() == *name) {
                Some(found) => selected.push(found),
                None => notices.push(format!("{}: disabled in [specialists]", name.as_str())),
            }
        }
        if *unreadable
            && selected
                .iter()
                .any(|s| matches!(s.name(), SourceName::Github | SourceName::Openalex))
        {
            notices.push("github/openalex credentials unreadable, using no key".to_owned());
        }
        (selected, notices)
    }

    /// The reranker when reranking is on and the model is installed. A model installed after
    /// the engine opened is picked up on a later call, checked at most every 30 seconds.
    fn reranker(&self) -> Option<Arc<Reranker>> {
        if !self.config.rerank.enabled {
            return None;
        }
        let mut slot = self.reranker.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.reranker.is_none() && slot.tried.elapsed() >= RERANK_RETRY {
            slot.tried = Instant::now();
            slot.reranker = build_reranker(&self.config);
        }
        slot.reranker.clone()
    }

    /// Semantic search may run: switched on, and the evaluation gate passed (or a test forces it).
    fn semantic_allowed(&self) -> bool {
        self.semantic_enabled() && (SEMANTIC_GATE_PASSED || self.semantic_worker.is_some())
    }

    /// `semantic.enabled` as last saved; `settings.update` can switch it while running.
    pub fn semantic_enabled(&self) -> bool {
        self.read_live(|live| live.semantic_enabled)
    }

    /// The embedder when semantic search is allowed and the model is installed. A model installed
    /// after the engine opened is picked up on a later call, checked at most every 30 seconds.
    pub(crate) fn embedder(&self) -> Result<Arc<Embedder>, SemanticError> {
        if !self.semantic_allowed() {
            return Err(SemanticError::Disabled);
        }
        let mut slot = self.embedder.lock().unwrap_or_else(PoisonError::into_inner);
        if slot.built.is_err() && slot.tried.elapsed() >= RERANK_RETRY {
            slot.tried = Instant::now();
            slot.built = build_embedder(&self.settings(), self.semantic_worker.as_ref());
        }
        slot.built.clone()
    }

    /// The query's vector for hybrid search. `None` when semantic search is off or the query is
    /// blank. `Some(Err(notice))`
    /// when it is on but cannot embed (the caller keeps the keyword results and shows the
    /// notice): no model, no worker, a timeout, a failure or a worker turned off.
    ///
    /// The embedder holds its failures lock across the worker call, so a query queued behind a
    /// slow document batch would wait for it: the whole wait is bounded here by
    /// `semantic.timeout_ms`. Giving up is not a worker failure and does not count toward
    /// turning semantic search off. The embedder cuts the text to 4,000 characters.
    async fn embed_query(&self, query: &str) -> Option<Result<Vec<f32>, String>> {
        // Nothing to match: no model call, and no worker started for an empty query.
        if !self.semantic_allowed() || query.trim().is_empty() {
            return None;
        }
        let embedded = async {
            let embedder = self.embedder()?;
            let wait = Duration::from_millis(self.config.semantic.timeout_ms);
            let mut vectors = tokio::time::timeout(wait, embedder.embed(&[query.to_owned()]))
                .await
                .map_err(|_| SemanticError::Timeout)??;
            vectors
                .pop()
                .ok_or_else(|| SemanticError::Protocol("no query vector".into()))
        };
        Some(
            embedded
                .await
                .map_err(|error| unavailable_notice(&semantic_reason(&error))),
        )
    }

    /// The `k` documents nearest to `vector`. The scan is blocking and uses up to four threads
    /// over its own read-only connections to the database file, so it runs without the store
    /// lock and other store work (searches, crawling) is not held up behind it. An in-memory
    /// store has no file to reopen: the scan then runs under the lock.
    async fn vector_ids(
        &self,
        path: Option<PathBuf>,
        model: String,
        vector: Vec<f32>,
        k: usize,
        only: DocFilter,
    ) -> Result<Vec<(i64, f32)>, EngineError> {
        match path {
            Some(path) => Ok(join_blocking(move || {
                Store::vector_search_filtered_at(&path, &model, &vector, k, &only)
            })
            .await??),
            None => {
                self.with_store(move |store| {
                    store.vector_search_filtered(&model, &vector, k, &only)
                })
                .await
            }
        }
    }

    /// Semantic search is switched on, its model is installed and the worker is not turned off.
    /// How one stored page stands in the semantic index: `Failed` when this process gave up
    /// embedding it (a poison text); `None` when the page is not stored.
    pub async fn vector_doc_state(&self, url: &Url) -> Result<Option<DocVectorState>, EngineError> {
        let model = self.config.semantic.model.clone();
        let url = url.clone();
        let found = self
            .with_store(move |s| {
                let Some(doc) = s.doc_by_url(&url)? else {
                    return Ok(None);
                };
                Ok(s.vector_state(doc.id, &model)?
                    .map(|st| (doc.id, doc.content_hash, st)))
            })
            .await?;
        Ok(found.map(|(id, hash, state)| {
            // Failed only for the text that failed: a changed page is pending again.
            let failed = self
                .embed_skip
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .get(&id)
                == Some(&hash);
            match state {
                VectorState::Ready => DocVectorState::Ready,
                _ if failed => DocVectorState::Failed,
                _ => DocVectorState::Pending,
            }
        }))
    }

    pub fn semantic_active(&self) -> bool {
        self.embedder()
            .is_ok_and(|e| !matches!(e.state(), RerankerState::Disabled { .. }))
    }

    /// Embeds up to `max_docs` documents that have no vectors yet, or stale ones, most recently
    /// accessed first: their first 64 passages through the worker, then one `doc_vectors` row each
    /// (a document without passages gets an empty one, so it leaves the backlog). The row is
    /// written only if the document still exists with the content hash read with its passages:
    /// one deleted or edited meanwhile (its id may even belong to another page by then) is
    /// skipped, not an error, and an edited one is embedded again by a later tick. Returns how
    /// many documents were stored. Does nothing, and never starts the worker, while there is no
    /// work or the power policy pauses background work.
    ///
    /// After a scan that finds nothing to embed, later ticks skip the scan until this engine
    /// stores a document or 10 minutes have passed (a document another process stored is found
    /// then); [`Engine::embed_backlog_manual`] always scans.
    ///
    /// A document whose embedding fails with a timeout, a crash or a bad reply is skipped while
    /// its text stays the same (until it changes, is deleted or embedded, or the vectors are
    /// cleared), so one poison document cannot stall the backlog. A bad reply
    /// (`Protocol`) is about that text alone and the tick goes on with the next document (it
    /// fails with the last one only if nothing at all was stored); a timeout or crash ends the
    /// tick with the error. Any other error ends it too. Documents
    /// already stored stay, so the next tick resumes.
    pub async fn embed_backlog_tick(&self, max_docs: usize) -> Result<usize, EngineError> {
        self.embed_backlog_docs(max_docs, true).await
    }

    /// [`Engine::embed_backlog_tick`] for a build the user asked for: the power policy does not
    /// pause it and an empty backlog is not trusted (errors still end it). Use it only while
    /// holding the vectors lock.
    pub async fn embed_backlog_manual(&self, max_docs: usize) -> Result<usize, EngineError> {
        self.embed_backlog_docs(max_docs, false).await
    }

    /// Deletes the configured model's vectors (other models' stay); returns the document count.
    /// The caller holds the vectors lock, so no tick is storing vectors meanwhile.
    pub async fn clear_vectors(&self) -> Result<u64, EngineError> {
        let model = self.config.semantic.model.clone();
        let n = self.with_store(move |s| s.clear_vectors(&model)).await?;
        *self
            .backlog_count
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        // Every document is back in the backlog, and a rebuild tries failed ones again.
        self.embed_skip
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
        *self
            .backlog_idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
        Ok(n)
    }

    /// `automatic`: a background tick, which the power policy pauses and which trusts an empty
    /// backlog for a while (see [`Engine::embed_backlog_tick`]).
    async fn embed_backlog_docs(
        &self,
        max_docs: usize,
        automatic: bool,
    ) -> Result<usize, EngineError> {
        let embedder = self.embedder()?;
        if let RerankerState::Disabled { reason } = embedder.state() {
            return Err(SemanticError::Off(reason).into());
        }
        if automatic
            && should_pause(&self.power.sample(), self.config.resources.pause_on_battery).is_some()
        {
            return Ok(0);
        }
        // Read before the scan: a document stored during it makes the next tick scan again.
        let writes = self.doc_writes.load(Ordering::Acquire);
        if automatic
            && self
                .backlog_idle
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_some_and(|(at_writes, at)| {
                    at_writes == writes && at.elapsed() < self.backlog_recheck
                })
        {
            return Ok(0);
        }
        let model = self.config.semantic.model.clone();
        let skipped = self
            .embed_skip
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        // Skipped documents keep their place in the backlog, so ask for that many more.
        let want = max_docs.saturating_add(skipped.len());
        let backlog = {
            let model = model.clone();
            self.with_store(move |s| s.embed_backlog(&model, want))
                .await?
        };
        let listed = backlog.len();
        let todo: Vec<_> = backlog
            .into_iter()
            // Skipped only while the text is the one that failed.
            .filter(|(id, _, hash)| skipped.get(id) != Some(hash))
            .take(max_docs)
            .collect();
        // Nothing to embed (or only documents that failed): trust that until something is written.
        *self
            .backlog_idle
            .lock()
            .unwrap_or_else(PoisonError::into_inner) =
            todo.is_empty().then(|| (writes, Instant::now()));
        let mut done = 0;
        let mut bad_reply = None;
        for (doc_id, _, _) in todo {
            let Some((hash, passages)) = self
                .with_store(move |s| passages_for_embedding(s, doc_id))
                .await?
            else {
                continue; // deleted since the backlog was read
            };
            let vectors = if passages.is_empty() {
                Vec::new()
            } else {
                match embedder.embed_documents(&passages).await {
                    Ok(vectors) => vectors,
                    Err(error @ SemanticError::Protocol(_)) => {
                        self.skip_embedding(doc_id, hash);
                        bad_reply = Some(error);
                        continue;
                    }
                    Err(error @ (SemanticError::Timeout | SemanticError::Crashed(_))) => {
                        self.skip_embedding(doc_id, hash);
                        return Err(error.into());
                    }
                    Err(error) => return Err(error.into()),
                }
            };
            let packed = pack(&vectors);
            let model = model.clone();
            let stored = self
                .with_store(move |s| s.put_doc_vectors(doc_id, &model, &hash, &packed))
                .await?;
            if stored {
                done += 1;
                self.embed_skip
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .remove(&doc_id);
            }
        }
        // A listing shorter than asked for was the whole backlog: its size is known without a
        // count, minus what this tick stored.
        if listed < want {
            self.set_backlog_count(listed.saturating_sub(done) as u64);
        }
        match bad_reply {
            // Nothing got through: say why rather than report an idle tick.
            Some(error) if done == 0 => Err(error.into()),
            _ => Ok(done),
        }
    }

    fn set_backlog_count(&self, n: u64) {
        *self
            .backlog_count
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some((Instant::now(), n));
    }

    /// Documents still to embed: the last count while it is under [`BACKLOG_COUNT_TTL`] old
    /// (a backlog tick refreshes it for free), else counted now.
    async fn backlog_count(&self, model: &str) -> Result<u64, EngineError> {
        let cached = *self
            .backlog_count
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some((at, n)) = cached
            && at.elapsed() < BACKLOG_COUNT_TTL
        {
            return Ok(n);
        }
        let model = model.to_owned();
        let n = self
            .with_store(move |s| s.embed_backlog_count(&model))
            .await?;
        self.set_backlog_count(n);
        Ok(n)
    }

    fn skip_embedding(&self, doc_id: i64, hash: String) {
        self.embed_skip
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(doc_id, hash);
    }

    /// Documents this process gave up on that still wait with the text that failed. Entries for
    /// documents changed, deleted or embedded since (here or by another process) are dropped
    /// first; if that check fails, the set is counted as it stands.
    async fn failed_count(&self, model: &str) -> u64 {
        let failed: Vec<(i64, String)> = self
            .embed_skip
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(id, hash)| (*id, hash.clone()))
            .collect();
        if !failed.is_empty() {
            let model = model.to_owned();
            let check = failed.clone();
            if let Ok(gone) = self
                .with_store(move |s| s.failures_resolved(&model, &check))
                .await
            {
                let mut skip = self
                    .embed_skip
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                for id in gone {
                    // Unless it failed again, with other text, meanwhile.
                    if failed
                        .iter()
                        .any(|(i, h)| *i == id && skip.get(&id) == Some(h))
                    {
                        skip.remove(&id);
                    }
                }
            }
        }
        self.embed_skip
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len() as u64
    }

    /// Points docs indexing at other docs.rs, sparse-index and npm registry hosts (tests).
    pub fn with_docs_endpoints(mut self, endpoints: DocsEndpoints) -> Self {
        self.docs_endpoints = endpoints;
        self
    }

    /// The on-demand headless browser (nothing runs until a page is opened).
    pub fn browser(&self) -> &BrowserManager {
        &self.browser
    }

    /// The LLM client for `llm.base_url` (key from the credentials file or env); `None`
    /// when unset, so nothing is ever sent.
    pub(crate) fn llm_client(
        &self,
    ) -> Result<Option<crate::structured::llm::LlmClient>, EngineError> {
        if self.config.llm.base_url.is_none() {
            return Ok(None);
        }
        let key = load_secrets(&self.secrets_file)?.llm_api_key;
        crate::structured::llm::LlmClient::from_config(&self.config.llm, key.as_deref())
            .map_err(|e| EngineError::Extract(e.to_string()))
    }

    /// The config file `update_settings` saves to. Without it `update_settings` refuses, so a
    /// test engine can never write the user's real config; production callers pass the path
    /// the config was loaded from (usually `Config::default_path()`).
    pub fn with_config_path(mut self, path: PathBuf) -> Self {
        self.config_path = Some(path);
        self
    }

    /// Reads API tokens from `path` instead of the default credentials file (tests).
    pub fn with_secrets_file(mut self, path: PathBuf) -> Self {
        self.secrets_file = path;
        self
    }

    /// Searches the local index and/or the live providers, drops blocked hosts, and ranks the
    /// merged list with the user's preferences. Candidates are fetched at `limit * 2` so
    /// blocking and diversity do not shrink the page below `limit`.
    pub async fn search(
        &self,
        query: &str,
        mode: Mode,
        limit: usize,
    ) -> Result<SearchResponse, EngineError> {
        self.search_filtered(query, mode, limit, &SearchFilters::default())
            .await
    }

    /// [`Engine::search`] under search filters. Providers apply what they can natively, domain
    /// and date filters also post-filter live results, the local index filters in SQL, and
    /// each filter a provider cannot apply becomes one notice.
    pub async fn search_filtered(
        &self,
        query: &str,
        mode: Mode,
        limit: usize,
        f: &SearchFilters,
    ) -> Result<SearchResponse, EngineError> {
        self.search_with_discovery(query, mode, limit, f, true)
            .await
    }

    /// [`Engine::search_filtered`]; `discover: false` (callers that may not grow the index,
    /// such as a `search`-scope team key) keeps the results out of the crawl frontier even
    /// with `crawl.discover_from_search`, and leaves the shared ranking and eviction signals
    /// (`last_accessed`, `access_count`) untouched.
    pub async fn search_with_discovery(
        &self,
        query: &str,
        mode: Mode,
        limit: usize,
        f: &SearchFilters,
        discover: bool,
    ) -> Result<SearchResponse, EngineError> {
        // A caller that may not grow the index does not move its access signals either.
        let started = Instant::now();
        let result = self
            .search_inner(query, mode, limit, f, discover, discover)
            .await;
        self.record_search_latency(started.elapsed()).await;
        result
    }

    /// [`Engine::search_filtered`] for callers that are not the user: it neither refreshes
    /// `last_accessed` or counts an access on the local results, nor queues live results for
    /// the crawler. A monitor or a dataset seed searching on a schedule must not look like the
    /// user reading, or it would shape ranking and what eviction keeps.
    pub async fn search_untracked(
        &self,
        query: &str,
        mode: Mode,
        limit: usize,
        f: &SearchFilters,
    ) -> Result<SearchResponse, EngineError> {
        let started = Instant::now();
        let result = self.search_inner(query, mode, limit, f, false, false).await;
        self.record_search_latency(started.elapsed()).await;
        result
    }

    /// Counts the search and logs its latency. The log write runs off the runtime thread.
    async fn record_search_latency(&self, latency: Duration) {
        self.counters.record_search(latency);
        observability::record_async(
            &self.config.data_dir,
            "search",
            serde_json::json!({"latency_ms": latency.as_secs_f64() * 1000.0}),
        )
        .await;
    }

    /// `discover`: queue live results for the crawler. `touch`: count the local results as
    /// accessed.
    async fn search_inner(
        &self,
        query: &str,
        mode: Mode,
        limit: usize,
        f: &SearchFilters,
        discover: bool,
        touch: bool,
    ) -> Result<SearchResponse, EngineError> {
        let f = f.clone().normalized()?;
        let now = self.clock.now();
        let local_filter = LocalFilter::from_filters(&f, now);
        let wide = limit.saturating_mul(2);
        let personalize = self.config.ranking.personalize;
        let prefs = Arc::new(self.prefs().await?);
        let chain = self.live_chain();
        let live_mode = !matches!(mode, Mode::Local | Mode::Offline);
        let (specialists, disabled) = if live_mode {
            self.select_specialists(&f)
        } else {
            (Vec::new(), Vec::new())
        };
        // Nothing to ask live (no provider, no specialist selected): Live answers from the index.
        let no_provider = live_mode && chain.is_empty() && specialists.is_empty();
        let local = async {
            if mode == Mode::Live && !no_provider {
                return Ok::<_, EngineError>((Vec::new(), Vec::new()));
            }
            // The reranker reorders the head of the same `wide` pool (deeper when `candidates`
            // is larger); the tail keeps BM25 order, so ranking rules still see the whole pool.
            let depth = if self.reranker().is_some() {
                wide.max(self.config.rerank.candidates)
            } else {
                wide
            };
            let mut notices = Vec::new();
            // Hybrid search: a Live search never embeds, even when it answers from the index.
            let query_vector = match mode {
                Mode::Live => None,
                _ => match self.embed_query(query).await {
                    Some(Ok(vector)) => Some(vector),
                    Some(Err(notice)) => {
                        notices.push(notice);
                        None
                    }
                    None => None,
                },
            };
            let (q, prefs) = (query.to_owned(), Arc::clone(&prefs));
            let pool = match query_vector {
                None => {
                    self.with_store(move |store| {
                        if touch {
                            local::candidates_matching(
                                store,
                                &q,
                                depth,
                                &local_filter,
                                &|host| prefs.is_blocked(host),
                                personalize,
                            )
                        } else {
                            local::candidates_untouched(store, &q, depth, &local_filter, &|host| {
                                prefs.is_blocked(host)
                            })
                        }
                    })
                    .await?
                }
                Some(vector) => {
                    // The BM25 pool and the vector pool are fused as in the evaluated system
                    // (furrowly-eval `furrowly-hybrid-vec`): BM25 top 50, vector top
                    // `semantic.candidates`. A deeper request (`depth` above those, so a limit
                    // above 25) widens both pools to `depth`, so the pool never shrinks below
                    // what keyword search alone gives. The metadata filter is applied inside the
                    // scan, before ranking, so a selective filter still gets its full top `k`.
                    // The vector scan runs between two short store locks (see `vector_ids`).
                    let bm25_depth = HYBRID_BM25_DEPTH.max(depth);
                    let vector_depth = self.config.semantic.candidates.max(depth);
                    let only = local_filter.scan_filter();
                    let (bm25, path, hidden) = {
                        let (q, prefs, filter) =
                            (q.clone(), Arc::clone(&prefs), local_filter.clone());
                        self.with_store(move |store| {
                            let blocked = |host: &str| prefs.is_blocked(host);
                            let bm25 = local::candidates_untouched(
                                store, &q, bm25_depth, &filter, &blocked,
                            )?;
                            // Hidden pages near the query must not use up the vector depth: the
                            // scan asks for that many more and drops them.
                            let hidden = if prefs.hides_anything() {
                                local::hidden_doc_ids(store, &blocked)?
                            } else {
                                HashSet::new()
                            };
                            Ok((bm25, store.db_path(), hidden))
                        })
                        .await?
                    };
                    let model = self.config.semantic.model.clone();
                    let scan = self
                        .vector_ids(
                            path,
                            model.clone(),
                            vector.clone(),
                            vector_depth.saturating_add(hidden.len()),
                            only,
                        )
                        .await;
                    // A failed scan leaves the keyword results, with the notice.
                    let scan_failed = scan.is_err();
                    let mut ids = scan.unwrap_or_else(|_| {
                        notices.push(unavailable_notice("the vector scan failed"));
                        Vec::new()
                    });
                    ids.retain(|(id, _)| !hidden.contains(id));
                    ids.truncate(vector_depth);
                    let (fused, lookup_failed) = self
                        .with_store(move |store| {
                            // Failing to read the vector hits back must not lose the keyword
                            // pool, which is already in hand.
                            let (nearest, failed) = match local::hits_for_docs(
                                store,
                                &model,
                                &vector,
                                &ids,
                                &local_filter,
                                &|host| prefs.is_blocked(host),
                            ) {
                                Ok(nearest) => (nearest, false),
                                Err(_) => (Vec::new(), true),
                            };
                            let fused = rrf_fuse_local(bm25, nearest, depth);
                            // What `candidates_matching` does for the documents it returns.
                            if touch {
                                local::touch_candidates(store, &fused, personalize);
                            }
                            Ok((fused, failed))
                        })
                        .await?;
                    if lookup_failed && !scan_failed {
                        notices.push(unavailable_notice("the vector lookup failed"));
                    }
                    // Never embedded here: a search only reports the documents still waiting.
                    // Documents this process gave up on are left out: a build cannot fix them.
                    // The failed set is checked against the store only when something waits.
                    if let Ok(pending) = self.backlog_count(&self.config.semantic.model).await
                        && pending > 0
                    {
                        let failed = self.failed_count(&self.config.semantic.model).await;
                        if pending > failed {
                            notices.push(pending_notice(pending - failed));
                        }
                    }
                    fused
                }
            };
            let (pool, notice) = self
                .rerank_head(query, pool, |c| format!("{}\n{}", c.hit.title, c.passage))
                .await;
            notices.extend(notice);
            Ok((pool.into_iter().map(|c| c.hit).collect(), notices))
        };
        let live = async {
            if !live_mode || no_provider {
                return None;
            }
            // The provider chain and the specialists run side by side.
            let asked = join_all(
                specialists
                    .iter()
                    .map(|s| ask_specialist(s, query, wide, &f, SPECIALIST_DEADLINE)),
            );
            Some(tokio::join!(chain.search_with(query, wide, &f), asked))
        };
        let (local, live) = tokio::join!(local, live);
        let mut notices = Vec::new();
        if no_provider {
            notices.push(NO_PROVIDER_NOTICE.to_owned());
        }
        notices.extend(disabled);
        let local = match local {
            Ok((hits, found)) => {
                notices.extend(found);
                hits
            }
            Err(err) => {
                notices.push(format!("local index: {}", err.public_message()));
                Vec::new()
            }
        };
        let mut offline = false;
        let mut degraded = false;
        let (web, provider) = match live {
            Some((chain, asked)) => {
                // A fallback that answers after the primary returned an empty list is normal
                // for a rare query; only a provider error makes the search untrustworthy.
                degraded = !chain.errors.is_empty();
                notices.extend(chain.errors.iter().map(|(name, err)| {
                    format!("{}: {}", display_name(name), err.public_message())
                }));
                let mut provider = chain.provider;
                let mut chain_results = chain.results;
                if let Some(name) = provider {
                    for r in &mut chain_results {
                        r.provider.get_or_insert(name);
                    }
                    notices.extend(chain.unapplied.iter().map(|k| filters::notice(name, *k)));
                    notices.extend(chain.notes);
                }
                let mut lists = vec![chain_results];
                // Any answer from a specialist, even an empty one, proves the network works.
                let mut reached = false;
                for (source, found) in specialists.iter().zip(asked) {
                    let name = source.name().as_str();
                    match found {
                        Ok(mut found) => {
                            reached = true;
                            if !found.results.is_empty() {
                                provider.get_or_insert(name);
                                for r in &mut found.results {
                                    r.provider.get_or_insert(name);
                                }
                                notices.extend(
                                    found.unapplied.iter().map(|k| filters::notice(name, *k)),
                                );
                            }
                            notices.extend(found.notes);
                            lists.push(found.results);
                        }
                        Err(message) => notices.push(format!("{name}: {message}")),
                    }
                }
                offline = !reached
                    && chain.provider.is_none()
                    && !chain.errors.is_empty()
                    && chain.errors.iter().all(|(_, err)| {
                        // A refused redirect reached the server: not offline.
                        matches!(err, ProviderError::Network(_)) && !err.is_redirect_refused()
                    });
                if offline {
                    notices.push(OFFLINE_NOTICE.to_owned());
                }
                // Every provider failed or sat open behind its breaker: name each provider
                // and its reason class, and how fresh the local results are. The classes are
                // fixed words, so no key and no URL can appear here; web hits are never made up.
                if provider.is_none() && !reached && !chain.failures.is_empty() {
                    degraded = true;
                    let classes = chain
                        .failures
                        .iter()
                        .map(|(name, outcome)| {
                            format!("{}: {}", display_name(name), outcome.as_str())
                        })
                        .collect::<Vec<_>>()
                        .join("; ");
                    let freshness = match local.iter().map(|hit| hit.fetched_at).max() {
                        Some(at) => DateTime::from_timestamp(at, 0).map_or_else(
                            || "showing local results".to_owned(),
                            |at| {
                                format!("showing local results, newest fetched {}", at.date_naive())
                            },
                        ),
                        None => "no live or local results".to_owned(),
                    };
                    notices.push(format!("Live search degraded ({classes}); {freshness}"));
                }
                let today = DateTime::from_timestamp(now, 0)
                    .unwrap_or_default()
                    .date_naive();
                let live = if specialists.is_empty() {
                    lists.swap_remove(0)
                } else {
                    interleave(lists, wide)
                };
                (post_filter_web(live, &f, today), provider)
            }
            None => (Vec::new(), None),
        };
        if discover
            && self.config.crawl.discover_from_search
            && !matches!(mode, Mode::Local | Mode::Offline)
            && let Err(err) = self.discover(&web, &prefs, now).await
        {
            notices.push(format!("discovery: {}", err.public_message()));
        }
        let merged = rrf_merge(&local, &web, provider, wide);
        let country_tld = f.country.as_deref().map(|cc| match cc {
            "GB" => "uk".to_owned(),
            other => other.to_ascii_lowercase(),
        });
        let boost = |r: &SearchResult| {
            let host = r.url.host_str().unwrap_or_default();
            let local = !matches!(r.origin, Origin::Live { .. });
            let mut boost = f.category.map_or(1.0, |c| category_boost(host, c));
            if local && f.category == Some(filters::Category::News) && r.published_at.is_some() {
                boost *= 2.0;
            }
            if local && country_tld.as_deref() == host.rsplit('.').next() {
                boost *= 1.5;
            }
            boost
        };
        let ranked = apply_ranking_boosted(merged, &prefs, now, limit, &boost);
        // Feedback goes last, in every mode, so a vote beats the other signals.
        let results = {
            let (q, urls): (String, Vec<Url>) = (
                query.to_owned(),
                ranked.iter().map(|r| r.url.clone()).collect(),
            );
            match self
                .with_store(move |store| store.votes_for(&q, &urls))
                .await
            {
                Ok(votes) => apply_feedback(ranked, &votes),
                Err(err) => {
                    notices.push(format!("feedback: {}", err.public_message()));
                    ranked
                }
            }
        };
        let coverage = self
            .coverage(query, &results, now)
            .await
            .unwrap_or_else(|err| {
                notices.push(format!("coverage: {}", err.public_message()));
                Coverage::default()
            });
        Ok(SearchResponse {
            results,
            notices,
            offline,
            coverage,
            degraded,
        })
    }

    /// Queues the top live results for the crawler (never fetched here). The frontier applies
    /// `is_crawlable`, block rules and caps.
    async fn discover(
        &self,
        web: &[crate::provider::WebResult],
        prefs: &Arc<Prefs>,
        now: i64,
    ) -> Result<(), EngineError> {
        let urls: Vec<Url> = web
            .iter()
            .take(DISCOVER_TOP)
            .map(|r| r.url.clone())
            .collect();
        let (prefs, caps) = (Arc::clone(prefs), self.frontier_caps());
        self.with_store(move |store| {
            for url in urls {
                let candidate = Candidate {
                    url,
                    priority: priority::SEARCH,
                    source: DocSource::SearchResult,
                    depth: 0,
                    not_before: now,
                    title_hint: None,
                };
                store.enqueue(&candidate, &prefs, &caps, now)?;
            }
            Ok(())
        })
        .await
    }

    async fn coverage(
        &self,
        query: &str,
        results: &[SearchResult],
        now: i64,
    ) -> Result<Coverage, EngineError> {
        let query = query.to_owned();
        let local_urls: Vec<String> = results
            .iter()
            .filter(|r| !matches!(r.origin, Origin::Live { .. }))
            .map(|r| r.url.as_str().to_owned())
            .collect();
        let prefs = self.prefs().await?;
        self.with_store(move |store| {
            let blocked = |host: &str| prefs.is_blocked(host);
            let hidden = prefs
                .hides_anything()
                .then_some(&blocked as &dyn Fn(&str) -> bool);
            let local_matches = local::count_matches(store, &query, hidden)?;
            let documents: i64 =
                store
                    .conn()
                    .query_row("SELECT count(*) FROM documents", [], |row| row.get(0))?;
            let mut coverage = Coverage {
                local_matches,
                index_documents: u64::try_from(documents).unwrap_or(0),
                ..Coverage::default()
            };
            let mut stmt = store
                .conn()
                .prepare("SELECT fetched_at, next_refresh_at FROM documents WHERE url = ?1")?;
            for url in &local_urls {
                let row = stmt
                    .query_row([url], |row| {
                        Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
                    })
                    .optional()?;
                let Some((fetched, refresh)) = row else {
                    continue;
                };
                coverage.newest_fetched_at = coverage.newest_fetched_at.max(Some(fetched));
                coverage.oldest_fetched_at = Some(
                    coverage
                        .oldest_fetched_at
                        .map_or(fetched, |o| o.min(fetched)),
                );
                coverage.stale_results += u32::from(refresh < now);
            }
            Ok(coverage)
        })
        .await
    }

    /// Fetches a page for an agent and, when `index` is set, adds it to the index. Indexing a
    /// URL with credentials or one that is not crawlable is refused before any request, and a
    /// page that redirects to such a URL is returned but not stored.
    pub async fn fetch_page(&self, url: &str, index: bool) -> Result<FetchOutput, EngineError> {
        let out = self
            .scrape(
                url,
                &ScrapeOptions {
                    index,
                    render: RenderMode::Never,
                    allow_stale: true,
                    ..ScrapeOptions::default()
                },
            )
            .await?;
        Ok(FetchOutput {
            url: out.final_url,
            title: out.title,
            markdown: out.markdown,
            fetched_at: out.fetched_at,
            indexed: out.indexed,
            scrape_status: out.scrape_status,
            retryable: out.retryable,
            stale: out.stale,
        })
    }

    /// Fetches and indexes a page on explicit request.
    pub async fn index_url(&self, url: &str) -> Result<IndexOutcome, EngineError> {
        Ok(self.index_explicit(url, false).await?.0)
    }

    /// Indexes `url` as an explicit request, optionally pinning it in the same step, and
    /// returns the outcome with the URL the page was stored under (after redirects).
    async fn index_explicit(
        &self,
        url: &str,
        pinned: bool,
    ) -> Result<(IndexOutcome, Option<Url>), EngineError> {
        let url = match indexable(url) {
            Ok(url) => url,
            Err(EngineError::Refused(why)) => return Ok((IndexOutcome::Skipped(why), None)),
            Err(other) => return Err(other),
        };
        let prefs = self.prefs().await?;
        if prefs.is_excluded_url(&url) {
            return Ok((IndexOutcome::Skipped(EXCLUDED_TEXT.into()), None));
        }
        let policy = self.robots.policy(&self.fetcher, &url).await;
        if !policy.allowed {
            let reason = if policy.unreachable {
                policy
                    .reason
                    .unwrap_or_else(|| "robots.txt unreachable".into())
            } else {
                "robots.txt".into()
            };
            return Ok((IndexOutcome::Skipped(reason), None));
        }
        let (final_url, page) = self.fetch_raw(&url).await?;
        if !final_indexable(&page, &final_url) || prefs.is_excluded_url(&final_url) {
            return Ok((IndexOutcome::Skipped(REDIRECT_REFUSED.into()), None));
        }
        if final_url != url {
            let policy = self.robots.policy(&self.fetcher, &final_url).await;
            if !policy.allowed {
                let reason = if policy.unreachable {
                    policy
                        .reason
                        .unwrap_or_else(|| "robots.txt unreachable".into())
                } else {
                    "robots.txt".into()
                };
                return Ok((IndexOutcome::Skipped(reason), None));
            }
        }
        let parsed = self.parse(page, &final_url).await?;
        let outcome = self
            .store_page(
                &final_url,
                &parsed,
                self.clock.now(),
                DocSource::Explicit,
                pinned,
            )
            .await?;
        Ok((outcome, Some(final_url)))
    }

    pub async fn search_passages(
        &self,
        query: &str,
        token_budget: usize,
        max_passages: usize,
    ) -> Result<Vec<PassageHit>, EngineError> {
        self.search_passages_as(query, token_budget, max_passages, true)
            .await
    }

    /// One stored passage by stable ref parts (`doc:{doc_id}#p{ordinal}`); `None` when the
    /// document or passage is gone, or when its host is blocked or excluded (the same check
    /// search makes), so a ref of a hidden page reads exactly like a missing one.
    pub async fn get_passage(
        &self,
        doc_id: i64,
        ordinal: usize,
    ) -> Result<Option<PassageHit>, EngineError> {
        let prefs = self.prefs().await?;
        let hit = self
            .with_store(move |store| local::passage_at(store, doc_id, ordinal))
            .await?;
        Ok(hit.filter(|hit| !prefs.is_blocked(hit.url.host_str().unwrap_or_default())))
    }

    /// [`Engine::search_passages`]; `touch: false` leaves `last_accessed` and `access_count`
    /// alone (a caller that may not write to the shared index).
    pub async fn search_passages_as(
        &self,
        query: &str,
        token_budget: usize,
        max_passages: usize,
        touch: bool,
    ) -> Result<Vec<PassageHit>, EngineError> {
        let (hits, notice) = self
            .search_passages_notice(query, token_budget, max_passages, touch)
            .await?;
        if let Some(notice) = notice {
            // Said once per process: with the model missing every call would repeat it.
            static MISSING_SAID: AtomicBool = AtomicBool::new(false);
            if notice != RERANK_MISSING || !MISSING_SAID.swap(true, Ordering::Relaxed) {
                eprintln!("furrowly: {notice}");
            }
        }
        Ok(hits)
    }

    /// [`Engine::search_passages_as`] that hands the reranker notice back (reranking is on but
    /// could not run) instead of printing it, for callers that can show it to their user.
    pub async fn search_passages_notice(
        &self,
        query: &str,
        token_budget: usize,
        max_passages: usize,
        touch: bool,
    ) -> Result<(Vec<PassageHit>, Option<String>), EngineError> {
        let started = Instant::now();
        let result = self
            .search_passages_inner(query, token_budget, max_passages, touch)
            .await;
        self.record_search_latency(started.elapsed()).await;
        result
    }

    async fn search_passages_inner(
        &self,
        query: &str,
        token_budget: usize,
        max_passages: usize,
        touch: bool,
    ) -> Result<(Vec<PassageHit>, Option<String>), EngineError> {
        let query = query.to_owned();
        let prefs = self.prefs().await?;
        let personalize = touch.then_some(self.config.ranking.personalize);
        if !self.config.rerank.enabled {
            let hits = self
                .with_store(move |store| {
                    local::search_passages_with(
                        store,
                        &query,
                        token_budget,
                        max_passages,
                        &|host| prefs.is_blocked(host),
                        personalize,
                    )
                })
                .await?;
            return Ok((hits, None));
        }
        // Rerank a BM25 pool, then apply the budget to the reranked order.
        let depth = max_passages.max(self.config.rerank.candidates);
        let q = query.clone();
        let hits = self
            .with_store(move |store| {
                local::search_passages_with(
                    store,
                    &q,
                    usize::MAX,
                    depth,
                    &|host| prefs.is_blocked(host),
                    personalize,
                )
            })
            .await?;
        let (hits, notice) = self.rerank_head(&query, hits, |h| h.text.clone()).await;
        Ok((
            local::take_within_budget(hits, token_budget, max_passages),
            notice,
        ))
    }

    /// Reorders the first `min(items.len(), candidates, 64)` items by reranker score; the rest
    /// keep their order. Returns a notice when reranking is on but could not run, with `items`
    /// unchanged. Off, or with fewer than 2 items, nothing happens.
    pub(crate) async fn rerank_head<T>(
        &self,
        query: &str,
        mut items: Vec<T>,
        text: impl Fn(&T) -> String,
    ) -> (Vec<T>, Option<String>) {
        let head = items.len().min(self.config.rerank.candidates).min(MAX_DOCS);
        if !self.config.rerank.enabled || head < 2 {
            return (items, None);
        }
        let docs: Vec<String> = items[..head].iter().map(&text).collect();
        match self.rerank_scores(query, &docs).await {
            Some(Ok(scores)) => {
                let tail = items.split_off(head);
                items = local::apply_scores(items, &scores);
                items.extend(tail);
                (items, None)
            }
            Some(Err(notice)) => (items, Some(notice)),
            None => (items, None),
        }
    }

    /// Scores for `docs` from the reranker. `None` when reranking is off; `Some(Err(notice))`
    /// when it is on but cannot run, in which case the caller keeps the BM25 order.
    pub(crate) async fn rerank_scores(
        &self,
        query: &str,
        docs: &[String],
    ) -> Option<Result<Vec<f32>, String>> {
        if !self.config.rerank.enabled {
            return None;
        }
        let Some(reranker) = self.reranker() else {
            return Some(Err(RERANK_MISSING.to_owned()));
        };
        Some(reranker.rerank(query, docs).await.map_err(|err| {
            let reason: String = redact_urls(&err.to_string())
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .chars()
                .take(200)
                .collect();
            format!("Reranker unavailable ({reason}); showing keyword ranking.")
        }))
    }

    pub async fn status(&self) -> Result<IndexStatus, EngineError> {
        let budget = self.storage_budget();
        let mut status = self.with_store(move |store| store.status(budget)).await?;
        if self.semantic_enabled() {
            let model = self.config.semantic.model.clone();
            let (docs, bytes) = {
                let model = model.clone();
                self.with_store(move |s| s.vector_stats(&model)).await?
            };
            let backlog = self.backlog_count(&model).await?;
            let failed = self.failed_count(&model).await;
            let state = match self.embedder().map(|e| e.state()) {
                Ok(RerankerState::Idle) => "idle".to_owned(),
                Ok(RerankerState::Running { .. }) => "running".to_owned(),
                // The reason can quote worker output; it stays out of status.
                Ok(RerankerState::Disabled { .. }) => "off: repeated worker failures".to_owned(),
                Err(error) => format!("unavailable: {}", semantic_reason(&error)),
            };
            status.vectors = Some(VectorStatus {
                model,
                docs,
                bytes,
                backlog,
                state,
                ready: status.documents.saturating_sub(backlog),
                failed,
            });
        }
        let rerank = &self.config.rerank;
        let installed = model_state(&models_dir(&self.config), &rerank.model);
        let (running, disabled_reason) = match self.reranker().map(|r| r.state()) {
            Some(RerankerState::Running { .. }) => (true, None),
            Some(RerankerState::Disabled { reason }) => (false, Some(reason)),
            _ => (false, None),
        };
        status.reranker = RerankerStatus {
            enabled: rerank.enabled,
            installed: matches!(installed, ModelState::Installed { .. }),
            running,
            disabled_reason,
        };
        if let ModelState::Installed { bytes, .. } = installed {
            status.model_bytes = bytes;
        }
        let queued = self
            .with_store(|store| {
                store
                    .conn()
                    .query_row(
                        "SELECT COUNT(*) FROM jobs WHERE status = 'queued'",
                        [],
                        |row| row.get::<_, i64>(0),
                    )
                    .map_err(StoreError::from)
            })
            .await?;
        self.counters.set_queue_depth(queued as u64);
        Ok(status)
    }

    // ---- imports -------------------------------------------------------------------------

    /// Queues imported links for the crawler. Nothing is fetched here. A history item while
    /// `imports.allow_history` is off refuses the whole import before anything is written.
    /// Links with credentials, intranet or non-web hosts and blocked domains are counted and
    /// dropped; bookmarks, history and stars enter the frontier at `IMPORT` priority, feeds are
    /// registered as feeds.
    pub async fn import(&self, items: Vec<ImportItem>) -> Result<ImportReport, EngineError> {
        if !self.config.imports.allow_history
            && items
                .iter()
                .any(|item| matches!(item.kind, ImportKind::History { .. }))
        {
            return Err(EngineError::HistoryDisabled);
        }
        let now = self.clock.now();
        let caps = self.frontier_caps();
        let personalize = self.config.ranking.personalize;
        let allow_private = self.allow_private;
        let mut report = ImportReport {
            seen: u32::try_from(items.len()).unwrap_or(u32::MAX),
            ..ImportReport::default()
        };
        for batch in items.chunks(IMPORT_BATCH) {
            let batch = batch.to_vec();
            let part = self
                .with_store(move |store| {
                    let prefs = store.load_prefs(personalize)?;
                    let mut part = ImportReport::default();
                    for item in &batch {
                        import_one(store, &prefs, &caps, item, now, allow_private, &mut part)?;
                    }
                    Ok(part)
                })
                .await?;
            report.absorb(&part);
        }
        Ok(report)
    }

    /// Imports the user's GitHub stars (`user` for a public account, else the token's own).
    pub async fn import_github(&self, user: Option<&str>) -> Result<ImportReport, EngineError> {
        self.import_github_from(&canonicalize(GITHUB_API)?, user)
            .await
    }

    /// As [`import_github`](Self::import_github) against another API base (tests).
    pub async fn import_github_from(
        &self,
        base: &Url,
        user: Option<&str>,
    ) -> Result<ImportReport, EngineError> {
        // The token stays in this scope: it is never logged, stored or returned.
        let token = load_secrets(&self.secrets_file)?.github_token;
        let items = fetch_github_stars(
            self.fetcher.no_redirect_client(),
            base,
            user,
            token.as_deref(),
        )
        .await?;
        self.import(items).await
    }

    /// Imports every Raindrop.io bookmark of the token's account.
    pub async fn import_raindrop(&self) -> Result<ImportReport, EngineError> {
        self.import_raindrop_from(&canonicalize(RAINDROP_API)?)
            .await
    }

    /// As [`import_raindrop`](Self::import_raindrop) against another API base (tests).
    pub async fn import_raindrop_from(&self, base: &Url) -> Result<ImportReport, EngineError> {
        let token = load_secrets(&self.secrets_file)?
            .raindrop_token
            .ok_or_else(|| ImportError::NotConfigured("raindrop token".to_owned()))?;
        let items = fetch_raindrop(self.fetcher.no_redirect_client(), base, &token).await?;
        self.import(items).await
    }

    // ---- crawling ------------------------------------------------------------------------

    /// Approves `domain` (a host, `host:port` or a pasted URL) and seeds its crawl: sitemaps
    /// from robots.txt and `/sitemap.xml` become feeds, the home page is queued at `EXPLICIT`
    /// priority. A bare host is seeded over https.
    pub async fn index_domain(
        &self,
        domain: &str,
        max_pages: Option<u32>,
        max_depth: Option<u8>,
    ) -> Result<DomainSeed, EngineError> {
        let origin = seed_origin(domain)?;
        let host = origin
            .host_str()
            .ok_or_else(|| DomainError::Invalid(domain.to_owned()))?
            .to_owned();
        let approved = ApprovedDomain {
            domain: host,
            max_pages: max_pages.unwrap_or(self.config.crawl.domain_max_pages),
            max_depth: max_depth.unwrap_or(self.config.crawl.domain_max_depth),
        };
        let mut sitemaps = self.robots.policy(&self.fetcher, &origin).await.sitemaps;
        if let Ok(default) = origin.join("sitemap.xml") {
            sitemaps.push(default);
        }
        let (now, caps, personalize) = (
            self.clock.now(),
            self.frontier_caps(),
            self.config.ranking.personalize,
        );
        let to_approve = approved.clone();
        let approved_domain = approved.domain.clone();
        self.with_store(move |store| Ok(store.approve_domain(&to_approve, now)))
            .await??;
        self.with_store(move |store| {
            let prefs = store.load_prefs(personalize)?;
            let mut urls: Vec<Url> = Vec::new();
            for url in sitemaps {
                // A robots.txt `Sitemap:` may point anywhere; only the approved domain's own
                // hosts may be registered.
                let usable = canonicalize(url.as_str()).ok().filter(|u| {
                    is_crawlable(u)
                        && u.host_str().is_some_and(|h| {
                            host_in_domain(h, &approved_domain) && !prefs.is_blocked(h)
                        })
                });
                if let Some(url) = usable
                    && !urls.contains(&url)
                {
                    urls.push(url);
                }
            }
            let registered = store.register_sitemaps(&urls, false, now)?;
            let seed = Candidate {
                url: origin,
                priority: priority::EXPLICIT,
                source: DocSource::Explicit,
                depth: 0,
                not_before: now,
                title_hint: None,
            };
            let enqueued = matches!(
                store.enqueue(&seed, &prefs, &caps, now)?,
                EnqueueResult::Added | EnqueueResult::Updated
            );
            Ok(DomainSeed {
                sitemaps: registered.added,
                enqueued: u32::from(enqueued),
            })
        })
        .await
    }

    /// Runs the crawler with this engine's fetcher, robots cache, worker pool and store.
    pub async fn crawl(&self, mode: RunMode) -> Result<CrawlReport, EngineError> {
        Crawler::new(CrawlDeps {
            store: Arc::clone(&self.store),
            fetcher: Arc::clone(&self.fetcher),
            robots: Arc::clone(&self.robots),
            workers: Arc::clone(&self.workers),
            power: Arc::clone(&self.power),
            clock: Arc::clone(&self.clock),
            config: Arc::new(self.settings()),
            allow_in_process_pdf: self.allow_in_process_pdf,
        })
        .run(mode)
        .await
    }

    pub async fn crawl_status(&self) -> Result<CrawlSummary, EngineError> {
        let now = self.clock.now();
        let daily_cap = self.config.resources.daily_bandwidth_bytes;
        self.with_store(move |store| {
            let count = |sql: &str| -> Result<u64, StoreError> {
                let n: i64 = store.conn().query_row(sql, [], |row| row.get(0))?;
                Ok(u64::try_from(n).unwrap_or(0))
            };
            Ok(CrawlSummary {
                frontier: store.frontier_stats(now)?,
                bandwidth_today: store.bandwidth_used(&utc_day(now))?,
                daily_cap,
                feeds: count("SELECT count(*) FROM feeds")?,
                snapshots: count("SELECT count(*) FROM snapshots")?,
                pinned: count("SELECT count(*) FROM documents WHERE pinned = 1")?,
            })
        })
        .await
    }

    /// The frontier, leased rows first, then by priority.
    pub async fn crawl_queue(&self, limit: usize) -> Result<Vec<QueuedUrl>, EngineError> {
        let (now, limit) = (self.clock.now(), limit.min(MAX_LIST));
        self.with_store(move |store| store.frontier_list(now, limit))
            .await
    }

    // ---- index management ----------------------------------------------------------------

    /// Pins or unpins a document. Pinning a URL that is not indexed indexes it first (and pins
    /// the URL it ends up stored under, which differs after a redirect). Returns false when the
    /// URL still is not in the index (refused, robots.txt, or an unpin of an unknown URL).
    pub async fn pin(&self, url: &str, pinned: bool) -> Result<bool, EngineError> {
        let known = canonicalize(url)?;
        if self
            .with_store(move |store| store.set_pinned(&known, pinned))
            .await?
        {
            return Ok(true);
        }
        if !pinned {
            return Ok(false);
        }
        // Pinned inside the store step, before eviction can drop the new page.
        let (outcome, stored) = self.index_explicit(url, true).await?;
        Ok(outcome == IndexOutcome::Indexed && stored.is_some())
    }

    /// Indexes `url` if needed and pins it, returning the [`IndexOutcome`] so callers can
    /// report why a page was skipped.
    pub async fn pin_with_outcome(&self, url: &str) -> Result<IndexOutcome, EngineError> {
        let known = canonicalize(url)?;
        if self
            .with_store(move |store| store.set_pinned(&known, true))
            .await?
        {
            return Ok(IndexOutcome::Indexed);
        }
        let (outcome, stored) = self.index_explicit(url, true).await?;
        if outcome == IndexOutcome::Indexed && stored.is_none() {
            return Ok(IndexOutcome::Skipped(
                "the page could not be indexed".into(),
            ));
        }
        Ok(outcome)
    }

    pub async fn pinned(&self, limit: usize) -> Result<Vec<DocRecord>, EngineError> {
        let limit = limit.min(MAX_LIST);
        self.with_store(move |store| store.pinned_docs(limit)).await
    }

    /// The indexed copy of `url`, if any, with its stored markdown. Counts as an access.
    /// Never touches the network.
    pub async fn cached_page(&self, url: &str) -> Result<Option<FetchOutput>, EngineError> {
        let url = canonicalize(url)?;
        self.with_store(move |store| {
            let Some(doc) = store.doc_by_url_or_variant(&url)? else {
                return Ok(None);
            };
            let markdown = store.markdown(doc.id)?;
            store.touch(doc.id)?;
            Ok(Some(FetchOutput {
                url: doc.url,
                title: doc.title,
                markdown,
                fetched_at: doc.fetched_at,
                indexed: IndexOutcome::Indexed,
                scrape_status: crate::status::ScrapeStatus::Success,
                retryable: false,
                stale: false,
            }))
        })
        .await
    }

    /// Outbound links, backlinks and co-cited pages of `url`, each capped at `limit`.
    ///
    /// Pages on a blocked or excluded host (the same check search makes) are dropped from
    /// every list, and such a `url` answers exactly as an unknown one (`indexed: false`, empty
    /// lists). The cap applies after the drop, and a co-citation counts only citing pages that
    /// are not hidden, so no part of the answer comes from a hidden page's links.
    pub async fn related(&self, url: &str, limit: usize) -> Result<Related, EngineError> {
        let url = canonicalize(url)?;
        let prefs = self.prefs().await?;
        let hidden = move |url: &Url| prefs.is_blocked(url.host_str().unwrap_or_default());
        if hidden(&url) {
            return Ok(Related {
                url,
                indexed: false,
                outbound: Vec::new(),
                inbound: Vec::new(),
                cocited: Vec::new(),
            });
        }
        self.with_store(move |store| store.related_visible(&url, limit, &hidden))
            .await
    }

    /// Rebuilds the link graph from every stored document. Returns the links written.
    pub async fn rebuild_links(&self) -> Result<u64, EngineError> {
        self.with_store(Store::rebuild_links).await
    }

    /// Deletes the cached documents in `scope`, keeping pinned ones and crawl approvals.
    /// Returns the documents removed.
    pub async fn clear_cache(&self, scope: ClearScope) -> Result<u64, EngineError> {
        let removed = self
            .with_store(move |store| store.delete_documents(&scope))
            .await?;
        if removed > 0 {
            // Deleted text must not linger in FTS segments or free pages.
            self.with_store(|store| compact_fts(store.conn())).await?;
        }
        Ok(removed)
    }

    /// Deletes matching documents (with passages, FTS rows and snapshots), frontier rows and
    /// feeds. `Domain` also removes its politeness rows and every crawl approval at or under it
    /// (unless limited to one `host:port`). Returns the documents removed.
    pub async fn forget(&self, target: ForgetTarget) -> Result<u64, EngineError> {
        let ids = match target {
            ForgetTarget::Url(url) => {
                let url = canonicalize(&url)?;
                self.with_store(move |store| {
                    let matched = store.doc_by_url_or_variant(&url)?;
                    let ids = matched.as_ref().map(|d| d.id).into_iter().collect();
                    for table in ["frontier", "feeds"] {
                        store.conn().execute(
                            &format!("DELETE FROM {table} WHERE url = ?1"),
                            [url.as_str()],
                        )?;
                        if let Some(doc) = &matched
                            && doc.url != url
                        {
                            store.conn().execute(
                                &format!("DELETE FROM {table} WHERE url = ?1"),
                                [doc.url.as_str()],
                            )?;
                        }
                    }
                    Ok(ids)
                })
                .await?
            }
            ForgetTarget::Domain(domain) => {
                let m = HostMatch::parse(&domain)?;
                self.with_store(move |store| {
                    let ids = collect_ids(store, &m)?;
                    forget_rows(store, &m)?;
                    Ok(ids)
                })
                .await?
            }
            ForgetTarget::AllHistory => self.forget_source(DocSource::History).await?,
            ForgetTarget::Source(source) => self.forget_source(source).await?,
        };
        let mut removed = 0;
        for batch in ids.chunks(FORGET_BATCH) {
            let batch = batch.to_vec();
            removed += self
                .with_store(move |store| {
                    let mut removed = 0u64;
                    for id in batch {
                        match store.delete_doc(id) {
                            Ok(()) => removed += 1,
                            // Removed by a concurrent crawler since the id list was read.
                            Err(StoreError::NotFound(_)) => {}
                            Err(e) => return Err(e),
                        }
                    }
                    Ok(removed)
                })
                .await?;
        }
        if removed > 0 {
            // Deleted text must not linger in FTS segments or free pages.
            self.with_store(|store| compact_fts(store.conn())).await?;
        }
        Ok(removed)
    }

    async fn forget_source(&self, source: DocSource) -> Result<Vec<i64>, EngineError> {
        self.with_store(move |store| {
            let ids = {
                let mut stmt = store
                    .conn()
                    .prepare("SELECT id FROM documents WHERE source = ?1 ORDER BY id")?;
                stmt.query_map([source], |row| row.get(0))?
                    .collect::<Result<Vec<i64>, _>>()?
            };
            store
                .conn()
                .execute("DELETE FROM frontier WHERE source = ?1", [source])?;
            Ok(ids)
        })
        .await
    }

    /// Writes every document as one JSON line (`url, title, source, fetched_at, pinned,
    /// markdown`), a page at a time. Documents whose URL carries credentials are left out.
    /// Returns the lines written.
    pub async fn export(&self, out: &mut (dyn Write + Send)) -> Result<u64, EngineError> {
        let (mut after, mut written) = (0i64, 0u64);
        loop {
            let rows = self
                .with_store(move |store| export_page(store, after))
                .await?;
            let Some(last) = rows.last() else {
                return Ok(written);
            };
            after = last.id;
            for row in &rows {
                if Url::parse(&row.url).is_ok_and(|url| has_credentials(&url)) {
                    continue;
                }
                serde_json::to_writer(&mut *out, &row.line())
                    .map_err(|e| std::io::Error::other(e.to_string()))?;
                out.write_all(b"\n")?;
                written += 1;
            }
        }
    }

    pub async fn inspect(&self, url: &str) -> Result<Option<Inspection>, EngineError> {
        let url = canonicalize(url)?;
        self.with_store(move |store| {
            let Some(doc) = store.doc_by_url_or_variant(&url)? else {
                return Ok(None);
            };
            let queued = store.conn().query_row(
                "SELECT EXISTS (SELECT 1 FROM frontier WHERE url = ?1 OR url = ?2)",
                [url.as_str(), doc.url.as_str()],
                |row| row.get(0),
            )?;
            let snapshots = list_snapshots(store, doc.id)?;
            Ok(Some(Inspection {
                doc,
                snapshots,
                queued,
            }))
        })
        .await
    }

    /// Stored documents belonging to `host`, newest first.
    pub async fn domain_pages(
        &self,
        host: &str,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<DomainPage>, EngineError> {
        let host = host.trim().to_ascii_lowercase();
        let limit = i64::try_from(limit.min(MAX_LIST)).unwrap_or(i64::MAX);
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        self.with_store(move |store| {
            let mut stmt = store.conn().prepare(
                "SELECT url, title, fetched_at, pinned
                 FROM documents
                 WHERE lower(host) = ?1
                 ORDER BY fetched_at DESC, id DESC
                 LIMIT ?2 OFFSET ?3",
            )?;
            let rows = stmt
                .query_map(params![host, limit, offset], |row| {
                    Ok(DomainPage {
                        url: row.get(0)?,
                        title: row.get(1)?,
                        fetched_at: row.get(2)?,
                        pinned: row.get::<_, i64>(3)? != 0,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await
    }

    /// Hosts with their stored documents and queued URLs, by stored bytes (largest first), then
    /// host. Groups by the indexed `documents.host` column, never by URL prefix.
    pub async fn domains(
        &self,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<DomainStats>, EngineError> {
        let limit = i64::try_from(limit.min(MAX_LIST)).unwrap_or(i64::MAX);
        let offset = i64::try_from(offset).unwrap_or(i64::MAX);
        let personalize = self.config.ranking.personalize;
        self.with_store(move |store| {
            let prefs = store.load_prefs(personalize)?;
            let approved = store.approved_domains()?;
            let mut stmt = store.conn().prepare(
                "WITH d AS (SELECT host, count(*) AS n,
                                   sum(length(CAST(markdown AS BLOB))) AS b,
                                   max(fetched_at) AS last
                            FROM documents WHERE host IS NOT NULL GROUP BY host),
                      q AS (SELECT host, count(*) AS n FROM frontier GROUP BY host),
                      h AS (SELECT host FROM d UNION SELECT host FROM q)
                 SELECT h.host, COALESCE(d.n, 0), COALESCE(d.b, 0), COALESCE(q.n, 0), d.last
                 FROM h LEFT JOIN d ON d.host = h.host LEFT JOIN q ON q.host = h.host
                 ORDER BY COALESCE(d.b, 0) DESC, h.host LIMIT ?1 OFFSET ?2",
            )?;
            let rows = stmt
                .query_map(params![limit, offset], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, Option<i64>>(4)?,
                    ))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            let n = |v: i64| u64::try_from(v).unwrap_or(0);
            Ok(rows
                .into_iter()
                .map(|(host, documents, bytes, queued, last_fetched)| {
                    let bare = split_host_key(&host).0;
                    DomainStats {
                        approved: approved.iter().any(|d| host_in_domain(bare, &d.domain)),
                        rule: prefs.rule_for(bare),
                        documents: n(documents),
                        bytes: n(bytes),
                        queued: n(queued),
                        last_fetched,
                        host,
                    }
                })
                .collect())
        })
        .await
    }

    /// With a `url`: the diff against its stored snapshot (see `snapshots::diff_since`).
    /// Without: documents changed after `since` (default: ever), most recent first.
    pub async fn changes(
        &self,
        url: Option<&str>,
        since: Option<i64>,
        limit: usize,
    ) -> Result<Changes, EngineError> {
        let limit = limit.min(MAX_LIST);
        match url {
            Some(url) => {
                let url = canonicalize(url)?;
                Ok(Changes::Diff(
                    self.with_store(move |store| diff_since(store, &url, since))
                        .await?,
                ))
            }
            None => Ok(Changes::List(
                self.with_store(move |store| changed_since(store, since.unwrap_or(0), limit))
                    .await?,
            )),
        }
    }

    // ---- preferences and crawl domains ---------------------------------------------------

    pub async fn add_excluded_domain(&self, domain: &str) -> Result<String, EngineError> {
        let domain = domain.to_owned();
        let now = self.clock.now();
        let added = self
            .with_store(move |store| store.add_excluded_domain(&domain, now))
            .await?;
        self.refresh_exclusions().await?;
        Ok(added)
    }

    /// Re-reads the excluded domains into the fetcher, so a change made here or by another
    /// process stops requests (redirect hops included) from the next one on.
    pub(crate) async fn refresh_exclusions(&self) -> Result<(), EngineError> {
        let domains = self.excluded_domains().await?;
        self.fetcher.set_exclusions(domains);
        Ok(())
    }

    pub async fn remove_excluded_domain(&self, domain: &str) -> Result<bool, EngineError> {
        let domain = domain.to_owned();
        let removed = self
            .with_store(move |store| store.remove_excluded_domain(&domain))
            .await?;
        self.refresh_exclusions().await?;
        Ok(removed)
    }

    pub async fn excluded_domains(&self) -> Result<Vec<String>, EngineError> {
        self.with_store(|store| store.list_excluded_domains()).await
    }

    pub async fn set_rule(&self, domain: &str, action: RuleAction) -> Result<(), EngineError> {
        let domain = domain.to_owned();
        self.with_store(move |store| store.set_rule(&domain, action))
            .await
    }

    pub async fn remove_rule(&self, domain: &str) -> Result<bool, EngineError> {
        let domain = domain.to_owned();
        self.with_store(move |store| store.remove_rule(&domain))
            .await
    }

    pub async fn set_topic(&self, topic: Topic) -> Result<(), EngineError> {
        self.with_store(move |store| store.set_topic(&topic)).await
    }

    pub async fn remove_topic(&self, name: &str) -> Result<bool, EngineError> {
        let name = name.to_owned();
        self.with_store(move |store| store.remove_topic(&name))
            .await
    }

    pub async fn prefs(&self) -> Result<Prefs, EngineError> {
        let personalize = self.config.ranking.personalize;
        let prefs = self
            .with_store(move |store| store.load_prefs(personalize))
            .await?;
        // Every fetch starts from these preferences, so the fetcher follows them.
        self.fetcher.set_exclusions(prefs.excluded.clone());
        Ok(prefs)
    }

    pub async fn reset_prefs(&self) -> Result<(), EngineError> {
        self.with_store(|store| store.reset_prefs()).await
    }

    pub async fn approved_domains(&self) -> Result<Vec<ApprovedDomain>, EngineError> {
        self.with_store(|store| store.approved_domains()).await
    }

    /// Removes a crawl approval only; its documents stay.
    pub async fn remove_domain(&self, domain: &str) -> Result<bool, EngineError> {
        let domain = domain.to_owned();
        self.with_store(move |store| store.remove_domain(&domain))
            .await
    }

    // ---- feedback, history and settings --------------------------------------------------

    /// `None` clears the vote. Votes are keyed by the normalized query and the canonical URL.
    pub async fn set_vote(
        &self,
        query: &str,
        url: &str,
        vote: Option<Vote>,
    ) -> Result<(), EngineError> {
        let (query, url) = (query.to_owned(), canonicalize(url)?);
        self.with_store(move |store| store.set_vote(&query, &url, vote))
            .await
    }

    pub async fn reset_feedback(&self) -> Result<(), EngineError> {
        self.with_store(|store| store.reset_feedback()).await
    }

    /// Records a search in the history; does nothing while `record_history` is off.
    pub async fn record_search(&self, query: &str, mode: Mode) -> Result<(), EngineError> {
        if !self.read_live(|live| live.record_history) {
            return Ok(());
        }
        let (query, at) = (query.to_owned(), self.clock.now());
        let mode = format!("{mode:?}").to_ascii_lowercase();
        self.with_store(move |store| store.record_history(&query, &mode, at))
            .await
    }

    /// Distinct past queries starting with `prefix` (any case), newest first.
    pub async fn history(
        &self,
        prefix: &str,
        limit: usize,
    ) -> Result<Vec<HistoryEntry>, EngineError> {
        let prefix = prefix.to_owned();
        self.with_store(move |store| store.history(&prefix, limit.min(MAX_LIST)))
            .await
    }

    pub async fn clear_history(&self) -> Result<(), EngineError> {
        self.with_store(|store| store.clear_history()).await
    }

    /// The config with the live settings overlaid on the one the engine opened with.
    pub fn settings(&self) -> Config {
        self.read_live(|live| Config {
            providers: live.providers.clone(),
            storage_budget_bytes: live.storage_budget_bytes,
            record_history: live.record_history,
            browsing_integration: live.browsing_integration,
            http_enabled: live.http_enabled,
            semantic: crate::config::SemanticConfig {
                enabled: live.semantic_enabled,
                ..self.config.semantic.clone()
            },
            ..(*self.config).clone()
        })
    }

    /// Validates and saves the patch, swaps the live settings in, enforces the new budget and
    /// finally syncs the crawl allowlist when it is given, so the file and the live state
    /// agree even when the allowlist sync fails (its error is returned after). Calls run one
    /// at a time. Needs [`Engine::with_config_path`]. The returned `Config` carries API keys:
    /// callers must redact it before it leaves the process.
    pub async fn update_settings(&self, patch: &SettingsPatch) -> Result<Config, EngineError> {
        let _serial = self.settings_lock.lock().await;
        let path = self.config_path.clone().ok_or_else(|| {
            EngineError::Unsupported("settings cannot be saved: no config file path is set".into())
        })?;
        let next = self.settings().apply(patch)?;
        // Checked here, not in `apply`, so a test engine's stand-in worker counts.
        let worker = self.semantic_worker.is_some() || crate::rerank::worker_present();
        if patch.semantic_enabled == Some(true) && !worker {
            return Err(SettingsError::WorkerMissing.into());
        }
        let to_save = next.clone();
        join_blocking(move || to_save.save(&path)).await??;
        let chain = patch.providers.is_some().then(|| {
            let providers = build_providers(&next.providers, self.fetcher.no_redirect_client());
            // A fresh chain resets every provider breaker (a fixed key clears an auth latch).
            Arc::new(ProviderChain::with_clock(
                providers,
                Arc::clone(&self.clock),
            ))
        });
        {
            let mut live = self.live.write().unwrap_or_else(PoisonError::into_inner);
            if let Some(chain) = chain {
                live.chain = chain;
                live.providers = next.providers.clone();
            }
            live.storage_budget_bytes = next.storage_budget_bytes;
            live.record_history = next.record_history;
            live.browsing_integration = next.browsing_integration;
            live.http_enabled = next.http_enabled;
            live.semantic_enabled = next.semantic.enabled;
        }
        if patch.semantic_enabled.is_some() {
            // Rebuilt now, not after the 30 s retry: the switch takes effect at once.
            let mut slot = self.embedder.lock().unwrap_or_else(PoisonError::into_inner);
            slot.tried = Instant::now();
            slot.built = build_embedder(&next, self.semantic_worker.as_ref());
        }
        let (budget, policy, now) = (
            next.storage_budget_bytes,
            self.evict_policy(),
            self.clock.now(),
        );
        self.with_store(move |store| enforce_configured(store, budget, policy, now).map(|_| ()))
            .await?;
        if let Some(list) = &patch.crawl_allowlist {
            self.sync_allowlist(list).await?;
        }
        Ok(self.settings())
    }

    /// One small search against `provider` alone, for a settings screen's test button. Nothing
    /// is saved and the live provider chain is untouched; a provider slower than `wait` is a
    /// network error.
    pub async fn test_provider(
        &self,
        provider: &ProviderConfig,
        wait: Duration,
    ) -> Result<(), ProviderError> {
        let provider = Provider::from_config(provider, self.fetcher.no_redirect_client().clone());
        match tokio::time::timeout(wait, provider.search("furrowly", 1)).await {
            Ok(found) => found.map(|_| ()),
            Err(_) => Err(ProviderError::Network("timed out".into())),
        }
    }

    /// Approves newly listed domains and drops approvals no longer listed; documents stay.
    async fn sync_allowlist(&self, list: &[String]) -> Result<(), EngineError> {
        let wanted = list
            .iter()
            .map(|d| normalize_domain(d))
            .collect::<Result<Vec<_>, _>>()?;
        let have: Vec<String> = self
            .approved_domains()
            .await?
            .into_iter()
            .map(|d| d.domain)
            .collect();
        for domain in have.iter().filter(|d| !wanted.contains(d)) {
            self.remove_domain(domain).await?;
        }
        for domain in wanted.iter().filter(|d| !have.contains(d)) {
            self.index_domain(domain, None, None).await?;
        }
        Ok(())
    }

    /// The live storage budget; every budget check reads it here, not from `config`.
    pub(crate) fn storage_budget(&self) -> u64 {
        self.read_live(|live| live.storage_budget_bytes)
    }

    pub fn counters_snapshot(&self) -> CountersSnapshot {
        self.counters.snapshot()
    }

    pub fn provider_breakers(&self) -> Vec<BreakerState> {
        self.read_live(|live| live.chain.breaker_states())
    }

    fn live_chain(&self) -> Arc<ProviderChain> {
        self.read_live(|live| Arc::clone(&live.chain))
    }

    fn read_live<T>(&self, f: impl FnOnce(&Live) -> T) -> T {
        // A poisoned lock still holds a consistent value: writers only assign fields.
        f(&self.live.read().unwrap_or_else(PoisonError::into_inner))
    }

    // ---- internals -----------------------------------------------------------------------

    fn frontier_caps(&self) -> FrontierCaps {
        FrontierCaps {
            max_total: self.config.crawl.max_frontier,
            max_per_host: self.config.crawl.max_frontier_per_host,
        }
    }

    /// Downloads `url` (HTML, text, PDF or Office) with the guarded fetcher.
    pub(crate) async fn fetch_raw(&self, url: &Url) -> Result<(Url, RawPage), EngineError> {
        let outcome = self
            .fetcher
            .fetch_with(url, &FetchOptions::default())
            .await
            .map_err(|e| match e {
                FetchError::Interrupted { cause, .. } => *cause,
                other => other,
            })?;
        match outcome {
            FetchOutcome::Fetched(page) => {
                let final_url = canonicalize(page.final_url.as_str())?;
                Ok((final_url, page))
            }
            FetchOutcome::NotModified { .. } => {
                Err(FetchError::Network("unexpected 304 Not Modified".to_owned()).into())
            }
        }
    }

    /// Parses fetched bytes through the worker pool. PDF and Office files are never parsed in this process.
    pub(crate) async fn parse(&self, page: RawPage, base: &Url) -> Result<Parsed, EngineError> {
        let RawPage {
            body, validators, ..
        } = page;
        self.parse_body(body, validators, base).await
    }

    pub(crate) async fn parse_body(
        &self,
        body: Body,
        validators: crate::fetch::Validators,
        base: &Url,
    ) -> Result<Parsed, EngineError> {
        let mut signals_of_html = HtmlSignals::default();
        let job = match body {
            Body::Html(html) => {
                let (html, signals) = crate::quality::signals_off_thread(html)
                    .await
                    .map_err(|e| EngineError::Join(e.to_string()))?;
                signals_of_html = signals;
                Job::ExtractHtml {
                    html,
                    base: base.clone(),
                }
            }
            Body::Pdf(_) if !self.workers.is_isolated() && !self.allow_in_process_pdf => {
                return Err(EngineError::Unsupported(
                    "PDF needs isolated workers (resources.isolate_workers)".to_owned(),
                ));
            }
            Body::Pdf(bytes) => Job::ExtractPdf {
                bytes,
                base: base.clone(),
            },
            Body::Office { .. } if !self.workers.is_isolated() && !self.allow_in_process_pdf => {
                return Err(EngineError::Unsupported(
                    "Office files need isolated workers (resources.isolate_workers)".to_owned(),
                ));
            }
            Body::Office { bytes, .. } => Job::ExtractOffice {
                bytes,
                base: base.clone(),
            },
            Body::Text(text) => {
                let verdict = assess(
                    base.as_str(),
                    &text,
                    ContentKind::Text,
                    &HtmlSignals::default(),
                );
                return Ok(Parsed {
                    verdict,
                    extracted: Extracted {
                        title: base.to_string(),
                        markdown: text.clone(),
                        text,
                    },
                    kind: ContentKind::Text,
                    validators,
                    lang: None,
                    published_at: None,
                    links: Vec::new(),
                    description: None,
                    notices: Vec::new(),
                });
            }
            Body::Xml(_) => return Err(FetchError::UnsupportedType("xml".to_owned()).into()),
        };
        let mut notices = Vec::new();
        let (extracted, kind, signals) = match self.workers.run(job).await? {
            JobOutput::Html { extracted, signals } => (extracted, ContentKind::Html, signals),
            JobOutput::Pdf { extracted } => (
                extracted,
                ContentKind::Pdf,
                crate::extract::PageSignals::default(),
            ),
            JobOutput::Office {
                extracted,
                kind,
                notices: found,
            } => {
                notices = found;
                (
                    extracted,
                    kind.content_kind(),
                    crate::extract::PageSignals::default(),
                )
            }
        };
        let verdict = assess(&extracted.title, &extracted.text, kind, &signals_of_html);
        Ok(Parsed {
            verdict,
            extracted,
            kind,
            validators,
            lang: signals.lang,
            published_at: signals.published_at,
            links: signals.links,
            description: signals.description,
            notices,
        })
    }

    pub(crate) async fn store_page(
        &self,
        url: &Url,
        parsed: &Parsed,
        fetched_at: i64,
        source: DocSource,
        pinned: bool,
    ) -> Result<IndexOutcome, EngineError> {
        let extracted = &parsed.extracted;
        // A login wall, soft 404, bot check or empty page never becomes (or replaces) a document.
        match parsed.verdict.unusable() {
            Some(Unusable::Empty) => {
                return Ok(IndexOutcome::Skipped("no extractable text".into()));
            }
            Some(why) => return Ok(IndexOutcome::Skipped(why.message().into())),
            None => {}
        }
        if extracted.text.trim().is_empty() {
            return Ok(IndexOutcome::Skipped("no extractable text".into()));
        }
        let doc = NewDocument {
            url: url.clone(),
            title: extracted.title.clone(),
            markdown: extracted.markdown.clone(),
            text: extracted.text.clone(),
            passages: chunk(&extracted.text),
            fetched_at,
            source,
        };
        let meta = FetchMeta {
            etag: parsed.validators.etag.clone(),
            last_modified: parsed.validators.last_modified.clone(),
            content_kind: parsed.kind,
            refresh_interval_secs: WEEK_SECS,
            next_refresh_at: fetched_at.saturating_add(WEEK_SECS),
        };
        let budget = self.storage_budget();
        let snapshots = self.config.snapshots.clone();
        let policy = self.evict_policy();
        let (lang, published_at) = (parsed.lang.clone(), parsed.published_at);
        self.with_store(move |store| {
            let outcome = store.upsert_tracked(&doc, &meta)?;
            store.set_doc_meta(outcome.doc_id, lang.as_deref(), published_at)?;
            // Asking for a stored page again counts as an access.
            if let Change::Changed {
                prev_hash,
                prev_markdown,
                prev_fetched_at,
            } = &outcome.change
            {
                record_snapshot(
                    store,
                    outcome.doc_id,
                    prev_markdown,
                    prev_hash,
                    *prev_fetched_at,
                    &snapshots,
                    fetched_at,
                )?;
            }
            if outcome.change != Change::New {
                store.touch(outcome.doc_id)?;
            }
            // Before eviction, which must not drop a page that was just pinned.
            if pinned {
                store.set_pinned(&doc.url, true)?;
            }
            enforce_configured(store, budget, policy, fetched_at)?;
            Ok(())
        })
        .await?;
        Ok(IndexOutcome::Indexed)
    }

    /// The eviction policy the user's config describes (retention, snapshots, personalize), for
    /// every path that enforces the budget after a write. Topics come from the stored
    /// preferences under the store lock; see [`enforce_configured`].
    pub(crate) fn evict_policy(&self) -> EvictPolicy {
        EvictPolicy {
            topics: Vec::new(),
            personalize: self.config.ranking.personalize,
            snapshots: self.config.snapshots.clone(),
            retention: self.config.retention.clone(),
            // Per-document retention ran when the snapshot was recorded; the crawler's daily
            // pass handles the rest.
            prune_snapshots: false,
        }
    }

    /// Runs `f` on a blocking thread with the store locked.
    pub(crate) async fn with_store<T, F>(&self, f: F) -> Result<T, EngineError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Store) -> Result<T, StoreError> + Send + 'static,
    {
        let store = Arc::clone(&self.store);
        join(tokio::task::spawn_blocking(move || {
            let mut guard = store.lock().map_err(|_| EngineError::Poisoned)?;
            Ok(f(&mut guard)?)
        }))
        .await?
    }
}

/// Why semantic search cannot run, in words that may leave the process: a worker's stderr (in
/// `Crashed` and `Protocol`) can carry local paths.
fn semantic_reason(error: &SemanticError) -> String {
    match error {
        SemanticError::NotInstalled(model) => {
            format!("embedding model not installed; run: furrowly models install {model}")
        }
        SemanticError::Off(_) => "turned off after repeated worker failures".to_owned(),
        SemanticError::Crashed(_) | SemanticError::Protocol(_) => {
            "the embedding worker failed".to_owned()
        }
        other => other.to_string(),
    }
}

/// One page's place in the semantic index, as [`Engine::vector_doc_state`] reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DocVectorState {
    /// Vectors made from its current text and this model, chunker and size.
    Ready,
    /// Waiting for the backlog: new, changed, or made by another model or chunker.
    Pending,
    /// Embedding failed in this process; skipped until restart.
    Failed,
}

/// Shown on a hybrid search while documents wait for their vectors (new, changed or from an
/// older model or chunker): those match on keywords only until the backlog is embedded.
fn pending_notice(pending: u64) -> String {
    let (noun, verb) = if pending == 1 {
        ("document is", "matches")
    } else {
        ("documents are", "match")
    };
    format!(
        "semantic search: {pending} {noun} not embedded yet and {verb} on keywords only (run: furrowly vectors build)"
    )
}

fn unavailable_notice(reason: &str) -> String {
    format!("semantic search unavailable ({reason}); keyword results only")
}

/// Evicts down to `budget` under `policy` plus the topics stored in the user's preferences.
pub(crate) fn enforce_configured(
    store: &mut Store,
    budget: u64,
    policy: EvictPolicy,
    now: i64,
) -> Result<EvictionReport, StoreError> {
    let policy = EvictPolicy {
        topics: store.load_prefs(policy.personalize)?.topics,
        ..policy
    };
    store.enforce_budget_with(budget, &policy, now)
}

pub(crate) struct Parsed {
    pub(crate) extracted: Extracted,
    pub(crate) kind: ContentKind,
    pub(crate) validators: crate::fetch::Validators,
    pub(crate) lang: Option<String>,
    pub(crate) published_at: Option<i64>,
    pub(crate) links: Vec<Url>,
    pub(crate) description: Option<String>,
    /// What the parser cut (Office files); the scrape result passes them on.
    pub(crate) notices: Vec<String>,
    /// Whether this is a document, a short page, a JS shell or a page that must not be stored.
    pub(crate) verdict: Verdict,
}

/// Runs bounded CPU work on a blocking thread; a panic becomes an error, not a crash.
pub(crate) async fn join_blocking<T: Send + 'static>(
    f: impl FnOnce() -> T + Send + 'static,
) -> Result<T, EngineError> {
    join(tokio::task::spawn_blocking(f)).await
}

async fn join<T>(handle: tokio::task::JoinHandle<T>) -> Result<T, EngineError> {
    handle.await.map_err(|e| EngineError::Join(e.to_string()))
}

/// The longest one specialist call may take in all (gate wait, request and parsing).
const SPECIALIST_DEADLINE: Duration = Duration::from_secs(12);

/// One specialist call under `deadline`; the error is the notice text (no URL, no key).
async fn ask_specialist(
    source: &Specialist,
    query: &str,
    limit: usize,
    f: &SearchFilters,
    deadline: Duration,
) -> Result<crate::provider::ProviderSearch, String> {
    match tokio::time::timeout(deadline, source.search_with(query, limit, f)).await {
        Ok(found) => found.map_err(|err| err.public_message()),
        Err(_) => Err("timed out".to_owned()),
    }
}

fn display_name(provider: &str) -> &str {
    match provider {
        "searxng" => "SearXNG",
        "brave" => "Brave",
        "tavily" => "Tavily",
        "marginalia" => "Marginalia",
        other => other,
    }
}

/// Canonicalizes `raw` for indexing, refusing URLs with credentials (checked before
/// canonicalizing, which drops fragments) and URLs the crawler would not fetch. The error
/// never contains the URL.
pub(crate) fn indexable(raw: &str) -> Result<Url, EngineError> {
    let url = canonicalize(raw)?;
    if Url::parse(raw.trim()).is_ok_and(|parsed| has_credentials(&parsed)) || has_credentials(&url)
    {
        return Err(EngineError::Refused("the URL carries credentials".into()));
    }
    if !is_crawlable(&url) {
        return Err(EngineError::Refused("the URL is not crawlable".into()));
    }
    Ok(url)
}

/// Whether a fetched page may be stored under its final URL (the redirect target).
pub(crate) fn final_indexable(page: &RawPage, final_url: &Url) -> bool {
    !has_credentials(&page.final_url) && final_url_indexable(final_url)
}

/// Whether a page at `final_url` may be stored there.
pub(crate) fn final_url_indexable(final_url: &Url) -> bool {
    !has_credentials(final_url) && is_crawlable(final_url)
}

/// The URL a domain crawl starts from: a pasted URL's origin, else `https://<domain>/`.
fn seed_origin(domain: &str) -> Result<Url, EngineError> {
    let text = domain.trim();
    let text = if text.contains("://") {
        text.to_owned()
    } else {
        format!("https://{text}")
    };
    let invalid = || DomainError::Invalid(redact_input(domain));
    let mut url = Url::parse(&text).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || has_credentials(&url)
        || url.host_str().is_none()
    {
        return Err(invalid().into());
    }
    url.set_path("/");
    url.set_query(None);
    url.set_fragment(None);
    Ok(canonicalize(url.as_str())?)
}

/// Queues or registers one imported item, counting what happened to it.
fn import_one(
    store: &mut Store,
    prefs: &Prefs,
    caps: &FrontierCaps,
    item: &ImportItem,
    now: i64,
    allow_private: bool,
    report: &mut ImportReport,
) -> Result<(), StoreError> {
    let Ok(url) = Url::parse(item.url.trim()) else {
        report.skipped_other += 1;
        return Ok(());
    };
    // Checked before canonicalizing, which would drop an OAuth fragment.
    if has_credentials(&url) {
        report.skipped_credentials += 1;
        return Ok(());
    }
    // The fetcher refuses these at connect time; counting them here keeps them out of the queue.
    if !allow_private && url.host_str().is_some_and(is_private_ip_host) {
        report.skipped_other += 1;
        return Ok(());
    }
    let source = match item.kind {
        ImportKind::Feed => {
            let Ok(feed) = canonicalize(url.as_str())
                .map_err(|_| ())
                .and_then(|u| is_crawlable(&u).then_some(u).ok_or(()))
            else {
                report.skipped_other += 1;
                return Ok(());
            };
            if feed.host_str().is_some_and(|host| prefs.is_blocked(host)) {
                report.skipped_blocked += 1;
            } else if store.add_feed(&feed, FeedKind::Rss, now)? {
                report.feeds_added += 1;
            } else {
                report.duplicates += 1;
            }
            return Ok(());
        }
        ImportKind::Bookmark => DocSource::Bookmark,
        ImportKind::History { .. } => DocSource::History,
        ImportKind::Starred => DocSource::Starred,
    };
    let candidate = Candidate {
        url,
        priority: priority::IMPORT,
        source,
        depth: 0,
        not_before: now,
        title_hint: None,
    };
    match store.enqueue(&candidate, prefs, caps, now)? {
        EnqueueResult::Added => report.enqueued += 1,
        EnqueueResult::Updated | EnqueueResult::Known => report.duplicates += 1,
        EnqueueResult::Skipped(SkipReason::Credentials) => report.skipped_credentials += 1,
        EnqueueResult::Skipped(SkipReason::Blocked) => report.skipped_blocked += 1,
        EnqueueResult::Skipped(_) => report.skipped_other += 1,
    }
    Ok(())
}

/// A domain (with its subdomains) or one `host:port` origin.
#[derive(Debug, Clone)]
struct HostMatch {
    host: String,
    port: Option<u16>,
}

impl HostMatch {
    fn parse(input: &str) -> Result<HostMatch, DomainError> {
        let invalid = || DomainError::Invalid(redact_input(input));
        let text = input.trim();
        let text = if text.contains("://") {
            text.to_owned()
        } else {
            format!("http://{text}")
        };
        let url = Url::parse(&text).map_err(|_| invalid())?;
        let host = url.host_str().ok_or_else(invalid)?.trim_end_matches('.');
        if host.is_empty() || has_credentials(&url) {
            return Err(invalid());
        }
        Ok(HostMatch {
            host: host.to_owned(),
            port: url.port(),
        })
    }

    /// `key` is a `documents.host` / `frontier.host` value (`host[:port]`).
    fn matches(&self, key: &str) -> bool {
        let (host, port) = split_host_key(key);
        host_in_domain(host, &self.host)
            && self
                .port
                .is_none_or(|want| port.is_some_and(|p| p == want.to_string()))
    }
}

/// Splits a host key into host and port.
pub(crate) fn split_host_key(key: &str) -> (&str, Option<&str>) {
    match key.rsplit_once(':') {
        Some((host, port)) if !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => {
            (host, Some(port))
        }
        _ => (key, None),
    }
}

/// Ids of the documents whose host matches. A row without a host column value (older rows) is
/// matched by parsing its URL.
fn collect_ids(store: &Store, m: &HostMatch) -> Result<Vec<i64>, StoreError> {
    let mut stmt = store
        .conn()
        .prepare("SELECT id, host, CASE WHEN host IS NULL THEN url END FROM documents")?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .filter(|(_, host, url)| match (host, url) {
            (Some(host), _) => m.matches(host),
            (None, Some(url)) => Url::parse(url).is_ok_and(|u| m.matches(&host_key(&u))),
            (None, None) => false,
        })
        .map(|(id, _, _)| id)
        .collect())
}

/// Removes a matching host's frontier rows, feeds, politeness rows and (for a whole domain,
/// not one `host:port`) every crawl approval at or under it.
fn forget_rows(store: &mut Store, m: &HostMatch) -> Result<(), StoreError> {
    let frontier = {
        let mut stmt = store.conn().prepare("SELECT url, host FROM frontier")?;
        stmt.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?
    };
    let feeds = {
        let mut stmt = store.conn().prepare("SELECT url FROM feeds")?;
        stmt.query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    let hosts = {
        let mut stmt = store.conn().prepare("SELECT host FROM hosts")?;
        stmt.query_map([], |row| row.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    let tx = store.conn_mut().transaction()?;
    for (url, host) in frontier {
        if m.matches(&host) {
            tx.execute("DELETE FROM frontier WHERE url = ?1", [url])?;
        }
    }
    for url in feeds {
        if Url::parse(&url).is_ok_and(|u| m.matches(&host_key(&u))) {
            tx.execute("DELETE FROM feeds WHERE url = ?1", [url])?;
        }
    }
    for host in hosts {
        if m.matches(&host) {
            tx.execute("DELETE FROM hosts WHERE host = ?1", [host])?;
        }
    }
    tx.commit()?;
    if m.port.is_none() {
        for approved in store.approved_domains()? {
            if host_in_domain(&approved.domain, &m.host) {
                store.remove_domain(&approved.domain)?;
            }
        }
    }
    Ok(())
}

struct ExportRow {
    id: i64,
    url: String,
    title: String,
    source: DocSource,
    fetched_at: i64,
    pinned: bool,
    markdown: String,
}

#[derive(Serialize)]
struct ExportLine<'a> {
    url: &'a str,
    title: &'a str,
    source: DocSource,
    fetched_at: i64,
    pinned: bool,
    markdown: &'a str,
}

impl ExportRow {
    fn line(&self) -> ExportLine<'_> {
        ExportLine {
            url: &self.url,
            title: &self.title,
            source: self.source,
            fetched_at: self.fetched_at,
            pinned: self.pinned,
            markdown: &self.markdown,
        }
    }
}

/// The next page of documents after id `after`.
fn export_page(store: &Store, after: i64) -> Result<Vec<ExportRow>, StoreError> {
    let mut stmt = store.conn().prepare(
        "SELECT id, url, title, source, fetched_at, pinned, markdown FROM documents
         WHERE id > ?1 ORDER BY id LIMIT ?2",
    )?;
    Ok(stmt
        .query_map(params![after, EXPORT_PAGE], |row| {
            Ok(ExportRow {
                id: row.get(0)?,
                url: row.get(1)?,
                title: row.get(2)?,
                source: row.get(3)?,
                fetched_at: row.get(4)?,
                pinned: row.get(5)?,
                markdown: row.get(6)?,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?)
}

#[cfg(test)]
mod tests {
    #[test]
    fn public_message_hides_internals() {
        let e = EngineError::Browser(BrowserError::NamedProfileDevToolsRefused);
        assert_eq!(
            e.public_message(),
            "named browser profiles are disabled on Windows because DevTools would listen on a local port; set browser.allow_devtools_port = true to allow it (any program on this PC could then control the browser)"
        );
        assert_eq!(
            BrowserError::NamedProfileDevToolsRefused.to_string(),
            e.public_message()
        );
        use crate::browser::BrowserError;
        let e = EngineError::Browser(BrowserError::Launch("/Users/me/chrome: denied".into()));
        assert_eq!(e.public_message(), "the browser could not be driven");
        let e = EngineError::Browser(BrowserError::Cdp("ws://127.0.0.1:1/x".into()));
        assert_eq!(e.public_message(), "the browser could not be driven");
        let e = EngineError::Io(std::io::Error::other("/Users/me/db"));
        assert_eq!(e.public_message(), "internal error");
        let e = EngineError::Store(crate::store::StoreError::Io(std::io::Error::other("/p")));
        assert_eq!(e.public_message(), "index storage error");
        let e = EngineError::Browser(BrowserError::Blocked("http://10.0.0.1/".into()));
        assert!(e.public_message().starts_with("blocked: "));
        let e = EngineError::Browser(BrowserError::Blocked(
            "navigation to https://evil.example/x?q=1 was blocked (net::ERR_BLOCKED_BY_CLIENT)"
                .into(),
        ));
        let text = e.public_message();
        assert!(
            !text.contains("evil.example") && text.contains("[url]"),
            "{text}"
        );
        let long = EngineError::Unsupported("a\nb".repeat(500)).public_message();
        assert!(long.chars().count() <= 300 && !long.contains('\n'));
    }

    use super::*;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn engine_records_scrape_and_search() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        let engine = Engine::open_with_options(config, EngineOptions::default())
            .await
            .unwrap();
        assert_eq!(engine.counters_snapshot().source, "in_process");
        assert!(
            engine
                .scrape("not a url", &ScrapeOptions::default())
                .await
                .is_err()
        );
        let _ = engine.search("test", Mode::Local, 1).await;
        let counters = engine.counters_snapshot();
        assert_eq!(counters.scrape_latency_ms.count, 1);
        assert_eq!(counters.cache_misses, 1);
        assert_eq!(counters.search_latency_ms.count, 1);
    }

    #[tokio::test]
    async fn vector_scan_does_not_need_the_store_lock() {
        use crate::semantic::codec::{DIMS, pack};
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        let engine = Engine::open_with_options(config, EngineOptions::default())
            .await
            .unwrap();
        let path = engine
            .with_store(|s| Ok(s.db_path()))
            .await
            .unwrap()
            .expect("a file-backed store");
        let unit = vec![1.0 / (DIMS as f32).sqrt(); DIMS];
        let packed = pack(std::slice::from_ref(&unit));
        engine
            .with_store(move |s| {
                let id = s.upsert(&NewDocument {
                    url: Url::parse("https://a.test/").unwrap(),
                    title: "a".into(),
                    markdown: "a".into(),
                    text: "a".into(),
                    passages: vec!["a".into()],
                    fetched_at: 1,
                    source: DocSource::AgentFetch,
                })?;
                s.put_doc_vectors(id, "m", &s.test_hash(id), &packed)
            })
            .await
            .unwrap();

        // Another thread holds the store lock for as long as the scan runs.
        let store = Arc::clone(&engine.store);
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let holder = std::thread::spawn(move || {
            let _guard = store.lock().unwrap();
            held_tx.send(()).unwrap();
            release_rx.recv().unwrap();
        });
        held_rx.recv().unwrap();
        let scan = tokio::time::timeout(
            Duration::from_secs(10),
            engine.vector_ids(
                Some(path),
                "m".into(),
                unit.clone(),
                5,
                DocFilter::default(),
            ),
        )
        .await;
        release_tx.send(()).unwrap();
        holder.join().unwrap();
        assert_eq!(
            scan.expect("the scan waited for the store lock")
                .unwrap()
                .len(),
            1
        );
        // No file to reopen (an in-memory store): the scan runs under the lock instead.
        assert_eq!(
            engine
                .vector_ids(None, "m".into(), unit, 5, DocFilter::default())
                .await
                .unwrap()
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn specialist_call_past_its_deadline_is_a_timeout() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(5)))
            .mount(&server)
            .await;
        let mut cfg = crate::config::SpecialistsConfig::default();
        cfg.bases.insert("hackernews".to_owned(), server.uri());
        let built = specialist::build(&cfg, None, None);
        let hn = built
            .iter()
            .find(|s| s.name() == SourceName::Hackernews)
            .unwrap();
        let started = Instant::now();
        let found = ask_specialist(
            hn,
            "rust",
            10,
            &SearchFilters::default(),
            Duration::from_millis(50),
        )
        .await;
        assert_eq!(found.err().as_deref(), Some("timed out"));
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn invalid_provider_url_is_not_echoed() {
        let e = EngineError::Settings(SettingsError::InvalidUrl("http://u:secret@x".into()));
        assert_eq!(e.public_message(), "provider URL must be http or https");
    }

    #[tokio::test]
    async fn update_settings_evicts_down_to_the_new_budget() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: dir.path().to_path_buf(),
            storage_budget_bytes: 1_000_000_000,
            ..Config::default()
        };
        let engine = Engine::open_with(config, FetchLimits::default())
            .await
            .unwrap()
            .with_config_path(dir.path().join("config.toml"));
        // Four ~10 MB documents are well past the 50 MB minimum budget.
        let text = "ownership borrowing lifetimes ".repeat(340_000);
        engine
            .with_store(move |store| {
                for i in 0..4 {
                    let url = Url::parse(&format!("https://big.test/{i}")).unwrap();
                    store.upsert(&NewDocument {
                        url,
                        title: format!("Big {i}"),
                        markdown: text.clone(),
                        text: text.clone(),
                        passages: chunk(&text),
                        fetched_at: i,
                        source: DocSource::AgentFetch,
                    })?;
                }
                Ok(())
            })
            .await
            .unwrap();
        let before = engine.status().await.unwrap();
        assert!(before.db_bytes > 50_000_000, "{}", before.db_bytes);
        assert_eq!(before.documents, 4);

        engine
            .update_settings(&SettingsPatch {
                storage_budget_bytes: Some(50_000_000),
                ..SettingsPatch::default()
            })
            .await
            .unwrap();

        let after = engine.status().await.unwrap();
        assert_eq!(after.budget_bytes, 50_000_000);
        assert!(after.documents < 4, "nothing was evicted");
        assert!(after.db_bytes <= 50_000_000, "{}", after.db_bytes);
        assert_eq!(engine.job_bytes_cap(), 50_000_000);
    }

    #[tokio::test]
    async fn store_failure_still_returns_the_fetched_page() {
        let site = MockServer::start().await;
        let body = "<html><head><title>T</title></head><body><article><p>Some readable text \
                    about ownership and borrowing that is long enough to extract.</p></article>\
                    </body></html>";
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/html"))
            .mount(&site)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        let limits = FetchLimits {
            allow_private: true,
            ..FetchLimits::default()
        };
        let engine = Engine::open_with(config, limits).await.unwrap();
        engine
            .store
            .lock()
            .unwrap()
            .conn()
            .execute_batch("DROP TABLE passages")
            .unwrap();

        let out = engine.fetch_page(&site.uri(), true).await.unwrap();
        assert!(
            matches!(out.indexed, IndexOutcome::Skipped(ref m) if m.starts_with("index error"))
        );
        assert!(out.markdown.contains("ownership"));
    }

    #[test]
    fn public_message_never_carries_a_request_url() {
        let url = "error sending request for url (http://h.test/p?token=s3cret)";
        let network = EngineError::Fetch(FetchError::Network(url.into()));
        assert_eq!(network.public_message(), "fetch error: network error");
        let cut = EngineError::Fetch(FetchError::Interrupted {
            bytes_read: 7,
            cause: Box::new(FetchError::Network(url.into())),
        });
        assert_eq!(
            cut.public_message(),
            "fetch error: network error after 7 bytes"
        );
        // Status and policy phrases stay, as callers act on them.
        let status = EngineError::Fetch(FetchError::Http(404));
        assert_eq!(status.public_message(), "fetch error: HTTP status 404");
    }
}
