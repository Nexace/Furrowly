//! Configuration: defaults, TOML file and environment overrides.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use directories::ProjectDirs;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use url::Url;

const QUALIFIER: &str = "dev";
const ORGANIZATION: &str = "furrowly";
const APPLICATION: &str = "furrowly";
const DATA_DIR_ENV: &str = "FURROWLY_DATA_DIR";
const CONFIG_DIR_ENV: &str = "FURROWLY_CONFIG_DIR";
pub(crate) const CONFIG_FILE: &str = "furrowly.toml";

/// A search provider the chain may use, in configured order.
#[derive(Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ProviderConfig {
    Searxng {
        base_url: String,
    },
    Brave {
        #[serde(default)]
        api_key: String,
    },
    Tavily {
        #[serde(default)]
        api_key: String,
    },
    /// `api_key` defaults to Marginalia's shared public key; `base_url` is for tests.
    Marginalia {
        #[serde(default)]
        api_key: Option<String>,
        #[serde(default)]
        base_url: Option<String>,
    },
}

impl ProviderConfig {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Searxng { .. } => "searxng",
            Self::Brave { .. } => "brave",
            Self::Tavily { .. } => "tavily",
            Self::Marginalia { .. } => "marginalia",
        }
    }
}

#[derive(Debug, Clone, serde::Serialize, PartialEq, Eq)]
pub struct ProviderSummary {
    pub name: &'static str,
    pub detail: String,
    pub key_configured: bool,
}

// Manual impl so API keys never reach logs through `Debug`.
impl fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProviderConfig::Searxng { base_url } => f
                .debug_struct("Searxng")
                .field("base_url", &crate::settings::redact_url(base_url))
                .finish(),
            ProviderConfig::Brave { .. } => f
                .debug_struct("Brave")
                .field("api_key", &"<redacted>")
                .finish(),
            ProviderConfig::Tavily { .. } => f
                .debug_struct("Tavily")
                .field("api_key", &"<redacted>")
                .finish(),
            ProviderConfig::Marginalia { api_key, base_url } => f
                .debug_struct("Marginalia")
                .field("api_key", &api_key.as_ref().map(|_| "<redacted>"))
                .field(
                    "base_url",
                    &base_url.as_deref().map(crate::settings::redact_url),
                )
                .finish(),
        }
    }
}

/// Runtime configuration. Missing TOML fields keep their defaults.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub data_dir: PathBuf,
    #[serde(deserialize_with = "de_storage_budget")]
    pub storage_budget_bytes: u64,
    /// Live search providers, tried in order. Empty (the default) means no live search.
    #[serde(deserialize_with = "de_provider_list")]
    pub providers: Vec<ProviderConfig>,
    #[serde(default = "default_true")]
    pub record_history: bool,
    #[serde(default)]
    pub browsing_integration: bool,
    #[serde(default = "default_true")]
    pub http_enabled: bool,
    pub crawl: CrawlConfig,
    pub resources: ResourceConfig,
    pub imports: ImportConfig,
    pub snapshots: SnapshotConfig,
    pub retention: RetentionConfig,
    pub ranking: RankingConfig,
    pub api: ApiConfig,
    pub browser: BrowserConfig,
    pub llm: LlmConfig,
    pub rerank: RerankConfig,
    pub monitors: MonitorConfig,
    pub semantic: SemanticConfig,
    pub specialists: SpecialistsConfig,
    pub team: TeamConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            data_dir: default_data_dir(),
            storage_budget_bytes: 500_000_000,
            providers: Vec::new(),
            record_history: true,
            browsing_integration: false,
            http_enabled: true,
            crawl: CrawlConfig::default(),
            resources: ResourceConfig::default(),
            imports: ImportConfig::default(),
            snapshots: SnapshotConfig::default(),
            retention: RetentionConfig::default(),
            ranking: RankingConfig::default(),
            api: ApiConfig::default(),
            browser: BrowserConfig::default(),
            llm: LlmConfig::default(),
            rerank: RerankConfig::default(),
            monitors: MonitorConfig::default(),
            semantic: SemanticConfig::default(),
            specialists: SpecialistsConfig::default(),
            team: TeamConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct CrawlConfig {
    pub concurrency: usize,
    pub per_host_delay_ms: u64,
    pub max_frontier: u64,
    pub max_frontier_per_host: u64,
    pub domain_max_pages: u32,
    pub domain_max_depth: u8,
    pub discover_from_search: bool,
    pub background_interval_mins: u32,
    pub background_max_runtime_mins: u32,
}

