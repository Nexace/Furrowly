//! Documentation packages: spec parsing, names and resolved references.

pub mod crates_index;
pub mod ingest;
pub mod lockfile;
pub mod npm;
pub mod rustdoc;

use std::fmt;
use std::str::FromStr;

pub use ingest::{DocsIndexReport, DocsSearchResponse};

use crate::archive::ArchiveError;
use crate::fetch::FetchError;

/// Package registry an ecosystem names.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Ecosystem {
    Crates,
    Npm,
}

impl fmt::Display for Ecosystem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Crates => "crates",
            Self::Npm => "npm",
        })
    }
}

impl FromStr for Ecosystem {
    type Err = DocsError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "crates" => Ok(Self::Crates),
            "npm" => Ok(Self::Npm),
            other => Err(DocsError::InvalidSpec(format!(
                "unknown ecosystem: {other}"
            ))),
        }
    }
}

/// A resolved package version.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub struct PackageRef {
    pub ecosystem: Ecosystem,
    pub name: String,
    pub version: String,
}

impl fmt::Display for PackageRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}@{}", self.ecosystem, self.name, self.version)
    }
}

/// A package spec as written by the user: `ecosystem:name[@version]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageSpec {
    pub ecosystem: Ecosystem,
    pub name: String,
    pub version: Option<String>,
}

impl PackageSpec {
    /// The spec under the registry's own spelling. crates.io names are case-insensitive, but the
    /// sparse index and docs.rs URLs only know the lowercase one. npm names are validated
    /// lowercase already.
    pub fn canonical(&self) -> PackageSpec {
        let name = match self.ecosystem {
            Ecosystem::Crates => self.name.to_ascii_lowercase(),
            Ecosystem::Npm => self.name.clone(),
        };
        PackageSpec {
            name,
            ..self.clone()
        }
    }
}

/// A fetched document destined for storage; `markdown` is the stored text.
#[derive(Debug, Clone)]
pub struct DocDraft {
    pub url: url::Url,
    pub title: String,
    pub markdown: String,
}

