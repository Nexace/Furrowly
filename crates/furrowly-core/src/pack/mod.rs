//! Pack format v1: manifest and document validation for `.fpack` files.
//!
//! A pack is a hostile file from a stranger, so every check fails closed.

use std::collections::HashSet;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use url::Url;

use crate::docs::{Ecosystem, PackageRef};
use crate::store::StoreError;

pub mod engine;
pub mod read;
pub mod write;

#[allow(dead_code)]
pub const PACK_EXTENSION: &str = "fpack";
pub const PACK_FORMAT: &str = "furrowly-pack";
pub const FORMAT_VERSION: u32 = 1;
pub const MAX_PACK_FILE_BYTES: u64 = 2_147_483_648;
pub const MAX_UNCOMPRESSED_BYTES: u64 = 4_294_967_296;
pub const MAX_MANIFEST_BYTES: u64 = 1_048_576;
pub const MAX_DOCUMENTS: u64 = 250_000;
pub const MAX_PACKAGES: usize = 10_000;
pub const MAX_FIELD_BYTES: usize = 5 * 1024 * 1024;
pub const MAX_LINE_BYTES: usize = 11 * 1024 * 1024;
pub const MAX_URL_CHARS: usize = 2048;
pub const MAX_TITLE_CHARS: usize = 1000;
pub const IMPORT_SIZE_FACTOR: f64 = 1.5;
pub const ZSTD_LEVEL: i32 = 9;
pub const IMPORT_BATCH: usize = 500;
pub const MANIFEST_PATH: &str = "manifest.json";
pub const DOCUMENTS_PATH: &str = "documents.jsonl";

/// `manifest.json`; field order is the serialization order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackManifest {
    pub format: String,
    pub format_version: u32,
    pub name: String,
    pub title: String,
    pub description: String,
    pub pack_version: String,
    pub created_at: i64,
    pub created_by: String,
    pub author: Option<String>,
    pub license: Option<String>,
    pub documents: u64,
    pub uncompressed_bytes: u64,
    pub packages: Vec<PackPackage>,
    pub files: Vec<PackFile>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackPackage {
    pub ecosystem: Ecosystem,
    pub name: String,
    pub version: String,
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackFile {
    pub path: String,
    pub bytes: u64,
    pub blake3: String,
}

/// One line of `documents.jsonl`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PackDocument {
    pub url: String,
    pub title: String,
    pub markdown: String,
    pub text: String,
    pub fetched_at: i64,
    pub package: Option<PackageRef>,
}

/// A document that passed `validate_document`; `url` is canonical.
#[derive(Debug, Clone, PartialEq)]
pub struct ValidDocument {
    pub url: Url,
    pub title: String,
    pub markdown: String,
    pub text: String,
    pub fetched_at: i64,
    pub package: Option<PackageRef>,
}

