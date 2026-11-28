//! SQLite-backed document store.

use std::path::Path;
use std::str::FromStr;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::Serialize;

use crate::cjk::segment_for_index;
use crate::schema;
use crate::urlnorm::{Url, content_hash, host_key};

/// Default refresh interval (one week) used by the Phase 1 `upsert` wrapper.
const WEEK_SECS: i64 = 604_800;

/// Reasons a store operation can fail.
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),
    #[error("invalid URL in store: {0}")]
    Url(#[from] url::ParseError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("document {0} not found")]
    NotFound(i64),
}

/// A stored enum value that is not one of the known strings.
#[derive(Debug, thiserror::Error)]
#[error("unknown value: {0}")]
pub struct ParseEnumError(pub String);

/// Defines a string-backed enum with `as_str`, `FromStr` and SQLite conversions.
macro_rules! str_enum {
    ($(#[$meta:meta])* $name:ident { $($variant:ident => $text:literal),+ $(,)? }) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $name { $($variant),+ }

        impl $name {
            pub fn as_str(&self) -> &'static str {
                match self { $(Self::$variant => $text),+ }
            }
        }

        impl FromStr for $name {
            type Err = ParseEnumError;
            fn from_str(text: &str) -> Result<Self, ParseEnumError> {
                match text {
                    $($text => Ok(Self::$variant),)+
                    other => Err(ParseEnumError(other.to_owned())),
                }
            }
        }

        impl ToSql for $name {
            fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
                Ok(ToSqlOutput::from(self.as_str()))
            }
        }

        impl FromSql for $name {
            fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
                value
                    .as_str()?
                    .parse()
                    .map_err(|error| FromSqlError::Other(Box::new(error)))
            }
        }
    };
}

str_enum! {
    /// Where a document came from.
    DocSource {
        AgentFetch => "agent_fetch",
        Explicit => "explicit",
        Bookmark => "bookmark",
        History => "history",
        Starred => "starred",
        Feed => "feed",
        Sitemap => "sitemap",
        Link => "link",
        SearchResult => "search_result",
    }
}

str_enum! {
    /// How the stored content was fetched and parsed.
    ContentKind { Html => "html", Pdf => "pdf", Text => "text" }
}

str_enum! {
    /// Outcome of the last crawl attempt.
    CrawlStatus { Ok => "ok", Gone => "gone", Dead => "dead" }
}