/// Reasons a documentation package cannot be parsed or fetched.
#[derive(Debug, thiserror::Error)]
pub enum DocsError {
    #[error("invalid package spec: {0}")]
    InvalidSpec(String),
    #[error("invalid package name: {0}")]
    InvalidName(String),
    #[error("version not found: {0}")]
    VersionNotFound(String),
    #[error("documentation not available: {0}")]
    NotAvailable(String),
    #[error("integrity check failed: {0}")]
    Integrity(String),
    #[error("parse error: {0}")]
    Parse(String),
    #[error(transparent)]
    Fetch(#[from] FetchError),
    #[error(transparent)]
    Archive(#[from] ArchiveError),
}

/// Registry endpoints, overridable for tests.
#[derive(Debug, Clone)]
pub struct DocsEndpoints {
    pub docs_rs: url::Url,
    pub crates_index: url::Url,
    pub npm_registry: url::Url,
}

impl Default for DocsEndpoints {
    fn default() -> Self {
        Self {
            docs_rs: url::Url::parse("https://docs.rs/").expect("static URL"),
            crates_index: url::Url::parse("https://index.crates.io/").expect("static URL"),
            npm_registry: url::Url::parse("https://registry.npmjs.org/").expect("static URL"),
        }
    }
}

/// Parse `ecosystem:name[@version]`. The version separator is the last `@`
/// that is not at the start of the name, so npm scopes keep their `@`.
pub fn parse_spec(s: &str) -> Result<PackageSpec, DocsError> {
    let (ecosystem, rest) = s
        .split_once(':')
        .ok_or_else(|| DocsError::InvalidSpec(format!("missing ecosystem: {s}")))?;
    let ecosystem = ecosystem.parse()?;
    let (name, version) = match rest.rfind('@') {
        Some(i) if i > 0 => (&rest[..i], Some(&rest[i + 1..])),
        _ => (rest, None),
    };
    validate_package_name(ecosystem, name)?;
    if let Some(version) = version {
        validate_version(version)?;
    }
    Ok(PackageSpec {
        ecosystem,
        name: name.to_owned(),
        version: version.map(str::to_owned),
    }
    .canonical())
}

/// Check a package name against its ecosystem's naming rules.
pub fn validate_package_name(eco: Ecosystem, name: &str) -> Result<(), DocsError> {
    let valid = match eco {
        Ecosystem::Crates => {
            let mut chars = name.chars();
            name.len() <= 64
                && matches!(chars.next(), Some(c) if c.is_ascii_alphabetic())
                && chars.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        }
        Ecosystem::Npm => npm_name_ok(name),
    };
    if valid {
        Ok(())
    } else {
        Err(DocsError::InvalidName(name.to_owned()))
    }
}

/// ≤ 214 chars, optional `@scope/`, lowercase `[a-z0-9._~-]` parts that do not
/// start with `.` or `_`.
fn npm_name_ok(name: &str) -> bool {
    if name.is_empty() || name.len() > 214 {
        return false;
    }
    let package = match name.strip_prefix('@') {
        Some(scoped) => match scoped.split_once('/') {
            Some((scope, package)) if npm_part_ok(scope) => package,
            _ => return false,
        },
        None => name,
    };
    npm_part_ok(package)
}

fn npm_part_ok(part: &str) -> bool {
    !part.is_empty()
        && !(part.starts_with('.') || part.starts_with('_'))
        && part
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._~-".contains(&b))
}

/// Version text is opaque here (semver parsing happens in consumers):
/// 1–64 characters with no control characters.
fn validate_version(version: &str) -> Result<(), DocsError> {
    if (1..=64).contains(&version.len()) && !version.chars().any(char::is_control) {
        Ok(())
    } else {
        Err(DocsError::InvalidSpec(format!(
            "invalid version: {version}"
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crate_names_are_case_folded_and_npm_names_are_not_touched() {
        assert_eq!(
            parse_spec("crates:Serde_JSON@1.0.140").unwrap(),
            parse_spec("crates:serde_json@1.0.140").unwrap()
        );
        assert_eq!(parse_spec("crates:Serde_JSON").unwrap().name, "serde_json");
        // npm names must already be lowercase.
        assert!(parse_spec("npm:Left-Pad").is_err());
    }

    #[test]
    fn parses_specs() {
        assert_eq!(
            parse_spec("crates:serde").unwrap(),
            PackageSpec {
                ecosystem: Ecosystem::Crates,
                name: "serde".into(),
                version: None
            }
        );
        assert_eq!(
            parse_spec("crates:serde@1.0.210")
                .unwrap()
                .version
                .as_deref(),
            Some("1.0.210")
        );
        let s = parse_spec("npm:@types/node@22.1.0").unwrap();
        assert_eq!(
            (s.name.as_str(), s.version.as_deref()),
            ("@types/node", Some("22.1.0"))
        );
        assert_eq!(parse_spec("npm:@types/node").unwrap().version, None);
        assert_eq!(
            parse_spec("crates:tokio@^1").unwrap().version.as_deref(),
            Some("^1")
        );
    }

    #[test]
    fn rejects_bad_specs() {
        for s in [
            "serde",
            "pypi:x",
            "crates:",
            "crates:serde@",
            "crates:../etc",
            "npm:UPPER",
            "npm:@scope/",
            "crates:a b",
        ] {
            assert!(parse_spec(s).is_err(), "{s}");
        }
    }

    #[test]
    fn name_rules() {
        assert!(validate_package_name(Ecosystem::Crates, "serde-json_2").is_ok());
        assert!(validate_package_name(Ecosystem::Crates, "1abc").is_err());
        assert!(validate_package_name(Ecosystem::Crates, &"a".repeat(65)).is_err());
        assert!(validate_package_name(Ecosystem::Npm, "@types/node").is_ok());
        assert!(validate_package_name(Ecosystem::Npm, ".hidden").is_err());
        assert!(validate_package_name(Ecosystem::Npm, &"a".repeat(215)).is_err());
    }

    #[test]
    fn package_ref_display() {
        let r = PackageRef {
            ecosystem: Ecosystem::Crates,
            name: "serde".into(),
            version: "1.0.210".into(),
        };
        assert_eq!(r.to_string(), "crates:serde@1.0.210");
    }

    #[test]
    fn endpoints_default() {
        let e = DocsEndpoints::default();
        assert_eq!(e.docs_rs.as_str(), "https://docs.rs/");
        assert_eq!(e.crates_index.as_str(), "https://index.crates.io/");
        assert_eq!(e.npm_registry.as_str(), "https://registry.npmjs.org/");
    }
}
