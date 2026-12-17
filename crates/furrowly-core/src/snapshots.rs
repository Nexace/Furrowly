//! Page snapshots and change tracking.

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use serde::Serialize;

use crate::config::SnapshotConfig;
use crate::store::{Store, StoreError};
use crate::urlnorm::Url;

const DAY: i64 = 86_400;

/// Largest unified diff `diff_since` returns; an old snapshot can be far larger.
const MAX_DIFF_BYTES: usize = 256 * 1024;

/// One stored snapshot, without its compressed body.
#[derive(Debug, Clone, Serialize)]
pub struct SnapshotInfo {
    pub id: i64,
    pub fetched_at: i64,
    pub content_hash: String,
    pub bytes: u64,
}

/// A page's change between a snapshot and its current content.
#[derive(Debug, Clone, Serialize)]
pub struct PageDiff {
    pub url: Url,
    pub from_fetched_at: i64,
    pub to_fetched_at: i64,
    pub unified: String,
    pub added_lines: usize,
    pub removed_lines: usize,
}

/// A document whose content changed at or after a point in time.
#[derive(Debug, Clone, Serialize)]
pub struct ChangedDoc {
    pub url: Url,
    pub title: String,
    pub changed_at: i64,
    pub snapshots: u32,
}

/// Stores the previous version of a document, then applies retention to it.
pub fn record_snapshot(
    store: &mut Store,
    doc_id: i64,
    prev_markdown: &str,
    prev_hash: &str,
    prev_fetched_at: i64,
    cfg: &SnapshotConfig,
    now: i64,
) -> Result<(), StoreError> {
    if !cfg.enabled {
        return Ok(());
    }
    let compressed = zstd::encode_all(prev_markdown.as_bytes(), 3)?;
    let tx = store
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO snapshots (doc_id, fetched_at, content_hash, markdown_zstd)
         VALUES (?1, ?2, ?3, ?4)",
        params![doc_id, prev_fetched_at, prev_hash, compressed],
    )?;
    prune_doc(&tx, doc_id, cfg, now)?;
    tx.commit()?;
    Ok(())
}

/// Lists a document's snapshots, newest first.
pub fn list_snapshots(store: &Store, doc_id: i64) -> Result<Vec<SnapshotInfo>, StoreError> {
    let mut stmt = store.conn().prepare(
        "SELECT id, fetched_at, content_hash, length(markdown_zstd)
         FROM snapshots WHERE doc_id = ?1 ORDER BY fetched_at DESC, id DESC",
    )?;
    let snaps = stmt
        .query_map([doc_id], |row| {
            Ok(SnapshotInfo {
                id: row.get(0)?,
                fetched_at: row.get(1)?,
                content_hash: row.get(2)?,
                bytes: u64::try_from(row.get::<_, i64>(3)?).unwrap_or(0),
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(snaps)
}

/// Diffs the current content against the newest snapshot at or before `since`.
pub fn diff_since(
    store: &Store,
    url: &Url,
    since: Option<i64>,
) -> Result<Option<PageDiff>, StoreError> {
    let doc = store
        .conn()
        .query_row(
            "SELECT id, markdown, fetched_at FROM documents WHERE url = ?1",
            [url.as_str()],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            },
        )
        .optional()?;
    let Some((doc_id, current, to_fetched_at)) = doc else {
        return Ok(None);
    };
    let base = match since {
        Some(since) => store.conn().query_row(
            "SELECT fetched_at, markdown_zstd FROM snapshots
             WHERE doc_id = ?1 AND fetched_at <= ?2
             ORDER BY fetched_at DESC, id DESC LIMIT 1",
            params![doc_id, since],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)),
        ),
        None => store.conn().query_row(
            "SELECT fetched_at, markdown_zstd FROM snapshots
             WHERE doc_id = ?1 ORDER BY fetched_at DESC, id DESC LIMIT 1",
            [doc_id],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?)),
        ),
    }
    .optional()?;
    let Some((from_fetched_at, compressed)) = base else {
        return Ok(None);
    };

    let previous = String::from_utf8_lossy(&zstd::decode_all(compressed.as_slice())?).into_owned();
    // Bounded: a diff of two multi-MiB pages must not stall a request.
    let diff = similar::TextDiff::configure()
        .timeout(std::time::Duration::from_secs(2))
        .diff_lines(previous.as_str(), current.as_str());
    let (mut added_lines, mut removed_lines) = (0, 0);
    for change in diff.iter_all_changes() {
        match change.tag() {
            similar::ChangeTag::Insert => added_lines += 1,
            similar::ChangeTag::Delete => removed_lines += 1,
            similar::ChangeTag::Equal => {}
        }
    }
    let mut unified = diff.unified_diff().context_radius(2).to_string();
    if unified.len() > MAX_DIFF_BYTES {
        let mut end = MAX_DIFF_BYTES;
        while !unified.is_char_boundary(end) {
            end -= 1;
        }
        unified.truncate(end);
    }
    Ok(Some(PageDiff {
        url: url.clone(),
        from_fetched_at,
        to_fetched_at,
        unified,
        added_lines,
        removed_lines,
    }))
}

