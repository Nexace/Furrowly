//! Firefox bookmarks and history (`places.sqlite`).

use std::path::Path;

use rusqlite::Connection;

use super::chromium::map_sqlite;
use super::{ImportError, ImportItem, ImportKind, MAX_IMPORT_ITEMS, copy_db_to_temp};

/// Firefox bookmarks (`moz_bookmarks`); the parent folder title becomes a tag.
pub fn read_firefox_bookmarks(profile_dir: &Path) -> Result<Vec<ImportItem>, ImportError> {
    let (_dir, copied) = copy_db_to_temp(&profile_dir.join("places.sqlite"))?;
    // Read-write only on the temp copy, so SQLite can recover the copied WAL.
    let conn = Connection::open(&copied).map_err(map_sqlite)?;
    let mut stmt = conn
        .prepare(
            "SELECT p.url, b.title, b.dateAdded, pf.title \
             FROM moz_bookmarks b \
             JOIN moz_places p ON p.id = b.fk \
             LEFT JOIN moz_bookmarks pf ON pf.id = b.parent \
             WHERE b.type = 1 AND p.url LIKE 'http%'",
        )
        .map_err(map_sqlite)?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<i64>>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(map_sqlite)?;
    let mut items = Vec::new();
    for row in rows.take(MAX_IMPORT_ITEMS) {
        let (url, title, added, folder) = row.map_err(map_sqlite)?;
        if !is_http(&url) {
            continue;
        }
        items.push(ImportItem {
            url,
            title: clean(title),
            tags: clean(folder).into_iter().collect(),
            added_at: added.filter(|us| *us > 0).map(|us| us / 1_000_000),
            kind: ImportKind::Bookmark,
        });
    }
    Ok(items)
}

/// Firefox history (`moz_places`). `since` is a Unix timestamp in seconds.
pub fn read_firefox_history(
    profile_dir: &Path,
    since: i64,
) -> Result<Vec<ImportItem>, ImportError> {
    let (_dir, copied) = copy_db_to_temp(&profile_dir.join("places.sqlite"))?;
    // Read-write only on the temp copy, so SQLite can recover the copied WAL.
    let conn = Connection::open(&copied).map_err(map_sqlite)?;
    let mut stmt = conn
        .prepare(
            "SELECT url, title, visit_count, last_visit_date FROM moz_places \
             WHERE hidden = 0 AND visit_count > 0 AND last_visit_date >= ?1",
        )
        .map_err(map_sqlite)?;
    let cutoff = since.saturating_mul(1_000_000);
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
        let (url, title, visits, last_visit) = row.map_err(map_sqlite)?;
        let url = url.trim();
        if url.is_empty() {
            continue;
        }
        items.push(ImportItem {
            url: url.to_owned(),
            title: clean(title),
            tags: Vec::new(),
            added_at: Some(last_visit / 1_000_000),
            kind: ImportKind::History {
                visits: visits.clamp(0, i64::from(u32::MAX)) as u32,
            },
        });
    }
    Ok(items)
}

fn is_http(url: &str) -> bool {
    url.split_once("://").is_some_and(|(scheme, _)| {
        scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https")
    })
}

