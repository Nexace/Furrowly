//! Internal evaluation, benchmark, and integration-test seam.
//!
//! Not part of the front-end interface; exposed only for `furrowly-eval`, benches, and
//! workspace integration tests that seed or inspect internal modules directly.

pub mod backup {
    pub use crate::backup::{
        BACKUP_FORMAT, BackupError, KeyCarry, Manifest, RestoreOptions, create, manifest_path,
        restore, verify,
    };
}
pub use crate::backup::{
    BACKUP_FORMAT, BackupError, KeyCarry, Manifest as BackupManifest, RestoreOptions,
    manifest_path as backup_manifest_path,
};
pub use crate::browser::cdp::CdpConn;
pub use crate::browser::discover::{
    NOT_FOUND_MESSAGE as BROWSER_NOT_FOUND_MESSAGE, discover as discover_browser,
};
pub use crate::browser::proxy::{EgressPolicy, EgressProxy};
pub use crate::browser::safety::SessionLimits;
pub use crate::browser::session::Action as BrowserAction;
pub use crate::browser::{
    ActionResult, BrowserError, BrowserManager, PageAction, PageHandle, Target, WaitFor,
};
pub use crate::budget::{MIN_ALLOWANCE, utc_day};
pub use crate::chunk::{CHUNKER_VERSION, chunk};
pub use crate::crawler::{CrawlDeps, CrawlReport, CrawlScope, Crawler, RunMode, worker_isolation};
pub use crate::dataset::{DatasetSpec, DatasetView};
pub use crate::docs::rustdoc::rustdoc_documents;
pub use crate::docs::{DocsEndpoints, DocsError, Ecosystem, PackageRef, PackageSpec, parse_spec};
pub mod doctor {
    pub use crate::doctor::{
        Options, ProbeOutcome, Report, Status, expected_schema_version, probe_providers, run,
    };
}
pub use crate::doctor::{
    Options as DoctorOptions, ProbeOutcome, Report as DoctorReport, Status as DoctorStatus,
    run as run_doctor,
};
pub use crate::extract::{
    MAX_LINKS_PER_PAGE, PageSignals, Shape, ShapeError, extract, page_signals, shape_html,
    shaped_extract,
};
pub use crate::feedback::Vote;
pub use crate::fetch::{
    Accept, Body, FEED_MAX_BYTES, FetchError, FetchLimits, FetchOptions, FetchOutcome, Fetcher,
    PDF_MAX_BYTES, RawPage, Validators,
};
pub use crate::filters::{Category, FilterError, SearchFilters};
pub use crate::frontier::{
    ApprovedDomain, Candidate, EnqueueResult, FrontierCaps, QueuedUrl, SkipReason,
};
pub use crate::governor::{FixedPower, PauseReason, PowerState, ProcessSampler};
pub use crate::imports::chromium::read_chromium_bookmarks;
pub use crate::imports::netscape::parse_netscape_html;
pub use crate::imports::{ImportItem, ImportKind};
pub use crate::jobs::runner::{JobRunner, RunnerActivity, RunnerOptions, StepHook};
pub use crate::jobs::webhook::{WebhookError, WebhookEvent, WebhookTarget};
pub use crate::jobs::{
    BatchSpec, CrawlSpec, ExtractJobSpec, ItemStatus, JobKind, JobRow, JobStatus, JobsError,
    MAX_RECOVERIES, NewJob,
};
pub use crate::local::{
    Candidate as LocalCandidate, LocalFilter, apply_scores, document_passages, est_tokens,
    hits_for_docs, search_candidates, search_docs, search_package_passages, search_passages,
};
pub use crate::map::{MAP_MAX_LIMIT, MapOptions, MapResult, SitemapMode};
pub use crate::merge::{Origin, SearchResult, rrf_fuse_local};
pub use crate::models::{
    ModelError, ModelFile, ModelManifest, ModelState, install_model, model_state, remove_model,
};
pub use crate::monitor::MonitorError;
pub use crate::monitor::runner::{CheckReport, MonitorRunner, check_due_once};
pub use crate::monitor::store::{EventKind, MonitorEvent, MonitorSpec, Owner};
pub use crate::observability::{CountersSnapshot, log_path};
pub use crate::pack::engine::PackSelection;
pub use crate::pack::read::{read_documents, read_manifest as read_pack_manifest};
pub use crate::pack::write::{PackMeta, PackWriter, WriteReport};
pub use crate::pack::{
    DOCUMENTS_PATH, IMPORT_BATCH, MANIFEST_PATH, PackDocument, PackError, PackManifest,
    PackPackage, estimated_db_bytes,
};
pub use crate::poller::{Allowance, FeedKind, PollCtx, PollReport, poll_due_feeds};
pub use crate::prefs::{Prefs, RuleAction, Topic};
pub use crate::provider::searxng::REDIRECT_REFUSED as SEARXNG_REDIRECT_REFUSED;
pub use crate::provider::specialist::SourceName;
pub use crate::provider::{Brave, BreakerState};
pub use crate::rerank::proto::{
    self as rerank_proto, MAX_DOC_CHARS, MAX_DOCS, RerankRequest, RerankResponse,
};
pub use crate::rerank::{
    RerankError, Reranker, RerankerSpec, RerankerState, RerankerStatus, WorkerStats,
};
pub use crate::research::{
    Limit, ResearchBudget, ResearchBundle, ResearchRequest, SourceFrom, SourceStatus, sanitize,
    untrusted_header as research_untrusted_header,
};
pub use crate::robots::RobotsCache;
pub use crate::schedule::{
    Clock, DAY, INITIAL_FEED_INTERVAL, ManualClock, SITEMAP_INTERVAL, SystemClock, priority,
    url_failure_backoff,
};
pub use crate::scrape::{Formats, RenderMode, ScrapeOptions, ScrapeOutput, ScreenshotOpts};
pub use crate::secrets::{load_secrets, load_secrets_with, secrets_path};
pub use crate::semantic::codec::{
    BYTES_PER_VECTOR, DIMS, DocFilter, MAX_PASSAGES_PER_DOC, model_version, pack, score_packed,
};
pub use crate::semantic::embed::{Embedder, EmbedderSpec, SemanticError};
pub use crate::semantic::similar::{Similar, SimilarMethod, SimilarRequest};
pub use crate::settings::{ProviderPatch, SettingsPatch};
pub use crate::snapshots::{list_snapshots, record_snapshot};
pub use crate::status::{DEADLINE_NOTICE, ScrapeStatus, status_of_error, within};
pub use crate::store::{
    Change, ClearScope, ContentKind, CrawlStatus, DocRecord, DocSource, FetchMeta, NewDocument,
    Store, StoreError,
};
pub use crate::structured::Layer;
pub use crate::structured::extract::{
    ExtractRequest, ExtractTargets, MAX_EXTRACT_URLS, PageExtraction, merge_pages,
};
pub use crate::structured::jschema::ExtractSchema;
pub use crate::team::{
    AuditEntry, Caller, KEY_MAX_MONITORS, REMOTE_BROWSER_REFUSED, REMOTE_MAX_MONITORS, Scope,
    restrict_scrape, tool_decision, tool_scope,
};
pub use crate::urlnorm::{Url, canonicalize, content_hash, host_key};
pub use crate::worker::program::ProgramWorker;
pub use crate::worker::{Isolation, Job, JobOutput, WorkerError, WorkerPool};
