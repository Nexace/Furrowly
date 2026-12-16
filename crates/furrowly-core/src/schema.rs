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

/// Phase 7 tables: monitors, vectors, team keys and the audit log; jobs gain the `dataset` kind
/// and an owner. `DROP TABLE` on a parent would cascade-delete `job_items` (foreign_keys is ON
/// and cannot change inside the step's transaction), so both tables are rebuilt children-first
/// and renamed (SQLite 3.26 and later rewrite the foreign key target).
/// Phase 8: a vector also records the model revision and the chunker it was made with. Rows that
/// exist now keep their data with unknown values (`''`, `0`), which count as stale and go back
/// into the embedding backlog; none is deleted.
const V9: &str = "\
ALTER TABLE doc_vectors ADD COLUMN model_version TEXT NOT NULL DEFAULT '';
ALTER TABLE doc_vectors ADD COLUMN chunker_version INTEGER NOT NULL DEFAULT 0;
";

const V10: &str = "\
ALTER TABLE api_keys ADD COLUMN expires_at INTEGER;
CREATE TABLE excluded_domains (domain TEXT PRIMARY KEY, created_at INTEGER NOT NULL);
CREATE TABLE jobs_m (id TEXT PRIMARY KEY,
  kind TEXT NOT NULL CHECK (kind IN ('crawl','batch_scrape','extract','dataset')),
  status TEXT NOT NULL CHECK (status IN ('queued','running','interrupted','completed','failed','cancelled')),
  request TEXT NOT NULL, webhook TEXT, max_items INTEGER NOT NULL, error TEXT,
  webhook_seq INTEGER NOT NULL DEFAULT -1, result_bytes INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, finished_at INTEGER, expires_at INTEGER,
  owner TEXT, recoveries INTEGER NOT NULL DEFAULT 0);
INSERT INTO jobs_m (id, kind, status, request, webhook, max_items, error, webhook_seq, result_bytes,
  created_at, updated_at, finished_at, expires_at, owner)
  SELECT id, kind, status, request, webhook, max_items, error, webhook_seq, result_bytes,
  created_at, updated_at, finished_at, expires_at, owner FROM jobs;
CREATE TABLE job_items_m (job_id TEXT NOT NULL REFERENCES jobs_m(id) ON DELETE CASCADE, seq INTEGER NOT NULL,
  url TEXT NOT NULL, depth INTEGER NOT NULL DEFAULT 0,
  status TEXT NOT NULL CHECK (status IN ('pending','running','done','failed','skipped')),
  result TEXT, error TEXT, bytes INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (job_id, seq), UNIQUE (job_id, url));
INSERT INTO job_items_m SELECT job_id, seq, url, depth, status, result, error, bytes FROM job_items;
DROP TABLE job_items;
DROP TABLE jobs;
ALTER TABLE jobs_m RENAME TO jobs;
ALTER TABLE job_items_m RENAME TO job_items;
CREATE INDEX jobs_status ON jobs(status, created_at);
CREATE INDEX jobs_owner ON jobs(owner);
CREATE INDEX job_items_status ON job_items(job_id, status, seq);
";

const V8: &str = "\
CREATE TABLE jobs_m (id TEXT PRIMARY KEY,
  kind TEXT NOT NULL CHECK (kind IN ('crawl','batch_scrape','extract','dataset')),
  status TEXT NOT NULL CHECK (status IN ('queued','running','completed','failed','cancelled')),
  request TEXT NOT NULL, webhook TEXT, max_items INTEGER NOT NULL, error TEXT,
  webhook_seq INTEGER NOT NULL DEFAULT -1, result_bytes INTEGER NOT NULL DEFAULT 0,
  created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL, finished_at INTEGER, expires_at INTEGER,
  owner TEXT);
INSERT INTO jobs_m (id, kind, status, request, webhook, max_items, error, webhook_seq, result_bytes,
  created_at, updated_at, finished_at, expires_at)
  SELECT id, kind, status, request, webhook, max_items, error, webhook_seq, result_bytes,
  created_at, updated_at, finished_at, expires_at FROM jobs;
CREATE TABLE job_items_m (job_id TEXT NOT NULL REFERENCES jobs_m(id) ON DELETE CASCADE, seq INTEGER NOT NULL,
  url TEXT NOT NULL, depth INTEGER NOT NULL DEFAULT 0,
  status TEXT NOT NULL CHECK (status IN ('pending','running','done','failed','skipped')),
  result TEXT, error TEXT, bytes INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (job_id, seq), UNIQUE (job_id, url));
