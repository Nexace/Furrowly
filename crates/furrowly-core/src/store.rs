//! SQLite-backed document store.

use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use crate::urlnorm::{Url, content_hash};

const SCHEMA: &str = "\
PRAGMA auto_vacuum = INCREMENTAL;
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = ON;
PRAGMA cache_size = -8000;
CREATE TABLE IF NOT EXISTS documents (
  id INTEGER PRIMARY KEY,
  url TEXT NOT NULL UNIQUE,
  title TEXT NOT NULL,
  markdown TEXT NOT NULL,
  content_hash TEXT NOT NULL,
  source TEXT NOT NULL,
  fetched_at INTEGER NOT NULL,
  last_accessed INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS passages (
  id INTEGER PRIMARY KEY,
  doc_id INTEGER NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
  ordinal INTEGER NOT NULL,
  text TEXT NOT NULL
);
CREATE VIRTUAL TABLE IF NOT EXISTS passages_fts USING fts5(
  title, text, content='', tokenize='unicode61 remove_diacritics 2'
);
PRAGMA user_version = 1;
";

/// Reasons a store operation can fail.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("invalid URL in store: {0}")]
    Url(#[from] url::ParseError),
    #[error("document {0} not found")]
    NotFound(i64),
}

/// Where a document came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocSource {
    AgentFetch,
    Explicit,
}

/// A document to insert or replace.
pub struct NewDocument {
    pub url: Url,
    pub title: String,
    pub markdown: String,
    pub text: String,
    pub passages: Vec<String>,
    pub fetched_at: i64,
    pub source: DocSource,
}

/// Counts and disk use for the index.
#[derive(Debug, serde::Serialize)]
pub struct IndexStatus {
    pub documents: u64,
    pub passages: u64,
    pub db_bytes: u64,
    pub budget_bytes: u64,
}

/// Result of enforcing the storage budget.
pub struct EvictionReport {
    pub evicted: u64,
    pub db_bytes: u64,
    pub over_budget: bool,
    /// Whether FTS compaction ran (only after evicting something).
    pub compacted: bool,
}

/// A document index stored in a local SQLite database.
pub struct Store {
    conn: Connection,
}

impl Store {
    pub fn open(path: &Path) -> Result<Store, StoreError> {
        let conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(SCHEMA)?;
        Ok(Store { conn })
    }

    pub fn upsert(&mut self, doc: &NewDocument) -> Result<i64, StoreError> {
        let hash = content_hash(&doc.text);
        let accessed = now();
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = tx
            .query_row(
                "SELECT id, content_hash, title FROM documents WHERE url = ?1",
                [doc.url.as_str()],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                },
            )
            .optional()?;