/// Lists documents changed after `since`, most recent first.
pub fn changed_since(
    store: &Store,
    since: i64,
    limit: usize,
) -> Result<Vec<ChangedDoc>, StoreError> {
    let mut stmt = store.conn().prepare(
        "SELECT d.url, d.title, d.changed_at,
                (SELECT count(*) FROM snapshots s WHERE s.doc_id = d.id)
         FROM documents d
         WHERE d.changed_at > ?1
         ORDER BY d.changed_at DESC, d.id
         LIMIT ?2",
    )?;
    let rows = stmt
        .query_map(
            params![since, i64::try_from(limit).unwrap_or(i64::MAX)],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            },
        )?
        .collect::<Result<Vec<_>, _>>()?;
    rows.into_iter()
        .map(|(url, title, changed_at, snapshots)| {
            Ok(ChangedDoc {
                url: Url::parse(&url)?,
                title,
                changed_at,
                snapshots: u32::try_from(snapshots).unwrap_or(u32::MAX),
            })
        })
        .collect()
}

/// Applies snapshot retention to every document; returns rows removed.
pub fn prune_snapshots(
    store: &mut Store,
    cfg: &SnapshotConfig,
    now: i64,
) -> Result<u64, StoreError> {
    let doc_ids = {
        let mut stmt = store
            .conn()
            .prepare("SELECT DISTINCT doc_id FROM snapshots")?;
        stmt.query_map([], |row| row.get::<_, i64>(0))?
            .collect::<Result<Vec<_>, _>>()?
    };
    let tx = store
        .conn_mut()
        .transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut removed = 0;
    for doc_id in doc_ids {
        removed += prune_doc(&tx, doc_id, cfg, now)?;
    }
    tx.commit()?;
    Ok(removed)
}

