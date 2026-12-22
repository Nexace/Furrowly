//! Chromium-family bookmarks (Chrome, Chromium, Edge, Brave, Vivaldi, Opera, Arc).

use std::path::Path;

use rusqlite::{Connection, ErrorCode};
use serde_json::Value;

use super::{ImportError, ImportItem, ImportKind, MAX_IMPORT_ITEMS, copy_db_to_temp, map_io};

/// Chrome bookmarks file (`roots.{bookmark_bar,other,synced}`). Folder names are tags.
pub fn read_chromium_bookmarks(path: &Path) -> Result<Vec<ImportItem>, ImportError> {
    let bytes = std::fs::read(path).map_err(map_io)?;
    let doc: Value =
        serde_json::from_slice(&bytes).map_err(|e| ImportError::Parse(e.to_string()))?;
    let roots = doc.get("roots");
    let mut tags = Vec::new();
    let mut items = Vec::new();
    for root in ["bookmark_bar", "other", "synced"] {
        if let Some(node) = roots.and_then(|r| r.get(root)) {
            walk_bookmarks(node, &mut tags, &mut items);
        }
    }
    Ok(items)
}

fn walk_bookmarks(node: &Value, tags: &mut Vec<String>, out: &mut Vec<ImportItem>) {
    if out.len() >= MAX_IMPORT_ITEMS {
        return;
    }
    match node.get("type").and_then(Value::as_str) {
        Some("url") => {
            let Some(url) = node
                .get("url")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|u| !u.is_empty())
            else {
                return;
            };
            let title = node
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty());
            let added_at = node
                .get("date_added")
                .and_then(Value::as_str)
                .and_then(|s| s.parse::<i64>().ok())
                .filter(|us| *us > 0)
                .map(webkit_to_unix);
            out.push(ImportItem {
                url: url.to_owned(),
                title: title.map(str::to_owned),
                tags: tags.clone(),
                added_at,
                kind: ImportKind::Bookmark,
            });
        }
        Some("folder") => walk_folder(node, tags, out),
        None if node.get("children").and_then(Value::as_array).is_some() => {
            walk_folder(node, tags, out);
        }
        _ => {}
    }
}

fn walk_folder(node: &Value, tags: &mut Vec<String>, out: &mut Vec<ImportItem>) {
    let named = node
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|n| !n.is_empty());
    if let Some(name) = named {
        tags.push(name.to_owned());
    }
    if let Some(children) = node.get("children").and_then(Value::as_array) {
        for child in children {
            walk_bookmarks(child, tags, out);
        }
    }
    if named.is_some() {
        tags.pop();
    }
}

/// Chrome history database (`History`), copied before opening so the profile is
/// never locked. `since` is a Unix timestamp in seconds.
pub fn read_chromium_history(path: &Path, since: i64) -> Result<Vec<ImportItem>, ImportError> {
    let (_dir, copied) = copy_db_to_temp(path)?;
    // Read-write only on the temp copy, so SQLite can recover the copied WAL.
    let conn = Connection::open(&copied).map_err(map_sqlite)?;
    let mut stmt = conn
        .prepare(
            "SELECT url, title, visit_count, last_visit_time FROM urls \
             WHERE hidden = 0 AND last_visit_time >= ?1",
        )
        .map_err(map_sqlite)?;
    // last_visit_time is WebKit microseconds.
    let cutoff = since
        .saturating_add(11_644_473_600)
        .saturating_mul(1_000_000);
    let rows = stmt
        .query_map([cutoff], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })
        .map_err(map_sqlite)?;
    let mut items = Vec::new();
    for row in rows.take(MAX_IMPORT_ITEMS) {
        let (url, title, visits, last_visit_time) = row.map_err(map_sqlite)?;
        let url = url.trim();
        if url.is_empty() {
            continue;
        }
        items.push(ImportItem {
            url: url.to_owned(),
            title: title.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()),
            tags: Vec::new(),
            added_at: Some(webkit_to_unix(last_visit_time)),
            kind: ImportKind::History {
                visits: visits.clamp(0, i64::from(u32::MAX)) as u32,
            },
        });
    }
    Ok(items)
}

pub(crate) fn map_sqlite(e: rusqlite::Error) -> ImportError {
    match e.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => {
            ImportError::Locked(e.to_string())
        }
        Some(ErrorCode::PermissionDenied) => ImportError::PermissionDenied(e.to_string()),
        _ => ImportError::Parse(e.to_string()),
    }
}

