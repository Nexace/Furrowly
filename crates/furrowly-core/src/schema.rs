//! Versioned schema migrations. Connection pragmas live in `Store::open`, not here, because
//! `journal_mode` and `foreign_keys` cannot change inside a transaction.

use rusqlite::{Connection, Transaction, TransactionBehavior};

use crate::cjk::segment_for_index;
use crate::store::StoreError;
use crate::urlnorm::{Url, host_key};

/// Phase 1 tables.
pub(crate) const V1: &str = "\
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
";

/// Crawl, snapshot and preference tables (the `host` backfill runs in Rust afterwards).
pub(crate) const V2: &str = "\
ALTER TABLE documents ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0;
ALTER TABLE documents ADD COLUMN access_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE documents ADD COLUMN etag TEXT;
ALTER TABLE documents ADD COLUMN last_modified TEXT;
ALTER TABLE documents ADD COLUMN content_kind TEXT NOT NULL DEFAULT 'html';
ALTER TABLE documents ADD COLUMN crawl_status TEXT NOT NULL DEFAULT 'ok';
ALTER TABLE documents ADD COLUMN fail_count INTEGER NOT NULL DEFAULT 0;
ALTER TABLE documents ADD COLUMN refresh_interval_secs INTEGER NOT NULL DEFAULT 604800;
ALTER TABLE documents ADD COLUMN next_refresh_at INTEGER NOT NULL DEFAULT 0;
ALTER TABLE documents ADD COLUMN changed_at INTEGER;
ALTER TABLE documents ADD COLUMN host TEXT;
UPDATE documents SET next_refresh_at = fetched_at + 604800;
CREATE INDEX documents_refresh ON documents(next_refresh_at);
CREATE INDEX documents_hash ON documents(content_hash);
CREATE INDEX documents_host ON documents(host);
CREATE INDEX IF NOT EXISTS passages_doc ON passages(doc_id);
CREATE TABLE frontier (url TEXT PRIMARY KEY, host TEXT NOT NULL, priority INTEGER NOT NULL,
  source TEXT NOT NULL, depth INTEGER NOT NULL DEFAULT 0, not_before INTEGER NOT NULL,
  leased_until INTEGER NOT NULL DEFAULT 0, attempts INTEGER NOT NULL DEFAULT 0,
  added_at INTEGER NOT NULL, title_hint TEXT);
CREATE INDEX frontier_due ON frontier(not_before, priority DESC);
CREATE INDEX frontier_host ON frontier(host);
CREATE TABLE hosts (host TEXT PRIMARY KEY, next_allowed_ms INTEGER NOT NULL DEFAULT 0,
  delay_ms INTEGER NOT NULL DEFAULT 2000, backoff_until INTEGER NOT NULL DEFAULT 0,
  consecutive_failures INTEGER NOT NULL DEFAULT 0);
CREATE TABLE domains (domain TEXT PRIMARY KEY, max_pages INTEGER NOT NULL,
  max_depth INTEGER NOT NULL, added_at INTEGER NOT NULL);
CREATE TABLE feeds (url TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK (kind IN ('rss','sitemap')),
  etag TEXT, last_modified TEXT, interval_secs INTEGER NOT NULL, next_poll_at INTEGER NOT NULL,
  fail_count INTEGER NOT NULL DEFAULT 0, last_ok_at INTEGER);
CREATE TABLE snapshots (id INTEGER PRIMARY KEY,
  doc_id INTEGER NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
  fetched_at INTEGER NOT NULL, content_hash TEXT NOT NULL, markdown_zstd BLOB NOT NULL);
CREATE INDEX snapshots_doc ON snapshots(doc_id, fetched_at);
CREATE TABLE domain_rules (domain TEXT PRIMARY KEY,
  action TEXT NOT NULL CHECK (action IN ('boost','lower','block')));
CREATE TABLE topics (name TEXT PRIMARY KEY, terms TEXT NOT NULL, weight REAL NOT NULL);
CREATE TABLE bandwidth (day TEXT PRIMARY KEY, bytes INTEGER NOT NULL);
";

/// Phase 3 tables: documentation packages, their documents and imported packs.
pub(crate) const V4: &str = "\
CREATE TABLE packages (id INTEGER PRIMARY KEY, ecosystem TEXT NOT NULL, name TEXT NOT NULL,
  version TEXT NOT NULL, source TEXT NOT NULL, source_url TEXT NOT NULL,
  indexed_at INTEGER NOT NULL, UNIQUE (ecosystem, name, version));
CREATE TABLE package_docs (
  package_id INTEGER NOT NULL REFERENCES packages(id) ON DELETE CASCADE,
  doc_id INTEGER NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
  PRIMARY KEY (package_id, doc_id));
CREATE INDEX package_docs_doc ON package_docs(doc_id);
CREATE TABLE packs (id INTEGER PRIMARY KEY, name TEXT NOT NULL, pack_version TEXT NOT NULL,
  pack_id TEXT NOT NULL, title TEXT NOT NULL, author TEXT, license TEXT,
  created_at INTEGER NOT NULL, imported_at INTEGER NOT NULL, documents INTEGER NOT NULL);