/// Keeps the newest `keep_per_doc` rows and drops rows older than `max_age_days`.
fn prune_doc(
    conn: &Connection,
    doc_id: i64,
    cfg: &SnapshotConfig,
    now: i64,
) -> Result<u64, StoreError> {
    let oldest = now.saturating_sub(i64::from(cfg.max_age_days).saturating_mul(DAY));
    let mut removed = conn.execute(
        "DELETE FROM snapshots WHERE doc_id = ?1 AND fetched_at < ?2",
        params![doc_id, oldest],
    )?;
    removed += conn.execute(
        "DELETE FROM snapshots WHERE doc_id = ?1 AND id NOT IN (
             SELECT id FROM snapshots WHERE doc_id = ?1
             ORDER BY fetched_at DESC, id DESC LIMIT ?2)",
        params![doc_id, i64::from(cfg.keep_per_doc)],
    )?;
    Ok(removed as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    use tempfile::TempDir;

    use crate::config::SnapshotConfig;
    use crate::store::{DocSource, NewDocument};
    use crate::urlnorm::content_hash;

    fn open_store() -> (TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store.db")).unwrap();
        (dir, store)
    }

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn put(store: &mut Store, url: &Url, markdown: &str, fetched_at: i64) -> i64 {
        let doc = NewDocument {
            url: url.clone(),
            title: "Example".to_owned(),
            markdown: markdown.to_owned(),
            text: markdown.to_owned(),
            passages: Vec::new(),
            fetched_at,
            source: DocSource::AgentFetch,
        };
        store.upsert(&doc).unwrap()
    }

    fn keep(keep_per_doc: u32, max_age_days: u32) -> SnapshotConfig {
        SnapshotConfig {
            enabled: true,
            keep_per_doc,
            max_age_days,
        }
    }

    fn random_text(seed: u64, len: usize) -> String {
        let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mut text = String::with_capacity(len);
        for _ in 0..len {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            text.push((b' ' + (state >> 33) as u8 % 95) as char);
        }
        text
    }

    #[test]
    fn snapshot_roundtrip_and_diff() {
        let (_dir, mut store) = open_store();
        let page = url("https://example.com/page");
        let id = put(&mut store, &page, "a\nb\n", 100);
        record_snapshot(
            &mut store,
            id,
            "a\nb\n",
            &content_hash("a\nb\n"),
            100,
            &SnapshotConfig::default(),
            100,
        )
        .unwrap();

        put(&mut store, &page, "a\nc\n", 200);
        let diff = diff_since(&store, &page, Some(150)).unwrap().unwrap();
        assert_eq!(diff.url, page);
        assert_eq!(diff.from_fetched_at, 100);
        assert_eq!(diff.to_fetched_at, 200);
        assert!(diff.unified.contains("-b"), "{}", diff.unified);
        assert!(diff.unified.contains("+c"), "{}", diff.unified);
        assert_eq!(diff.added_lines, 1);
        assert_eq!(diff.removed_lines, 1);

        let snaps = list_snapshots(&store, id).unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].fetched_at, 100);
        assert_eq!(snaps[0].content_hash, content_hash("a\nb\n"));
        assert!(snaps[0].bytes > 0);
    }

    #[test]
    fn keeps_only_five() {
        let (_dir, mut store) = open_store();
        let id = put(&mut store, &url("https://example.com/many"), "v0\n", 0);
        let cfg = SnapshotConfig::default();
        for i in 1..=8 {
            let prev = format!("v{}\n", i - 1);
            record_snapshot(&mut store, id, &prev, &content_hash(&prev), i, &cfg, i).unwrap();
        }

        let snaps = list_snapshots(&store, id).unwrap();
        let fetched: Vec<i64> = snaps.iter().map(|snap| snap.fetched_at).collect();
        assert_eq!(fetched, [8, 7, 6, 5, 4]);
    }

    #[test]
    fn prunes_older_than_90_days() {
        let (_dir, mut store) = open_store();
        let id = put(
            &mut store,
            &url("https://example.com/aged"),
            "recent\n",
            100,
        );
        let cfg = keep(10, 90);
        let recent = 100 + 90 * DAY;
        record_snapshot(
            &mut store,
            id,
            "old\n",
            &content_hash("old\n"),
            100,
            &cfg,
            100,
        )
        .unwrap();
        record_snapshot(
            &mut store,
            id,
            "recent\n",
            &content_hash("recent\n"),
            recent,
            &cfg,
            recent,
        )
        .unwrap();
        assert_eq!(list_snapshots(&store, id).unwrap().len(), 2);

        let removed = prune_snapshots(&mut store, &cfg, 100 + 91 * DAY).unwrap();
        assert_eq!(removed, 1);
        let snaps = list_snapshots(&store, id).unwrap();
        assert_eq!(snaps.len(), 1);
        assert_eq!(snaps[0].fetched_at, recent);
    }

    #[test]
    fn disabled_records_nothing() {
        let (_dir, mut store) = open_store();
        let id = put(&mut store, &url("https://example.com/off"), "text\n", 100);
        let cfg = SnapshotConfig {
            enabled: false,
            ..SnapshotConfig::default()
        };
        record_snapshot(
            &mut store,
            id,
            "text\n",
            &content_hash("text\n"),
            100,
            &cfg,
            100,
        )
        .unwrap();
        assert!(list_snapshots(&store, id).unwrap().is_empty());
    }

    #[test]
    fn since_picks_the_right_base() {
        let (_dir, mut store) = open_store();
        let page = url("https://example.com/since");
        let id = put(&mut store, &page, "v3\n", 300);
        let cfg = keep(10, 90);
        for (index, text) in ["v0\n", "v1\n", "v2\n"].iter().enumerate() {
            let at = 10 * (index as i64 + 1);
            record_snapshot(&mut store, id, text, &content_hash(text), at, &cfg, at).unwrap();
        }

        let base = |since| {
            diff_since(&store, &page, since)
                .unwrap()
                .unwrap()
                .from_fetched_at
        };
        assert_eq!(base(None), 30);
        assert_eq!(base(Some(30)), 30);
        assert_eq!(base(Some(25)), 20);
        assert!(diff_since(&store, &page, Some(5)).unwrap().is_none());

        let bare = url("https://example.com/no-snapshots");
        put(&mut store, &bare, "x\n", 100);
        assert!(diff_since(&store, &bare, None).unwrap().is_none());
        let absent = url("https://example.com/absent");
        assert!(diff_since(&store, &absent, None).unwrap().is_none());
    }

    #[test]
    fn changed_since_lists_changed_docs() {
        let (_dir, mut store) = open_store();
        let cfg = SnapshotConfig::default();
        let a = url("https://a.test/page");
        let b = url("https://b.test/page");
        let c = url("https://c.test/page");

        let a_id = put(&mut store, &a, "a1\n", 100);
        put(&mut store, &a, "a2\n", 300);
        let b_id = put(&mut store, &b, "b1\n", 100);
        put(&mut store, &b, "b2\n", 200);
        put(&mut store, &c, "c1\n", 400);
        record_snapshot(
            &mut store,
            a_id,
            "a1\n",
            &content_hash("a1\n"),
            100,
            &cfg,
            300,
        )
        .unwrap();
        record_snapshot(
            &mut store,
            b_id,
            "b1\n",
            &content_hash("b1\n"),
            100,
            &cfg,
            200,
        )
        .unwrap();

        let docs = changed_since(&store, 150, 10).unwrap();
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].url, a);
        assert_eq!(docs[0].title, "Example");
        assert_eq!(docs[0].changed_at, 300);
        assert_eq!(docs[0].snapshots, 1);
        assert_eq!(docs[1].url, b);
        assert_eq!(docs[1].changed_at, 200);
        assert_eq!(changed_since(&store, 150, 1).unwrap().len(), 1);
    }

    #[test]
    fn snapshots_count_toward_db_bytes() {
        let (_dir, mut store) = open_store();
        let id = put(&mut store, &url("https://example.com/big"), "start\n", 0);
        let before = store.status(0).unwrap().db_bytes;
        let cfg = keep(50, 90);
        for index in 0..50_u64 {
            let text = random_text(index + 1, 20 * 1024);
            let at = index as i64 * 1_000;
            record_snapshot(&mut store, id, &text, &content_hash(&text), at, &cfg, at).unwrap();
        }

        let after = store.status(0).unwrap().db_bytes;
        assert!(after - before > 500_000, "before {before}, after {after}");
        assert_eq!(list_snapshots(&store, id).unwrap().len(), 50);
    }

    #[test]
    fn diff_is_capped() {
        let (_dir, mut store) = open_store();
        let page = url("https://example.com/capped");
        let id = put(&mut store, &page, "start\n", 100);
        let big = random_text(7, MAX_DIFF_BYTES * 3 / 2);
        record_snapshot(
            &mut store,
            id,
            &big,
            &content_hash(&big),
            100,
            &SnapshotConfig::default(),
            100,
        )
        .unwrap();
        put(&mut store, &page, "changed\n", 200);

        let diff = diff_since(&store, &page, None).unwrap().unwrap();
        assert!(diff.unified.len() <= MAX_DIFF_BYTES);
    }
}
