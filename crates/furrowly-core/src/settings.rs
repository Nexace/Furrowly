//! Settings patches applied to a loaded [`Config`], and atomic config save.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use url::Url;

use crate::config::{
    CONFIG_FILE, Config, ConfigError, ProviderConfig, SEMANTIC_GATE_PASSED, config_dir,
    de_opt_provider_list,
};
use crate::models::{ModelState, model_state, models_dir};
use crate::secrets::{SecretKey, load_secrets, load_secrets_with, save_secret, secrets_path};

/// Storage budget presets offered by the settings UI.
pub const BUDGET_OPTIONS: [u64; 4] = [500_000_000, 1_000_000_000, 5_000_000_000, 10_000_000_000];

/// A partial settings update; `None` leaves the current value alone.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct SettingsPatch {
    /// An empty list turns live search off; a removed provider type is dropped.
    #[serde(deserialize_with = "de_opt_provider_list")]
    pub providers: Option<Vec<ProviderPatch>>,
    pub storage_budget_bytes: Option<u64>,
    pub crawl_allowlist: Option<Vec<String>>,
    pub record_history: Option<bool>,
    pub browsing_integration: Option<bool>,
    pub http_enabled: Option<bool>,
    /// Turning semantic search on needs the evaluation gate and the installed model.
    pub semantic_enabled: Option<bool>,
}

/// A provider update. A client may echo the displayed (redacted) SearXNG URL back unchanged;
/// `Config::apply` then keeps the stored URL, credentials and query included.
#[derive(Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ProviderPatch {
    Searxng {
        base_url: String,
    },
    Brave {
        api_key: Option<String>,
    },
    Tavily {
        api_key: Option<String>,
    },
    /// `None` keeps the stored key, or the shared public key when none is stored.
    Marginalia {
        api_key: Option<String>,
    },
}