fn clean(s: Option<String>) -> Option<String> {
    s.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imports::ImportKind;
    use std::path::Path;

    const CREATE_PLACES: &str = "CREATE TABLE moz_places (id INTEGER PRIMARY KEY, url TEXT, \
         title TEXT, visit_count INTEGER, hidden INTEGER, last_visit_date INTEGER);
         CREATE TABLE moz_bookmarks (id INTEGER PRIMARY KEY, type INTEGER, fk INTEGER, \
         parent INTEGER, title TEXT, dateAdded INTEGER)";

    /// Source DB in WAL mode with autocheckpoint off; the returned writer stays open.
    fn places_db(path: &Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        conn.execute_batch(CREATE_PLACES).unwrap();
        conn
    }

    fn hash_file(path: &Path) -> blake3::Hash {
        blake3::hash(&std::fs::read(path).unwrap())
    }

    fn contains(hay: &[u8], needle: &str) -> bool {
        hay.windows(needle.len()).any(|w| w == needle.as_bytes())
    }

    #[test]
    fn bookmarks_with_folder_tag() {
        let dir = tempfile::tempdir().unwrap();
        let writer = places_db(&dir.path().join("places.sqlite"));
        writer
            .execute_batch(
                "INSERT INTO moz_places (id, url, title) VALUES
                 (1, 'https://one.example.com/', 'One'),
                 (2, 'https://two.example.com/', 'Two');
                 INSERT INTO moz_bookmarks (id, type, fk, parent, title, dateAdded) VALUES
                 (1, 2, NULL, 0, NULL, 0),
                 (2, 2, NULL, 1, '', 0),
                 (3, 1, 1, 2, 'One', 1705526400123456),
                 (4, 2, NULL, 2, 'Folder', 0),
                 (5, 1, 2, 4, 'Two', 1705526401000000);",
            )
            .unwrap();

        let items = read_firefox_bookmarks(dir.path()).unwrap();
        let urls: Vec<_> = items.iter().map(|i| i.url.as_str()).collect();
        assert_eq!(
            urls,
            ["https://one.example.com/", "https://two.example.com/"]
        );
        assert_eq!(items[0].title.as_deref(), Some("One"));
        assert!(items[0].tags.is_empty());
        assert_eq!(items[0].added_at, Some(1_705_526_400));
        assert_eq!(items[1].tags, ["Folder"]);
        assert_eq!(items[1].added_at, Some(1_705_526_401));
        assert!(items.iter().all(|i| matches!(i.kind, ImportKind::Bookmark)));
        drop(writer);
    }

    #[test]
    fn skips_place_and_javascript_urls() {
        let dir = tempfile::tempdir().unwrap();
        let writer = places_db(&dir.path().join("places.sqlite"));
        writer
            .execute_batch(
                "INSERT INTO moz_places (id, url, title) VALUES
                 (1, 'place:sortBy=8', 'Place'),
                 (2, 'javascript:void(0)', 'Javascript'),
                 (3, 'data:text/html,hi', 'Data'),
                 (4, 'httpfoo://example.com/', 'Not http'),
                 (5, 'https://kept.example.com/', 'Kept');
                 INSERT INTO moz_bookmarks (id, type, fk, parent, title, dateAdded) VALUES
                 (1, 2, NULL, 0, NULL, 0),
                 (2, 1, 1, 1, 'Place', 1000000),
                 (3, 1, 2, 1, 'Javascript', 1000000),
                 (4, 1, 3, 1, 'Data', 1000000),
                 (5, 1, 4, 1, 'Not http', 1000000),
                 (6, 1, 5, 1, 'Kept', 1000000);",
            )
            .unwrap();

        let items = read_firefox_bookmarks(dir.path()).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].url, "https://kept.example.com/");
        drop(writer);
    }

    #[test]
    fn includes_uncheckpointed_wal_bookmarks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("places.sqlite");
        let writer = places_db(&path);
        writer
            .execute_batch(
                "INSERT INTO moz_places (id, url, title) VALUES
                 (1, 'https://wal.example.com/', 'Wal');
                 INSERT INTO moz_bookmarks (id, type, fk, parent, title, dateAdded) VALUES
                 (1, 2, NULL, 0, NULL, 0),
                 (2, 2, NULL, 1, 'Folder', 0),
                 (3, 1, 1, 2, 'Wal Bookmark', 1705526400000000);",
            )
            .unwrap();

        // The bookmark lives only in the uncheckpointed WAL: the main file lacks it.
        let wal = dir.path().join("places.sqlite-wal");
        assert!(!contains(
            &std::fs::read(&path).unwrap(),
            "https://wal.example.com/"
        ));
        let wal_bytes = std::fs::read(&wal).unwrap();
        assert!(!wal_bytes.is_empty());
        assert!(contains(&wal_bytes, "https://wal.example.com/"));

        // Writer stays open: closing it would checkpoint and empty the WAL.
        let items = read_firefox_bookmarks(dir.path()).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].url, "https://wal.example.com/");
        assert_eq!(items[0].tags, ["Folder"]);
        drop(writer);
    }

    #[test]
    fn history_window() {
        let dir = tempfile::tempdir().unwrap();
        let writer = places_db(&dir.path().join("places.sqlite"));
        writer
            .execute_batch(
                "INSERT INTO moz_places
                 (id, url, title, visit_count, hidden, last_visit_date) VALUES
                 (1, 'https://old.example.com/', 'Old', 3, 0, 1600000000000000),
                 (2, 'https://hidden.example.com/', 'Hidden', 5, 1, 1705526400000000),
                 (3, 'https://unvisited.example.com/', 'Unvisited', 0, 0, 1705526400000000),
                 (4, 'https://recent.example.com/', 'Recent', 7, 0, 1705526400000000),
                 (5, 'https://popular.example.com/', 'Popular', 5000000000, 0, 1710000000000000),
                 (6, 'https://untitled.example.com/', NULL, 1, 0, 1710000000000001);",
            )
            .unwrap();

        let items = read_firefox_history(dir.path(), 1_700_000_000).unwrap();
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
    fn source_db_is_not_modified() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("places.sqlite");
        let writer = places_db(&src);
        writer
            .execute_batch(
                "INSERT INTO moz_places
                 (id, url, title, visit_count, hidden, last_visit_date) VALUES
                 (1, 'https://seen.example.com/', 'Seen', 2, 0, 1705526400000000),
                 (2, 'https://saved.example.com/', 'Saved', 0, 0, NULL);
                 INSERT INTO moz_bookmarks (id, type, fk, parent, title, dateAdded) VALUES
                 (1, 2, NULL, 0, NULL, 0),
                 (2, 1, 2, 1, 'Saved', 1705526400000000);",
            )
            .unwrap();
        let wal = dir.path().join("places.sqlite-wal");
        let (db_before, wal_before) = (hash_file(&src), hash_file(&wal));

        assert_eq!(read_firefox_bookmarks(dir.path()).unwrap().len(), 1);
        assert_eq!(
            read_firefox_history(dir.path(), 1_700_000_000)
                .unwrap()
                .len(),
            1
        );

        assert_eq!(hash_file(&src), db_before);
        assert_eq!(hash_file(&wal), wal_before);
        drop(writer);
    }
}