impl Default for CrawlConfig {
    fn default() -> Self {
        Self {
            concurrency: 4,
            per_host_delay_ms: 2000,
            max_frontier: 100_000,
            max_frontier_per_host: 5_000,
            domain_max_pages: 500,
            domain_max_depth: 3,
            discover_from_search: false,
            background_interval_mins: 30,
            background_max_runtime_mins: 20,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ResourceConfig {
    pub memory_target_mb: u32,
    pub cpu_target_percent: u8,
    pub bandwidth_bytes_per_sec: u64,
    pub daily_bandwidth_bytes: u64,
    pub pause_on_battery: bool,
    pub isolate_workers: bool,
    pub worker_memory_mb: u32,
}

impl Default for ResourceConfig {
    fn default() -> Self {
        Self {
            memory_target_mb: 150,
            cpu_target_percent: 25,
            bandwidth_bytes_per_sec: 524_288,
            daily_bandwidth_bytes: 250_000_000,
            pause_on_battery: true,
            isolate_workers: true,
            worker_memory_mb: 512,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ImportConfig {
    pub allow_history: bool,
    pub history_days: u32,
}

impl Default for ImportConfig {
    fn default() -> Self {
        Self {
            allow_history: false,
            history_days: 90,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SnapshotConfig {
    pub enabled: bool,
    pub keep_per_doc: u32,
    pub max_age_days: u32,
}

impl Default for SnapshotConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            keep_per_doc: 5,
            max_age_days: 90,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RetentionConfig {
    pub evict_unaccessed_days: u32,
    pub history_unaccessed_days: u32,
}

impl Default for RetentionConfig {
    fn default() -> Self {
        Self {
            evict_unaccessed_days: 0,
            history_unaccessed_days: 90,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct RankingConfig {
    pub personalize: bool,
}

impl Default for RankingConfig {
    fn default() -> Self {
        Self { personalize: true }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct ApiConfig {
    pub port: u16,
    pub webhook_allow_local: Vec<String>,
    pub max_running_jobs: usize,
    pub job_retention_hours: u32,
}

impl Default for ApiConfig {
    fn default() -> Self {
        Self {
            port: 47615,
            webhook_allow_local: Vec::new(),
            max_running_jobs: 2,
            job_retention_hours: 24,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct BrowserConfig {
    pub enabled: bool,
    /// Opt in to Windows named profiles despite the locally accessible DevTools port.
    pub allow_devtools_port: bool,
    pub executable: Option<PathBuf>,
    pub idle_secs: u64,
    pub render_timeout_secs: u64,
    pub max_sessions: usize,
}

impl Default for BrowserConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            allow_devtools_port: false,
            executable: None,
            idle_secs: 60,
            render_timeout_secs: 30,
            max_sessions: 4,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct LlmConfig {
    pub base_url: Option<Url>,
    pub model: Option<String>,
    pub timeout_secs: u64,
    pub max_input_tokens: usize,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            base_url: None,
            model: None,
            timeout_secs: 60,
            max_input_tokens: 24_000,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
/// Opt-in local reranking. The worker is `furrowly-rerank` beside the `furrowly` executable;
/// in debug builds only, the `FURROWLY_RERANK_BIN` environment variable overrides that path.
pub struct RerankConfig {
    pub enabled: bool,
    pub model: String,
    /// Local results reordered per search (clamped to 1-64). The default 10 is the depth that
    /// passed the offline gate (docs/benchmarks/phase-5.md).
    pub candidates: usize,
    /// Tokens kept per query + document pair (clamped to 8-512); 128 is the gated default.
    pub max_seq_len: usize,
    /// Seconds without a request before the worker unloads (at least 1).
    pub idle_unload_secs: u64,
    pub timeout_ms: u64,
}

impl Default for RerankConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            model: "minilm-l6-int8".into(),
            candidates: 10,
            max_seq_len: 128,
            idle_unload_secs: 60,
            timeout_ms: 2000,
        }
    }
}

/// Whether the semantic search evaluation gate passed (docs/benchmarks/phase-7.md). Set from
/// the gate verdict; while false, `semantic.enabled = true` is refused.
pub const SEMANTIC_GATE_PASSED: bool = true;

/// Page and search monitors (file-only section).
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct MonitorConfig {
    pub desktop_notifications: bool,
    /// At most 200 per data dir (clamped on load).
    pub max_monitors: u32,
    /// Checks running at once (at least 1).
    pub max_concurrent_checks: usize,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            desktop_notifications: true,
            max_monitors: 200,
            max_concurrent_checks: 2,
        }
    }
}

/// Opt-in semantic (vector) search; see [`SEMANTIC_GATE_PASSED`].
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct SemanticConfig {
    pub enabled: bool,
    pub model: String,
    /// Documents taken from the vector scan, 1..=200 (an error outside the range).
    pub candidates: usize,
    pub timeout_ms: u64,
    /// Seconds without a request before the worker unloads (at least 1).
    pub idle_unload_secs: u64,
    pub backlog_docs_per_tick: usize,
}

impl Default for SemanticConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            model: "minilm-l6-embed-int8".into(),
            candidates: 50,
            timeout_ms: 2000,
            idle_unload_secs: 60,
            backlog_docs_per_tick: 16,
        }
    }
}

/// Specialist sources: arXiv, OpenAlex, GitHub, Hacker News, Wikipedia, Stack Exchange.
#[derive(Clone, Deserialize)]
#[serde(default)]
pub struct SpecialistsConfig {
    pub enabled: bool,
    pub arxiv: bool,
    pub openalex: bool,
    pub github: bool,
    pub hackernews: bool,
    pub wikipedia: bool,
    pub stackexchange: bool,
    /// An email or URL for the User-Agent; Wikipedia stays off until it is set.
    pub contact: Option<String>,
    pub stackexchange_key: Option<String>,
    /// Test/advanced seam, file-only: base URL per source (keys in [`SPECIALIST_BASE_KEYS`]).
    pub bases: BTreeMap<String, String>,
}

impl Default for SpecialistsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            arxiv: true,
            openalex: true,
            github: true,
            hackernews: true,
            wikipedia: true,
            stackexchange: true,
            contact: None,
            stackexchange_key: None,
            bases: BTreeMap::new(),
        }
    }
}

// Manual impl so the Stack Exchange key never reaches logs through `Debug`.
impl fmt::Debug for SpecialistsConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpecialistsConfig")
            .field("enabled", &self.enabled)
            .field("arxiv", &self.arxiv)
            .field("openalex", &self.openalex)
            .field("github", &self.github)
            .field("hackernews", &self.hackernews)
            .field("wikipedia", &self.wikipedia)
            .field("stackexchange", &self.stackexchange)
            .field("contact", &self.contact)
            .field(
                "stackexchange_key",
                &self.stackexchange_key.as_ref().map(|_| "<redacted>"),
            )
            .field("bases", &self.bases)
            .finish()
    }
}

const SPECIALIST_BASE_KEYS: [&str; 6] = [
    "arxiv",
    "openalex",
    "github",
    "hackernews",
    "wikipedia",
    "stackexchange",
];

/// Team listener (file-only section). Unset `bind` keeps the API on loopback.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct TeamConfig {
    pub bind: Option<SocketAddr>,
    pub tls_cert: Option<PathBuf>,
    pub tls_key: Option<PathBuf>,
    pub public_hosts: Vec<String>,
}

/// `host` or `host:port`: no scheme, path, query, fragment or userinfo.
fn valid_public_host(entry: &str) -> bool {
    if entry.is_empty()
        || entry.ends_with(':')
        || entry.contains(['/', '?', '#', '@', '\\', '*'])
        || entry.contains(char::is_whitespace)
    {
        return false;
    }
    Url::parse(&format!("http://{entry}"))
        .is_ok_and(|url| url.host_str().is_some() && url.path() == "/")
}

impl Config {
    pub fn provider_summaries(&self) -> Vec<ProviderSummary> {
        self.providers
            .iter()
            .map(|provider| {
                let (detail, key_configured) = match provider {
                    ProviderConfig::Searxng { base_url } => {
                        (crate::settings::redact_url(base_url), false)
                    }
                    ProviderConfig::Brave { api_key } | ProviderConfig::Tavily { api_key } => {
                        let configured = !api_key.trim().is_empty();
                        (
                            if configured {
                                "api key configured"
                            } else {
                                "api key missing"
                            }
                            .to_owned(),
                            configured,
                        )
                    }
                    ProviderConfig::Marginalia { api_key, base_url } => (
                        base_url
                            .as_deref()
                            .map(crate::settings::redact_url)
                            .unwrap_or_else(|| "default endpoint".to_owned()),
                        api_key.as_ref().is_some_and(|key| !key.trim().is_empty()),
                    ),
                };
                ProviderSummary {
                    name: provider.name(),
                    detail,
                    key_configured,
                }
            })
            .collect()
    }

    /// Load from `path`, or the platform config path when `None`. A missing
    /// default file means defaults; an explicit missing `path` is an error.
    /// `FURROWLY_DATA_DIR` overrides `data_dir`.
    pub fn load(path: Option<&Path>) -> Result<Config, ConfigError> {
        let explicit = path.is_some();
        let path = path.map_or_else(|| config_dir().join(CONFIG_FILE), Path::to_path_buf);
        let mut config = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).map_err(|e| parse_error(&path, &text, &e))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound && !explicit => {
                Config::default()
            }
            Err(source) => return Err(ConfigError::Read { path, source }),
        };
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.load(Ordering::Relaxed)
            && warn_if_key_file_readable(&path, &config, &mut std::io::stderr())
        {
            WARNED.store(true, Ordering::Relaxed);
        }
        // An unreadable credentials file (wrong permissions, bad TOML) must not stop the whole
        // program: say so once and carry on without stored keys.
        let credentials = match crate::secrets::load_secrets(&crate::secrets::secrets_path(
            path.parent().unwrap_or(Path::new(".")),
        )) {
            Ok(found) => found,
            Err(e) => {
                eprintln!("furrowly: credentials.toml ignored: {e}");
                crate::secrets::Secrets::default()
            }
        };
        // Precedence: environment, then credentials.toml, then an inline key (kept for old files).
        for provider in &mut config.providers {
            match provider {
                ProviderConfig::Brave { api_key } => {
                    if let Some(found) = &credentials.brave_api_key {
                        api_key.clone_from(found);
                    }
                }
                ProviderConfig::Tavily { api_key } => {
                    if let Some(found) = &credentials.tavily_api_key {
                        api_key.clone_from(found);
                    }
                }
                ProviderConfig::Marginalia { api_key, .. }
                    if credentials.marginalia_api_key.is_some() =>
                {
                    api_key.clone_from(&credentials.marginalia_api_key);
                }
                _ => {}
            }
        }
        if credentials.stackexchange_key.is_some() {
            config.specialists.stackexchange_key = credentials.stackexchange_key;
        }
        apply_data_dir_env(&mut config, std::env::var_os(DATA_DIR_ENV).as_deref());
        config.rerank.candidates = config.rerank.candidates.clamp(1, 64);
        // The worker refuses --max-len outside 8..=512, and an idle limit of 0 would unload it
        // between every request.
        config.rerank.max_seq_len = config.rerank.max_seq_len.clamp(8, 512);
        config.rerank.idle_unload_secs = config.rerank.idle_unload_secs.max(1);
        config.semantic.idle_unload_secs = config.semantic.idle_unload_secs.max(1);
        config.monitors.max_monitors = config.monitors.max_monitors.min(200);
        config.monitors.max_concurrent_checks = config.monitors.max_concurrent_checks.clamp(1, 16);
        config.validate()?;
        Ok(config)
    }

    /// The gate is a parameter so tests can exercise the refusal while the constant is true.
    fn validate_semantic(&self, gate_passed: bool) -> Result<(), ConfigError> {
        if self.semantic.enabled && !gate_passed {
            return Err(ConfigError::Invalid(
                "semantic search did not pass its evaluation gate; see docs/benchmarks/phase-7.md"
                    .into(),
            ));
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.storage_budget_bytes < 50_000_000 {
            return Err(ConfigError::Invalid(format!(
                "storage_budget_bytes must be at least 50000000, got {}",
                self.storage_budget_bytes
            )));
        }
        if !(1..=16).contains(&self.crawl.concurrency) {
            return Err(ConfigError::Invalid(format!(
                "crawl.concurrency must be 1..=16, got {}",
                self.crawl.concurrency
            )));
        }
        if !(1..=100).contains(&self.resources.cpu_target_percent) {
            return Err(ConfigError::Invalid(format!(
                "resources.cpu_target_percent must be 1..=100, got {}",
                self.resources.cpu_target_percent
            )));
        }
        if !(1..=1439).contains(&self.crawl.background_interval_mins) {
            return Err(ConfigError::Invalid(format!(
                "crawl.background_interval_mins must be 1..=1439, got {}",
                self.crawl.background_interval_mins
            )));
        }
        if self.api.port == 0 {
            return Err(ConfigError::Invalid("api.port must not be 0".into()));
        }
        if !(1..=8).contains(&self.api.max_running_jobs) {
            return Err(ConfigError::Invalid(format!(
                "api.max_running_jobs must be 1..=8, got {}",
                self.api.max_running_jobs
            )));
        }
        for entry in &self.api.webhook_allow_local {
            let url = Url::parse(entry).map_err(|_| {
                ConfigError::Invalid(format!(
                    "api.webhook_allow_local entry {entry:?} is not a URL"
                ))
            })?;
            if !matches!(url.scheme(), "http" | "https")
                || url.host_str().is_none()
                || url.path() != "/"
                || url.query().is_some()
                || url.fragment().is_some()
            {
                return Err(ConfigError::Invalid(format!(
                    "api.webhook_allow_local entry {entry:?} must be an origin (scheme://host[:port])"
                )));
            }
        }
        if let Some(base_url) = &self.llm.base_url {
            if !base_url.username().is_empty() || base_url.password().is_some() {
                return Err(ConfigError::Invalid(
                    "llm.base_url must not contain credentials (use llm_api_key)".into(),
                ));
            }
            let loopback = matches!(
                base_url.host_str(),
                Some("localhost" | "127.0.0.1" | "[::1]")
            );
            if base_url.scheme() != "https" && !(base_url.scheme() == "http" && loopback) {
                return Err(ConfigError::Invalid(format!(
                    "llm.base_url {base_url} must be https, or http on localhost"
                )));
            }
            if self.llm.timeout_secs == 0 {
                return Err(ConfigError::Invalid(
                    "llm.timeout_secs must be at least 1".into(),
                ));
            }
            if self.llm.model.is_none() {
                return Err(ConfigError::Invalid(
                    "llm.model must be set when llm.base_url is set".into(),
                ));
            }
        }
        if !(1..=200).contains(&self.semantic.candidates) {
            return Err(ConfigError::Invalid(format!(
                "semantic.candidates must be 1..=200, got {}",
                self.semantic.candidates
            )));
        }
        if !(100..=60_000).contains(&self.semantic.timeout_ms) {
            return Err(ConfigError::Invalid(format!(
                "semantic.timeout_ms must be 100..=60000, got {}",
                self.semantic.timeout_ms
            )));
        }
        if !(1..=256).contains(&self.semantic.backlog_docs_per_tick) {
            return Err(ConfigError::Invalid(format!(
                "semantic.backlog_docs_per_tick must be 1..=256, got {}",
                self.semantic.backlog_docs_per_tick
            )));
        }
        self.validate_semantic(SEMANTIC_GATE_PASSED)?;
        if let Some(contact) = &self.specialists.contact
            && (contact.chars().count() > 200 || contact.chars().any(char::is_control))
        {
            return Err(ConfigError::Invalid(
                "specialists.contact must be at most 200 characters with no control characters"
                    .into(),
            ));
        }
        for (name, base) in &self.specialists.bases {
            let ok_url = Url::parse(base).is_ok_and(|url| {
                matches!(url.scheme(), "http" | "https") && url.host_str().is_some()
            });
            if !SPECIALIST_BASE_KEYS.contains(&name.as_str()) || !ok_url {
                return Err(ConfigError::Invalid(format!(
                    "specialists.bases.{name} must name a known source ({}) with an http(s) URL",
                    SPECIALIST_BASE_KEYS.join(", ")
                )));
            }
        }
        if let Some(bind) = self.team.bind
            && !bind.ip().is_loopback()
            && (self.team.tls_cert.is_none()
                || self.team.tls_key.is_none()
                || self.team.public_hosts.is_empty())
        {
            return Err(ConfigError::Invalid(
                "team.bind off loopback needs team.tls_cert, team.tls_key and team.public_hosts"
                    .into(),
            ));
        }
        for host in &self.team.public_hosts {
            if !valid_public_host(host) {
                return Err(ConfigError::Invalid(format!(
                    "team.public_hosts entry {host:?} must be host or host:port, without scheme or path"
                )));
            }
        }
        Ok(())
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("furrowly.db")
    }
}

/// Provider types that no longer exist. An entry naming one is dropped, with a warning, so an
/// old config file or settings payload still loads.
const REMOVED_PROVIDERS: [&str; 1] = ["duckduckgo"];

/// Printed at most once per process.
pub const REMOVED_PROVIDER_WARNING: &str = "warning: the DuckDuckGo search provider was removed; \
     ignoring its [[providers]] entry. Configure searxng, tavily or brave in furrowly.toml, \
     or use --mode local.";

static REMOVED_WARNED: AtomicBool = AtomicBool::new(false);

/// Drops entries whose `type` is a removed provider, then parses the rest as `T`.
fn known_providers<T: DeserializeOwned, E: serde::de::Error>(
    raw: Vec<serde_json::Value>,
) -> Result<Vec<T>, E> {
    let mut kept = Vec::with_capacity(raw.len());
    for entry in raw {
        let kind = entry.get("type").and_then(serde_json::Value::as_str);
        if kind.is_some_and(|kind| REMOVED_PROVIDERS.contains(&kind)) {
            if !REMOVED_WARNED.swap(true, Ordering::Relaxed) {
                eprintln!("{REMOVED_PROVIDER_WARNING}");
            }
            continue;
        }
        kept.push(serde_json::from_value(entry).map_err(E::custom)?);
    }
    Ok(kept)
}

/// A provider list (config file or settings patch) that tolerates removed provider types.
pub fn de_provider_list<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: DeserializeOwned,
{
    known_providers(Vec::deserialize(deserializer)?)
}

/// [`de_provider_list`] for an optional list; the field needs `#[serde(default)]`.
pub fn de_opt_provider_list<'de, D, T>(deserializer: D) -> Result<Option<Vec<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: DeserializeOwned,
{
    Option::<Vec<serde_json::Value>>::deserialize(deserializer)?
        .map(known_providers)
        .transpose()
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error(transparent)]
    Secrets(#[from] crate::secrets::SecretsError),
    #[error("failed to read config file {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse config file {path} at line {line}, column {column}: {message}")]
    Parse {
        path: PathBuf,
        line: usize,
        column: usize,
        message: String,
    },
    #[error("failed to write config file {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid size {0:?}: expected bytes or a number with KB, MB or GB")]
    InvalidSize(String),
    #[error("invalid configuration: {0}")]
    Invalid(String),
}

/// Builds a [`ConfigError::Parse`] without toml's quoted source line (it may hold an API key);
/// a message that could quote the offending value is cut at its first quote.
pub(crate) fn parse_error(path: &Path, text: &str, e: &toml::de::Error) -> ConfigError {
    let start = e.span().map_or(0, |s| s.start.min(text.len()));
    let before = text.get(..start).unwrap_or("");
    let line = before.matches('\n').count() + 1;
    let column = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
    // "unknown variant/field" and "missing field" names come from the config vocabulary. Every
    // other message may quote the offending value (a pasted key), so it is cut at the first quote.
    let raw = e.message();
    let message = if raw.starts_with("unknown ") || raw.starts_with("missing ") {
        raw.to_owned()
    } else {
        match raw.find(['`', '"']) {
            Some(i) => format!("{} (value hidden)", raw[..i].trim_end()),
            None => raw.to_owned(),
        }
    };
    ConfigError::Parse {
        path: path.to_path_buf(),
        line,
        column,
        message,
    }
}

/// On Unix, warns (never printing a key) when a config file that holds a provider or
/// StackExchange key can be read by group or others. Returns whether it warned.
pub(crate) fn warn_if_key_file_readable(
    path: &Path,
    config: &Config,
    out: &mut dyn std::io::Write,
) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let has_key = config.specialists.stackexchange_key.is_some()
            || config.providers.iter().any(|p| match p {
                ProviderConfig::Brave { api_key } | ProviderConfig::Tavily { api_key } => {
                    !api_key.trim().is_empty()
                }
                ProviderConfig::Marginalia { api_key, .. } => api_key.is_some(),
                ProviderConfig::Searxng { .. } => false,
            });
        let mode = std::fs::metadata(path).map(|m| m.permissions().mode() & 0o777);
        if has_key && mode.is_ok_and(|m| m & 0o077 != 0) {
            let _ = writeln!(
                out,
                "furrowly: warning: {} holds API keys and is readable by other users; run: chmod 600 {}",
                path.display(),
                path.display()
            );
            let _ = writeln!(
                out,
                "furrowly: use settings or furrowly secret set to store keys safely in credentials.toml"
            );
            return true;
        }
    }
    #[cfg(not(unix))]
    let _ = (path, config, out);
    false
}

/// Parse `"500"`, `"500MB"`, `"1GB"` or `"10 gb"` into bytes (decimal units).
pub fn parse_size(s: &str) -> Result<u64, ConfigError> {
    let s = s.trim();
    let digits = s.bytes().take_while(u8::is_ascii_digit).count();
    let (number, unit) = s.split_at(digits);
    let value: u64 = number
        .parse()
        .map_err(|_| ConfigError::InvalidSize(s.to_owned()))?;
    let factor = match unit.trim().to_ascii_uppercase().as_str() {
        "" => 1,
        "KB" => 1_000,
        "MB" => 1_000_000,
        "GB" => 1_000_000_000,
        _ => return Err(ConfigError::InvalidSize(s.to_owned())),
    };
    value
        .checked_mul(factor)
        .ok_or_else(|| ConfigError::InvalidSize(s.to_owned()))
}

#[derive(Deserialize)]
#[serde(untagged)]
enum SizeValue {
    Bytes(u64),
    Text(String),
}

fn de_storage_budget<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    match SizeValue::deserialize(deserializer)? {
        SizeValue::Bytes(bytes) => Ok(bytes),
        SizeValue::Text(text) => parse_size(&text).map_err(serde::de::Error::custom),
    }
}