/// Reasons a pack cannot be read, validated or imported.
#[derive(Debug, thiserror::Error)]
pub enum PackError {
    #[error("not a Furrowly pack")]
    NotAPack,
    #[error(
        "pack format version {found} is newer than this Furrowly supports ({supported}); upgrade Furrowly to import it"
    )]
    UnsupportedVersion { found: u32, supported: u32 },
    #[error("malformed pack: {0}")]
    Malformed(String),
    #[error("pack exceeds a limit: {0}")]
    Limit(String),
    #[error("pack integrity check failed: {0}")]
    Integrity(String),
    #[error(
        "pack needs about {} MB but only {} MB of the {} MB storage budget is free; raise storage_budget_bytes (1, 5 or 10 GB) or export fewer documents",
        mb(*needed), mb(*available), mb(*budget)
    )]
    OverBudget {
        needed: u64,
        available: u64,
        budget: u64,
    },
    #[error("{} already exists", .0.display())]
    Exists(PathBuf),
    #[error("I/O error: {0}")]
    Io(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Bytes to MB (1,000,000), rounded up.
fn mb(bytes: u64) -> u64 {
    bytes.div_ceil(1_000_000)
}

fn malformed(msg: impl Into<String>) -> PackError {
    PackError::Malformed(msg.into())
}

fn limit(msg: impl Into<String>) -> PackError {
    PackError::Limit(msg.into())
}

/// Parse and validate `manifest.json`. The format and version are read
/// leniently first so a newer pack gets the upgrade message, not a field error.
pub fn parse_manifest(bytes: &[u8]) -> Result<PackManifest, PackError> {
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        return Err(limit(format!("manifest over {MAX_MANIFEST_BYTES} bytes")));
    }
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| PackError::NotAPack)?;
    // An object only: serde would also accept a struct written as a JSON array.
    let head = value.as_object().ok_or(PackError::NotAPack)?;
    if head.get("format").and_then(|f| f.as_str()) != Some(PACK_FORMAT) {
        return Err(PackError::NotAPack);
    }
    let version = head
        .get("format_version")
        .and_then(|v| v.as_u64())
        .ok_or_else(|| malformed("format_version must be a non-negative integer"))?;
    if version > u64::from(FORMAT_VERSION) {
        return Err(PackError::UnsupportedVersion {
            found: u32::try_from(version).unwrap_or(u32::MAX),
            supported: FORMAT_VERSION,
        });
    }
    if version != u64::from(FORMAT_VERSION) {
        return Err(malformed(format!("unknown format_version {version}")));
    }
    // Re-parse the bytes (not `value`) so duplicate keys are rejected instead of collapsed.
    let m: PackManifest =
        serde_json::from_slice(bytes).map_err(|e| malformed(format!("manifest: {e}")))?;
    validate_manifest(&m)?;
    Ok(m)
}

fn validate_manifest(m: &PackManifest) -> Result<(), PackError> {
    if !pack_name_ok(&m.name) {
        return Err(malformed(format!("invalid pack name {:?}", m.name)));
    }
    short_text("title", &m.title, 120)?;
    short_text("created_by", &m.created_by, 64)?;
    if let Some(author) = &m.author {
        short_text("author", author, 120)?;
    }
    if let Some(license) = &m.license {
        short_text("license", license, 64)?;
    }
    if m.description.chars().count() > 2000 {
        return Err(limit("description over 2000 characters"));
    }
    if m.description.chars().any(|c| c.is_control() && c != '\n') {
        return Err(malformed("description contains control characters"));
    }
    semver::Version::parse(&m.pack_version)
        .map_err(|_| malformed(format!("pack_version {:?} is not semver", m.pack_version)))?;
    if m.documents > MAX_DOCUMENTS {
        return Err(limit(format!("more than {MAX_DOCUMENTS} documents")));
    }
    if m.uncompressed_bytes > MAX_UNCOMPRESSED_BYTES {
        return Err(limit(format!(
            "uncompressed_bytes over {MAX_UNCOMPRESSED_BYTES}"
        )));
    }
    if m.packages.len() > MAX_PACKAGES {
        return Err(limit(format!("more than {MAX_PACKAGES} packages")));
    }
    let mut seen = HashSet::with_capacity(m.packages.len());
    for p in &m.packages {
        crate::docs::validate_package_name(p.ecosystem, &p.name)
            .map_err(|e| malformed(e.to_string()))?;
        semver::Version::parse(&p.version).map_err(|_| {
            malformed(format!(
                "package {} version {:?} is not semver",
                p.name, p.version
            ))
        })?;
        short_text("package source", &p.source, 120)?;
        if !seen.insert((p.ecosystem, p.name.as_str(), p.version.as_str())) {
            return Err(malformed(format!(
                "duplicate package {}:{}@{}",
                p.ecosystem, p.name, p.version
            )));
        }
    }
    let [file] = m.files.as_slice() else {
        return Err(malformed(format!("files must list only {DOCUMENTS_PATH}")));
    };
    if file.path != DOCUMENTS_PATH {
        return Err(malformed(format!("unexpected file {:?}", file.path)));
    }
    if file.bytes != m.uncompressed_bytes {
        return Err(malformed("file bytes differ from uncompressed_bytes"));
    }
    if file.blake3.len() != 64
        || !file
            .blake3
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(malformed("blake3 must be 64 lowercase hex characters"));
    }
    Ok(())
}

