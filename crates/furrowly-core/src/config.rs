//! Configuration: defaults, TOML file and environment overrides.

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use directories::ProjectDirs;
use serde::Deserialize;

const QUALIFIER: &str = "dev";
const ORGANIZATION: &str = "furrowly";
const APPLICATION: &str = "furrowly";
const DATA_DIR_ENV: &str = "FURROWLY_DATA_DIR";
const CONFIG_FILE: &str = "furrowly.toml";

/// A search provider the chain may use, in configured order.
#[derive(Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum ProviderConfig {
    DuckDuckGo,
    Searxng { base_url: String },
    Brave { api_key: String },
    Tavily { api_key: String },
}

// Manual impl so API keys never reach logs through `Debug`.
impl fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ProviderConfig::DuckDuckGo => f.write_str("DuckDuckGo"),
            ProviderConfig::Searxng { base_url } => f
                .debug_struct("Searxng")
                .field("base_url", base_url)
                .finish(),
            ProviderConfig::Brave { .. } => f
                .debug_struct("Brave")
                .field("api_key", &"<redacted>")
                .finish(),
            ProviderConfig::Tavily { .. } => f
                .debug_struct("Tavily")
                .field("api_key", &"<redacted>")
                .finish(),
        }
    }
}

/// Runtime configuration. Missing TOML fields keep their defaults.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub data_dir: PathBuf,
    pub storage_budget_bytes: u64,
    pub providers: Vec<ProviderConfig>,
    pub ddg_min_interval_secs: u64,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            data_dir: default_data_dir(),
            storage_budget_bytes: 500_000_000,
            providers: vec![ProviderConfig::DuckDuckGo],
            ddg_min_interval_secs: 2,
        }
    }
}

impl Config {
    /// Load from `path`, or the platform config path when `None`. A missing
    /// file means defaults; `FURROWLY_DATA_DIR` overrides `data_dir`.
    pub fn load(path: Option<&Path>) -> Result<Config, ConfigError> {
        let path = path.map_or_else(default_config_path, Path::to_path_buf);
        let mut config = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str(&text).map_err(|source| ConfigError::Parse {
                path: path.clone(),
                source,
            })?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(source) => return Err(ConfigError::Read { path, source }),
        };
        apply_data_dir_env(&mut config, std::env::var_os(DATA_DIR_ENV).as_deref());
        Ok(config)
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("furrowly.db")
    }

    /// Never below 2 s, so a config of 0 cannot disable the DuckDuckGo rate limit.
    pub fn ddg_min_interval(&self) -> Duration {
        Duration::from_secs(self.ddg_min_interval_secs.max(2))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("failed to read config file {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse config file {path}: {source}")]
    Parse {
        path: PathBuf,
        #[source]
        source: toml::de::Error,
    },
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

fn default_config_path() -> PathBuf {
    project_dirs().map_or_else(
        || PathBuf::from(CONFIG_FILE),
        |dirs| dirs.config_dir().join(CONFIG_FILE),
    )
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

    fn write_toml(contents: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("furrowly.toml");
        let mut file = std::fs::File::create(&path).unwrap();
        file.write_all(contents.as_bytes()).unwrap();
        (dir, path)
    }

    #[test]
    fn defaults_match_spec() {
        let c = Config::default();
        assert_eq!(c.storage_budget_bytes, 500_000_000);
        assert_eq!(c.providers, vec![ProviderConfig::DuckDuckGo]);
        assert_eq!(c.ddg_min_interval(), Duration::from_secs(2));
    }

    #[test]
    fn ddg_min_interval_is_clamped_to_two_seconds() {
        for (secs, want) in [(0, 2), (1, 2), (2, 2), (9, 9)] {
            let c = Config {
                ddg_min_interval_secs: secs,
                ..Config::default()
            };
            assert_eq!(c.ddg_min_interval(), Duration::from_secs(want));
        }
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
type = "duckduckgo"
"#,
        );
        let c = Config::load(Some(&file)).unwrap();
        assert_eq!(c.storage_budget_bytes, 1_000_000_000);
        assert_eq!(
            c.providers[0],
            ProviderConfig::Searxng {
                base_url: "http://localhost:8888".into()
            }
        );
        assert_eq!(c.providers[1], ProviderConfig::DuckDuckGo);
    }

    #[test]
    fn env_data_dir_wins() {
        let mut c = Config::default();
        apply_data_dir_env(&mut c, Some(OsStr::new("/tmp/x")));
        assert_eq!(c.data_dir, PathBuf::from("/tmp/x"));
    }

    #[test]
    fn missing_fields_fall_back_to_defaults() {
        let (_dir, file) = write_toml("storage_budget_bytes = 42\n");
        let c = Config::load(Some(&file)).unwrap();
        assert_eq!(c.providers, vec![ProviderConfig::DuckDuckGo]);
        assert_eq!(c.ddg_min_interval(), Duration::from_secs(2));
    }

    #[test]
    fn missing_file_means_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let c = Config::load(Some(&dir.path().join("absent.toml"))).unwrap();
        assert_eq!(c.storage_budget_bytes, 500_000_000);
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
    fn debug_redacts_api_keys() {
        for cfg in [
            ProviderConfig::Brave {
                api_key: "sekret".into(),
            },
            ProviderConfig::Tavily {
                api_key: "sekret".into(),
            },
        ] {
            let shown = format!("{cfg:?}");
            assert!(shown.contains("<redacted>"), "{shown}");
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
}