fn default_true() -> bool {
    true
}

fn project_dirs() -> Option<ProjectDirs> {
    ProjectDirs::from(QUALIFIER, ORGANIZATION, APPLICATION)
}

fn default_data_dir() -> PathBuf {
    project_dirs().map_or_else(
        || PathBuf::from(".furrowly"),
        |dirs| dirs.data_dir().to_path_buf(),
    )
}

/// `FURROWLY_CONFIG_DIR`, else the platform config directory.
pub fn config_dir() -> PathBuf {
    match std::env::var_os(CONFIG_DIR_ENV).filter(|dir| !dir.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => project_dirs().map_or_else(
            || PathBuf::from("."),
            |dirs| dirs.config_dir().to_path_buf(),
        ),
    }
}

fn apply_data_dir_env(config: &mut Config, value: Option<&OsStr>) {
    if let Some(dir) = value.filter(|dir| !dir.is_empty()) {
        config.data_dir = PathBuf::from(dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[cfg(unix)]
    #[test]
    fn a_loose_credentials_file_is_ignored_not_fatal() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, path) = write_toml("[[providers]]\ntype = \"brave\"\n");
        let credentials = dir.path().join("credentials.toml");
        crate::secrets::save_secret(&credentials, crate::secrets::SecretKey::Brave, "stored")
            .unwrap();
        std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o644)).unwrap();
        let c = Config::load(Some(&path)).unwrap();
        assert_eq!(
            c.providers,
            vec![ProviderConfig::Brave {
                api_key: String::new()
            }]
        );
    }

    #[test]
    fn loads_provider_and_specialist_credentials() {
        let _env = crate::secrets::TEST_ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (dir, path) = write_toml(
            "[[providers]]\ntype = \"brave\"\n[[providers]]\ntype = \"tavily\"\napi_key = \"\"\n[[providers]]\ntype = \"marginalia\"\n",
        );
        let credentials = dir.path().join("credentials.toml");
        for key in [
            crate::secrets::SecretKey::Brave,
            crate::secrets::SecretKey::Tavily,
            crate::secrets::SecretKey::Marginalia,
            crate::secrets::SecretKey::StackExchange,
        ] {
            crate::secrets::save_secret(&credentials, key, "stored").unwrap();
        }
        let c = Config::load(Some(&path)).unwrap();
        assert_eq!(
            c.providers,
            vec![
                ProviderConfig::Brave {
                    api_key: "stored".into()
                },
                ProviderConfig::Tavily {
                    api_key: "stored".into()
                },
                ProviderConfig::Marginalia {
                    api_key: Some("stored".into()),
                    base_url: None
                },
            ]
        );
        assert_eq!(c.specialists.stackexchange_key.as_deref(), Some("stored"));
    }
    #[test]
    fn provider_summaries_hide_keys_and_queries() {
        let c = Config {
            providers: vec![
                ProviderConfig::Searxng {
                    base_url: "https://user:pass@host/path?key=FAKE".into(),
                },
                ProviderConfig::Brave {
                    api_key: "FAKE".into(),
                },
                ProviderConfig::Tavily {
                    api_key: " ".into(),
                },
                ProviderConfig::Marginalia {
                    api_key: Some("FAKE".into()),
                    base_url: Some("https://host/?key=FAKE".into()),
                },
            ],
            ..Config::default()
        };
        let s = c.provider_summaries();
        let serialized = serde_json::to_string(&s).unwrap();
        assert!(
            !serialized.contains("FAKE")
                && !serialized.contains('?')
                && !serialized.contains("user:pass"),
            "{serialized}"
        );
        assert_eq!(
            s.iter().map(|x| x.key_configured).collect::<Vec<_>>(),
            [false, true, false, true]
        );
    }

    #[test]
    fn parse_error_never_quotes_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("furrowly.toml");
        for text in [
            "[[providers]]\ntype = \"brave\"\napi_key = \"FAKEKEY123 oops\n",
            "[[providers]]\ntype = \"brave\"\napi_key = FAKEKEY123\n",
            "[[providers]]\ntype = \"brave\"\napi_key = \"FAKEKEY123\"\nextra = [\n",
            "[[providers]]\ntype = \"brave\"\napi_key = \"ab\\\"FAKEKEY123\"\nextra = [\n",
            "[specialists]\nstackexchange_key = 5\n[[providers]]\ntype = \"brave\"\napi_key = true\n",
        ] {
            std::fs::write(&path, text).unwrap();
            let err = Config::load(Some(&path)).unwrap_err();
            let shown = format!("{err} {err:?}");
            assert!(!shown.contains("FAKEKEY123"), "{shown}");
            assert!(
                matches!(err, ConfigError::Parse { line, .. } if line >= 2),
                "{shown}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn warns_once_for_readable_key_file_without_the_key() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("furrowly.toml");
        std::fs::write(
            &path,
            "[[providers]]\ntype = \"brave\"\napi_key = \"FAKEKEY123\"\n",
        )
        .unwrap();
        let config: Config = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let set = |m| std::fs::set_permissions(&path, std::fs::Permissions::from_mode(m)).unwrap();
        set(0o644);
        let mut out = Vec::new();
        assert!(warn_if_key_file_readable(&path, &config, &mut out));
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.contains("chmod 600") && !out.contains("FAKEKEY123"),
            "{out}"
        );
        assert!(out.contains("furrowly secret set"));
        set(0o600);
        assert!(!warn_if_key_file_readable(&path, &config, &mut Vec::new()));
        set(0o644);
        let keyless: Config = toml::from_str("").unwrap();
        assert!(!warn_if_key_file_readable(&path, &keyless, &mut Vec::new()));
    }

    fn write_toml(contents: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("furrowly.toml");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(contents.as_bytes()).unwrap();
        (dir, path)
    }

    #[test]
    fn the_sample_config_loads_and_keeps_the_defaults() {
        let (_dir, file) = write_toml(include_str!("../../../docs/furrowly.sample.toml"));
        let c = Config::load(Some(&file)).unwrap();
        assert!(!c.semantic.enabled && c.team.bind.is_none());
        assert_eq!(c.monitors.max_monitors, 200);
        assert_eq!(c.semantic.model, "minilm-l6-embed-int8");
        assert!(c.specialists.arxiv && c.specialists.contact.is_none());
    }

    #[test]
    fn defaults_match_spec() {
        let c = Config::default();
        assert_eq!(c.storage_budget_bytes, 500_000_000);
        assert!(c.providers.is_empty());
    }

    #[test]
    fn toml_overrides_and_provider_order() {
        let (_dir, file) = write_toml(
            r#"
storage_budget_bytes = 1_000_000_000

[[providers]]
type = "searxng"
base_url = "http://localhost:8888"

[[providers]]
type = "tavily"
api_key = "k"
"#,
        );
        let c = Config::load(Some(&file)).unwrap();
        assert_eq!(c.storage_budget_bytes, 1_000_000_000);
        assert_eq!(
            c.providers,
            vec![
                ProviderConfig::Searxng {
                    base_url: "http://localhost:8888".into()
                },
                ProviderConfig::Tavily {
                    api_key: "k".into()
                },
            ]
        );
    }

    #[test]
    fn removed_duckduckgo_entry_is_dropped_not_an_error() {
        let (_dir, file) = write_toml(
            r#"
ddg_min_interval_secs = 2

[[providers]]
type = "duckduckgo"

[[providers]]
type = "searxng"
base_url = "http://localhost:8888"
"#,
        );
        let c = Config::load(Some(&file)).unwrap();
        assert_eq!(
            c.providers,
            vec![ProviderConfig::Searxng {
                base_url: "http://localhost:8888".into()
            }]
        );
        assert!(REMOVED_WARNED.load(Ordering::Relaxed));

        let (_dir, file) = write_toml("[[providers]]\ntype = \"duckduckgo\"\n");
        assert!(Config::load(Some(&file)).unwrap().providers.is_empty());
    }

    #[test]
    fn unknown_provider_type_is_still_an_error() {
        let (_dir, file) = write_toml("[[providers]]\ntype = \"bing\"\n");
        let err = Config::load(Some(&file)).unwrap_err().to_string();
        assert!(err.contains("bing"), "{err}");
        let (_dir, file) = write_toml("[[providers]]\ntype = \"brave\"\n");
        assert!(Config::load(Some(&file)).is_ok());
    }

    #[test]
    fn env_data_dir_wins() {
        let mut c = Config::default();
        apply_data_dir_env(&mut c, Some(OsStr::new("/tmp/x")));
        assert_eq!(c.data_dir, PathBuf::from("/tmp/x"));
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        let (_dir, file) = write_toml("storage_budget_bytes = 500_000_000\n");
        let c = Config::load(Some(&file)).unwrap();
        assert!(c.providers.is_empty());
    }

    #[test]
    fn phase2_defaults_match_spec() {
        let c = Config::default();
        assert_eq!(c.crawl.concurrency, 4);
        assert_eq!(c.crawl.per_host_delay_ms, 2000);
        assert_eq!(c.resources.daily_bandwidth_bytes, 250_000_000);
        assert!(!c.imports.allow_history);
        assert!(!c.crawl.discover_from_search);
        assert_eq!(c.snapshots.keep_per_doc, 5);
        assert!(c.ranking.personalize);
    }

    #[test]
    fn size_presets() {
        assert_eq!(parse_size("500MB").unwrap(), 500_000_000);
        assert_eq!(parse_size("1GB").unwrap(), 1_000_000_000);
        assert_eq!(parse_size("10 gb").unwrap(), 10_000_000_000);
        assert_eq!(parse_size("12345").unwrap(), 12_345);
        assert!(parse_size("ten").is_err());
    }

    #[test]
    fn toml_budget_string_and_sections() {
        let (_dir, file) =
            write_toml("storage_budget_bytes = \"5GB\"\n\n[crawl]\nconcurrency = 2\n");
        let c = Config::load(Some(&file)).unwrap();
        assert_eq!(c.storage_budget_bytes, 5_000_000_000);
        assert_eq!(c.crawl.concurrency, 2);
        assert_eq!(c.crawl.per_host_delay_ms, 2000);
    }

    #[test]
    fn validate_rejects_tiny_budget_and_bad_concurrency() {
        let tiny = Config {
            storage_budget_bytes: 10_000_000,
            ..Config::default()
        };
        assert!(tiny.validate().is_err());

        for concurrency in [0, 17] {
            let c = Config {
                crawl: CrawlConfig {
                    concurrency,
                    ..CrawlConfig::default()
                },
                ..Config::default()
            };
            assert!(c.validate().is_err());
        }
    }

    #[test]
    fn validate_rejects_bad_cpu_and_background_interval() {
        for cpu_target_percent in [0, 101] {
            let c = Config {
                resources: ResourceConfig {
                    cpu_target_percent,
                    ..ResourceConfig::default()
                },
                ..Config::default()
            };
            assert!(c.validate().is_err());
        }

        for background_interval_mins in [0, 1440] {
            let c = Config {
                crawl: CrawlConfig {
                    background_interval_mins,
                    ..CrawlConfig::default()
                },
                ..Config::default()
            };
            assert!(c.validate().is_err());
        }

        assert!(Config::default().validate().is_ok());
    }

    #[test]
    fn config_dir_env_override() {
        // SAFETY: test-only; no other test reads this variable.
        unsafe { std::env::set_var("FURROWLY_CONFIG_DIR", "/tmp/c") };
        assert_eq!(config_dir(), PathBuf::from("/tmp/c"));
        unsafe { std::env::remove_var("FURROWLY_CONFIG_DIR") };
    }

    #[test]
    fn explicit_missing_file_errors() {
        let dir = tempfile::tempdir().unwrap();
        let err = Config::load(Some(&dir.path().join("absent.toml"))).unwrap_err();
        assert!(matches!(err, ConfigError::Read { .. }));
    }

    #[test]
    fn api_key_providers_parse() {
        let (_dir, file) = write_toml(
            r#"
[[providers]]
type = "brave"
api_key = "b"

[[providers]]
type = "tavily"
api_key = "t"
"#,
        );
        let c = Config::load(Some(&file)).unwrap();
        assert_eq!(
            c.providers,
            vec![
                ProviderConfig::Brave {
                    api_key: "b".into()
                },
                ProviderConfig::Tavily {
                    api_key: "t".into()
                }
            ]
        );
    }

    #[test]
    fn marginalia_parses_with_and_without_optional_fields() {
        let (_dir, file) = write_toml(
            r#"
[[providers]]
type = "marginalia"

[[providers]]
type = "marginalia"
api_key = "m"
base_url = "http://localhost:9"
"#,
        );
        let c = Config::load(Some(&file)).unwrap();
        assert_eq!(
            c.providers,
            vec![
                ProviderConfig::Marginalia {
                    api_key: None,
                    base_url: None
                },
                ProviderConfig::Marginalia {
                    api_key: Some("m".into()),
                    base_url: Some("http://localhost:9".into())
                }
            ]
        );
    }

    #[test]
    fn debug_redacts_api_keys() {
        for cfg in [
            ProviderConfig::Brave {
                api_key: "sekret".into(),
            },
            ProviderConfig::Tavily {
                api_key: "sekret".into(),
            },
            ProviderConfig::Marginalia {
                api_key: Some("sekret".into()),
                base_url: None,
            },
            ProviderConfig::Searxng {
                base_url: "https://u:sekret@searx.example/?token=sekret".into(),
            },
            ProviderConfig::Marginalia {
                api_key: None,
                base_url: Some("https://u:sekret@marginalia.example/?token=sekret".into()),
            },
        ] {
            let shown = format!("{cfg:?}");
            assert!(
                shown.contains("<redacted>")
                    || shown.contains("searx.example/")
                    || shown.contains("marginalia.example/"),
                "{shown}"
            );
            assert!(!shown.contains("sekret"), "{shown}");
        }
    }

    #[test]
    fn db_path_is_in_data_dir() {
        let c = Config {
            data_dir: PathBuf::from("/data"),
            ..Config::default()
        };
        assert_eq!(c.db_path(), PathBuf::from("/data/furrowly.db"));
    }

    fn llm_config(base_url: &str, model: Option<&str>) -> Config {
        Config {
            llm: LlmConfig {
                base_url: Some(base_url.parse().unwrap()),
                model: model.map(Into::into),
                ..LlmConfig::default()
            },
            ..Config::default()
        }
    }

    fn webhook_allow(entry: &str) -> Config {
        Config {
            api: ApiConfig {
                webhook_allow_local: vec![entry.into()],
                ..ApiConfig::default()
            },
            ..Config::default()
        }
    }

    #[test]
    fn webhook_allow_local_rejects_non_http_schemes() {
        assert!(webhook_allow("ftp://localhost:21").validate().is_err());
        assert!(webhook_allow("http://localhost:5678").validate().is_ok());
    }

    #[test]
    fn phase6_defaults() {
        let c = Config::default();
        assert_eq!(c.api.port, 47615);
        assert!(c.api.webhook_allow_local.is_empty());
        assert_eq!(c.api.max_running_jobs, 2);
        assert_eq!(c.api.job_retention_hours, 24);
        assert!(c.browser.enabled);
        assert!(!c.browser.allow_devtools_port);
        assert!(c.browser.executable.is_none());
        assert_eq!(c.browser.idle_secs, 60);
        assert_eq!(c.browser.render_timeout_secs, 30);
        assert_eq!(c.browser.max_sessions, 4);
        assert!(c.llm.base_url.is_none());
        assert_eq!(c.llm.timeout_secs, 60);
        assert_eq!(c.llm.max_input_tokens, 24_000);
    }

    #[test]
    fn phase6_sections_parse_and_defaults_fill() {
        let (_dir, file) = write_toml(
            r#"
[api]
port = 8080

[browser]
enabled = false
executable = "/opt/chrome"
allow_devtools_port = true

[llm]
base_url = "http://localhost:11434/v1"
model = "llama3"
"#,
        );
        let c = Config::load(Some(&file)).unwrap();
        assert_eq!(c.api.port, 8080);
        assert_eq!(c.api.max_running_jobs, 2);
        assert!(!c.browser.enabled);
        assert!(c.browser.allow_devtools_port);
        assert_eq!(
            c.browser.executable.as_deref(),
            Some(Path::new("/opt/chrome"))
        );
        assert_eq!(c.browser.idle_secs, 60);
        assert_eq!(
            c.llm.base_url.as_ref().map(Url::as_str),
            Some("http://localhost:11434/v1")
        );
        assert_eq!(c.llm.model.as_deref(), Some("llama3"));
        assert_eq!(c.llm.timeout_secs, 60);
    }

    #[test]
    fn llm_http_only_on_loopback() {
        for ok in [
            "http://localhost:11434/v1",
            "http://127.0.0.1:11434/v1",
            "http://[::1]:11434/v1",
            "https://api.example.com/v1",
        ] {
            assert!(llm_config(ok, Some("m")).validate().is_ok(), "{ok}");
        }
        for bad in ["http://example.com/v1", "http://10.0.0.2:11434/v1"] {
            assert!(llm_config(bad, Some("m")).validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn llm_base_url_refuses_userinfo() {
        for bad in [
            "https://u:p@api.example.com/v1",
            "https://user@api.example.com/v1",
            "http://u:p@localhost:11434/v1",
        ] {
            assert!(llm_config(bad, Some("m")).validate().is_err(), "{bad}");
        }
    }

    #[test]
    fn llm_timeout_must_be_positive() {
        let mut c = llm_config("https://api.example.com/v1", Some("m"));
        c.llm.timeout_secs = 0;
        assert!(c.validate().is_err());
        c.llm.timeout_secs = 1;
        assert!(c.validate().is_ok());
    }

    #[test]
    fn llm_base_url_needs_model() {
        assert!(
            llm_config("https://api.example.com/v1", None)
                .validate()
                .is_err()
        );
        assert!(
            llm_config("https://api.example.com/v1", Some("m"))
                .validate()
                .is_ok()
        );
    }

    #[test]
    fn webhook_allow_local_rejects_paths() {
        assert!(webhook_allow("http://localhost:5678").validate().is_ok());
        assert!(webhook_allow("http://localhost:5678/").validate().is_ok());
        assert!(
            webhook_allow("http://localhost:5678/hook")
                .validate()
                .is_err()
        );
        assert!(
            webhook_allow("http://localhost:5678/?a=1")
                .validate()
                .is_err()
        );
        assert!(
            webhook_allow("http://localhost:5678/#frag")
                .validate()
                .is_err()
        );
        assert!(webhook_allow("localhost:5678").validate().is_err());
    }

    #[test]
    fn validate_rejects_bad_api_settings() {
        let zero_port = Config {
            api: ApiConfig {
                port: 0,
                ..ApiConfig::default()
            },
            ..Config::default()
        };
        assert!(zero_port.validate().is_err());

        for max_running_jobs in [0, 9] {
            let c = Config {
                api: ApiConfig {
                    max_running_jobs,
                    ..ApiConfig::default()
                },
                ..Config::default()
            };
            assert!(c.validate().is_err(), "{max_running_jobs}");
        }
        for max_running_jobs in [1, 8] {
            let c = Config {
                api: ApiConfig {
                    max_running_jobs,
                    ..ApiConfig::default()
                },
                ..Config::default()
            };
            assert!(c.validate().is_ok(), "{max_running_jobs}");
        }
    }

    #[test]
    fn rerank_defaults_match_plan() {
        let r = Config::default().rerank;
        assert!(!r.enabled);
        assert_eq!(r.model, "minilm-l6-int8");
        assert_eq!(
            (
                r.candidates,
                r.max_seq_len,
                r.idle_unload_secs,
                r.timeout_ms
            ),
            (10, 128, 60, 2000)
        );
    }

    #[test]
    fn candidates_clamped_to_64() {
        for (raw, want) in [(100, 64), (0, 1)] {
            let (_dir, file) = write_toml(&format!("[rerank]\ncandidates = {raw}\n"));
            let c = Config::load(Some(&file)).unwrap();
            assert_eq!(c.rerank.candidates, want, "{raw}");
        }
    }

    #[test]
    fn max_seq_len_and_idle_unload_clamped() {
        for (len, idle, want_len, want_idle) in
            [(0, 0, 8, 1), (4096, 5, 512, 5), (128, 60, 128, 60)]
        {
            let (_dir, file) = write_toml(&format!(
                "[rerank]\nmax_seq_len = {len}\nidle_unload_secs = {idle}\n"
            ));
            let c = Config::load(Some(&file)).unwrap();
            assert_eq!(
                (c.rerank.max_seq_len, c.rerank.idle_unload_secs),
                (want_len, want_idle),
                "{len} {idle}"
            );
        }
    }

    fn team(bind: &str, cert: bool, hosts: &[&str]) -> Config {
        Config {
            team: TeamConfig {
                bind: Some(bind.parse().unwrap()),
                tls_cert: cert.then(|| "cert.pem".into()),
                tls_key: cert.then(|| "key.pem".into()),
                public_hosts: hosts.iter().map(ToString::to_string).collect(),
            },
            ..Config::default()
        }
    }

    #[test]
    fn phase7_defaults() {
        let c = Config::default();
        assert!(!c.semantic.enabled);
        assert_eq!(c.semantic.candidates, 50);
        assert_eq!(c.semantic.model, "minilm-l6-embed-int8");
        assert!(c.monitors.desktop_notifications);
        assert_eq!(
            (c.monitors.max_monitors, c.monitors.max_concurrent_checks),
            (200, 2)
        );
        assert!(c.team.bind.is_none());
        assert!(c.specialists.enabled && c.specialists.wikipedia && c.specialists.stackexchange);
        assert!(c.specialists.bases.is_empty());
        assert!(c.validate().is_ok());
    }

    #[test]
    fn team_non_loopback_needs_tls_and_hosts() {
        assert!(team("0.0.0.0:47616", false, &[]).validate().is_err());
        assert!(team("0.0.0.0:47616", true, &[]).validate().is_err());
        assert!(team("0.0.0.0:47616", false, &["a.lan"]).validate().is_err());
        assert!(team("0.0.0.0:47616", true, &["a.lan"]).validate().is_ok());
        assert!(team("127.0.0.1:47616", false, &[]).validate().is_ok());
    }

    #[test]
    fn public_hosts_reject_scheme_and_path() {
        for bad in [
            "a.lan:",
            "*.a.lan",
            "https://a.lan",
            "a.lan/x",
            "",
            "a.lan:99999",
            "u@a.lan",
            "a lan",
        ] {
            assert!(
                team("127.0.0.1:1", false, &[bad]).validate().is_err(),
                "{bad}"
            );
        }
        for ok in ["a.lan", "a.lan:8443", "[::1]:8443"] {
            assert!(team("127.0.0.1:1", false, &[ok]).validate().is_ok(), "{ok}");
        }
    }

    #[test]
    fn semantic_enable_accepted_now_the_gate_passed() {
        const { assert!(SEMANTIC_GATE_PASSED) };
        let mut c = Config::default();
        c.semantic.enabled = true;
        assert!(c.validate().is_ok());
    }

    #[test]
    fn semantic_enable_refused_while_gate_not_passed() {
        let mut c = Config::default();
        assert!(c.validate_semantic(false).is_ok(), "off needs no gate");
        c.semantic.enabled = true;
        assert!(c.validate_semantic(true).is_ok());
        let err = c.validate_semantic(false).unwrap_err().to_string();
        assert!(err.contains("docs/benchmarks/phase-7.md"), "{err}");
    }

    #[test]
    fn semantic_candidates_range_and_load_clamps() {
        for (n, ok) in [(0, false), (1, true), (200, true), (201, false)] {
            let mut c = Config::default();
            c.semantic.candidates = n;
            assert_eq!(c.validate().is_ok(), ok, "{n}");
        }
        let (_dir, file) = write_toml(
            "[semantic]\nidle_unload_secs = 0\n[monitors]\nmax_monitors = 9999\nmax_concurrent_checks = 0\n",
        );
        let c = Config::load(Some(&file)).unwrap();
        assert_eq!(c.semantic.idle_unload_secs, 1);
        assert_eq!(
            (c.monitors.max_monitors, c.monitors.max_concurrent_checks),
            (200, 1)
        );
    }

    #[test]
    fn semantic_timeout_and_backlog_bounds_and_check_clamp() {
        for (t, ok) in [(99, false), (100, true), (60_000, true), (60_001, false)] {
            let mut c = Config::default();
            c.semantic.timeout_ms = t;
            assert_eq!(c.validate().is_ok(), ok, "timeout {t}");
        }
        for (n, ok) in [(0, false), (1, true), (256, true), (257, false)] {
            let mut c = Config::default();
            c.semantic.backlog_docs_per_tick = n;
            assert_eq!(c.validate().is_ok(), ok, "backlog {n}");
        }
        let (_dir, file) = write_toml("[monitors]\nmax_concurrent_checks = 500\n");
        assert_eq!(
            Config::load(Some(&file))
                .unwrap()
                .monitors
                .max_concurrent_checks,
            16
        );
    }

    #[test]
    fn specialists_debug_redacts_stackexchange_key() {
        let mut c = Config::default();
        c.specialists.stackexchange_key = Some("se_secret_123".into());
        let dbg = format!("{c:?}");
        assert!(!dbg.contains("se_secret_123"), "{dbg}");
        assert!(
            dbg.contains("stackexchange_key: Some(\"<redacted>\")"),
            "{dbg}"
        );
    }

    #[test]
    fn specialists_contact_and_bases_validated() {
        let mut c = Config::default();
        c.specialists.contact = Some("x".repeat(201));
        assert!(c.validate().is_err());
        c.specialists.contact = Some("me@example.org\n".into());
        assert!(c.validate().is_err());
        c.specialists.contact = Some("me@example.org".into());
        assert!(c.validate().is_ok());
        let (_dir, file) = write_toml("[specialists.bases]\narxiv = \"http://127.0.0.1:9\"\n");
        let c = Config::load(Some(&file)).unwrap();
        assert_eq!(c.specialists.bases["arxiv"], "http://127.0.0.1:9");
        for toml in [
            "[specialists.bases]\narxiv = \"ftp://x\"\n",
            "[specialists.bases]\narxiv = \"nope\"\n",
            "[specialists.bases]\nbing = \"http://x\"\n",
        ] {
            let (_dir, file) = write_toml(toml);
            assert!(Config::load(Some(&file)).is_err(), "{toml}");
        }
    }
}