/// `^[a-z0-9][a-z0-9-]{0,63}$`
fn pack_name_ok(name: &str) -> bool {
    name.len() <= 64
        && name.bytes().next().is_some_and(|b| b != b'-')
        && name
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

/// At most `max` characters, no control characters.
fn short_text(field: &str, value: &str, max: usize) -> Result<(), PackError> {
    if value.chars().count() > max {
        return Err(limit(format!("{field} over {max} characters")));
    }
    if value.chars().any(char::is_control) {
        return Err(malformed(format!("{field} contains control characters")));
    }
    Ok(())
}

/// Check one `documents.jsonl` line. `packages` is the manifest's package set.
pub fn validate_document(
    d: PackDocument,
    now: i64,
    packages: &HashSet<PackageRef>,
) -> Result<ValidDocument, PackError> {
    if d.url.chars().count() > MAX_URL_CHARS {
        return Err(limit(format!("URL over {MAX_URL_CHARS} characters")));
    }
    let url = crate::urlnorm::canonicalize(&d.url)
        .map_err(|e| malformed(format!("document URL {:?}: {e}", d.url)))?;
    if url.as_str().chars().count() > MAX_URL_CHARS {
        return Err(limit(format!("URL over {MAX_URL_CHARS} characters")));
    }
    let local_host = url.host_str().is_some_and(|h| {
        let h = h.trim_end_matches('.').to_ascii_lowercase();
        h == "localhost" || h.ends_with(".localhost")
    });
    if local_host
        || !crate::fetch::is_allowed_target(&url)
        || crate::urlpolicy::has_credentials(&url)
    {
        return Err(malformed(format!("document URL not allowed: {url}")));
    }
    if d.title.chars().count() > MAX_TITLE_CHARS {
        return Err(limit(format!("title over {MAX_TITLE_CHARS} characters")));
    }
    if d.markdown.len() > MAX_FIELD_BYTES || d.text.len() > MAX_FIELD_BYTES {
        return Err(limit(format!("document body over {MAX_FIELD_BYTES} bytes")));
    }
    if [&d.title, &d.markdown, &d.text]
        .iter()
        .any(|s| s.contains('\0'))
    {
        return Err(malformed(format!("NUL byte in document {url}")));
    }
    if d.fetched_at < 0 || d.fetched_at > now.saturating_add(86_400) {
        return Err(malformed(format!("fetched_at out of range in {url}")));
    }
    if let Some(p) = &d.package
        && !packages.contains(p)
    {
        return Err(malformed(format!("package {p} not listed in the manifest")));
    }
    Ok(ValidDocument {
        url,
        title: d.title,
        markdown: d.markdown,
        text: d.text,
        fetched_at: d.fetched_at,
        package: d.package,
    })
}

/// Pack identity: lowercase blake3 hex of the exact manifest bytes.
pub fn pack_id(manifest_bytes: &[u8]) -> String {
    blake3::hash(manifest_bytes).to_hex().to_string()
}

/// Expected database growth on import, rounded up.
pub fn estimated_db_bytes(m: &PackManifest) -> u64 {
    // Exact in f64: uncompressed_bytes is capped at 2^32.
    (m.uncompressed_bytes as f64 * IMPORT_SIZE_FACTOR).ceil() as u64
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn manifest_json() -> Value {
        json!({"format":"furrowly-pack","format_version":1,"name":"rust-ecosystem","title":"Rust ecosystem",
            "description":"","pack_version":"1.0.0","created_at":1764288000,"created_by":"furrowly 0.3.0",
            "author":null,"license":null,"documents":1234,"uncompressed_bytes":56789012,
            "packages":[{"ecosystem":"crates","name":"serde","version":"1.0.210","source":"docs.rs rustdoc-json"}],
            "files":[{"path":"documents.jsonl","bytes":56789012,"blake3":"a".repeat(64)}]})
    }

    fn parse(v: &Value) -> Result<PackManifest, PackError> {
        parse_manifest(v.to_string().as_bytes())
    }

    /// Apply `edit` to the valid manifest and expect parsing to fail.
    fn rejects(what: &str, edit: impl FnOnce(&mut Value)) {
        let mut v = manifest_json();
        edit(&mut v);
        assert!(parse(&v).is_err(), "accepted: {what}");
    }

    #[test]
    fn valid_manifest_parses() {
        let m = parse(&manifest_json()).unwrap();
        assert_eq!(m.name, "rust-ecosystem");
        assert_eq!(m.documents, 1234);
        assert_eq!(m.packages[0].ecosystem, Ecosystem::Crates);
        assert_eq!(m.files[0].path, DOCUMENTS_PATH);
        assert_eq!(m.author, None);
        // Serialization order matches the documented example.
        let out = serde_json::to_string(&m).unwrap();
        assert!(out.starts_with(r#"{"format":"furrowly-pack","format_version":1,"name":"#));
        assert!(out.ends_with(&format!(
            r#""files":[{{"path":"documents.jsonl","bytes":56789012,"blake3":"{}"}}]}}"#,
            "a".repeat(64)
        )));
        let mut v = manifest_json();
        v["author"] = json!("Ada");
        v["license"] = json!("MIT OR Apache-2.0");
        v["description"] = json!("line one\nline two");
        let m = parse(&v).unwrap();
        assert_eq!(m.author.as_deref(), Some("Ada"));
        assert_eq!(estimated_db_bytes(&m), 85_183_518);
    }

    #[test]
    fn wrong_format_is_not_a_pack() {
        let mut v = manifest_json();
        v["format"] = json!("zip");
        assert!(matches!(parse(&v), Err(PackError::NotAPack)));
        assert!(matches!(
            parse_manifest(b"PK\x03\x04 not json"),
            Err(PackError::NotAPack)
        ));
        assert!(matches!(parse_manifest(b"[1,2]"), Err(PackError::NotAPack)));
        let mut v = manifest_json();
        v.as_object_mut().unwrap().remove("format");
        assert!(matches!(parse(&v), Err(PackError::NotAPack)));
        assert_eq!(PackError::NotAPack.to_string(), "not a Furrowly pack");
    }

    #[test]
    fn newer_format_version_is_refused() {
        let mut v = manifest_json();
        v["format_version"] = json!(2);
        v["shiny_new_field"] = json!(true);
        let err = parse(&v).unwrap_err();
        assert!(
            matches!(
                err,
                PackError::UnsupportedVersion {
                    found: 2,
                    supported: 1
                }
            ),
            "{err:?}"
        );
        assert_eq!(
            err.to_string(),
            "pack format version 2 is newer than this Furrowly supports (1); upgrade Furrowly to import it"
        );
        let mut v = manifest_json();
        v["format_version"] = json!(0);
        assert!(matches!(parse(&v), Err(PackError::Malformed(_))));
    }

    #[test]
    fn unknown_fields_rejected_in_v1() {
        let mut v = manifest_json();
        v["shiny_new_field"] = json!(true);
        assert!(matches!(parse(&v), Err(PackError::Malformed(_))));
        let mut v = manifest_json();
        v["packages"][0]["extra"] = json!(1);
        assert!(matches!(parse(&v), Err(PackError::Malformed(_))));
        let mut v = manifest_json();
        v["files"][0]["extra"] = json!(1);
        assert!(matches!(parse(&v), Err(PackError::Malformed(_))));
    }

    #[test]
    fn manifest_field_limits() {
        // Oversize manifest.
        let big = vec![b' '; MAX_MANIFEST_BYTES as usize + 1];
        assert!(matches!(parse_manifest(&big), Err(PackError::Limit(_))));

        for bad in ["", "-x", "Rust", "a_b", "a b", &"a".repeat(65), "ä"] {
            rejects(&format!("name {bad:?}"), |v| v["name"] = json!(bad));
        }
        let mut v = manifest_json();
        v["name"] = json!(format!("0{}", "-".repeat(63)));
        assert!(parse(&v).is_ok(), "64-char name is fine");

        let mut v = manifest_json();
        v["title"] = json!("é".repeat(120));
        assert!(parse(&v).is_ok(), "title limit counts chars");
        rejects("title 121", |v| v["title"] = json!("t".repeat(121)));
        rejects("title control", |v| v["title"] = json!("a\nb"));
        rejects("description 2001", |v| {
            v["description"] = json!("d".repeat(2001))
        });
        rejects("description tab", |v| v["description"] = json!("a\tb"));
        rejects("description nul", |v| v["description"] = json!("a\0b"));
        rejects("author 121", |v| v["author"] = json!("a".repeat(121)));
        rejects("license 65", |v| v["license"] = json!("l".repeat(65)));
        rejects("created_by 65", |v| v["created_by"] = json!("c".repeat(65)));
        rejects("pack_version", |v| v["pack_version"] = json!("1.0"));
        rejects("documents", |v| v["documents"] = json!(MAX_DOCUMENTS + 1));
        rejects("uncompressed_bytes", |v| {
            v["uncompressed_bytes"] = json!(MAX_UNCOMPRESSED_BYTES + 1);
            v["files"][0]["bytes"] = json!(MAX_UNCOMPRESSED_BYTES + 1);
        });
        rejects("too many packages", |v| {
            let p = v["packages"][0].clone();
            v["packages"] = Value::Array(
                (0..=MAX_PACKAGES)
                    .map(|i| {
                        let mut p = p.clone();
                        p["name"] = json!(format!("p{i}"));
                        p
                    })
                    .collect(),
            );
        });
        rejects("package name", |v| {
            v["packages"][0]["name"] = json!("Bad Name")
        });
        rejects("package version", |v| {
            v["packages"][0]["version"] = json!("latest")
        });
        rejects("package ecosystem", |v| {
            v["packages"][0]["ecosystem"] = json!("pypi")
        });
        rejects("package source", |v| {
            v["packages"][0]["source"] = json!("s".repeat(121))
        });
        rejects("duplicate package", |v| {
            let p = v["packages"][0].clone();
            v["packages"].as_array_mut().unwrap().push(p);
        });
        rejects("no files", |v| v["files"] = json!([]));
        rejects("two files", |v| {
            let f = v["files"][0].clone();
            v["files"].as_array_mut().unwrap().push(f);
        });
        rejects("file path", |v| v["files"][0]["path"] = json!("../x.jsonl"));
        rejects("file bytes", |v| v["files"][0]["bytes"] = json!(1));
        rejects("blake3 upper", |v| {
            v["files"][0]["blake3"] = json!("A".repeat(64))
        });
        rejects("blake3 short", |v| {
            v["files"][0]["blake3"] = json!("a".repeat(63))
        });
        rejects("blake3 non-hex", |v| {
            v["files"][0]["blake3"] = json!("g".repeat(64))
        });
    }

    fn serde_pkg() -> PackageRef {
        PackageRef {
            ecosystem: Ecosystem::Crates,
            name: "serde".into(),
            version: "1.0.210".into(),
        }
    }

    fn doc() -> PackDocument {
        PackDocument {
            url: "HTTPS://Docs.RS/serde/latest/serde/?utm_source=x#frag".into(),
            title: "serde".into(),
            markdown: "# serde".into(),
            text: "serde".into(),
            fetched_at: 1_764_288_000,
            package: Some(serde_pkg()),
        }
    }

    #[test]
    fn document_validation() {
        let now = 1_764_288_000;
        let packages = HashSet::from([serde_pkg()]);
        let ok = validate_document(doc(), now, &packages).unwrap();
        assert_eq!(ok.url.as_str(), "https://docs.rs/serde/latest/serde/");
        assert_eq!(ok.package, Some(serde_pkg()));
        let mut d = doc();
        d.package = None;
        d.fetched_at = now + 86_400;
        assert!(validate_document(d, now, &packages).is_ok());

        type Edit = Box<dyn Fn(&mut PackDocument)>;
        let cases: Vec<(&str, Edit)> = vec![
            (
                "file url",
                Box::new(|d| d.url = "file:///etc/passwd".into()),
            ),
            (
                "loopback",
                Box::new(|d| d.url = "http://127.0.0.1/x".into()),
            ),
            ("private", Box::new(|d| d.url = "http://10.0.0.1/x".into())),
            (
                "ipv6 loopback",
                Box::new(|d| d.url = "http://[::1]/x".into()),
            ),
            (
                "localhost",
                Box::new(|d| d.url = "http://localhost/x".into()),
            ),
            (
                "LOCALHOST.",
                Box::new(|d| d.url = "http://LOCALHOST./x".into()),
            ),
            (
                "sub.localhost",
                Box::new(|d| d.url = "http://a.localhost/x".into()),
            ),
            (
                "userinfo",
                Box::new(|d| d.url = "https://u:p@docs.rs/x".into()),
            ),
            ("not a url", Box::new(|d| d.url = "not a url".into())),
            (
                "long url",
                Box::new(|d| d.url = format!("https://docs.rs/{}", "a".repeat(MAX_URL_CHARS))),
            ),
            (
                "long title",
                Box::new(|d| d.title = "t".repeat(MAX_TITLE_CHARS + 1)),
            ),
            (
                "big markdown",
                Box::new(|d| d.markdown = "m".repeat(MAX_FIELD_BYTES + 1)),
            ),
            (
                "big text",
                Box::new(|d| d.text = "m".repeat(MAX_FIELD_BYTES + 1)),
            ),
            ("nul text", Box::new(|d| d.text = "a\0b".into())),
            ("nul markdown", Box::new(|d| d.markdown = "a\0b".into())),
            ("nul title", Box::new(|d| d.title = "a\0b".into())),
            ("negative time", Box::new(|d| d.fetched_at = -1)),
            (
                "future time",
                Box::new(move |d| d.fetched_at = now + 86_401),
            ),
            (
                "unlisted package",
                Box::new(|d| {
                    d.package = Some(PackageRef {
                        version: "2.0.0".into(),
                        ..serde_pkg()
                    })
                }),
            ),
        ];
        for (what, edit) in cases {
            let mut d = doc();
            edit(&mut d);
            assert!(
                validate_document(d, now, &packages).is_err(),
                "accepted: {what}"
            );
        }
        // i64::MAX `now` must not overflow.
        assert!(validate_document(doc(), i64::MAX, &packages).is_ok());
    }

    #[test]
    fn document_lines_reject_unknown_fields() {
        let line = r#"{"url":"https://docs.rs/","title":"","markdown":"","text":"","fetched_at":0,"package":null,"x":1}"#;
        assert!(serde_json::from_str::<PackDocument>(line).is_err());
    }

    #[test]
    fn pack_id_is_blake3_hex() {
        let id = pack_id(b"{}");
        assert_eq!(id, blake3::hash(b"{}").to_hex().to_string());
        assert_eq!(id.len(), 64);
        assert!(id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
    }

    #[test]
    fn over_budget_message_is_exact() {
        let err = PackError::OverBudget {
            needed: 750_000_001,
            available: 120_000_000,
            budget: 500_000_000,
        };
        assert_eq!(
            err.to_string(),
            "pack needs about 751 MB but only 120 MB of the 500 MB storage budget is free; raise storage_budget_bytes (1, 5 or 10 GB) or export fewer documents"
        );
    }
}