INSERT INTO job_items_m SELECT job_id, seq, url, depth, status, result, error, bytes FROM job_items;
DROP TABLE job_items;
DROP TABLE jobs;
ALTER TABLE jobs_m RENAME TO jobs;
ALTER TABLE job_items_m RENAME TO job_items;
CREATE INDEX jobs_status ON jobs(status, created_at);
CREATE INDEX jobs_owner ON jobs(owner);
CREATE INDEX job_items_status ON job_items(job_id, status, seq);

CREATE TABLE monitors (id TEXT PRIMARY KEY, owner TEXT,
  kind TEXT NOT NULL CHECK (kind IN ('page','search')),
  url TEXT, selector TEXT, query TEXT, filters TEXT,
  render TEXT NOT NULL DEFAULT 'never', interval_secs INTEGER NOT NULL,
  min_change_chars INTEGER NOT NULL, ignore TEXT NOT NULL DEFAULT '[]',
  notify_desktop INTEGER NOT NULL, webhook TEXT, enabled INTEGER NOT NULL DEFAULT 1,
  state BLOB, checks INTEGER NOT NULL DEFAULT 0, next_check_at INTEGER NOT NULL, last_check_at INTEGER,
  fail_count INTEGER NOT NULL DEFAULT 0, last_error TEXT, muted_until INTEGER, created_at INTEGER NOT NULL);
CREATE INDEX monitors_due ON monitors(enabled, next_check_at);
CREATE TABLE monitor_events (id INTEGER PRIMARY KEY,
  monitor_id TEXT NOT NULL REFERENCES monitors(id) ON DELETE CASCADE, at INTEGER NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('baseline','change','error','recovered','flapping')),
  summary TEXT NOT NULL, added INTEGER NOT NULL DEFAULT 0, removed INTEGER NOT NULL DEFAULT 0,
  diff TEXT, desktop_sent INTEGER NOT NULL DEFAULT 0, webhook_sent INTEGER NOT NULL DEFAULT 0);
CREATE INDEX monitor_events_at ON monitor_events(monitor_id, at);
CREATE TABLE doc_vectors (doc_id INTEGER PRIMARY KEY REFERENCES documents(id) ON DELETE CASCADE,
  model TEXT NOT NULL, content_hash TEXT NOT NULL, dims INTEGER NOT NULL, count INTEGER NOT NULL,
  vecs BLOB NOT NULL);
CREATE TABLE api_keys (id TEXT PRIMARY KEY, name TEXT NOT NULL, key_hash BLOB NOT NULL,
  scopes TEXT NOT NULL, rate_per_min INTEGER, created_at INTEGER NOT NULL,
  last_used_at INTEGER, revoked_at INTEGER);
CREATE TABLE audit_log (id INTEGER PRIMARY KEY, at INTEGER NOT NULL, key_id TEXT, peer TEXT NOT NULL,
  method TEXT NOT NULL, route TEXT NOT NULL, tool TEXT, target_host TEXT, status INTEGER NOT NULL);
CREATE INDEX audit_log_at ON audit_log(at);
";

/// One report from a running migration step. `percent` is 0 when the step starts and 100 when
/// its work is done (the step commits just after). Only the slow steps report between.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MigrationProgress {
    /// The schema version this step produces.
    pub version: i64,
    /// The schema version the whole migration ends at.
    pub target: i64,
    /// What the step does, for example `link backfill`.
    pub what: &'static str,
    pub percent: u8,
}

/// Hands a step's progress to the caller, once per whole percent.
pub(crate) struct Reporter<'a> {
    callback: &'a mut dyn FnMut(&MigrationProgress),
    version: i64,
    what: &'static str,
    last: Option<u8>,
}

impl Reporter<'_> {
    pub(crate) fn at(&mut self, done: usize, total: usize) {
        let percent = done
            .saturating_mul(100)
            .checked_div(total)
            .map_or(100, |p| p.min(100) as u8);
        if self.last != Some(percent) {
            self.last = Some(percent);
            (self.callback)(&MigrationProgress {
                version: self.version,
                target: LATEST,
                what: self.what,
                percent,
            });
        }
    }
}

type Step = fn(&Transaction, &mut Reporter) -> Result<(), StoreError>;

const STEPS: [(i64, &str, Step); 10] = [
    (1, "schema", step_v1),
    (2, "host backfill", step_v2),
    (3, "text re-index", step_v3),
    (4, "schema", step_v4),
    (5, "schema", step_v5),
    (6, "schema", step_v6),
    (7, "link backfill", step_v7),
    (8, "schema", step_v8),
    (9, "schema", step_v9),
    (10, "schema", step_v10),
];

/// The `user_version` of a database this build has fully migrated.
pub(crate) const LATEST: i64 = STEPS.len() as i64;

