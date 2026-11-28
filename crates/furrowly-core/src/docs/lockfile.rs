//! Dependency version detection from project lockfiles.

use std::fs;
use std::io::Read;
use std::path::Path;

use semver::Version;

use super::{DocsError, Ecosystem};

/// Lockfiles larger than this are rejected instead of parsed.
pub const MAX_LOCKFILE_BYTES: u64 = 50 * 1024 * 1024;

/// Highest version of `name` recorded in the project's lockfile.
///
/// Reads only `<project_dir>/Cargo.lock` (crates) or
/// `<project_dir>/package-lock.json` (npm); a missing lockfile is `Ok(None)`.
pub fn detect_version(
    project_dir: &Path,
    eco: Ecosystem,
    name: &str,
) -> Result<Option<Version>, DocsError> {
    let (file, cargo) = match eco {
        Ecosystem::Crates => ("Cargo.lock", true),
        Ecosystem::Npm => ("package-lock.json", false),
    };
    let path = project_dir.join(file);
    // Open first, then check the handle: a FIFO or /dev/zero reports length 0 and must not be read.
    let file = match fs::File::open(&path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(parse_err(&path, &e)),
    };
    let meta = file.metadata().map_err(|e| parse_err(&path, &e))?;
    if !meta.is_file() {
        return Err(parse_err(&path, &"not a regular file"));
    }
    let mut text = String::new();
    // The take() bounds the read even if the file grows after the metadata check.
    file.take(MAX_LOCKFILE_BYTES + 1)
        .read_to_string(&mut text)
        .map_err(|e| parse_err(&path, &e))?;
    if text.len() as u64 > MAX_LOCKFILE_BYTES {
        return Err(parse_err(
            &path,
            &format!("larger than {MAX_LOCKFILE_BYTES} bytes"),
        ));
    }
    if cargo {
        cargo_version(&text, name, &path)
    } else {
        npm_version(&text, name, &path)
    }
}

fn parse_err(path: &Path, message: &dyn std::fmt::Display) -> DocsError {
    DocsError::Parse(format!("{}: {message}", path.display()))
}

fn parse_version(raw: &str, name: &str, path: &Path) -> Result<Version, DocsError> {
    Version::parse(raw).map_err(|e| parse_err(path, &format!("{name}@{raw}: {e}")))
}

#[derive(serde::Deserialize)]
struct CargoLock {
    #[serde(default)]
    package: Vec<CargoPackage>,
}

#[derive(serde::Deserialize)]
struct CargoPackage {
    name: String,
    version: String,
}

fn cargo_version(text: &str, name: &str, path: &Path) -> Result<Option<Version>, DocsError> {
    let lock: CargoLock = toml::from_str(text).map_err(|e| parse_err(path, &e))?;
    let mut best: Option<Version> = None;
    for package in lock.package.iter().filter(|p| p.name == name) {
        let version = parse_version(&package.version, name, path)?;
        if best.as_ref().is_none_or(|b| version > *b) {
            best = Some(version);
        }
    }
    Ok(best)
}

fn npm_version(text: &str, name: &str, path: &Path) -> Result<Option<Version>, DocsError> {
    let lock: serde_json::Value = serde_json::from_str(text).map_err(|e| parse_err(path, &e))?;
    // v2/v3: top-level installed copy only; v1: the flat `dependencies` map.
    let raw = lock
        .get("packages")
        .and_then(|packages| packages.get(format!("node_modules/{name}")))
        .or_else(|| {
            lock.get("dependencies")
                .and_then(|dependencies| dependencies.get(name))
        })
        .and_then(|entry| entry.get("version"))
        .and_then(|version| version.as_str());
    raw.map(|raw| parse_version(raw, name, path)).transpose()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn tempdir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    fn write(dir: &Path, file: &str, contents: &str) {
        fs::write(dir.join(file), contents).unwrap();
    }

    fn is_parse<T>(r: Result<T, DocsError>) -> bool {
        matches!(r, Err(DocsError::Parse(_)))
    }

    #[test]
    fn cargo_lock_highest_of_duplicates() {
        let dir = tempdir();
        write(
            dir.path(),
            "Cargo.lock",
            r#"
version = 4

[[package]]
name = "syn"
version = "1.0.109"

[[package]]
name = "syn"
version = "2.0.87"
"#,
        );
        assert_eq!(
            detect_version(dir.path(), Ecosystem::Crates, "syn").unwrap(),
            Some(Version::new(2, 0, 87))
        );
    }

    #[test]
    fn package_lock_v3_top_level_only() {
        let dir = tempdir();
        write(
            dir.path(),
            "package-lock.json",
            r#"{
  "lockfileVersion": 3,
  "packages": {
    "node_modules/react": { "version": "18.3.1" },
    "node_modules/x/node_modules/react": { "version": "17.0.2" }
  }
}"#,
        );
        assert_eq!(
            detect_version(dir.path(), Ecosystem::Npm, "react").unwrap(),
            Some(Version::new(18, 3, 1))
        );
    }

    #[test]
    fn package_lock_v1_dependencies() {
        let dir = tempdir();
        write(
            dir.path(),
            "package-lock.json",
            r#"{
  "lockfileVersion": 1,
  "dependencies": {
    "react": { "version": "17.0.2" }
  }
}"#,
        );
        assert_eq!(
            detect_version(dir.path(), Ecosystem::Npm, "react").unwrap(),
            Some(Version::new(17, 0, 2))
        );
    }

    #[test]
    fn scoped_npm_name() {
        let dir = tempdir();
        write(
            dir.path(),
            "package-lock.json",
            r#"{
  "lockfileVersion": 3,
  "packages": {
    "node_modules/@types/node": { "version": "22.1.0" }
  }
}"#,
        );
        assert_eq!(
            detect_version(dir.path(), Ecosystem::Npm, "@types/node").unwrap(),
            Some(Version::new(22, 1, 0))
        );
    }

    #[test]
    fn missing_lockfile_is_none() {
        let dir = tempdir();
        assert_eq!(
            detect_version(dir.path(), Ecosystem::Crates, "syn").unwrap(),
            None
        );
        assert_eq!(
            detect_version(dir.path(), Ecosystem::Npm, "react").unwrap(),
            None
        );
    }

    #[test]
    fn malformed_lockfile_is_error_not_panic() {
        let dir = tempdir();
        write(dir.path(), "Cargo.lock", "not = [valid");
        assert!(is_parse(detect_version(
            dir.path(),
            Ecosystem::Crates,
            "syn"
        )));
        write(dir.path(), "package-lock.json", "{ oops");
        assert!(is_parse(detect_version(
            dir.path(),
            Ecosystem::Npm,
            "react"
        )));
    }

    #[test]
    fn oversized_lockfile_is_error() {
        let dir = tempdir();
        let path = dir.path().join("Cargo.lock");
        fs::File::create(&path)
            .unwrap()
            .set_len(MAX_LOCKFILE_BYTES + 1)
            .unwrap();
        assert!(is_parse(detect_version(
            dir.path(),
            Ecosystem::Crates,
            "syn"
        )));
    }

    #[test]
    fn non_regular_lockfile_is_error_not_read() {
        let dir = tempdir();
        // A directory stands in for a FIFO or device: anything but a regular file is refused unread.
        fs::create_dir(dir.path().join("Cargo.lock")).unwrap();
        assert!(is_parse(detect_version(
            dir.path(),
            Ecosystem::Crates,
            "syn"
        )));
    }
}