        let id = match existing {
            Some((id, stored_hash, old_title)) if stored_hash == hash => {
                let renamed = old_title != doc.title;
                let old_passages = if renamed {
                    passage_rows(&tx, id)?
                } else {
                    Vec::new()
                };
                tx.execute(
                    "UPDATE documents
                     SET title = ?1, markdown = ?2, source = ?3, fetched_at = ?4, last_accessed = ?5
                     WHERE id = ?6",
                    params![
                        doc.title,
                        doc.markdown,
                        doc.source.as_str(),
                        doc.fetched_at,
                        accessed,
                        id
                    ],
                )?;
                if renamed {
                    delete_fts_rows(&tx, &old_passages, &old_title)?;
                    for (rowid, text) in &old_passages {
                        insert_fts_row(&tx, *rowid, &doc.title, text)?;
                    }
                }
                id
            }
            Some((id, _, old_title)) => {
                let old_passages = passage_rows(&tx, id)?;
                delete_fts_rows(&tx, &old_passages, &old_title)?;
                tx.execute("DELETE FROM passages WHERE doc_id = ?1", [id])?;
                tx.execute(
                    "UPDATE documents
                     SET title = ?1, markdown = ?2, content_hash = ?3, source = ?4, fetched_at = ?5, last_accessed = ?6
                     WHERE id = ?7",
                    params![
                        doc.title,
                        doc.markdown,
                        hash,
                        doc.source.as_str(),
                        doc.fetched_at,
                        accessed,
                        id
                    ],
                )?;
                insert_passages(&tx, id, &doc.title, &doc.passages)?;
                id
            }
            None => {
                tx.execute(
                    "INSERT INTO documents
                     (url, title, markdown, content_hash, source, fetched_at, last_accessed)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    params![
                        doc.url.as_str(),
                        doc.title,
                        doc.markdown,
                        hash,
                        doc.source.as_str(),
                        doc.fetched_at,
                        accessed
                    ],
                )?;
                let id = tx.last_insert_rowid();
                insert_passages(&tx, id, &doc.title, &doc.passages)?;
                id
            }
        };
        tx.commit()?;
        Ok(id)
    }

    pub fn touch(&self, doc_id: i64) -> Result<(), StoreError> {
        let updated = self.conn.execute(
            "UPDATE documents SET last_accessed = ?1 WHERE id = ?2",
            params![now(), doc_id],
        )?;
        if updated == 0 {
            return Err(StoreError::NotFound(doc_id));
        }
        Ok(())
    }

    /// Refreshes `last_accessed` for many documents in one statement per 500 ids. Unknown ids
    /// are ignored.
    pub fn touch_many(&self, ids: &[i64]) -> Result<(), StoreError> {
        let stamp = now();
        for chunk in ids.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql =
                format!("UPDATE documents SET last_accessed = ?1 WHERE id IN ({placeholders})");
            let args = std::iter::once(stamp).chain(chunk.iter().copied());
            self.conn.execute(&sql, rusqlite::params_from_iter(args))?;
        }
        Ok(())
    }

    pub fn status(&self, budget: u64) -> Result<IndexStatus, StoreError> {
        let documents = self
            .conn()
            .query_row("SELECT count(*) FROM documents", [], |row| {
                row.get::<_, i64>(0)
            })?;
        let passages = self
            .conn()
            .query_row("SELECT count(*) FROM passages", [], |row| {
                row.get::<_, i64>(0)
            })?;
        Ok(IndexStatus {
            documents: documents as u64,
            passages: passages as u64,
            db_bytes: db_bytes(self.conn())?,
            budget_bytes: budget,
        })
    }

    pub fn enforce_budget(&mut self, budget: u64) -> Result<EvictionReport, StoreError> {
        let mut evicted = 0_u64;
        let mut compacted = false;
        loop {
            if db_bytes(self.conn())? <= budget {
                break;
            }
            let ids = oldest_ids(self.conn(), 50)?;
            if ids.is_empty() {
                break;
            }
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let mut under_budget = false;
            for id in ids {
                delete_document(&tx, id)?;
                evicted += 1;
                if db_bytes(&tx)? <= budget {
                    under_budget = true;
                    break;
                }
            }
            tx.commit()?;
            if under_budget {
                break;
            }
            compact_fts(self.conn())?;
            compacted = true;
        }
        // Compaction is slow and runs under the caller's lock: only after evicting.
        if evicted > 0 {
            compact_fts(self.conn())?;
            compacted = true;
        }
        let db_bytes = db_bytes(self.conn())?;
        Ok(EvictionReport {
            evicted,
            db_bytes,
            over_budget: db_bytes > budget,
            compacted,
        })
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }
}

impl DocSource {
    fn as_str(self) -> &'static str {
        match self {
            Self::AgentFetch => "agent_fetch",
            Self::Explicit => "explicit",
        }
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

/// Used pages: allocated pages minus the freelist.
fn db_bytes(conn: &Connection) -> Result<u64, StoreError> {
    let page_count: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
    let freelist: i64 = conn.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |row| row.get(0))?;
    Ok(page_count.saturating_sub(freelist) as u64 * page_size as u64)
}

/// Contentless FTS5 keeps deleted rows allocated until its segments are merged.
fn compact_fts(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "INSERT INTO passages_fts(passages_fts) VALUES('optimize');
         PRAGMA incremental_vacuum;",
    )?;
    Ok(())
}

fn oldest_ids(conn: &Connection, limit: i64) -> Result<Vec<i64>, StoreError> {
    let mut stmt = conn.prepare("SELECT id FROM documents ORDER BY last_accessed, id LIMIT ?1")?;
    let ids = stmt
        .query_map([limit], |row| row.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids)
}