impl std::fmt::Debug for ProviderPatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Searxng { .. } => f.write_str("Searxng(<redacted>)"),
            Self::Brave { .. } => f.write_str("Brave(<redacted>)"),
            Self::Tavily { .. } => f.write_str("Tavily(<redacted>)"),
            Self::Marginalia { .. } => f.write_str("Marginalia(<redacted>)"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    #[error("storage budget must be at least 50000000 bytes, got {0}")]
    InvalidBudget(u64),
    #[error("provider URL {0:?} must be http or https")]
    InvalidUrl(String),
    #[error("{0} needs an API key")]
    MissingKey(&'static str),
    #[error("invalid domain {0:?}")]
    InvalidDomain(String),
    #[error("semantic search did not pass its evaluation gate")]
    SemanticGate,
    #[error("model {0} is not installed; install it first")]
    ModelNotInstalled(String),
    #[error("{}", crate::rerank::WORKER_MISSING)]
    WorkerMissing,
}

/// Semantic search may be switched on: the gate passed and its model is installed.
pub fn semantic_ready(config: &Config, gate_passed: bool) -> Result<(), SettingsError> {
    if !gate_passed {
        return Err(SettingsError::SemanticGate);
    }
    match model_state(&models_dir(config), &config.semantic.model) {
        ModelState::Installed { .. } => Ok(()),
        ModelState::NotInstalled => Err(SettingsError::ModelNotInstalled(
            config.semantic.model.clone(),
        )),
    }
}

/// A provider URL without userinfo, query and fragment, which can carry credentials; empty
/// when it does not parse.
pub fn redact_url(raw: &str) -> String {
    let Ok(mut url) = Url::parse(raw) else {
        return String::new();
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

/// Trim and lowercase a hostname; schemes, paths and empty input are rejected.
pub fn normalize_domain(s: &str) -> Result<String, SettingsError> {
    let domain = s.trim().to_ascii_lowercase();
    if domain.is_empty()
        || !domain
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
    {
        return Err(SettingsError::InvalidDomain(s.to_owned()));
    }
    Ok(domain)
}

impl Config {
    /// The config file `Config::load(None)` reads.
    pub fn default_path() -> PathBuf {
        config_dir().join(CONFIG_FILE)
    }

    /// Apply a patch to a copy; `crawl_allowlist` is validated, not stored.
    pub fn apply(&self, patch: &SettingsPatch) -> Result<Config, SettingsError> {
        let mut config = self.clone();
        if let Some(providers) = &patch.providers {
            let mut stored = Vec::with_capacity(providers.len());
            for provider in providers {
                stored.push(match provider {
                    ProviderPatch::Searxng { base_url } => {
                        let url = Url::parse(base_url).map_err(|_| {
                            SettingsError::InvalidUrl(crate::urlpolicy::redact_input(base_url))
                        })?;
                        if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
                            return Err(SettingsError::InvalidUrl(crate::urlpolicy::redact_input(
                                base_url,
                            )));
                        }
                        // The client may echo the redacted URL; keep the stored one then.
                        let kept = self.providers.iter().find_map(|p| match p {
                            ProviderConfig::Searxng { base_url: old }
                                if *base_url == redact_url(old) =>
                            {
                                Some(old.clone())
                            }
                            _ => None,
                        });
                        ProviderConfig::Searxng {
                            base_url: kept.unwrap_or_else(|| base_url.clone()),
                        }
                    }
                    ProviderPatch::Brave { api_key } => ProviderConfig::Brave {
                        api_key: match api_key {
                            Some(key) => key.trim().to_owned(),
                            None => self
                                .providers
                                .iter()
                                .find_map(|provider| match provider {
                                    ProviderConfig::Brave { api_key } => Some(api_key.clone()),
                                    _ => None,
                                })
                                .ok_or(SettingsError::MissingKey("brave"))?,
                        },
                    },
                    ProviderPatch::Tavily { api_key } => ProviderConfig::Tavily {
                        api_key: match api_key {
                            Some(key) => key.trim().to_owned(),
                            None => self
                                .providers
                                .iter()
                                .find_map(|provider| match provider {
                                    ProviderConfig::Tavily { api_key } => Some(api_key.clone()),
                                    _ => None,
                                })
                                .ok_or(SettingsError::MissingKey("tavily"))?,
                        },
                    },
                    ProviderPatch::Marginalia { api_key } => {
                        let stored = self.providers.iter().find_map(|provider| match provider {
                            ProviderConfig::Marginalia { api_key, base_url } => {
                                Some((api_key.clone(), base_url.clone()))
                            }
                            _ => None,
                        });
                        let (old_key, base_url) = stored.unwrap_or_default();
                        ProviderConfig::Marginalia {
                            api_key: api_key
                                .as_deref()
                                .map(str::trim)
                                .map(str::to_owned)
                                .or(old_key),
                            base_url,
                        }
                    }
                });
            }
            stored.sort_by_key(provider_rank);
            stored.dedup_by(|a, b| provider_rank(a) == provider_rank(b));
            config.providers = stored;
        }
        if let Some(bytes) = patch.storage_budget_bytes {
            if bytes < 50_000_000 {
                return Err(SettingsError::InvalidBudget(bytes));
            }
            config.storage_budget_bytes = bytes;
        }
        if let Some(allowlist) = &patch.crawl_allowlist {
            for domain in allowlist {
                normalize_domain(domain)?;
            }
        }
        if let Some(record_history) = patch.record_history {
            config.record_history = record_history;
        }
        if let Some(browsing_integration) = patch.browsing_integration {
            config.browsing_integration = browsing_integration;
        }
        if let Some(http_enabled) = patch.http_enabled {
            config.http_enabled = http_enabled;
        }
        if let Some(on) = patch.semantic_enabled {
            if on {
                semantic_ready(&config, SEMANTIC_GATE_PASSED)?;
            }
            config.semantic.enabled = on;
        }
        Ok(config)
    }

    /// Persist only the settings-managed top-level keys; every other key in
    /// the existing file is kept.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let mut table = match std::fs::read_to_string(path) {
            Ok(text) => toml::from_str::<toml::Table>(&text)
                .map_err(|e| crate::config::parse_error(path, &text, &e))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
            Err(source) => {
                return Err(ConfigError::Read {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        let credentials = secrets_path(path.parent().unwrap_or(Path::new(".")));
        // A key already stored on disk wins over an inline one (it is the newer, deliberate
        // choice). Environment variables do not count: an inline key must still be migrated
        // while an env var is temporarily set.
        let stored = load_secrets_with(&credentials, &|_| None)?;
        if let Some(providers) = table.get("providers").and_then(toml::Value::as_array) {
            for provider in providers {
                let (key, has_stored) = match provider.get("type").and_then(toml::Value::as_str) {
                    Some("brave") => (SecretKey::Brave, stored.brave_api_key.is_some()),
                    Some("tavily") => (SecretKey::Tavily, stored.tavily_api_key.is_some()),
                    Some("marginalia") => {
                        (SecretKey::Marginalia, stored.marginalia_api_key.is_some())
                    }
                    _ => continue,
                };
                if has_stored {
                    continue;
                }
                if let Some(value) = provider
                    .get("api_key")
                    .and_then(toml::Value::as_str)
                    .filter(|v| !v.trim().is_empty())
                {
                    save_secret(&credentials, key, value)?;
                }
            }
        }
        if let Some(specialists) = table
            .get_mut("specialists")
            .and_then(toml::Value::as_table_mut)
            && let Some(value) = specialists
                .remove("stackexchange_key")
                .and_then(|v| v.as_str().map(str::to_owned))
            && !value.trim().is_empty()
            && stored.stackexchange_key.is_none()
        {
            save_secret(&credentials, SecretKey::StackExchange, &value)?;
        }
        let effective = load_secrets(&credentials)?;
        for provider in &self.providers {
            let (key, value, existing) = match provider {
                ProviderConfig::Brave { api_key } => (
                    SecretKey::Brave,
                    Some(api_key.as_str()),
                    effective.brave_api_key.as_deref(),
                ),
                ProviderConfig::Tavily { api_key } => (
                    SecretKey::Tavily,
                    Some(api_key.as_str()),
                    effective.tavily_api_key.as_deref(),
                ),
                ProviderConfig::Marginalia { api_key, .. } => (
                    SecretKey::Marginalia,
                    api_key.as_deref(),
                    effective.marginalia_api_key.as_deref(),
                ),
                ProviderConfig::Searxng { .. } => continue,
            };
            if let Some(value) = value
                .map(str::trim)
                .filter(|v| !v.is_empty() && Some(*v) != existing)
            {
                save_secret(&credentials, key, value)?;
            }
        }
        // No providers is the default, so the key is left out: an inline `providers = []`
        // would clash with a `[[providers]]` block the user appends later.
        if self.providers.is_empty() {
            let _ = table.remove("providers");
        } else {
            let providers = self.providers.iter().map(provider_value).collect();
            let _ = table.insert("providers".to_owned(), toml::Value::Array(providers));
        }
        let budget = i64::try_from(self.storage_budget_bytes).map_err(|_| {
            ConfigError::Invalid(format!(
                "storage_budget_bytes {} is too large to save",
                self.storage_budget_bytes
            ))
        })?;
        let _ = table.insert(
            "storage_budget_bytes".to_owned(),
            toml::Value::Integer(budget),
        );
        let _ = table.insert(
            "record_history".to_owned(),
            toml::Value::Boolean(self.record_history),
        );
        let _ = table.insert(
            "browsing_integration".to_owned(),
            toml::Value::Boolean(self.browsing_integration),
        );
        let _ = table.insert(
            "http_enabled".to_owned(),
            toml::Value::Boolean(self.http_enabled),
        );
        // `[semantic]` is otherwise file-only: only `enabled` is managed, and the section is
        // not added for a default "off".
        if self.semantic.enabled || table.contains_key("semantic") {
            let section = table
                .entry("semantic")
                .or_insert_with(|| toml::Value::Table(toml::Table::new()));
            match section {
                toml::Value::Table(semantic) => {
                    let _ = semantic.insert(
                        "enabled".to_owned(),
                        toml::Value::Boolean(self.semantic.enabled),
                    );
                }
                _ => {
                    return Err(ConfigError::Invalid("semantic must be a table".into()));
                }
            }
        }
        let text = toml::to_string_pretty(&table)
            .map_err(|error| ConfigError::Invalid(format!("failed to encode config: {error}")))?;
        write_atomic(path, text.as_bytes())
    }
}

fn provider_rank(provider: &ProviderConfig) -> u8 {
    match provider {
        ProviderConfig::Searxng { .. } => 0,
        ProviderConfig::Brave { .. } => 1,
        ProviderConfig::Tavily { .. } => 2,
        ProviderConfig::Marginalia { .. } => 3,
    }
}

fn provider_value(provider: &ProviderConfig) -> toml::Value {
    let text = |s: &str| toml::Value::String(s.to_owned());
    let mut table = toml::Table::new();
    match provider {
        ProviderConfig::Searxng { base_url } => {
            let _ = table.insert("type".to_owned(), text("searxng"));
            let _ = table.insert("base_url".to_owned(), text(base_url));
        }
        ProviderConfig::Brave { .. } => {
            let _ = table.insert("type".to_owned(), text("brave"));
        }
        ProviderConfig::Tavily { .. } => {
            let _ = table.insert("type".to_owned(), text("tavily"));
        }
        ProviderConfig::Marginalia { base_url, .. } => {
            let _ = table.insert("type".to_owned(), text("marginalia"));
            if let Some(base_url) = base_url {
                let _ = table.insert("base_url".to_owned(), text(base_url));
            }
        }
    }
    toml::Value::Table(table)
}

/// The temp file `write_atomic` uses for `path`: `<path>.<pid>.tmp`.
fn tmp_path(path: &Path) -> PathBuf {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".{}.tmp", std::process::id()));
    PathBuf::from(tmp)
}

/// Write `bytes` to a temp file next to `path`, fsync, then rename over `path`.
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        // New config dirs are 0700 (an existing dir keeps its mode: it may be shared).
        let mut dir = std::fs::DirBuilder::new();
        dir.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
        dir.create(parent).map_err(|source| ConfigError::Write {
            path: path.to_path_buf(),
            source,
        })?;
    }
    // A temp name of its own per process (an app and the CLI may save at once), and one saver
    // at a time inside a process, so two writers never share a temp file.
    static SAVING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _saving = SAVING.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = tmp_path(path);
    // rename replaces an existing file on every platform, Windows included, so there is
    // no window in which the settings file is missing.
    let outcome = (|| {
        write_tmp(&tmp, bytes)?;
        std::fs::rename(&tmp, path)
    })();
    if outcome.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    outcome.map_err(|source| ConfigError::Write {
        path: path.to_path_buf(),
        source,
    })
}

