//! Importers for browser bookmarks, Pocket and Raindrop exports.

pub mod chromium;
pub mod firefox;
pub mod netscape;
pub mod pocket;
pub mod profiles;
pub mod raindrop;
pub mod safari;

use std::path::{Path, PathBuf};

/// Hard cap on items parsed from any single import file.
pub(crate) const MAX_IMPORT_ITEMS: usize = 200_000;

/// One imported link. URLs stay as strings; canonicalization is downstream.
#[derive(serde::Serialize, serde::Deserialize, Debug, Clone)]
pub struct ImportItem {
    pub url: String,
    pub title: Option<String>,
    pub tags: Vec<String>,
    pub added_at: Option<i64>,
    pub kind: ImportKind,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, Clone)]
pub enum ImportKind {
    Bookmark,
    History { visits: u32 },
    Starred,
    Feed,
}

/// Errors carry messages only, never file contents.
#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("i/o error: {0}")]
    Io(String),
    #[error("parse error: {0}")]
    Parse(String),
    #[error("database is locked: {0}")]
    Locked(String),
    #[error("permission denied: {0}")]
    PermissionDenied(String),
    #[error("http error {0}")]
    Http(u16),
    #[error("not configured: {0}")]
    NotConfigured(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileFormat {
    NetscapeHtml,
    PocketCsv,
    RaindropCsv,
    Opml,
    ChromiumJson,
}

/// Column index by header name, case-insensitive.
pub(crate) fn column(headers: &csv::StringRecord, name: &str) -> Option<usize> {
    headers
        .iter()
        .position(|h| h.trim().eq_ignore_ascii_case(name))
}

/// Trimmed, non-empty field at `idx`.
pub(crate) fn text_at(rec: &csv::StringRecord, idx: Option<usize>) -> Option<String> {
    let s = rec.get(idx?)?.trim();
    (!s.is_empty()).then(|| s.to_owned())
}

pub(crate) fn split_tags(raw: &str, sep: char) -> Vec<String> {
    raw.split(sep)
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Extension plus a cheap sniff of the first 4 KiB. Non-UTF-8 content yields None.
pub fn detect_format(path: &Path, bytes: &[u8]) -> Option<FileFormat> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if std::str::from_utf8(bytes).is_err() {
        return None;
    }
    // Lossy only for a multibyte char split by the sniff window, not for bad input.
    let text = String::from_utf8_lossy(&bytes[..bytes.len().min(4096)]).to_ascii_lowercase();
    match ext.as_str() {
        "html" | "htm" => ["<!doctype netscape", "<html", "<a "]
            .iter()
            .any(|hint| text.contains(hint))
            .then_some(FileFormat::NetscapeHtml),
        "opml" => text.contains("<opml").then_some(FileFormat::Opml),
        "json" => text
            .contains("\"roots\"")
            .then_some(FileFormat::ChromiumJson),
        "csv" => {
            let header = text.lines().next()?;
            let has = |name: &str| header.split(',').any(|h| h.trim() == name);
            if has("time_added") {
                Some(FileFormat::PocketCsv)
            } else if has("folder") || has("created") {
                Some(FileFormat::RaindropCsv)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Copies `src` (read-only on the source) plus its `-wal` sibling, never `-shm`.
pub fn copy_db_to_temp(src: &Path) -> Result<(tempfile::TempDir, PathBuf), ImportError> {
    let dir = tempfile::tempdir().map_err(map_io)?;
    let name = src
        .file_name()
        .ok_or_else(|| ImportError::Io("source has no file name".to_owned()))?;
    let copied = dir.path().join(name);
    std::fs::copy(src, &copied).map_err(map_io)?;

    let mut wal = src.as_os_str().to_owned();
    wal.push("-wal");
    let wal = PathBuf::from(wal);
    if wal.is_file()
        && let Some(wal_name) = wal.file_name()
    {
        std::fs::copy(&wal, dir.path().join(wal_name)).map_err(map_io)?;
    }
    Ok((dir, copied))
}

fn map_io(e: std::io::Error) -> ImportError {
    use std::io::ErrorKind;
    match e.kind() {
        ErrorKind::PermissionDenied => ImportError::PermissionDenied(e.to_string()),
        ErrorKind::WouldBlock => ImportError::Locked(e.to_string()),
        _ => ImportError::Io(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(format!(
            "{}/tests/fixtures/imports/{name}",
            env!("CARGO_MANIFEST_DIR")
        ))
        .unwrap()
    }

    #[test]
    fn detects_formats() {
        let p = Path::new;
        assert_eq!(
            detect_format(p("bookmarks.html"), &fixture("bookmarks.html")),
            Some(FileFormat::NetscapeHtml)
        );
        assert_eq!(
            detect_format(
                p("pocket_ril_export.html"),
                &fixture("pocket_ril_export.html")
            ),
            Some(FileFormat::NetscapeHtml)
        );
        assert_eq!(
            detect_format(p("pocket.csv"), &fixture("pocket.csv")),
            Some(FileFormat::PocketCsv)
        );
        assert_eq!(
            detect_format(p("raindrop.csv"), &fixture("raindrop.csv")),
            Some(FileFormat::RaindropCsv)
        );
        assert_eq!(
            detect_format(p("subs.opml"), &fixture("subs.opml")),
            Some(FileFormat::Opml)
        );
        assert_eq!(detect_format(p("noise.bin"), b"\x00\x01nope"), None);
        assert_eq!(detect_format(p("empty.csv"), b""), None);
        assert_eq!(detect_format(p("bad.html"), b"\xff\xfe<html"), None);
        // A multibyte char straddling the 4 KiB sniff boundary must not hide the format.
        let mut big = "<a href=\"https://e.com/x\">".to_owned();
        big.push_str(&" ".repeat(4095 - big.len()));
        big.push('é');
        assert_eq!(
            detect_format(p("big.html"), big.as_bytes()),
            Some(FileFormat::NetscapeHtml)
        );
    }

    #[test]
    fn copies_db_with_wal() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("places.sqlite");
        std::fs::write(&src, b"db-bytes").unwrap();
        std::fs::write(dir.path().join("places.sqlite-wal"), b"wal-bytes").unwrap();
        std::fs::write(dir.path().join("places.sqlite-shm"), b"shm-bytes").unwrap();
        let before = std::fs::metadata(&src).unwrap().modified().unwrap();

        let (tmp, copied) = copy_db_to_temp(&src).unwrap();
        assert_eq!(std::fs::read(&copied).unwrap(), b"db-bytes");
        assert_eq!(
            std::fs::read(tmp.path().join("places.sqlite-wal")).unwrap(),
            b"wal-bytes"
        );
        assert!(!tmp.path().join("places.sqlite-shm").exists());
        assert!(copied.starts_with(tmp.path()));
        assert_eq!(std::fs::metadata(&src).unwrap().modified().unwrap(), before);
        assert_eq!(std::fs::read(&src).unwrap(), b"db-bytes");
    }
}
