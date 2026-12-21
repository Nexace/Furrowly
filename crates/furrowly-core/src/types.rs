//! Front-end DTOs, value types, and domain helpers re-exported from internal modules.
//!
//! Front ends import through this module (plus [`crate::config`], [`crate::engine`], and
//! [`crate::tools`]) rather than depending on internal module paths directly.

pub use crate::answer::{ANSWER_HEADER, Answer, AnswerDepth};
pub use crate::backup::{
    BackupError, KeyCarry, Manifest as BackupManifest, RestoreOptions,
    manifest_path as backup_manifest_path,
};
pub use crate::browser::discover::{
    NOT_FOUND_MESSAGE as BROWSER_NOT_FOUND_MESSAGE, discover as discover_browser,
};
pub use crate::browser::proxy::EgressPolicy;
pub use crate::browser::{BrowserError, BrowserManager, PageAction, Target, WaitFor};
pub use crate::chunk::chunk;
pub use crate::crawler::{CrawlReport, RunMode, worker_isolation};
pub use crate::dataset::export::{
    json_value as dataset_json_value, sanitize as sanitize_csv_cell, write_csv as write_dataset_csv,
};
pub use crate::dataset::{DEFAULT_MAX_SECONDS, DatasetSpec, DatasetView};
pub use crate::docs::{DocsError, DocsIndexReport, Ecosystem, PackageRef, PackageSpec, parse_spec};
pub use crate::doctor::{
    Options as DoctorOptions, ProbeOutcome, Report as DoctorReport, Status as DoctorStatus,
    run as run_doctor,
};
pub use crate::extract::{Shape, strip_markdown};
pub use crate::feedback::Vote;
pub use crate::feeds::parse_opml;
pub use crate::fetch::{FetchError, FetchLimits};
pub use crate::filters::{Category, FilterError, SearchFilters};
pub use crate::frontier::{Candidate, FrontierCaps, QueuedUrl};
pub use crate::governor::{FixedPower, PowerState, ProcessSampler};
pub use crate::imports::profiles::{Browser, Profile, current_os, discover_profiles};
pub use crate::imports::{
    FileFormat, ImportError, ImportItem, ImportKind, chromium, detect_format, firefox, netscape,
    pocket, raindrop, safari,
};
pub use crate::jobs::webhook::{WebhookEvent, WebhookTarget};
pub use crate::jobs::{
    BatchSpec, CrawlSpec, ExtractJobSpec, ItemStatus, JobKind, JobRow, JobStatus, JobsError,
    MAX_RECOVERIES,
};
pub use crate::map::{MAP_MAX_LIMIT, MapOptions, SitemapMode};
pub use crate::merge::{Origin, SearchResult};
pub use crate::models::{
    ModelError, ModelFile, ModelManifest, ModelState, manifest, manifests, model_state, models_dir,
    remove_model,
};
pub use crate::monitor::MonitorError;
pub use crate::monitor::runner::CheckReport;
pub use crate::monitor::store::{Monitor, MonitorEvent, MonitorSpec, Owner};
pub use crate::observability::{CountersSnapshot, aggregate_log, log_path, redact_value};
pub use crate::office::OfficeKind;
pub use crate::pack::PackError;
pub use crate::pack::engine::PackSelection;
pub use crate::pack::read::read_manifest as read_pack_manifest;
pub use crate::pack::write::PackMeta;
pub use crate::prefs::{Prefs, RuleAction, Topic};
pub use crate::provider::searxng::{
    REDIRECT_LIMIT as SEARXNG_REDIRECT_LIMIT, REDIRECT_REFUSED as SEARXNG_REDIRECT_REFUSED,
};
pub use crate::provider::{BreakerState, ProviderError};
pub use crate::quality::Unusable;
pub use crate::render::{markdown_to_safe_html, markdown_to_safe_html_with};
pub use crate::rerank::{RerankerStatus, WORKER_MISSING, worker_present};
pub use crate::research::{ResearchBudget, sanitize};
pub use crate::schedule::{Clock, ManualClock, SystemClock, priority};
pub use crate::scrape::{Formats, RenderMode, ScrapeOptions, ScrapeOutput, ScreenshotOpts};
pub use crate::secrets::{
    SecretKey, SecretsError, load_api_token_with, load_secrets, load_secrets_with, save_secret,
    secrets_path,
};
pub use crate::semantic::similar::{SimilarMethod, SimilarRequest};
pub use crate::semantic::try_vectors_lock;
pub use crate::settings::{BUDGET_OPTIONS, SettingsError, SettingsPatch, redact_url};
pub use crate::status::{DEADLINE_NOTICE, ScrapeStatus, status_of_error, within};
pub use crate::store::{
    Change, ClearScope, ContentKind, DocRecord, DocSource, FetchMeta, IndexStatus, NewDocument,
    Store, StoreError, VectorStatus,
};
pub use crate::structured::extract::{
    ExtractRequest, ExtractTargets, MAX_EXTRACT_URLS, PageExtraction,
};
pub use crate::structured::jschema::ExtractSchema;
pub use crate::team::{
    AUDIT_LIMIT, ApiKeyInfo, AuditEntry, Caller, Scope, restrict_scrape, tool_decision, tool_scope,
};
pub use crate::urlnorm::{Url, UrlError, canonicalize};
pub use crate::urlpolicy::{has_credentials, is_crawlable};
pub use crate::worker::{Isolation, Job, JobOutput, WorkerError, WorkerPool};