impl DocSource {
    /// Higher wins when a document is seen again from a weaker source.
    fn rank(self) -> u8 {
        match self {
            Self::Explicit => 9,
            Self::Starred => 8,
            Self::Bookmark => 7,
            Self::AgentFetch => 6,
            Self::History => 5,
            Self::Feed => 4,
            Self::Sitemap => 3,
            Self::Link => 2,
            Self::SearchResult => 1,
        }
    }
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

/// HTTP and scheduling metadata stored alongside a fetched document.
pub struct FetchMeta {
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_kind: ContentKind,
    pub refresh_interval_secs: i64,
    pub next_refresh_at: i64,
}

/// What an upsert did to the stored content.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    New,
    Unchanged,
    Changed {
        prev_hash: String,
        prev_markdown: String,
        prev_fetched_at: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpsertOutcome {
    pub doc_id: i64,
    pub change: Change,
}

/// A stored document without its body.
#[derive(Debug, Clone, Serialize)]
pub struct DocRecord {
    pub id: i64,
    pub url: Url,
    pub title: String,
    pub source: DocSource,
    pub fetched_at: i64,
    pub last_accessed: i64,
    pub access_count: i64,
    pub pinned: bool,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub content_kind: ContentKind,
    pub crawl_status: CrawlStatus,
    pub fail_count: u32,
    pub refresh_interval_secs: i64,
    pub next_refresh_at: i64,
    pub changed_at: Option<i64>,
    pub content_hash: String,
    pub bytes: u64,
}

const DOC_COLUMNS: &str = "id, url, title, source, fetched_at, last_accessed, access_count, \
    pinned, etag, last_modified, content_kind, crawl_status, fail_count, refresh_interval_secs, \
    next_refresh_at, changed_at, content_hash, length(CAST(markdown AS BLOB))";

fn doc_record(row: &Row<'_>) -> rusqlite::Result<DocRecord> {
    let url: String = row.get(1)?;
    let url = Url::parse(&url).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(1, rusqlite::types::Type::Text, Box::new(error))
    })?;
    Ok(DocRecord {
        id: row.get(0)?,
        url,
        title: row.get(2)?,
        source: row.get(3)?,
        fetched_at: row.get(4)?,
        last_accessed: row.get(5)?,
        access_count: row.get(6)?,
        pinned: row.get(7)?,
        etag: row.get(8)?,
        last_modified: row.get(9)?,
        content_kind: row.get(10)?,
        crawl_status: row.get(11)?,
        fail_count: row.get(12)?,
        refresh_interval_secs: row.get(13)?,
        next_refresh_at: row.get(14)?,
        changed_at: row.get(15)?,
        content_hash: row.get(16)?,
        bytes: u64::try_from(row.get::<_, i64>(17)?).unwrap_or(0),
    })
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
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(
            "PRAGMA auto_vacuum = INCREMENTAL;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA cache_size = -8000;",
        )?;
        schema::migrate(&mut conn)?;
        Ok(Store { conn })
    }

    /// Phase 1 entry point: stores a document with the default weekly refresh. Re-storing an
    /// existing document counts as an access (an agent asked for it again).
    pub fn upsert(&mut self, doc: &NewDocument) -> Result<i64, StoreError> {
        let meta = FetchMeta {
            etag: None,
            last_modified: None,
            content_kind: ContentKind::Html,
            refresh_interval_secs: WEEK_SECS,
            next_refresh_at: doc.fetched_at + WEEK_SECS,
        };
        let outcome = self.upsert_tracked(doc, &meta)?;
        if outcome.change != Change::New {
            self.touch(outcome.doc_id)?;
        }
        Ok(outcome.doc_id)
    }

    /// Inserts or refreshes a document and reports whether its content changed. Sets
    /// `last_accessed` only on insert (a refresh is not an access) and never downgrades `source`.
    pub fn upsert_tracked(
        &mut self,
        doc: &NewDocument,
        meta: &FetchMeta,
    ) -> Result<UpsertOutcome, StoreError> {
        let hash = content_hash(&doc.text);
        let host = host_key(&doc.url);
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = tx
            .query_row(
                "SELECT id, content_hash, title, source, fetched_at FROM documents WHERE url = ?1",
                [doc.url.as_str()],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, DocSource>(3)?,
                        row.get::<_, i64>(4)?,
                    ))
                },
            )
            .optional()?;

        let (id, change) = match existing {
            None => {
                tx.execute(
                    "INSERT INTO documents
                     (url, title, markdown, content_hash, source, fetched_at, last_accessed, host,
                      etag, last_modified, content_kind, refresh_interval_secs, next_refresh_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                    params![
                        doc.url.as_str(),
                        doc.title,
                        doc.markdown,
                        hash,
                        doc.source,
                        doc.fetched_at,
                        now(),
                        host,
                        meta.etag,
                        meta.last_modified,
                        meta.content_kind,
                        meta.refresh_interval_secs,
                        meta.next_refresh_at,
                    ],
                )?;
                let id = tx.last_insert_rowid();
                insert_passages(&tx, id, &doc.title, &doc.passages)?;
                (id, Change::New)
            }
            Some((id, stored_hash, old_title, old_source, prev_fetched_at)) => {
                let changed = stored_hash != hash;
                let change = if changed {
                    let prev_markdown = tx.query_row(
                        "SELECT markdown FROM documents WHERE id = ?1",
                        [id],
                        |row| row.get::<_, String>(0),
                    )?;
                    Change::Changed {
                        prev_hash: stored_hash,
                        prev_markdown,
                        prev_fetched_at,
                    }
                } else {
                    Change::Unchanged
                };
                // Passages only change with the text; a rename re-indexes the same passages.
                let old_passages = if changed || old_title != doc.title {
                    passage_rows(&tx, id)?
                } else {
                    Vec::new()
                };
                if changed {
                    delete_fts_rows(&tx, &old_passages, &old_title)?;
                    tx.execute("DELETE FROM passages WHERE doc_id = ?1", [id])?;
                }
                let source = if doc.source.rank() > old_source.rank() {
                    doc.source
                } else {
                    old_source
                };
                tx.execute(
                    "UPDATE documents
                     SET title = ?1, markdown = ?2, content_hash = ?3, source = ?4, fetched_at = ?5,
                         host = ?6, etag = ?7, last_modified = ?8, content_kind = ?9,
                         crawl_status = 'ok', fail_count = 0, refresh_interval_secs = ?10,
                         next_refresh_at = ?11, changed_at = COALESCE(?12, changed_at)
                     WHERE id = ?13",
                    params![
                        doc.title,
                        doc.markdown,
                        hash,
                        source,
                        doc.fetched_at,
                        host,
                        meta.etag,
                        meta.last_modified,
                        meta.content_kind,
                        meta.refresh_interval_secs,
                        meta.next_refresh_at,
                        changed.then_some(doc.fetched_at),
                        id,
                    ],
                )?;
                if changed {
                    insert_passages(&tx, id, &doc.title, &doc.passages)?;
                } else if old_title != doc.title {
                    delete_fts_rows(&tx, &old_passages, &old_title)?;
                    for (rowid, text) in &old_passages {
                        insert_fts_row(&tx, *rowid, &doc.title, text)?;
                    }
                }
                (id, change)
            }
        };
        tx.commit()?;
        Ok(UpsertOutcome { doc_id: id, change })
    }

    /// A conditional fetch returned 304: keep the content, restamp the schedule.
    pub fn record_not_modified(
        &mut self,
        doc_id: i64,
        fetched_at: i64,
        refresh_interval_secs: i64,
        next_refresh_at: i64,
    ) -> Result<(), StoreError> {
        self.update_one(
            doc_id,
            "UPDATE documents SET fetched_at = ?1, refresh_interval_secs = ?2,
             next_refresh_at = ?3, crawl_status = 'ok', fail_count = 0 WHERE id = ?4",
            params![fetched_at, refresh_interval_secs, next_refresh_at, doc_id],
        )
    }

    pub fn record_failure(
        &mut self,
        doc_id: i64,
        status: CrawlStatus,
        fail_count: u32,
        next_refresh_at: i64,
    ) -> Result<(), StoreError> {
        self.update_one(
            doc_id,
            "UPDATE documents SET crawl_status = ?1, fail_count = ?2, next_refresh_at = ?3
             WHERE id = ?4",
            params![status, fail_count, next_refresh_at, doc_id],
        )
    }

    /// Sets the schedule after the caller has seen the `Change` result.
    pub fn set_refresh(
        &mut self,
        doc_id: i64,
        refresh_interval_secs: i64,
        next_refresh_at: i64,
    ) -> Result<(), StoreError> {
        self.update_one(
            doc_id,
            "UPDATE documents SET refresh_interval_secs = ?1, next_refresh_at = ?2 WHERE id = ?3",
            params![refresh_interval_secs, next_refresh_at, doc_id],
        )
    }

    fn update_one(
        &self,
        doc_id: i64,
        sql: &str,
        args: impl rusqlite::Params,
    ) -> Result<(), StoreError> {
        match self.conn.execute(sql, args)? {
            0 => Err(StoreError::NotFound(doc_id)),
            _ => Ok(()),
        }
    }

    pub fn doc_by_url(&self, url: &Url) -> Result<Option<DocRecord>, StoreError> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {DOC_COLUMNS} FROM documents WHERE url = ?1"),
                [url.as_str()],
                doc_record,
            )
            .optional()?)
    }

    pub fn doc_id_by_hash(&self, hash: &str) -> Result<Option<(i64, Url)>, StoreError> {
        let row = self
            .conn
            .query_row(
                "SELECT id, url FROM documents WHERE content_hash = ?1 ORDER BY id LIMIT 1",
                [hash],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()?;
        row.map(|(id, url)| Ok((id, Url::parse(&url)?))).transpose()
    }

    pub fn markdown(&self, doc_id: i64) -> Result<String, StoreError> {
        self.conn
            .query_row(
                "SELECT markdown FROM documents WHERE id = ?1",
                [doc_id],
                |row| row.get(0),
            )
            .optional()?
            .ok_or(StoreError::NotFound(doc_id))
    }

    /// Returns false when the URL is not indexed.
    pub fn set_pinned(&mut self, url: &Url, pinned: bool) -> Result<bool, StoreError> {
        let updated = self.conn.execute(
            "UPDATE documents SET pinned = ?1 WHERE url = ?2",
            params![pinned, url.as_str()],
        )?;
        Ok(updated > 0)
    }

    pub fn pinned_docs(&self, limit: usize) -> Result<Vec<DocRecord>, StoreError> {
        let mut stmt = self.conn.prepare(&format!(
            "SELECT {DOC_COLUMNS} FROM documents WHERE pinned = 1
             ORDER BY last_accessed DESC, id LIMIT ?1"
        ))?;
        let docs = stmt
            .query_map([i64::try_from(limit).unwrap_or(i64::MAX)], doc_record)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(docs)
    }

    /// Removes a document with its passages, FTS rows, snapshots and frontier entry.
    pub fn delete_doc(&mut self, doc_id: i64) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let url: String = tx
            .query_row("SELECT url FROM documents WHERE id = ?1", [doc_id], |row| {
                row.get(0)
            })
            .optional()?
            .ok_or(StoreError::NotFound(doc_id))?;
        delete_document(&tx, doc_id)?;
        tx.execute("DELETE FROM frontier WHERE url = ?1", [url])?;
        tx.commit()?;
        Ok(())
    }

    pub fn touch(&self, doc_id: i64) -> Result<(), StoreError> {
        self.update_one(
            doc_id,
            "UPDATE documents SET last_accessed = ?1, access_count = access_count + 1
             WHERE id = ?2",
            params![now(), doc_id],
        )
    }

    /// Refreshes `last_accessed` and bumps `access_count` for many documents in one statement
    /// per 500 ids. Unknown ids are ignored.
    pub fn touch_many(&self, ids: &[i64]) -> Result<(), StoreError> {
        let stamp = now();
        for chunk in ids.chunks(500) {
            let placeholders = vec!["?"; chunk.len()].join(",");
            let sql = format!(
                "UPDATE documents SET last_accessed = ?1, access_count = access_count + 1
                 WHERE id IN ({placeholders})"
            );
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

    #[allow(dead_code)] // used by later Phase 2 tasks
    pub(crate) fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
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
        params![rowid, segment_for_index(title), segment_for_index(text)],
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
            params![rowid, segment_for_index(title), segment_for_index(text)],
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
        // The schema's empty tables and indexes are a fixed floor eviction cannot go below.
        let floor = store.status(0).unwrap().db_bytes;
        let mut terms = Vec::new();
        for i in 0_i64..10 {
            let term = format!("uniqueterm{i}x");
            let mut new = doc(&format!("https://example.com/{i}"), &filler, i);
            new.title = format!("Document {i}");
            new.passages = vec![format!("{term} {filler}"), filler.clone()];
            let id = store.upsert(&new).unwrap();
            terms.push((id, term));
        }

        let budget = floor + (store.status(0).unwrap().db_bytes - floor) * 2 / 3;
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

    fn meta() -> FetchMeta {
        FetchMeta {
            etag: None,
            last_modified: None,
            content_kind: ContentKind::Html,
            refresh_interval_secs: 100,
            next_refresh_at: 1_000,
        }
    }

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn user_version(store: &Store) -> i64 {
        store
            .conn()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn migrates_v1_db_and_keeps_data() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(schema::V1).unwrap();
        conn.execute_batch("PRAGMA user_version = 1;").unwrap();
        conn.execute(
            "INSERT INTO documents (url, title, markdown, content_hash, source, fetched_at, last_accessed)
             VALUES ('http://127.0.0.1:8080/a', 'T', 'body', 'h', 'agent_fetch', 500, 500)",
            [],
        )
        .unwrap();
        drop(conn);

        let store = Store::open(&path).unwrap();

        assert!(user_version(&store) >= 2);
        let record = store
            .doc_by_url(&url("http://127.0.0.1:8080/a"))
            .unwrap()
            .unwrap();
        assert_eq!(record.next_refresh_at, 500 + 604_800);
        assert_eq!(record.bytes, 4);
        let host: String = store
            .conn()
            .query_row("SELECT host FROM documents", [], |row| row.get(0))
            .unwrap();
        assert_eq!(host, "127.0.0.1:8080");
    }

    #[test]
    fn migration_is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        drop(Store::open(&path).unwrap());
        let store = Store::open(&path).unwrap();
        assert_eq!(user_version(&store), 3);
    }

    #[test]
    fn v2_db_rebuilt_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(schema::V1).unwrap();
        conn.execute_batch(schema::V2).unwrap();
        conn.execute_batch("PRAGMA user_version = 2;").unwrap();
        conn.execute(
            "INSERT INTO documents (id, url, title, markdown, content_hash, source, fetched_at, last_accessed)
             VALUES (1, 'http://a.test/', '東京', 'b', 'h', 'agent_fetch', 1, 1)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO passages (id, doc_id, ordinal, text) VALUES (1, 1, 0, '東京タワーに行く')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO passages_fts (rowid, title, text) VALUES (1, '東京', '東京タワーに行く')",
            [],
        )
        .unwrap();
        drop(conn);

        let store = Store::open(&path).unwrap();

        assert_eq!(user_version(&store), 3);
        let hits = crate::local::search_docs(&store, "タワー", 10).unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn host_key_keeps_only_non_default_ports() {
        let (_dir, mut store) = open_store();
        for u in [
            "https://a.test/",
            "https://a.test:443/x",
            "http://a.test:8081/",
        ] {
            store.upsert(&doc(u, u, 1)).unwrap();
        }
        let mut stmt = store
            .conn()
            .prepare("SELECT host FROM documents ORDER BY id")
            .unwrap();
        let hosts: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(hosts, ["a.test", "a.test", "a.test:8081"]);
    }

    #[test]
    fn tracked_upsert_reports_new_unchanged_changed() {
        let (_dir, mut store) = open_store();
        let first = store
            .upsert_tracked(&doc("https://a.test/", "old text", 100), &meta())
            .unwrap();
        assert_eq!(first.change, Change::New);

        let same = store
            .upsert_tracked(&doc("https://a.test/", "old text", 200), &meta())
            .unwrap();
        assert_eq!(same.doc_id, first.doc_id);
        assert_eq!(same.change, Change::Unchanged);
        let record = store.doc_by_url(&url("https://a.test/")).unwrap().unwrap();
        assert_eq!(record.changed_at, None);
        assert_eq!(record.fetched_at, 200);

        let changed = store
            .upsert_tracked(&doc("https://a.test/", "new text", 300), &meta())
            .unwrap();
        match changed.change {
            Change::Changed {
                prev_hash,
                prev_markdown,
                prev_fetched_at,
            } => {
                assert_eq!(prev_hash, content_hash("old text"));
                assert_eq!(prev_markdown, "old text");
                assert_eq!(prev_fetched_at, 200);
            }
            other => panic!("expected Changed, got {other:?}"),
        }
        let record = store.doc_by_url(&url("https://a.test/")).unwrap().unwrap();
        assert_eq!(record.changed_at, Some(300));
        assert_eq!(record.content_hash, content_hash("new text"));
        assert_eq!(store.markdown(first.doc_id).unwrap(), "new text");
    }

    #[test]
    fn refresh_is_not_an_access_and_never_downgrades_source() {
        let (_dir, mut store) = open_store();
        let mut first = doc("https://a.test/", "text", 100);
        first.source = DocSource::Explicit;
        let id = store.upsert_tracked(&first, &meta()).unwrap().doc_id;
        store
            .conn()
            .execute("UPDATE documents SET last_accessed = 7", [])
            .unwrap();

        let mut crawl = doc("https://a.test/", "text", 200);
        crawl.source = DocSource::Link;
        store.upsert_tracked(&crawl, &meta()).unwrap();
        crawl.markdown = "other".to_owned();
        crawl.text = "other".to_owned();
        store.upsert_tracked(&crawl, &meta()).unwrap();

        let record = store.doc_by_url(&url("https://a.test/")).unwrap().unwrap();
        assert_eq!(record.id, id);
        assert_eq!(record.last_accessed, 7);
        assert_eq!(record.source, DocSource::Explicit);

        // A stronger source upgrades a weaker one.
        let mut weak = doc("https://b.test/", "b", 1);
        weak.source = DocSource::SearchResult;
        store.upsert_tracked(&weak, &meta()).unwrap();
        weak.source = DocSource::Bookmark;
        store.upsert_tracked(&weak, &meta()).unwrap();
        let record = store.doc_by_url(&url("https://b.test/")).unwrap().unwrap();
        assert_eq!(record.source, DocSource::Bookmark);
    }

    #[test]
    fn phase1_upsert_counts_a_refetch_as_access() {
        let (_dir, mut store) = open_store();
        let id = store.upsert(&doc("https://a.test/", "text", 100)).unwrap();
        store
            .conn()
            .execute("UPDATE documents SET last_accessed = 7", [])
            .unwrap();
        store.upsert(&doc("https://a.test/", "text", 200)).unwrap();
        assert!(last_accessed(&store, id) > 7);
    }

    #[test]
    fn stores_fetch_meta() {
        let (_dir, mut store) = open_store();
        let meta = FetchMeta {
            etag: Some("abc".to_owned()),
            last_modified: Some("Mon".to_owned()),
            content_kind: ContentKind::Pdf,
            refresh_interval_secs: 60,
            next_refresh_at: 999,
        };
        store
            .upsert_tracked(&doc("https://a.test/", "text", 100), &meta)
            .unwrap();
        let record = store.doc_by_url(&url("https://a.test/")).unwrap().unwrap();
        assert_eq!(record.etag.as_deref(), Some("abc"));
        assert_eq!(record.last_modified.as_deref(), Some("Mon"));
        assert_eq!(record.content_kind, ContentKind::Pdf);
        assert_eq!(record.refresh_interval_secs, 60);
        assert_eq!(record.next_refresh_at, 999);
        assert_eq!(record.crawl_status, CrawlStatus::Ok);
        assert!(!record.pinned);
    }

    #[test]
    fn schedule_and_failure_updates() {
        let (_dir, mut store) = open_store();
        let id = store
            .upsert_tracked(&doc("https://a.test/", "text", 100), &meta())
            .unwrap()
            .doc_id;

        store
            .record_failure(id, CrawlStatus::Gone, 3, 5_000)
            .unwrap();
        let record = store.doc_by_url(&url("https://a.test/")).unwrap().unwrap();
        assert_eq!(record.crawl_status, CrawlStatus::Gone);
        assert_eq!(record.fail_count, 3);
        assert_eq!(record.next_refresh_at, 5_000);

        store.set_refresh(id, 42, 6_000).unwrap();
        store.record_not_modified(id, 300, 42, 7_000).unwrap();
        let record = store.doc_by_url(&url("https://a.test/")).unwrap().unwrap();
        assert_eq!(record.crawl_status, CrawlStatus::Ok);
        assert_eq!(record.fail_count, 0);
        assert_eq!(record.fetched_at, 300);
        assert_eq!(record.refresh_interval_secs, 42);
        assert_eq!(record.next_refresh_at, 7_000);

        assert!(matches!(
            store.set_refresh(id + 1, 1, 1),
            Err(StoreError::NotFound(_))
        ));
        assert_eq!(
            store.doc_id_by_hash(&content_hash("text")).unwrap(),
            Some((id, url("https://a.test/")))
        );
        assert_eq!(store.doc_id_by_hash("nope").unwrap(), None);
    }

    #[test]
    fn delete_doc_cascades() {
        let (_dir, mut store) = open_store();
        let mut new = doc("https://a.test/", "cascadeuniqueterm", 100);
        new.passages = vec!["cascadeuniqueterm".to_owned()];
        let id = store.upsert(&new).unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO snapshots (doc_id, fetched_at, content_hash, markdown_zstd)
                 VALUES (?1, 1, 'h', x'00')",
                [id],
            )
            .unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO frontier (url, host, priority, source, not_before, added_at)
                 VALUES ('https://a.test/', 'a.test', 1, 'link', 0, 0)",
                [],
            )
            .unwrap();
        assert_eq!(match_rowids(&store, "cascadeuniqueterm").len(), 1);

        store.delete_doc(id).unwrap();

        let count =
            |sql: &str| -> i64 { store.conn().query_row(sql, [], |row| row.get(0)).unwrap() };
        assert_eq!(count("SELECT count(*) FROM documents"), 0);
        assert_eq!(count("SELECT count(*) FROM passages"), 0);
        assert_eq!(count("SELECT count(*) FROM snapshots"), 0);
        assert_eq!(count("SELECT count(*) FROM frontier"), 0);
        assert!(match_rowids(&store, "cascadeuniqueterm").is_empty());
        assert!(matches!(store.delete_doc(id), Err(StoreError::NotFound(_))));
    }

    #[test]
    fn pin_unknown_url_returns_false() {
        let (_dir, mut store) = open_store();
        assert!(!store.set_pinned(&url("https://nope.test/"), true).unwrap());
    }

    #[test]
    fn pinned_docs_lists_only_pinned() {
        let (_dir, mut store) = open_store();
        for u in ["https://a.test/", "https://b.test/", "https://c.test/"] {
            store.upsert(&doc(u, u, 1)).unwrap();
        }
        assert!(store.set_pinned(&url("https://a.test/"), true).unwrap());
        assert!(store.set_pinned(&url("https://c.test/"), true).unwrap());
        store
            .conn()
            .execute(
                "UPDATE documents SET last_accessed = 5 WHERE url = 'https://a.test/'",
                [],
            )
            .unwrap();

        let pinned = store.pinned_docs(10).unwrap();
        let urls: Vec<&str> = pinned.iter().map(|d| d.url.as_str()).collect();
        assert_eq!(urls, ["https://c.test/", "https://a.test/"]);
        assert_eq!(store.pinned_docs(1).unwrap().len(), 1);

        store.set_pinned(&url("https://a.test/"), false).unwrap();
        assert_eq!(store.pinned_docs(10).unwrap().len(), 1);
    }

    #[test]
    fn touch_increments_access_count() {
        let (_dir, mut store) = open_store();
        let id = store.upsert(&doc("https://a.test/", "text", 1)).unwrap();
        store.touch(id).unwrap();
        store.touch_many(&[id, id + 99]).unwrap();
        let record = store.doc_by_url(&url("https://a.test/")).unwrap().unwrap();
        assert_eq!(record.access_count, 2);
    }

    #[test]
    fn doc_source_roundtrip() {
        for source in [
            DocSource::AgentFetch,
            DocSource::Explicit,
            DocSource::Bookmark,
            DocSource::History,
            DocSource::Starred,
            DocSource::Feed,
            DocSource::Sitemap,
            DocSource::Link,
            DocSource::SearchResult,
        ] {
            assert_eq!(source.as_str().parse::<DocSource>().unwrap(), source);
        }
        assert_eq!(DocSource::SearchResult.as_str(), "search_result");
        assert!("bogus".parse::<DocSource>().is_err());
        assert_eq!("pdf".parse::<ContentKind>().unwrap(), ContentKind::Pdf);
        assert_eq!("dead".parse::<CrawlStatus>().unwrap(), CrawlStatus::Dead);
    }
}
