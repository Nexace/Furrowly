//! Wire types for the Furrowly local IPC API, version 1.
//!
//! These types are the shared contract between the Rust core and the Swift and
//! JavaScript clients. The JSON fixtures under `tests/fixtures/v1` pin them.

use serde::de::Error as _;
use serde::ser::SerializeMap;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// API versions this core understands.
pub const API_VERSIONS: &[u32] = &[1];

/// JSON-RPC error codes used by the local API.
pub mod code {
    pub const PARSE: i32 = -32700;
    pub const INVALID_REQUEST: i32 = -32600;
    pub const METHOD_NOT_FOUND: i32 = -32601;
    pub const INVALID_PARAMS: i32 = -32602;
    pub const INTERNAL: i32 = -32603;
    pub const UNSUPPORTED_VERSION: i32 = -32001;
    pub const HANDSHAKE_REQUIRED: i32 = -32002;
    pub const NOT_FOUND: i32 = -32003;
    pub const UNAVAILABLE: i32 = -32004;
    pub const BUSY: i32 = -32005;
    pub const FRAME_TOO_LARGE: i32 = -32006;
    pub const UPSTREAM: i32 = -32007;
}

/// Every method name in API v1.
pub mod method {
    pub const HELLO: &str = "hello";
    pub const SEARCH: &str = "search";
    pub const PAGE_GET: &str = "page.get";
    pub const INDEX_ADD: &str = "index.add";
    pub const INDEX_STATUS: &str = "index.status";
    pub const INDEX_DOMAINS: &str = "index.domains";
    pub const INDEX_CLEAR: &str = "index.clear";
    pub const FEEDBACK_SET: &str = "feedback.set";
    pub const FEEDBACK_RESET: &str = "feedback.reset";
    pub const HISTORY_LIST: &str = "history.list";
    pub const HISTORY_CLEAR: &str = "history.clear";
    pub const SETTINGS_GET: &str = "settings.get";
    pub const SETTINGS_UPDATE: &str = "settings.update";
    pub const HTTP_TOKEN: &str = "http.token";
    pub const HTTP_ROTATE_TOKEN: &str = "http.rotate_token";
    pub const RESOURCES_GET: &str = "resources.get";
    pub const PINS_LIST: &str = "pins.list";
    pub const PINS_ADD: &str = "pins.add";
    pub const PINS_REMOVE: &str = "pins.remove";
    pub const CRAWL_QUEUE: &str = "crawl.queue";

    pub const ALL: &[&str] = &[
        HELLO,
        SEARCH,
        PAGE_GET,
        INDEX_ADD,
        INDEX_STATUS,
        INDEX_DOMAINS,
        INDEX_CLEAR,
        FEEDBACK_SET,
        FEEDBACK_RESET,
        HISTORY_LIST,
        HISTORY_CLEAR,
        SETTINGS_GET,
        SETTINGS_UPDATE,
        HTTP_TOKEN,
        HTTP_ROTATE_TOKEN,
        RESOURCES_GET,
        PINS_LIST,
        PINS_ADD,
        PINS_REMOVE,
        CRAWL_QUEUE,
    ];
}

// Envelope ------------------------------------------------------------------

/// A JSON-RPC request frame.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub jsonrpc: String,
    pub id: u64,
    pub method: String,
    pub params: serde_json::Value,
}

/// A JSON-RPC response frame; exactly one of `result` or `error` is present.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub jsonrpc: String,
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

/// A JSON-RPC error object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcError {
    pub code: i32,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

// Shared --------------------------------------------------------------------

/// Search mode requested by a client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiMode {
    #[default]
    Hybrid,
    Live,
    Local,
    Offline,
}

/// A user vote on a search result.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Vote {
    Up,
    Down,
}

/// Empty params or result object (`{}`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Empty {}

pub const SEARCH_LIMIT_DEFAULT: u32 = 20;
pub const SEARCH_LIMIT_MAX: u32 = 50;
pub const DOMAINS_LIMIT_DEFAULT: u32 = 100;
pub const DOMAINS_LIMIT_MAX: u32 = 1000;
pub const HISTORY_LIMIT_DEFAULT: u32 = 10;
pub const HISTORY_LIMIT_MAX: u32 = 100;
pub const QUEUE_LIMIT_DEFAULT: u32 = 20;
pub const QUEUE_LIMIT_MAX: u32 = 200;
/// Read-only mirror of the core `api.port` setting.
pub const HTTP_PORT_DEFAULT: u16 = 47615;

fn default_true() -> bool {
    true
}

fn default_search_mode() -> ApiMode {
    ApiMode::Hybrid
}

fn default_search_limit() -> u32 {
    SEARCH_LIMIT_DEFAULT
}

fn default_domains_limit() -> u32 {
    DOMAINS_LIMIT_DEFAULT
}

fn default_history_limit() -> u32 {
    HISTORY_LIMIT_DEFAULT
}

fn default_queue_limit() -> u32 {
    QUEUE_LIMIT_DEFAULT
}

// hello ---------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HelloParams {
    pub client: String,
    pub versions: Vec<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HelloResult {
    pub version: u32,
    pub server: String,
    pub capabilities: Vec<String>,
}

