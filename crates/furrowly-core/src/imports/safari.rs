//! Safari bookmarks, Reading List and history (`Bookmarks.plist`, `History.db`).

use std::io::Cursor;
use std::path::Path;

use rusqlite::Connection;

use super::chromium::map_sqlite;
use super::{ImportError, ImportItem, ImportKind, MAX_IMPORT_ITEMS, copy_db_to_temp, map_io};

/// Apple's Core Data reference date (2001-01-01) as Unix seconds.
const CORE_DATA_EPOCH: i64 = 978_307_200;
/// `WebBookmarkIdentifier` of the Reading List folder.
const READING_LIST_ID: &str = "com.apple.ReadingList";
/// Plist `Children` nesting is untrusted; stop well before stack exhaustion.
const MAX_PLIST_DEPTH: usize = 64;
const FULL_DISK_ACCESS: &str = "Safari data needs Full Disk Access for the app running furrowly \
    (System Settings → Privacy & Security)";

/// Safari bookmarks (`Bookmarks.plist`, XML or binary). Folder titles become tags;
/// links under `com.apple.ReadingList` also get the `reading-list` tag.
pub fn read_safari_bookmarks(path: &Path) -> Result<Vec<ImportItem>, ImportError> {
    let bytes = std::fs::read(path)
        .map_err(map_io)
        .map_err(explain_permission)?;
    let root = plist::Value::from_reader(Cursor::new(bytes))
        .map_err(|e| ImportError::Parse(e.to_string()))?;
    let mut items = Vec::new();
    walk_bookmarks(&root, &mut Vec::new(), false, 0, &mut items);
    Ok(items)
}

fn walk_bookmarks(
    node: &plist::Value,
    tags: &mut Vec<String>,
    reading_list: bool,
    depth: usize,
    out: &mut Vec<ImportItem>,
) {
    if depth > MAX_PLIST_DEPTH || out.len() >= MAX_IMPORT_ITEMS {
        return;
    }
    let Some(dict) = node.as_dictionary() else {
        return;
    };
    if dict
        .get("WebBookmarkType")
        .and_then(plist::Value::as_string)
        == Some("WebBookmarkTypeLeaf")
    {
        let Some(url) = dict
            .get("URLString")
            .and_then(plist::Value::as_string)
            .map(str::trim)
            .filter(|u| !u.is_empty())
        else {
            return;
        };
        let title = dict
            .get("URIDictionary")
            .and_then(plist::Value::as_dictionary)
            .and_then(|uri| uri.get("title"))
            .and_then(plist::Value::as_string)
            .map(str::trim)
            .filter(|t| !t.is_empty());
        let mut item_tags = tags.clone();
        if reading_list {
            item_tags.push("reading-list".to_owned());
        }
        out.push(ImportItem {
            url: url.to_owned(),
            title: title.map(str::to_owned),
            tags: item_tags,
            added_at: None,
            kind: ImportKind::Bookmark,
        });
        return;
    }
    let title = dict
        .get("Title")
        .and_then(plist::Value::as_string)
        .map(str::trim)
        .filter(|t| !t.is_empty());
    let is_reading_list = dict
        .get("WebBookmarkIdentifier")
        .and_then(plist::Value::as_string)
        == Some(READING_LIST_ID);
    if let Some(title) = title {
        tags.push(title.to_owned());
    }
    if let Some(children) = dict.get("Children").and_then(plist::Value::as_array) {
        for child in children {
            walk_bookmarks(child, tags, reading_list || is_reading_list, depth + 1, out);
        }
    }
    if title.is_some() {
        tags.pop();
    }
}

/// Safari history (`History.db`). `since` is a Unix timestamp in seconds.
pub fn read_safari_history(path: &Path, since: i64) -> Result<Vec<ImportItem>, ImportError> {
    let (_dir, copied) = copy_db_to_temp(path).map_err(explain_permission)?;
    // Read-write only on the temp copy, so SQLite can recover the copied WAL.
    let conn = Connection::open(&copied)
        .map_err(map_sqlite)
        .map_err(explain_permission)?;
    let mut stmt = conn
        .prepare(
            "SELECT i.url, i.visit_count, v.title, v.visit_time \
             FROM history_items i JOIN history_visits v ON v.history_item = i.id \
             WHERE v.id = (SELECT v2.id FROM history_visits v2 \
                           WHERE v2.history_item = i.id \
                           ORDER BY v2.visit_time DESC, v2.id DESC LIMIT 1) \
             AND v.visit_time >= ?1",
        )
        .map_err(map_sqlite)?;
    // visit_time is seconds since 2001-01-01 (Apple's Core Data epoch).
    let cutoff = since.saturating_sub(CORE_DATA_EPOCH) as f64;
    let rows = stmt
        .query_map([cutoff], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, Option<f64>>(3)?,
            ))
        })
        .map_err(map_sqlite)?;
    let mut items = Vec::new();
    for row in rows.take(MAX_IMPORT_ITEMS) {
        let (url, visits, title, visit_time) = row.map_err(map_sqlite)?;
        let url = url.trim();
        if url.is_empty() {
            continue;
        }
        items.push(ImportItem {
            url: url.to_owned(),
            title: title.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty()),
            tags: Vec::new(),
            added_at: visit_time.and_then(core_data_to_unix),
            kind: ImportKind::History {
                visits: visits.clamp(0, i64::from(u32::MAX)) as u32,
            },
        });
    }
    Ok(items)
}