fn write_tmp(tmp: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(tmp)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    file.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, ProviderConfig};
    use std::path::PathBuf;

    #[test]
    fn save_does_not_persist_environment_provider_key() {
        let _env = crate::secrets::TEST_ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("furrowly.toml");
        write_config(&path, "[[providers]]\ntype = \"brave\"\n");
        let sentinel = "environment-only-brave-key";
        // SAFETY: This test keeps the environment mutation scoped to load and save.
        unsafe { std::env::set_var("FURROWLY_BRAVE_API_KEY", sentinel) };
        let result = Config::load(Some(&path)).and_then(|config| config.save(&path));
        // SAFETY: Remove the test variable immediately after saving.
        unsafe { std::env::remove_var("FURROWLY_BRAVE_API_KEY") };
        result.unwrap();
        let secrets =
            crate::secrets::load_secrets_with(&dir.path().join("credentials.toml"), &|_| None)
                .unwrap();
        assert!(secrets.brave_api_key.is_none());
        assert!(!std::fs::read_to_string(&path).unwrap().contains(sentinel));
    }

    #[test]
    fn save_migrates_inline_key_while_same_env_var_is_set() {
        let _env = crate::secrets::TEST_ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("furrowly.toml");
        write_config(
            &path,
            "[[providers]]\ntype = \"brave\"\napi_key = \"inline-old\"\n",
        );
        // SAFETY: Scoped to load and save under the test env lock.
        unsafe { std::env::set_var("FURROWLY_BRAVE_API_KEY", "env-overlay") };
        let result = Config::load(Some(&path)).and_then(|config| config.save(&path));
        // SAFETY: Restore the environment immediately after saving.
        unsafe { std::env::remove_var("FURROWLY_BRAVE_API_KEY") };
        result.unwrap();
        let credentials = dir.path().join("credentials.toml");
        let stored = crate::secrets::load_secrets_with(&credentials, &|_| None).unwrap();
        assert_eq!(stored.brave_api_key.as_deref(), Some("inline-old"));
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("inline-old")
        );
    }

    #[test]
    fn a_stored_key_is_not_overwritten_by_a_stale_inline_one() {
        let _env = crate::secrets::TEST_ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("furrowly.toml");
        write_config(
            &path,
            "[[providers]]\ntype = \"brave\"\napi_key = \"stale\"\n",
        );
        let credentials = dir.path().join("credentials.toml");
        crate::secrets::save_secret(&credentials, crate::secrets::SecretKey::Brave, "newer")
            .unwrap();
        // The stored key wins at load, and a save keeps it.
        let config = Config::load(Some(&path)).unwrap();
        assert_eq!(
            config.providers,
            vec![ProviderConfig::Brave {
                api_key: "newer".into()
            }]
        );
        config.save(&path).unwrap();
        let stored = crate::secrets::load_secrets_with(&credentials, &|_| None).unwrap();
        assert_eq!(stored.brave_api_key.as_deref(), Some("newer"));
    }

    #[test]
    fn save_moves_provider_and_specialist_keys_before_config_write() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("furrowly.toml");
        write_config(
            &path,
            "[[providers]]\ntype = \"brave\"\napi_key = \" old \"\n[specialists]\nstackexchange_key = \" stack \"\n",
        );
        let config = Config::load(Some(&path)).unwrap();
        let patch = SettingsPatch {
            providers: Some(vec![ProviderPatch::Tavily {
                api_key: Some(" new ".into()),
            }]),
            ..SettingsPatch::default()
        };
        let next = config.apply(&patch).unwrap();
        std::fs::create_dir(tmp_path(&path)).unwrap();
        assert!(next.save(&path).is_err());
        let credentials =
            crate::secrets::load_secrets_with(&dir.path().join("credentials.toml"), &|_| None)
                .unwrap();
        assert_eq!(credentials.brave_api_key.as_deref(), Some("old"));
        assert_eq!(credentials.tavily_api_key.as_deref(), Some("new"));
        assert_eq!(credentials.stackexchange_key.as_deref(), Some("stack"));
        std::fs::remove_dir(tmp_path(&path)).unwrap();
        next.save(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("api_key") && !text.contains("stackexchange_key"));
        assert_eq!(Config::load(Some(&path)).unwrap().providers, next.providers);
    }

    fn write_config(path: &std::path::Path, contents: &str) {
        std::fs::write(path, contents).unwrap();
    }

    #[test]
    fn concurrent_saves_never_share_a_temp_file_or_fail() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("furrowly.toml");
        let handles: Vec<_> = (0..8)
            .map(|n| {
                let path = path.clone();
                std::thread::spawn(move || {
                    for i in 0..50 {
                        let text = format!("# writer {n} round {i}\n");
                        write_atomic(&path, text.as_bytes()).expect("save");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .starts_with("# writer")
        );
        let stray: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
            .collect();
        assert!(stray.is_empty(), "{stray:?}");
    }

    #[test]
    fn new_defaults() {
        let c = Config::default();
        assert!(c.record_history);
        assert!(!c.browsing_integration);
        assert!(c.http_enabled);
    }

    #[test]
    fn marginalia_patch_keeps_stored_key_and_base_url() {
        let config = Config {
            providers: vec![ProviderConfig::Marginalia {
                api_key: Some("m".into()),
                base_url: Some("http://localhost:9".into()),
            }],
            ..Config::default()
        };
        let patch = SettingsPatch {
            providers: Some(vec![ProviderPatch::Marginalia { api_key: None }]),
            ..SettingsPatch::default()
        };
        assert_eq!(config.apply(&patch).unwrap().providers, config.providers);
        let fresh = Config::default().apply(&patch).unwrap();
        assert_eq!(
            fresh.providers,
            vec![ProviderConfig::Marginalia {
                api_key: None,
                base_url: None
            }]
        );
    }

    #[test]
    fn providers_are_ordered_searxng_brave_tavily() {
        let patch = SettingsPatch {
            providers: Some(vec![
                ProviderPatch::Tavily {
                    api_key: Some("t".into()),
                },
                ProviderPatch::Brave {
                    api_key: Some("b".into()),
                },
                ProviderPatch::Searxng {
                    base_url: "http://localhost:8888".into(),
                },
            ]),
            ..SettingsPatch::default()
        };
        let got = Config::default().apply(&patch).unwrap();
        assert_eq!(
            got.providers,
            vec![
                ProviderConfig::Searxng {
                    base_url: "http://localhost:8888".into()
                },
                ProviderConfig::Brave {
                    api_key: "b".into()
                },
                ProviderConfig::Tavily {
                    api_key: "t".into()
                },
            ]
        );
    }

    #[test]
    fn brave_without_key_keeps_existing_key() {
        let base = Config {
            providers: vec![ProviderConfig::Brave {
                api_key: "k1".into(),
            }],
            ..Config::default()
        };
        let patch = SettingsPatch {
            providers: Some(vec![ProviderPatch::Brave { api_key: None }]),
            ..SettingsPatch::default()
        };
        assert_eq!(
            base.apply(&patch).unwrap().providers,
            vec![ProviderConfig::Brave {
                api_key: "k1".into()
            }]
        );
    }

    #[test]
    fn brave_without_any_key_errors() {
        let patch = SettingsPatch {
            providers: Some(vec![ProviderPatch::Brave { api_key: None }]),
            ..SettingsPatch::default()
        };
        assert!(matches!(
            Config::default().apply(&patch),
            Err(SettingsError::MissingKey("brave"))
        ));
    }

    #[test]
    fn pasted_keys_are_trimmed() {
        let patch = SettingsPatch {
            providers: Some(vec![
                ProviderPatch::Brave {
                    api_key: Some(" b\n".into()),
                },
                ProviderPatch::Tavily {
                    api_key: Some("\tt ".into()),
                },
                ProviderPatch::Marginalia {
                    api_key: Some(" m ".into()),
                },
            ]),
            ..SettingsPatch::default()
        };
        assert_eq!(
            Config::default().apply(&patch).unwrap().providers,
            vec![
                ProviderConfig::Brave {
                    api_key: "b".into()
                },
                ProviderConfig::Tavily {
                    api_key: "t".into()
                },
                ProviderConfig::Marginalia {
                    api_key: Some("m".into()),
                    base_url: None
                },
            ]
        );
    }

    fn install_fake_model(cfg: &Config, name: &str) {
        let dir = crate::models::models_dir(cfg).join(name);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("model.onnx"), b"x").unwrap();
        std::fs::write(dir.join("manifest.sha256"), "00  model.onnx\n").unwrap();
    }

    #[test]
    fn semantic_needs_the_gate_and_the_model() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        let on = SettingsPatch {
            semantic_enabled: Some(true),
            record_history: Some(false),
            ..SettingsPatch::default()
        };
        assert!(matches!(
            semantic_ready(&cfg, true),
            Err(SettingsError::ModelNotInstalled(_))
        ));
        assert!(cfg.apply(&on).is_err());
        install_fake_model(&cfg, &cfg.semantic.model);
        assert!(matches!(
            semantic_ready(&cfg, false),
            Err(SettingsError::SemanticGate)
        ));
        semantic_ready(&cfg, true).unwrap();
        // `apply` follows the real gate, whichever way it is set.
        match cfg.apply(&on) {
            Ok(next) => assert!(next.semantic.enabled && !next.record_history),
            Err(error) => assert!(matches!(error, SettingsError::SemanticGate)),
        }
        // Switching off never needs the model.
        let off = SettingsPatch {
            semantic_enabled: Some(false),
            ..SettingsPatch::default()
        };
        assert!(!Config::default().apply(&off).unwrap().semantic.enabled);
    }

    #[test]
    fn save_writes_semantic_enabled_and_keeps_its_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("furrowly.toml");
        write_config(&path, "[semantic]\ncandidates = 40\n");
        let mut cfg = Config::default();
        cfg.semantic.enabled = true;
        cfg.save(&path).unwrap();
        let table: toml::Table = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(table["semantic"]["enabled"].as_bool(), Some(true));
        assert_eq!(table["semantic"]["candidates"].as_integer(), Some(40));
        // Off and never configured: no section is added.
        let bare = dir.path().join("bare.toml");
        Config::default().save(&bare).unwrap();
        let table: toml::Table = toml::from_str(&std::fs::read_to_string(&bare).unwrap()).unwrap();
        assert!(table.get("semantic").is_none());
    }

    #[test]
    fn budget_below_50mb_rejected() {
        let patch = SettingsPatch {
            storage_budget_bytes: Some(49_999_999),
            ..SettingsPatch::default()
        };
        assert!(matches!(
            Config::default().apply(&patch),
            Err(SettingsError::InvalidBudget(49_999_999))
        ));
        let ok = SettingsPatch {
            storage_budget_bytes: Some(50_000_000),
            ..SettingsPatch::default()
        };
        assert_eq!(
            Config::default().apply(&ok).unwrap().storage_budget_bytes,
            50_000_000
        );
    }

    #[test]
    fn searxng_url_must_be_http() {
        let patch = SettingsPatch {
            providers: Some(vec![ProviderPatch::Searxng {
                base_url: "ftp://x".into(),
            }]),
            ..SettingsPatch::default()
        };
        assert!(matches!(
            Config::default().apply(&patch),
            Err(SettingsError::InvalidUrl(_))
        ));
        let ok = SettingsPatch {
            providers: Some(vec![ProviderPatch::Searxng {
                base_url: "https://search.example".into(),
            }]),
            ..SettingsPatch::default()
        };
        assert!(Config::default().apply(&ok).is_ok());
    }

    fn searxng_patch(config: &Config, url: &str) -> Config {
        let patch = SettingsPatch {
            providers: Some(vec![ProviderPatch::Searxng {
                base_url: url.into(),
            }]),
            ..SettingsPatch::default()
        };
        config.apply(&patch).unwrap()
    }

    fn searxng_config(url: &str) -> Config {
        Config {
            providers: vec![ProviderConfig::Searxng {
                base_url: url.into(),
            }],
            ..Config::default()
        }
    }

    #[test]
    fn echoed_redacted_searxng_url_keeps_stored() {
        let stored = searxng_config("https://u:p@host/?token=x");
        assert_eq!(
            searxng_patch(&stored, "https://host/").providers,
            stored.providers
        );
        let other = searxng_patch(&stored, "https://other/");
        assert_eq!(
            other.providers,
            vec![ProviderConfig::Searxng {
                base_url: "https://other/".into()
            }]
        );
        let plain = searxng_config("https://host/");
        assert_eq!(
            searxng_patch(&plain, "https://host/").providers,
            plain.providers
        );
    }

    #[test]
    fn empty_providers_turn_live_search_off() {
        let base = searxng_config("https://host/");
        let patch = SettingsPatch {
            providers: Some(Vec::new()),
            ..SettingsPatch::default()
        };
        assert!(base.apply(&patch).unwrap().providers.is_empty());
    }

    #[test]
    fn removed_duckduckgo_in_a_patch_is_dropped() {
        let patch: SettingsPatch = serde_json::from_value(serde_json::json!({
            "providers": [{"type": "duckduckgo"}, {"type": "tavily", "api_key": "t"}]
        }))
        .unwrap();
        assert_eq!(
            Config::default().apply(&patch).unwrap().providers,
            vec![ProviderConfig::Tavily {
                api_key: "t".into()
            }]
        );
        let absent: SettingsPatch = serde_json::from_value(serde_json::json!({})).unwrap();
        assert!(absent.providers.is_none());
        let bad = serde_json::from_value::<SettingsPatch>(serde_json::json!({
            "providers": [{"type": "bing"}]
        }));
        assert!(bad.is_err());
    }

    #[test]
    fn allowlist_normalized() {
        assert_eq!(normalize_domain(" Docs.RS ").unwrap(), "docs.rs");
        assert!(matches!(
            normalize_domain("https://a.com/x"),
            Err(SettingsError::InvalidDomain(_))
        ));
        assert!(matches!(
            normalize_domain(""),
            Err(SettingsError::InvalidDomain(_))
        ));
        assert!(matches!(
            normalize_domain("a.com/path"),
            Err(SettingsError::InvalidDomain(_))
        ));
    }

    #[test]
    fn save_then_load_roundtrip() {
        // Another test sets FURROWLY_BRAVE_API_KEY for a moment; hold the same lock.
        let _env = crate::secrets::TEST_ENV
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("furrowly.toml");
        let config = Config {
            providers: vec![
                ProviderConfig::Searxng {
                    base_url: "http://localhost:8888".into(),
                },
                ProviderConfig::Brave {
                    api_key: "b".into(),
                },
                ProviderConfig::Tavily {
                    api_key: "t".into(),
                },
            ],
            storage_budget_bytes: 5_000_000_000,
            record_history: false,
            browsing_integration: true,
            http_enabled: false,
            ..Config::default()
        };
        config.save(&path).unwrap();
        let loaded = Config::load(Some(&path)).unwrap();
        assert_eq!(loaded.providers, config.providers);
        assert_eq!(loaded.storage_budget_bytes, config.storage_budget_bytes);
        assert_eq!(loaded.record_history, config.record_history);
        assert_eq!(loaded.browsing_integration, config.browsing_integration);
        assert_eq!(loaded.http_enabled, config.http_enabled);
    }

    #[test]
    fn saved_empty_providers_accept_an_appended_providers_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("furrowly.toml");
        write_config(&path, "[[providers]]\ntype = \"brave\"\napi_key = \"b\"\n");
        Config::default().save(&path).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("providers"), "{saved}");
        assert!(Config::load(Some(&path)).unwrap().providers.is_empty());

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap();
        std::io::Write::write_all(
            &mut file,
            b"\n[[providers]]\ntype = \"searxng\"\nbase_url = \"http://localhost:8888\"\n",
        )
        .unwrap();
        assert_eq!(
            Config::load(Some(&path)).unwrap().providers,
            vec![ProviderConfig::Searxng {
                base_url: "http://localhost:8888".into()
            }]
        );
    }

    #[test]
    fn save_keeps_unmanaged_keys() {
        let dir = tempfile::tempdir().unwrap();
        let path: PathBuf = dir.path().join("furrowly.toml");
        write_config(
            &path,
            "[crawl]\nconcurrency = 2\n\n[api]\nport = 8080\n\nunknown_setting = \"keep\"\n",
        );
        let config = Config {
            http_enabled: false,
            ..Config::default()
        };
        config.save(&path).unwrap();
        let loaded = Config::load(Some(&path)).unwrap();
        assert_eq!(loaded.crawl.concurrency, 2);
        assert_eq!(loaded.api.port, 8080);
        assert!(
            std::fs::read_to_string(&path)
                .unwrap()
                .contains("unknown_setting")
        );
    }

    #[cfg(unix)]
    #[test]
    fn saved_file_is_0600() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("furrowly.toml");
        Config::default().save(&path).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[test]
    fn save_is_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("furrowly.toml");
        write_config(
            &path,
            "storage_budget_bytes = 500000000\n[crawl]\nconcurrency = 2\n",
        );
        let config = Config {
            storage_budget_bytes: 1_000_000_000,
            ..Config::default()
        };
        config.save(&path).unwrap();
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let name = entry.unwrap().file_name();
            assert!(!name.to_string_lossy().ends_with(".tmp"), "{name:?}");
        }
        let loaded = Config::load(Some(&path)).unwrap();
        assert_eq!(loaded.storage_budget_bytes, 1_000_000_000);
        assert_eq!(loaded.crawl.concurrency, 2);
    }
}