// search --------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchParams {
    pub query: String,
    #[serde(default = "default_search_mode")]
    pub mode: ApiMode,
    #[serde(default = "default_search_limit")]
    pub limit: u32,
    #[serde(default = "default_true")]
    pub record_history: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchResponseDto {
    pub results: Vec<SearchResultDto>,
    #[serde(default)]
    pub notices: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchResultDto {
    pub url: String,
    pub title: String,
    pub snippet: String,
    pub origin: OriginDto,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fetched_at: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vote: Option<Vote>,
}

/// Where a search result came from. Unknown kinds are preserved as `Other`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OriginDto {
    Live { provider: String },
    Local,
    Both { provider: String },
    Other(String),
}

impl Serialize for OriginDto {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(None)?;
        match self {
            OriginDto::Live { provider } => {
                map.serialize_entry("kind", "live")?;
                map.serialize_entry("provider", provider)?;
            }
            OriginDto::Local => {
                map.serialize_entry("kind", "local")?;
            }
            OriginDto::Both { provider } => {
                map.serialize_entry("kind", "both")?;
                map.serialize_entry("provider", provider)?;
            }
            OriginDto::Other(kind) => {
                map.serialize_entry("kind", kind)?;
            }
        }
        map.end()
    }
}

impl<'de> Deserialize<'de> for OriginDto {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let map = serde_json::Map::<String, serde_json::Value>::deserialize(deserializer)?;
        let kind = map
            .get("kind")
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| D::Error::missing_field("kind"))?;
        let with_provider = |provider: String| match kind {
            "live" => OriginDto::Live { provider },
            _ => OriginDto::Both { provider },
        };
        Ok(match kind {
            "live" | "both" => match map.get("provider").and_then(serde_json::Value::as_str) {
                Some(provider) => with_provider(provider.to_string()),
                None => OriginDto::Other(kind.to_string()),
            },
            "local" => OriginDto::Local,
            other => OriginDto::Other(other.to_string()),
        })
    }
}

// page.get ------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PageFormat {
    #[default]
    Markdown,
    Html,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageParams {
    pub url: String,
    #[serde(default)]
    pub cache_only: bool,
    #[serde(default = "default_true")]
    pub index: bool,
    #[serde(default)]
    pub format: PageFormat,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PageSource {
    Cache,
    Live,
    /// A value from a newer core; clients keep the rest of the response.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageDto {
    pub url: String,
    pub title: String,
    pub markdown: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub html: Option<String>,
    pub fetched_at: i64,
    pub source: PageSource,
    pub indexed: IndexOutcomeDto,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UrlParams {
    pub url: String,
}

// index ---------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IndexOutcome {
    Indexed,
    Skipped,
    Disabled,
    /// A value from a newer core; clients keep the rest of the response.
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexOutcomeDto {
    pub outcome: IndexOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IndexStatusDto {
    pub documents: u64,
    pub passages: u64,
    pub db_bytes: u64,
    pub budget_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DomainsParams {
    #[serde(default = "default_domains_limit")]
    pub limit: u32,
    #[serde(default)]
    pub offset: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DomainDto {
    pub domain: String,
    pub documents: u64,
    pub bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_fetched: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "lowercase")]
pub enum ClearParams {
    All,
    Domain { domain: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClearResultDto {
    pub removed_documents: u64,
}

// feedback ------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FeedbackParams {
    pub query: String,
    pub url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vote: Option<Vote>,
}

// history -------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryParams {
    #[serde(default)]
    pub prefix: String,
    #[serde(default = "default_history_limit")]
    pub limit: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntryDto {
    pub query: String,
    pub mode: ApiMode,
    pub at: i64,
}

// settings ------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ProviderDto {
    Searxng { base_url: String },
    Brave { key_set: bool },
    Tavily { key_set: bool },
    Marginalia { key_set: bool },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ProviderPatch {
    Searxng {
        base_url: String,
    },
    Brave {
        #[serde(skip_serializing_if = "Option::is_none")]
        api_key: Option<String>,
    },
    Tavily {
        #[serde(skip_serializing_if = "Option::is_none")]
        api_key: Option<String>,
    },
    Marginalia {
        #[serde(skip_serializing_if = "Option::is_none")]
        api_key: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SettingsDto {
    pub providers: Vec<ProviderDto>,
    pub storage_budget_bytes: u64,
    pub budget_options: Vec<u64>,
    pub crawl_allowlist: Vec<String>,
    pub record_history: bool,
    pub browsing_integration: bool,
    pub http_enabled: bool,
    pub http_port: u16,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SettingsPatchDto {
    /// An empty list turns live search off. On the server a `duckduckgo` entry (a removed
    /// provider) is accepted and dropped so older clients keep working.
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(
        feature = "server",
        serde(deserialize_with = "furrowly_core::config::de_opt_provider_list")
    )]
    pub providers: Option<Vec<ProviderPatch>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub storage_budget_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crawl_allowlist: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_history: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browsing_integration: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub http_enabled: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TokenDto {
    pub token: String,
}

// resources -----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HttpStatusDto {
    pub listening: bool,
    pub port: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ResourcesDto {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub core_rss_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub core_cpu_percent: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_workers: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crawl_queue_len: Option<u64>,
    pub storage_bytes: u64,
    pub storage_budget_bytes: u64,
    pub documents: u64,
    pub http: HttpStatusDto,
}

// pins ----------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PinDto {
    pub url: String,
    pub title: String,
    pub fetched_at: i64,
}

// crawl.queue ---------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueParams {
    #[serde(default = "default_queue_limit")]
    pub limit: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueueState {
    Queued,
    Running,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueItemDto {
    pub url: String,
    pub state: QueueState,
    pub enqueued_at: i64,
}