/// Core Data seconds to Unix seconds; non-finite input is dropped, out-of-range clamps.
fn core_data_to_unix(seconds: f64) -> Option<i64> {
    if !seconds.is_finite() {
        return None;
    }
    let unix = seconds + CORE_DATA_EPOCH as f64;
    Some(unix.clamp(0.0, i64::MAX as f64) as i64)
}

fn explain_permission(e: ImportError) -> ImportError {
    match e {
        ImportError::PermissionDenied(_) => {
            ImportError::PermissionDenied(FULL_DISK_ACCESS.to_owned())
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn string(s: &str) -> plist::Value {
        plist::Value::String(s.to_owned())
    }

    fn leaf(url: &str, title: &str) -> plist::Value {
        let mut uri = plist::Dictionary::new();
        uri.insert("title".into(), string(title));
        let mut dict = plist::Dictionary::new();
        dict.insert("WebBookmarkType".into(), string("WebBookmarkTypeLeaf"));
        dict.insert("URLString".into(), string(url));
        dict.insert("URIDictionary".into(), plist::Value::Dictionary(uri));
        plist::Value::Dictionary(dict)
    }

    fn folder(title: &str, identifier: Option<&str>, children: Vec<plist::Value>) -> plist::Value {
        let mut dict = plist::Dictionary::new();
        dict.insert("WebBookmarkType".into(), string("WebBookmarkTypeList"));
        dict.insert("Title".into(), string(title));
        if let Some(identifier) = identifier {
            dict.insert("WebBookmarkIdentifier".into(), string(identifier));
        }
        dict.insert("Children".into(), plist::Value::Array(children));
        plist::Value::Dictionary(dict)
    }

    fn root(children: Vec<plist::Value>) -> plist::Value {
        let mut dict = plist::Dictionary::new();
        dict.insert("Title".into(), string(""));
        dict.insert("Children".into(), plist::Value::Array(children));
        plist::Value::Dictionary(dict)
    }

    fn write_plist(dir: &Path, value: &plist::Value) -> std::path::PathBuf {
        let path = dir.join("Bookmarks.plist");
        value.to_file_binary(&path).unwrap();
        path
    }

    #[test]
    fn bookmarks_and_reading_list() {
        let dir = tempfile::tempdir().unwrap();
        let plist = root(vec![
            folder(
                "BookmarksBar",
                None,
                vec![leaf("https://one.example.com/", "One")],
            ),
            folder(
                "Bookmarks Menu",
                None,
                vec![folder(
                    "Folder A",
                    None,
                    vec![leaf("https://nested.example.com/", "Nested")],
                )],
            ),
            folder(
                "Reading List",
                Some(READING_LIST_ID),
                vec![leaf("https://later.example.com/", "Read Later")],
            ),
            leaf("https://top.example.com/", "Top"),
            // Wrong types and missing keys are skipped, never a panic.
            plist::Value::Dictionary({
                let mut dict = plist::Dictionary::new();
                dict.insert("WebBookmarkType".into(), string("WebBookmarkTypeLeaf"));
                dict.insert("URLString".into(), plist::Value::Integer(42.into()));
                dict
            }),
            plist::Value::Dictionary({
                let mut dict = plist::Dictionary::new();
                dict.insert("WebBookmarkType".into(), string("WebBookmarkTypeLeaf"));
                dict.insert("URLString".into(), string("   "));
                dict
            }),
            plist::Value::Dictionary({
                let mut dict = plist::Dictionary::new();
                dict.insert("WebBookmarkType".into(), string("WebBookmarkTypeLeaf"));
                dict.insert("URLString".into(), string("https://no-title.example.com/"));
                dict.insert("URIDictionary".into(), string("not a dictionary"));
                dict
            }),
            plist::Value::Array(vec![string("not a node")]),
        ]);
        let path = write_plist(dir.path(), &plist);

        let items = read_safari_bookmarks(&path).unwrap();
        let urls: Vec<_> = items.iter().map(|i| i.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://one.example.com/",
                "https://nested.example.com/",
                "https://later.example.com/",
                "https://top.example.com/",
                "https://no-title.example.com/",
            ]
        );
        assert_eq!(items[0].title.as_deref(), Some("One"));
        assert_eq!(items[0].tags, ["BookmarksBar"]);
        assert_eq!(items[1].tags, ["Bookmarks Menu", "Folder A"]);
        assert_eq!(items[2].tags, ["Reading List", "reading-list"]);
        assert!(items[3].tags.is_empty());
        assert_eq!(items[4].title, None);
        assert!(items.iter().all(|i| i.added_at.is_none()));
        assert!(items.iter().all(|i| matches!(i.kind, ImportKind::Bookmark)));
    }

    #[test]
    fn bookmarks_malformed_and_deep_plists_do_not_panic() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("Bookmarks.plist");
        std::fs::write(&path, b"\x00\x01not a plist").unwrap();
        assert!(matches!(
            read_safari_bookmarks(&path),
            Err(ImportError::Parse(_))
        ));

        // Missing keys and non-dictionary nodes yield no items.
        plist::Value::Array(vec![]).to_file_binary(&path).unwrap();
        assert!(read_safari_bookmarks(&path).unwrap().is_empty());

        // A leaf nested deeper than the bound is ignored, while a shallow one is kept.
        let mut deep = leaf("https://too-deep.example.com/", "Too Deep");
        for _ in 0..(MAX_PLIST_DEPTH + 5) {
            deep = folder("Nested", None, vec![deep]);
        }
        let plist = root(vec![leaf("https://shallow.example.com/", "Shallow"), deep]);
        let path = write_plist(dir.path(), &plist);
        let items = read_safari_bookmarks(&path).unwrap();
        let urls: Vec<_> = items.iter().map(|i| i.url.as_str()).collect();
        assert_eq!(urls, ["https://shallow.example.com/"]);
    }

    #[test]
    fn history_core_data_epoch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("History.db");
        let writer = history_db(&path);

        // 700_000_000s after 2001-01-01 is 1_678_307_200 Unix seconds.
        let items = read_safari_history(&path, 1_678_000_000).unwrap();
        let urls: Vec<_> = items.iter().map(|i| i.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "https://one.example.com/",
                "https://untitled.example.com/",
                "https://popular.example.com/",
            ]
        );
        // Title comes from the latest visit, and the fractional second is truncated.
        assert_eq!(items[0].title.as_deref(), Some("New title"));
        assert_eq!(items[0].added_at, Some(1_678_307_700));
        assert!(matches!(&items[0].kind, ImportKind::History { visits: 2 }));
        assert_eq!(items[1].title, None);
        assert_eq!(items[1].added_at, Some(1_678_307_300));
        assert!(matches!(
            &items[2].kind,
            ImportKind::History { visits } if *visits == u32::MAX
        ));
        assert!(items.iter().all(|i| i.tags.is_empty()));
        drop(writer);
    }

    #[test]
    fn core_data_conversion_clamps() {
        assert_eq!(core_data_to_unix(700_000_000.0), Some(1_678_307_200));
        assert_eq!(core_data_to_unix(f64::NAN), None);
        assert_eq!(core_data_to_unix(f64::INFINITY), None);
        assert_eq!(core_data_to_unix(f64::NEG_INFINITY), None);
        assert_eq!(core_data_to_unix(f64::MAX), Some(i64::MAX));
        assert_eq!(core_data_to_unix(-1e300), Some(0));
    }

    #[cfg(unix)]
    #[test]
    fn permission_denied_is_explained() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let plist_path = write_plist(
            dir.path(),
            &root(vec![leaf("https://one.example.com/", "One")]),
        );
        let db_path = dir.path().join("History.db");
        drop(history_db(&db_path));

        for path in [&plist_path, &db_path] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
        }
        // Root ignores file modes, so the scenario cannot be reproduced.
        if std::fs::read(&plist_path).is_ok() {
            return;
        }

        assert_needs_full_disk_access(read_safari_bookmarks(&plist_path));
        assert_needs_full_disk_access(read_safari_history(&db_path, 0));

        for path in [&plist_path, &db_path] {
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644)).ok();
        }
    }

    #[cfg(unix)]
    fn assert_needs_full_disk_access(result: Result<Vec<ImportItem>, ImportError>) {
        match result {
            Err(ImportError::PermissionDenied(message)) => {
                assert!(message.contains("Full Disk Access"), "{message}");
            }
            other => panic!("expected PermissionDenied, got {other:?}"),
        }
    }

    const CREATE_HISTORY: &str = "CREATE TABLE history_items (id INTEGER PRIMARY KEY, \
         url TEXT, visit_count INTEGER);
         CREATE TABLE history_visits (id INTEGER PRIMARY KEY, history_item INTEGER, \
         visit_time REAL, title TEXT)";

    /// Source DB in WAL mode; the returned writer stays open so its WAL is uncheckpointed.
    fn history_db(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.execute_batch(CREATE_HISTORY).unwrap();
        conn.execute_batch(
            "INSERT INTO history_items (id, url, visit_count) VALUES
             (1, 'https://one.example.com/', 2),
             (2, 'https://ancient.example.com/', 9),
             (3, 'https://untitled.example.com/', 1),
             (4, 'https://popular.example.com/', 5000000000);
             INSERT INTO history_visits (id, history_item, visit_time, title) VALUES
             (1, 1, 700000000.0, 'Old title'),
             (2, 1, 700000500.75, 'New title'),
             (3, 2, 100000000.0, 'Ancient'),
             (4, 3, 700000100.0, NULL),
             (5, 4, 700000200.0, 'Popular');",
        )
        .unwrap();
        conn
    }
}