/// WebKit epoch (microseconds since 1601-01-01) to Unix seconds.
pub fn webkit_to_unix(us: i64) -> i64 {
    us / 1_000_000 - 11_644_473_600
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imports::ImportKind;
    use std::path::PathBuf;

    const CREATE_URLS: &str = "CREATE TABLE urls (id INTEGER PRIMARY KEY, url TEXT, \
        title TEXT, visit_count INTEGER, last_visit_time INTEGER, hidden INTEGER)";

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/imports")
            .join(name)
    }

    /// Source DB in WAL mode; the returned writer stays open so its WAL is uncheckpointed.
    fn history_db(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch(CREATE_URLS).unwrap();
        conn.execute_batch(
            "INSERT INTO urls (id, url, title, visit_count, last_visit_time, hidden) VALUES
             (1, 'https://old.example.com/', 'Old', 3, 13000000000000000, 0),
             (2, 'https://hidden.example.com/', 'Hidden', 5, 13350000000000000, 1),
             (3, 'https://recent.example.com/', 'Recent', 7, 13350000000000000, 0),
             (4, 'https://popular.example.com/', 'Popular', 5000000000, 13400000000000000, 0),
             (5, 'https://untitled.example.com/', NULL, 1, 13400000000000001, 0)",
        )
        .unwrap();
        conn
    }

    fn hash_file(path: &Path) -> blake3::Hash {
        blake3::hash(&std::fs::read(path).unwrap())
    }

    #[test]
    fn bookmarks_nested_with_folder_tags() {
        let items = read_chromium_bookmarks(&fixture("chromium_Bookmarks.json")).unwrap();
        let urls: Vec<_> = items.iter().map(|i| i.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://one.example.com/",
                "https://nested.example.com/",
                "https://deep.example.com/",
                "https://unnamed.example.com/",
                "https://other.example.com/",
                "https://synced.example.com/",
            ]
        );
        assert_eq!(items[0].title.as_deref(), Some("Example One"));
        assert_eq!(items[0].tags, ["Bookmarks bar"]);
        assert_eq!(items[0].added_at, Some(1_705_526_400));
        assert_eq!(items[2].tags, ["Bookmarks bar", "Folder A", "Inner"]);
        assert_eq!(items[2].added_at, None);
        assert_eq!(items[3].tags, ["Bookmarks bar"]);
        assert_eq!(items[5].tags, ["Mobile bookmarks"]);
        assert!(items.iter().all(|i| matches!(i.kind, ImportKind::Bookmark)));

        let dir = tempfile::tempdir().unwrap();
        let bad = dir.path().join("Bookmarks");
        std::fs::write(&bad, b"{ not json").unwrap();
        assert!(matches!(
            read_chromium_bookmarks(&bad),
            Err(ImportError::Parse(_))
        ));
        std::fs::write(&bad, br#"{"roots": {}}"#).unwrap();
        assert!(read_chromium_bookmarks(&bad).unwrap().is_empty());

        // serde_json's default depth limit stops pathological nesting before our walk.
        let mut deep = String::from(r#"{"roots": {"bookmark_bar": "#);
        for _ in 0..140 {
            deep.push_str(r#"{"type": "folder", "children": ["#);
        }
        deep.push_str(r#"{"type": "url", "url": "https://deep.example.com/"}"#);
        for _ in 0..140 {
            deep.push_str("]}");
        }
        deep.push_str("}}");
        std::fs::write(&bad, deep).unwrap();
        assert!(matches!(
            read_chromium_bookmarks(&bad),
            Err(ImportError::Parse(_))
        ));
    }

    #[test]
    fn webkit_epoch() {
        assert_eq!(webkit_to_unix(13_350_000_000_000_000), 1_705_526_400);
    }

    #[test]
    fn history_window_and_hidden_filtered() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("History");
        let writer = history_db(&path);

        let items = read_chromium_history(&path, 1_700_000_000).unwrap();
        let urls: Vec<_> = items.iter().map(|i| i.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://recent.example.com/",
                "https://popular.example.com/",
                "https://untitled.example.com/",
            ]
        );
        assert_eq!(items[0].title.as_deref(), Some("Recent"));
        assert_eq!(items[0].added_at, Some(1_705_526_400));
        assert!(matches!(&items[0].kind, ImportKind::History { visits: 7 }));
        assert!(matches!(
            &items[1].kind,
            ImportKind::History { visits } if *visits == u32::MAX
        ));
        assert_eq!(items[2].title, None);
        assert!(items.iter().all(|i| i.tags.is_empty()));
        drop(writer);
    }

    #[test]
    fn reads_while_source_locked() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("History");
        {
            let conn = Connection::open(&src).unwrap();
            conn.execute_batch(&format!(
                "{CREATE_URLS};
                 INSERT INTO urls (id, url, title, visit_count, last_visit_time, hidden)
                 VALUES (1, 'https://locked.example.com/', 'Locked', 2,
                         13350000000000000, 0)"
            ))
            .unwrap();
        }
        let lock = Connection::open(&src).unwrap();
        lock.execute_batch("BEGIN EXCLUSIVE").unwrap();
        let items = read_chromium_history(&src, 1_700_000_000).unwrap();
        lock.execute_batch("ROLLBACK").unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].url, "https://locked.example.com/");
    }

    #[test]
    fn source_db_is_not_modified() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("History");
        let wal = dir.path().join("History-wal");
        let writer = history_db(&src);
        let (db_before, wal_before) = (hash_file(&src), hash_file(&wal));

        assert_eq!(read_chromium_history(&src, 1_700_000_000).unwrap().len(), 3);

        assert_eq!(hash_file(&src), db_before);
        assert_eq!(hash_file(&wal), wal_before);
        drop(writer);
    }
}