";

/// Phase 6 tables: document metadata and background jobs.
pub(crate) const V5: &str = "\
ALTER TABLE documents ADD COLUMN lang TEXT;
ALTER TABLE documents ADD COLUMN published_at INTEGER;
CREATE INDEX documents_published ON documents(published_at);
CREATE TABLE jobs (id TEXT PRIMARY KEY,
  kind TEXT NOT NULL CHECK (kind IN ('crawl','batch_scrape','extract')),
  status TEXT NOT NULL CHECK (status IN ('queued','running','completed','failed','cancelled')),
  request TEXT NOT NULL, webhook TEXT, max_items INTEGER NOT NULL, error TEXT,
  webhook_seq INTEGER NOT NULL DEFAULT -1, result_bytes INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, finished_at INTEGER, expires_at INTEGER);
CREATE INDEX jobs_status ON jobs(status, created_at);
CREATE TABLE job_items (job_id TEXT NOT NULL REFERENCES jobs(id) ON DELETE CASCADE, seq INTEGER NOT NULL,
  url TEXT NOT NULL, depth INTEGER NOT NULL DEFAULT 0,
  status TEXT NOT NULL CHECK (status IN ('pending','running','done','failed','skipped')),
  result TEXT, error TEXT, bytes INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (job_id, seq), UNIQUE (job_id, url));
CREATE INDEX job_items_status ON job_items(job_id, status, seq);
";

/// Phase 4 tables: result feedback and search history.
pub(crate) const V6: &str = "\
CREATE TABLE feedback (url TEXT NOT NULL, query_norm TEXT NOT NULL,
  vote INTEGER NOT NULL CHECK (vote IN (-1, 1)), at INTEGER NOT NULL,
  PRIMARY KEY (url, query_norm));
CREATE TABLE history (id INTEGER PRIMARY KEY, query TEXT NOT NULL, mode TEXT NOT NULL,
  at INTEGER NOT NULL);
";

/// Phase 5 table: the link graph.
const V7: &str = "\
CREATE TABLE links (
  src_doc_id INTEGER NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
  dst_url TEXT NOT NULL, anchor TEXT NOT NULL,
  PRIMARY KEY (src_doc_id, dst_url)) WITHOUT ROWID;
CREATE INDEX links_dst ON links(dst_url);
";

type Step = fn(&Transaction) -> Result<(), StoreError>;

const STEPS: [(i64, Step); 7] = [
    (1, step_v1),
    (2, step_v2),
    (3, step_v3),
    (4, step_v4),
    (5, step_v5),
    (6, step_v6),
    (7, step_v7),
];

fn step_v1(tx: &Transaction) -> Result<(), StoreError> {
    Ok(tx.execute_batch(V1)?)
}

fn step_v2(tx: &Transaction) -> Result<(), StoreError> {
    tx.execute_batch(V2)?;
    let rows = {
        let mut stmt = tx.prepare("SELECT id, url FROM documents")?;
        stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?
    };
    for (id, url) in rows {
        // A stored URL that no longer parses keeps a NULL host rather than blocking the upgrade.
        if let Ok(url) = Url::parse(&url) {
            tx.execute(
                "UPDATE documents SET host = ?1 WHERE id = ?2",
                rusqlite::params![host_key(&url), id],
            )?;
        }
    }
    Ok(())
}

/// Re-indexes every passage with CJK bigram segmentation.
fn step_v3(tx: &Transaction) -> Result<(), StoreError> {
    tx.execute(
        "INSERT INTO passages_fts(passages_fts) VALUES('delete-all')",
        [],
    )?;
    let rows = {
        let mut stmt = tx.prepare(
            "SELECT p.id, d.title, p.text FROM passages p JOIN documents d ON d.id = p.doc_id",
        )?;
        stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?
    };
    for (id, title, text) in rows {
        tx.execute(
            "INSERT INTO passages_fts (rowid, title, text) VALUES (?1, ?2, ?3)",
            rusqlite::params![id, segment_for_index(&title), segment_for_index(&text)],
        )?;
    }
    Ok(())
}

fn step_v4(tx: &Transaction) -> Result<(), StoreError> {
    Ok(tx.execute_batch(V4)?)
}

fn step_v5(tx: &Transaction) -> Result<(), StoreError> {
    Ok(tx.execute_batch(V5)?)
}

fn step_v6(tx: &Transaction) -> Result<(), StoreError> {
    Ok(tx.execute_batch(V6)?)
}

/// Creates the link table and backfills it from the documents already stored.
fn step_v7(tx: &Transaction) -> Result<(), StoreError> {
    tx.execute_batch(V7)?;
    crate::graph::rebuild_links_in(tx)?;
    Ok(())
}

/// Runs every step above `user_version`, each in its own transaction.
pub(crate) fn migrate(conn: &mut Connection) -> Result<(), StoreError> {
    for (version, step) in STEPS {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Re-read under the write lock so a concurrent opener does not repeat the step.
        let current: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if current >= version {
            continue;
        }
        step(&tx)?;
        tx.pragma_update(None, "user_version", version)?;
        tx.commit()?;
    }
    Ok(())
}