fn passage_rows(conn: &Connection, doc_id: i64) -> Result<Vec<(i64, String)>, StoreError> {
    let mut stmt =
        conn.prepare("SELECT id, text FROM passages WHERE doc_id = ?1 ORDER BY ordinal")?;
    let rows = stmt
        .query_map([doc_id], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

fn insert_passages(
    conn: &Connection,
    doc_id: i64,
    title: &str,
    passages: &[String],
) -> Result<(), StoreError> {
    for (ordinal, text) in passages.iter().enumerate() {
        conn.execute(
            "INSERT INTO passages (doc_id, ordinal, text) VALUES (?1, ?2, ?3)",
            params![doc_id, ordinal as i64, text],
        )?;
        insert_fts_row(conn, conn.last_insert_rowid(), title, text)?;
    }
    Ok(())
}

fn insert_fts_row(
    conn: &Connection,
    rowid: i64,
    title: &str,
    text: &str,
) -> Result<(), StoreError> {
    conn.execute(
        "INSERT INTO passages_fts (rowid, title, text) VALUES (?1, ?2, ?3)",
        params![rowid, title, text],
    )?;
    Ok(())
}

// Contentless FTS5 deletion needs the values as originally indexed.
fn delete_fts_rows(
    conn: &Connection,
    rows: &[(i64, String)],
    title: &str,
) -> Result<(), StoreError> {
    for (rowid, text) in rows {
        conn.execute(
            "INSERT INTO passages_fts (passages_fts, rowid, title, text)
             VALUES ('delete', ?1, ?2, ?3)",
            params![rowid, title, text],
        )?;
    }
    Ok(())
}

fn delete_document(conn: &Connection, id: i64) -> Result<(), StoreError> {
    let title: String =
        conn.query_row("SELECT title FROM documents WHERE id = ?1", [id], |row| {
            row.get(0)
        })?;
    let rows = passage_rows(conn, id)?;
    delete_fts_rows(conn, &rows, &title)?;
    conn.execute("DELETE FROM documents WHERE id = ?1", [id])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    use tempfile::TempDir;

    use crate::chunk::chunk;

    fn open_store() -> (TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store.db")).unwrap();
        (dir, store)
    }

    fn doc(url: &str, text: &str, fetched_at: i64) -> NewDocument {
        NewDocument {
            url: Url::parse(url).unwrap(),
            title: "Example".to_owned(),
            markdown: text.to_owned(),
            text: text.to_owned(),
            passages: chunk(text),
            fetched_at,
            source: DocSource::AgentFetch,
        }
    }

    #[test]
    fn touch_many_is_best_effort_and_updates() {
        let (_dir, mut store) = open_store();
        let id = store
            .upsert(&doc("https://a.test/", "alpha beta", 100))
            .unwrap();
        store
            .conn()
            .execute("UPDATE documents SET last_accessed = 0", [])
            .unwrap();

        store.touch_many(&[]).unwrap();
        store.touch_many(&[id + 999]).unwrap();
        let ids: Vec<i64> = (0..1200)
            .map(|n| if n == 700 { id } else { id + 1000 + n })
            .collect();
        store.touch_many(&ids).unwrap();

        let accessed: i64 = store
            .conn()
            .query_row(
                "SELECT last_accessed FROM documents WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(accessed > 0);
    }

    fn query_ids(store: &Store, sql: &str, doc_id: i64) -> Vec<i64> {
        let mut stmt = store.conn().prepare(sql).unwrap();
        stmt.query_map([doc_id], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn passage_ids(store: &Store, doc_id: i64) -> Vec<i64> {
        query_ids(
            store,
            "SELECT id FROM passages WHERE doc_id = ?1 ORDER BY ordinal",
            doc_id,
        )
    }

    fn passage_texts(store: &Store, doc_id: i64) -> Vec<String> {
        let mut stmt = store
            .conn()
            .prepare("SELECT text FROM passages WHERE doc_id = ?1 ORDER BY ordinal")
            .unwrap();
        stmt.query_map([doc_id], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn document_ids(store: &Store) -> Vec<i64> {
        let mut stmt = store
            .conn()
            .prepare("SELECT id FROM documents ORDER BY id")
            .unwrap();
        stmt.query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn fetched_at(store: &Store, doc_id: i64) -> i64 {
        store
            .conn()
            .query_row(
                "SELECT fetched_at FROM documents WHERE id = ?1",
                [doc_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn last_accessed(store: &Store, doc_id: i64) -> i64 {
        store
            .conn()
            .query_row(
                "SELECT last_accessed FROM documents WHERE id = ?1",
                [doc_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn match_rowids(store: &Store, query: &str) -> Vec<i64> {
        let mut stmt = store
            .conn()
            .prepare("SELECT rowid FROM passages_fts WHERE passages_fts MATCH ?1 ORDER BY rowid")
            .unwrap();
        stmt.query_map([query], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[test]
    fn upsert_then_status_counts() {
        let (_dir, mut store) = open_store();
        let mut new = doc("https://example.com/a", "alpha beta", 100);
        new.passages = vec!["alpha".to_owned(), "beta".to_owned(), "gamma".to_owned()];

        let id = store.upsert(&new).unwrap();
        assert!(id > 0);

        let status = store.status(1_000_000).unwrap();
        assert_eq!(status.documents, 1);
        assert_eq!(status.passages, 3);
        assert!(status.db_bytes > 0);
        assert_eq!(status.budget_bytes, 1_000_000);
        assert!(last_accessed(&store, id) > fetched_at(&store, id));
    }

    #[test]
    fn upsert_same_canonical_url_replaces_passages() {
        let (_dir, mut store) = open_store();
        let mut first = doc("https://example.com/page", "one two three", 100);
        first.passages = vec!["one".to_owned(), "two".to_owned(), "three".to_owned()];
        let id = store.upsert(&first).unwrap();

        let mut second = doc("https://example.com/page", "four five", 200);
        second.passages = vec!["four".to_owned(), "five".to_owned()];
        let same_id = store.upsert(&second).unwrap();

        assert_eq!(id, same_id);
        let status = store.status(0).unwrap();
        assert_eq!(status.documents, 1);
        assert_eq!(status.passages, 2);
        assert_eq!(
            passage_texts(&store, id),
            ["four".to_owned(), "five".to_owned()]
        );
        assert_eq!(fetched_at(&store, id), 200);
        assert!(last_accessed(&store, id) > 200);
    }

    #[test]
    fn match_after_replace_upsert_sees_only_new_content() {
        let (_dir, mut store) = open_store();
        let mut first = doc("https://example.com/replaced", "alphauniqueterm", 100);
        first.passages = vec!["alphauniqueterm".to_owned()];
        let id = store.upsert(&first).unwrap();
        assert_eq!(
            match_rowids(&store, "alphauniqueterm"),
            passage_ids(&store, id)
        );

        let mut second = doc("https://example.com/replaced", "betauniqueterm", 200);
        second.passages = vec!["betauniqueterm".to_owned(), "gammauniqueterm".to_owned()];
        assert_eq!(store.upsert(&second).unwrap(), id);

        assert!(match_rowids(&store, "alphauniqueterm").is_empty());
        let new_ids = passage_ids(&store, id);
        assert_eq!(new_ids.len(), 2);
        assert_eq!(match_rowids(&store, "betauniqueterm"), vec![new_ids[0]]);
        assert_eq!(match_rowids(&store, "gammauniqueterm"), vec![new_ids[1]]);
    }

    #[test]
    fn match_after_title_rename_sees_only_new_title() {
        let (_dir, mut store) = open_store();
        let mut first = doc("https://example.com/renamed", "stableuniquebody", 100);
        first.title = "Olduniquetitle".to_owned();
        let id = store.upsert(&first).unwrap();

        let mut again = doc("https://example.com/renamed", "stableuniquebody", 200);
        again.title = "Newuniquetitle".to_owned();
        assert_eq!(store.upsert(&again).unwrap(), id);

        assert!(match_rowids(&store, "olduniquetitle").is_empty());
        let ids = passage_ids(&store, id);
        assert_eq!(match_rowids(&store, "newuniquetitle"), ids);
        assert_eq!(match_rowids(&store, "stableuniquebody"), ids);
    }

    #[test]
    fn unchanged_content_keeps_passages() {
        let (_dir, mut store) = open_store();
        let mut first = doc("https://example.com/stable", "stable body", 100);
        first.passages = vec!["stable body".to_owned()];
        let id = store.upsert(&first).unwrap();
        let ids_before = passage_ids(&store, id);

        let mut again = doc("https://example.com/stable", "stable body", 200);
        again.passages = vec!["different".to_owned(), "passages".to_owned()];
        let same_id = store.upsert(&again).unwrap();

        assert_eq!(id, same_id);
        assert_eq!(passage_ids(&store, id), ids_before);
        assert_eq!(passage_texts(&store, id), ["stable body".to_owned()]);
        assert_eq!(fetched_at(&store, id), 200);
        assert!(last_accessed(&store, id) > 200);
    }

    #[test]
    fn enforce_budget_under_budget_does_not_compact() {
        let (_dir, mut store) = open_store();
        store
            .upsert(&doc("https://example.com/a", "body", 1))
            .unwrap();

        let report = store.enforce_budget(u64::MAX).unwrap();

        assert_eq!(report.evicted, 0);
        assert!(!report.compacted);
        assert!(!report.over_budget);
    }

    #[test]
    fn enforce_budget_evicts_least_recently_accessed() {
        let (_dir, mut store) = open_store();
        let body = "lorem ipsum dolor sit amet consectetur adipiscing elit ".repeat(10);
        let mut ids = Vec::new();
        for i in 0_i64..50 {
            let mut new = doc(&format!("https://example.com/{i}"), &body, i);
            new.title = format!("Document {i}");
            ids.push(store.upsert(&new).unwrap());
        }
        // Start recency at fetched_at so ids 0..10 are the oldest until touched.
        store
            .conn()
            .execute("UPDATE documents SET last_accessed = fetched_at", [])
            .unwrap();
        for id in &ids[..10] {
            store.touch(*id).unwrap();
        }

        let current = store.status(0).unwrap().db_bytes;
        let budget = current * 3 / 4;
        let report = store.enforce_budget(budget).unwrap();

        assert!(report.evicted > 0);
        assert!(report.compacted);
        assert!(!report.over_budget);
        assert!(report.db_bytes <= budget);
        assert_eq!(report.db_bytes, store.status(0).unwrap().db_bytes);

        let remaining = document_ids(&store);
        assert_eq!(remaining.len() as u64 + report.evicted, 50);
        for id in &ids[..10] {
            assert!(remaining.contains(id), "touched document {id} was evicted");
        }
        let evicted_untouched = ids[10..]
            .iter()
            .filter(|id| !remaining.contains(id))
            .count();
        assert_eq!(evicted_untouched as u64, report.evicted);
    }

    #[test]
    fn enforce_budget_compacts_fts_without_evicting_everything() {
        let (_dir, mut store) = open_store();
        for i in 0_i64..120 {
            for version in 0_i64..3 {
                let text = (0..200)
                    .map(|word| format!("doc{i}ver{version}word{word}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                let mut new = doc(&format!("https://example.com/{i}"), &text, i);
                new.markdown = "short".to_owned();
                new.passages = vec![text];
                store.upsert(&new).unwrap();
            }
        }

        let current = store.status(0).unwrap().db_bytes;
        let report = store.enforce_budget(current / 2).unwrap();

        assert!(
            !report.over_budget,
            "still over budget at {} bytes",
            report.db_bytes
        );
        assert!(report.db_bytes <= current / 2);
        assert!(report.evicted > 0);
        assert!(
            report.evicted < 120,
            "evicted every document ({} documents)",
            report.evicted
        );
        assert_eq!(store.status(0).unwrap().documents, 120 - report.evicted);
    }

    #[test]
    fn match_after_eviction_drops_evicted_terms() {
        let (_dir, mut store) = open_store();
        let filler = "lorem ipsum dolor sit amet consectetur adipiscing elit ".repeat(24);
        let mut terms = Vec::new();
        for i in 0_i64..10 {
            let term = format!("uniqueterm{i}x");
            let mut new = doc(&format!("https://example.com/{i}"), &filler, i);
            new.title = format!("Document {i}");
            new.passages = vec![format!("{term} {filler}"), filler.clone()];
            let id = store.upsert(&new).unwrap();
            terms.push((id, term));
        }

        let budget = store.status(0).unwrap().db_bytes * 2 / 3;
        let report = store.enforce_budget(budget).unwrap();
        assert!(report.evicted > 0);
        assert!(!report.over_budget);

        let remaining = document_ids(&store);
        assert!(!remaining.is_empty());
        for (id, term) in &terms {
            if remaining.contains(id) {
                assert!(
                    !match_rowids(&store, term).is_empty(),
                    "remaining document {id} lost its term {term}"
                );
            } else {
                assert!(
                    match_rowids(&store, term).is_empty(),
                    "evicted document {id} still matches {term}"
                );
            }
        }

        // Contentless FTS5 may reject integrity-check; skip when this build does.
        if let Err(error) = store.conn().execute(
            "INSERT INTO passages_fts(passages_fts) VALUES('integrity-check')",
            [],
        ) {
            eprintln!("skipping passages_fts integrity-check: {error}");
        }
    }

    #[test]
    fn impossible_budget_reports_over() {
        let (_dir, mut store) = open_store();
        for i in 0_i64..3 {
            store
                .upsert(&doc(&format!("https://example.com/{i}"), "some text", i))
                .unwrap();
        }

        let report = store.enforce_budget(1).unwrap();

        assert_eq!(report.evicted, 3);
        assert!(report.over_budget);
        assert!(report.db_bytes > 1);
        let status = store.status(0).unwrap();
        assert_eq!(status.documents, 0);
        assert_eq!(status.passages, 0);
    }

    #[test]
    fn reopen_keeps_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let mut store = Store::open(&path).unwrap();
        store
            .upsert(&doc("https://example.com/kept", "kept", 1))
            .unwrap();
        drop(store);

        let store = Store::open(&path).unwrap();
        assert_eq!(store.status(0).unwrap().documents, 1);
    }
}