fn step_v1(tx: &Transaction, _: &mut Reporter) -> Result<(), StoreError> {
    Ok(tx.execute_batch(V1)?)
}

fn step_v2(tx: &Transaction, progress: &mut Reporter) -> Result<(), StoreError> {
    tx.execute_batch(V2)?;
    let rows = {
        let mut stmt = tx.prepare("SELECT id, url FROM documents")?;
        stmt.query_map([], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?
    };
    let total = rows.len();
    for (done, (id, url)) in rows.into_iter().enumerate() {
        progress.at(done, total);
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
fn step_v3(tx: &Transaction, progress: &mut Reporter) -> Result<(), StoreError> {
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
    let total = rows.len();
    for (done, (id, title, text)) in rows.into_iter().enumerate() {
        progress.at(done, total);
        tx.execute(
            "INSERT INTO passages_fts (rowid, title, text) VALUES (?1, ?2, ?3)",
            rusqlite::params![id, segment_for_index(&title), segment_for_index(&text)],
        )?;
    }
    Ok(())
}

fn step_v4(tx: &Transaction, _: &mut Reporter) -> Result<(), StoreError> {
    Ok(tx.execute_batch(V4)?)
}

fn step_v5(tx: &Transaction, _: &mut Reporter) -> Result<(), StoreError> {
    Ok(tx.execute_batch(V5)?)
}

fn step_v6(tx: &Transaction, _: &mut Reporter) -> Result<(), StoreError> {
    Ok(tx.execute_batch(V6)?)
}

/// Creates the link table and backfills it from the documents already stored.
fn step_v7(tx: &Transaction, progress: &mut Reporter) -> Result<(), StoreError> {
    tx.execute_batch(V7)?;
    crate::graph::rebuild_links_progress(tx, &mut |done, total| progress.at(done, total))?;
    Ok(())
}

fn step_v8(tx: &Transaction, _: &mut Reporter) -> Result<(), StoreError> {
    Ok(tx.execute_batch(V8)?)
}

fn step_v9(tx: &Transaction, _: &mut Reporter) -> Result<(), StoreError> {
    Ok(tx.execute_batch(V9)?)
}

fn step_v10(tx: &Transaction, _: &mut Reporter) -> Result<(), StoreError> {
    Ok(tx.execute_batch(V10)?)
}

/// Runs every step up to `max_version`, stopping there (tests build older databases with it).
#[cfg(test)]
pub(crate) fn migrate_to(conn: &mut Connection, max_version: i64) -> Result<(), StoreError> {
    migrate_with(conn, max_version, &mut |_| {})
}

/// Runs every step above `user_version` up to `max_version`, each in its own transaction, and
/// tells `callback` how each is going. The callback runs inside the step's write transaction, so a slow one holds the database lock like a slow step would.
pub(crate) fn migrate_with(
    conn: &mut Connection,
    max_version: i64,
    callback: &mut dyn FnMut(&MigrationProgress),
) -> Result<(), StoreError> {
    for (version, what, step) in STEPS.into_iter().filter(|(v, _, _)| *v <= max_version) {
        let old = user_version(conn).is_ok_and(|v| v < version);
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| upgrading_or(e, old))?;
        // Re-read under the write lock so a concurrent opener does not repeat the step.
        let current: i64 = tx.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if current >= version {
            continue;
        }
        let mut reporter = Reporter {
            callback: &mut *callback,
            version,
            what,
            last: None,
        };
        reporter.at(0, 1);
        step(&tx, &mut reporter)?;
        reporter.at(1, 1);
        tx.pragma_update(None, "user_version", version)?;
        tx.commit()?;
    }
    Ok(())
}

fn user_version(conn: &Connection) -> rusqlite::Result<i64> {
    conn.query_row("PRAGMA user_version", [], |row| row.get(0))
}

/// Another process holds the write lock. If this database is still old, it is most likely
/// running a long step, which deserves a clearer message than "database is locked".
fn upgrading_or(error: rusqlite::Error, old: bool) -> StoreError {
    let busy = matches!(&error, rusqlite::Error::SqliteFailure(e, _)
        if e.code == rusqlite::ErrorCode::DatabaseBusy);
    if busy && old {
        StoreError::Upgrading
    } else {
        error.into()
    }
}

/// Maps an error from opening a connection to [`StoreError::Upgrading`] when the database is
/// locked and still older than this build.
pub(crate) fn upgrading_if_old(conn: &Connection, error: rusqlite::Error) -> StoreError {
    upgrading_or(error, user_version(conn).is_ok_and(|v| v < LATEST))
}
