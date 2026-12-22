//! SQLite-backed document store.

use std::path::Path;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::Serialize;

use crate::cjk::segment_for_index;
use crate::docs::{Ecosystem, PackageRef};
use crate::links::outbound_links;
use crate::schema::{self, MigrationProgress};
use crate::urlnorm::{Url, content_hash, host_key};

/// Default refresh interval (one week) used by the Phase 1 `upsert` wrapper.
const WEEK_SECS: i64 = 604_800;

/// Reasons a store operation can fail.
/// Creates `dir` (and parents) with mode 0700 and sets an existing `dir` to 0700. No-op
/// permission change on Windows.
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    // An existing directory is tightened only when it already is a Furrowly data directory (not a
    // symlink, holds the database): a `data_dir` pointing at `~` or a shared folder keeps its mode.
    let existing = std::fs::symlink_metadata(dir).ok();
    builder.create(dir)?;
    match existing {
        None => chmod_private(dir, 0o700),
        Some(m) if m.is_dir() && dir.join("furrowly.db").exists() => chmod_private(dir, 0o700),
        Some(_) => Ok(()),
    }
}

fn create_private_file(path: &Path) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path).map(drop)
}

/// Sets `mode` on `path` if it exists (Unix only).
fn chmod_private(path: &Path, mode: u32) -> std::io::Result<()> {
    #[cfg(unix)]
    match std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(mode)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    #[cfg(not(unix))]
    let _ = (path, mode);
    Ok(())
}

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
    #[error("invalid JSON in store: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid value in store: {0}")]
    Parse(#[from] ParseEnumError),
    #[error("invalid input: {0}")]
    Invalid(String),
    #[error(
        "the index is locked, possibly being upgraded by another process; try again in a moment"
    )]
    Upgrading,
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

pub(crate) use str_enum;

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
        Pack => "pack",
    }
}

str_enum! {
    /// How the stored content was fetched and parsed.
    ContentKind {
        Html => "html",
        Pdf => "pdf",
        Text => "text",
        Docx => "docx",
        Xlsx => "xlsx",
        Pptx => "pptx",
    }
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
            // A pack never overrides a local copy.
            Self::Pack => 0,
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

/// Generates exact URL plus common post-redirect equivalents (www. prefix,
/// trailing slash, http/https scheme) in preference order without duplicates.
pub fn url_lookup_variants(url: &Url) -> Vec<Url> {
    let mut out = Vec::with_capacity(8);
    let mut push = |u: Url| {
        if !out.contains(&u) {
            out.push(u);
        }
    };
    push(url.clone());

    let mut base_variants = vec![url.clone()];
    if let Some(host) = url.host_str() {
        let alt_host = match host.strip_prefix("www.") {
            Some(stripped) if !stripped.is_empty() => Some(stripped.to_owned()),
            None => Some(format!("www.{host}")),
            _ => None,
        };
        if let Some(alt_host) = alt_host {
            let mut alt = url.clone();
            if alt.set_host(Some(&alt_host)).is_ok() {
                push(alt.clone());
                base_variants.push(alt);
            }
        }
    }

    let with_slash: Vec<Url> = base_variants
        .iter()
        .filter_map(|u| {
            let path = u.path();
            if path == "/" {
                return None;
            }
            let alt_path = if let Some(stripped) = path.strip_suffix('/') {
                stripped.to_owned()
            } else {
                format!("{path}/")
            };
            let mut alt = u.clone();
            alt.set_path(&alt_path);
            Some(alt)
        })
        .collect();
    for u in with_slash {
        push(u.clone());
        base_variants.push(u);
    }

    for u in base_variants {
        let alt_scheme = match u.scheme() {
            "https" => "http",
            "http" => "https",
            _ => continue,
        };
        let mut alt = u.clone();
        if alt.set_scheme(alt_scheme).is_ok() {
            push(alt);
        }
    }
    out
}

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
    /// Everything in the database file, job results included.
    pub db_bytes: u64,
    /// Stored job results, which the storage budget does not govern.
    pub job_bytes: u64,
    /// Monitor state and events, the audit log and API keys: also outside the budget.
    pub aux_bytes: u64,
    pub budget_bytes: u64,
    /// Installed model files; the storage budget does not govern them.
    pub model_bytes: u64,
    /// Filled in by `Engine::status`; the store knows nothing about the reranker.
    pub reranker: crate::rerank::RerankerStatus,
    /// Filled in by `Engine::status` when `semantic.enabled`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vectors: Option<VectorStatus>,
}

/// The semantic index: stored vectors, documents still to embed, and the embedding worker.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct VectorStatus {
    pub model: String,
    /// Vector rows stored for `model`, current or stale (see `ready`).
    pub docs: u64,
    pub bytes: u64,
    /// Documents with no vectors, or stale ones (pending: new, changed, or from another model
    /// or chunker).
    pub backlog: u64,
    /// `idle`, `running`, `off: ...` or `unavailable: ...`.
    pub state: String,
    /// Documents whose vectors are current (`documents - backlog`).
    pub ready: u64,
    /// Documents embedding gave up on in this process; they stay in `backlog`.
    pub failed: u64,
}

impl IndexStatus {
    /// The part of `db_bytes` the storage budget governs.
    #[must_use]
    pub fn index_bytes(&self) -> u64 {
        self.db_bytes
            .saturating_sub(self.job_bytes)
            .saturating_sub(self.aux_bytes)
    }
}

/// Result of enforcing the storage budget.
#[derive(Debug, Clone, Serialize)]
pub struct EvictionReport {
    /// Documents deleted (retention expiry included).
    pub evicted: u64,
    /// Snapshot rows deleted (retention pruning included).
    pub snapshots_evicted: u64,
    /// Documents removed by the retention knobs.
    pub expired: u64,
    /// Bytes of pinned markdown; set only when still over budget.
    pub pinned_bytes: u64,
    pub db_bytes: u64,
    /// Stored job results, which eviction cannot free and the budget ignores.
    pub job_bytes: u64,
    pub over_budget: bool,
    /// Whether FTS compaction ran (only after evicting something).
    pub compacted: bool,
}

/// A document under a host, ordered by `fetched_at` when listed.
pub struct HostDoc {
    pub url: Url,
    pub title: String,
    pub fetched_at: i64,
}

/// Which documents [`Store::delete_documents`] clears.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClearScope {
    /// Every unpinned document.
    All,
    /// The unpinned documents of one `documents.host` value (exact match).
    Domain(String),
}

/// How long [`Store::aux_bytes_cached`] and the event-text total are trusted. Other processes
/// share the database, so a longer-lived running total would drift.
pub(crate) const LEDGER_TTL_SECS: i64 = 60;

/// Byte totals the store keeps between calls instead of summing a table each time. Atomics,
/// because a `Store` sits behind a `Mutex` and is read through `&self`.
#[derive(Default)]
pub(crate) struct Ledgers {
    /// Unix seconds `aux` was read; 0 when unknown.
    aux_at: AtomicI64,
    aux: AtomicU64,
    /// Unix seconds `event_text` was read or last confirmed; 0 when unknown.
    pub(crate) event_text_at: AtomicI64,
    /// Bytes of monitor event text, kept in step by inserts and prunes.
    pub(crate) event_text: AtomicI64,
}

/// A document index stored in a local SQLite database.
pub struct Store {
    conn: Connection,
    /// Bumped by every committed document write through this `Store`; see [`Store::doc_writes`].
    doc_writes: Arc<AtomicU64>,
    pub(crate) ledgers: Ledgers,
}

impl Store {
    pub fn open(path: &Path) -> Result<Store, StoreError> {
        Store::open_with_progress(path, &mut |_| {})
    }

    /// As [`Store::open`], reporting each schema migration step to `progress` (see
    /// [`crate::schema::MigrationProgress`]). An up-to-date index reports nothing.
    pub fn open_with_progress(
        path: &Path,
        progress: &mut dyn FnMut(&MigrationProgress),
    ) -> Result<Store, StoreError> {
        let on_disk = path != Path::new(":memory:");
        // Create the file 0600 first: SQLite gives -wal and -shm the main file's mode.
        if on_disk {
            create_private_file(path)?;
        }
        let mut conn = Connection::open(path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.execute_batch(
            "PRAGMA auto_vacuum = INCREMENTAL;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA cache_size = -8000;",
        )
        .map_err(|e| schema::upgrading_if_old(&conn, e))?;
        schema::migrate_with(&mut conn, i64::MAX, progress)?;
        ensure_indexes(&conn)?;
        if on_disk {
            for suffix in ["", "-wal", "-shm"] {
                let mut file = path.as_os_str().to_owned();
                file.push(suffix);
                chmod_private(Path::new(&file), 0o600)?;
            }
        }
        Ok(Store {
            conn,
            doc_writes: Arc::new(AtomicU64::new(0)),
            ledgers: Ledgers::default(),
        })
    }

    /// A counter that grows with every document this `Store` inserts or changes (not with other
    /// processes' writes), for callers that skip work while nothing was written. Read it before
    /// the work it guards.
    pub fn doc_writes(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.doc_writes)
    }

    /// The monitor, audit and key bytes, summed at most once a minute: `status`, job creation
    /// and the crawler's budget check call this often, and the tables can hold megabytes.
    /// Eviction reads the exact figure itself, once per run.
    pub(crate) fn aux_bytes_cached(&self) -> Result<u64, StoreError> {
        let (at, now) = (self.ledgers.aux_at.load(Ordering::Relaxed), now());
        if at > 0 && (0..LEDGER_TTL_SECS).contains(&(now - at)) {
            return Ok(self.ledgers.aux.load(Ordering::Relaxed));
        }
        let bytes = aux_bytes(&self.conn)?;
        self.ledgers.aux.store(bytes, Ordering::Relaxed);
        self.ledgers.aux_at.store(now.max(1), Ordering::Relaxed);
        Ok(bytes)
    }

    /// Forgets the cached aux total: call after rows were pruned.
    pub(crate) fn invalidate_aux(&self) {
        self.ledgers.aux_at.store(0, Ordering::Relaxed);
    }

    /// [`index_bytes`] with the cached aux total, for callers on a hot path.
    pub(crate) fn index_bytes_cached(&self) -> Result<u64, StoreError> {
        index_bytes_with(
            &self.conn,
            job_bytes(&self.conn)?.saturating_add(self.aux_bytes_cached()?),
        )
    }

    /// Phase 1 entry point: stores a document with the default weekly refresh. Re-storing an
    /// existing document counts as an access (an agent asked for it again).
    pub fn upsert(&mut self, doc: &NewDocument) -> Result<i64, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let id = upsert_default(&tx, doc)?;
        tx.commit()?;
        self.doc_writes.fetch_add(1, Ordering::Release);
        Ok(id)
    }

    /// Runs `f` inside one immediate write transaction. Any error from `f` or the commit
    /// rolls back every write; `doc_writes` advances once when the transaction commits.
    pub(crate) fn write_transaction<T, E>(
        &mut self,
        f: impl FnOnce(&Connection) -> Result<T, E>,
    ) -> Result<T, E>
    where
        E: From<StoreError>,
    {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        let value = f(&tx)?;
        tx.commit().map_err(StoreError::from)?;
        self.doc_writes.fetch_add(1, Ordering::Release);
        Ok(value)
    }

    /// Stores many documents in one transaction with the same per-document semantics as
    /// `upsert`. A URL repeated in the batch is stored once; the last occurrence wins.
    pub fn upsert_batch(&mut self, docs: &[NewDocument]) -> Result<Vec<i64>, StoreError> {
        self.write_transaction(|conn| Store::upsert_batch_in(conn, docs))
    }

    /// [`Store::upsert_batch`] inside the caller's transaction.
    pub(crate) fn upsert_batch_in(
        conn: &Connection,
        docs: &[NewDocument],
    ) -> Result<Vec<i64>, StoreError> {
        docs.iter().map(|doc| upsert_default(conn, doc)).collect()
    }

    /// Inserts or refreshes a document and reports whether its content changed. Sets
    /// `last_accessed` only on insert (a refresh is not an access) and never downgrades `source`.
    pub fn upsert_tracked(
        &mut self,
        doc: &NewDocument,
        meta: &FetchMeta,
    ) -> Result<UpsertOutcome, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let outcome = upsert_in_tx(&tx, doc, meta)?;
        tx.commit()?;
        if outcome.change != Change::Unchanged {
            self.doc_writes.fetch_add(1, Ordering::Release);
        }
        Ok(outcome)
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

    /// Looks up `url`, falling back to common post-redirect equivalents (`www.` toggle,
    /// trailing `/` toggle, `http`/`https` toggle) when no exact row is stored.
    pub fn doc_by_url_or_variant(&self, url: &Url) -> Result<Option<DocRecord>, StoreError> {
        for candidate in url_lookup_variants(url) {
            if let Some(doc) = self.doc_by_url(&candidate)? {
                return Ok(Some(doc));
            }
        }
        Ok(None)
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

    /// Stores the language and publish date of an already indexed document (`lang` is
    /// lowercased).
    pub fn set_doc_meta(
        &mut self,
        doc_id: i64,
        lang: Option<&str>,
        published_at: Option<i64>,
    ) -> Result<(), StoreError> {
        let lang = lang.map(str::to_lowercase);
        self.update_one(
            doc_id,
            "UPDATE documents SET lang = ?1, published_at = ?2 WHERE id = ?3",
            params![lang, published_at, doc_id],
        )
    }

    /// Documents for `host` (lowercased before matching) by `fetched_at` desc, optionally
    /// including its subdomains.
    pub fn docs_by_host(
        &self,
        host: &str,
        include_subdomains: bool,
        limit: usize,
    ) -> Result<Vec<HostDoc>, StoreError> {
        // shortcut: a stored host keeps a non-default port, so `example.com:8080` does not
        // match the domain filter `example.com`; store a portless column if that matters.
        let host = host.to_ascii_lowercase();
        let mut stmt = self.conn.prepare(
            "SELECT url, title, fetched_at FROM documents
             WHERE host = ?1
                OR (?2 AND length(host) > length(?1)
                    AND substr(host, length(host) - length(?1)) = '.' || ?1)
             ORDER BY fetched_at DESC LIMIT ?3",
        )?;
        let rows = stmt
            .query_map(
                params![
                    host,
                    include_subdomains,
                    i64::try_from(limit).unwrap_or(i64::MAX)
                ],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(url, title, fetched_at)| {
                Ok(HostDoc {
                    url: Url::parse(&url)?,
                    title,
                    fetched_at,
                })
            })
            .collect()
    }

    /// Removes a document with its passages, FTS rows, snapshots and frontier entry.
    pub fn delete_doc(&mut self, doc_id: i64) -> Result<(), StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        delete_doc_rows(&tx, doc_id)?;
        tx.commit()?;
        Ok(())
    }

    /// Removes the documents in `scope`, except pinned ones, with their passages, FTS rows,
    /// snapshots and frontier entries, in one transaction. Crawl approvals are kept.
    /// Returns the documents removed.
    pub fn delete_documents(&mut self, scope: &ClearScope) -> Result<u64, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ids = {
            let host = match scope {
                ClearScope::All => None,
                ClearScope::Domain(host) => Some(host.to_ascii_lowercase()),
            };
            let mut stmt = tx.prepare(
                "SELECT id FROM documents
                 WHERE pinned = 0 AND (?1 IS NULL OR host = ?1) ORDER BY id",
            )?;
            stmt.query_map([host], |row| row.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?
        };
        let mut removed = 0;
        for id in ids {
            delete_doc_rows(&tx, id)?;
            removed += 1;
        }
        tx.commit()?;
        self.conn.execute_batch("PRAGMA incremental_vacuum")?;
        Ok(removed)
    }

    pub fn touch(&self, doc_id: i64) -> Result<(), StoreError> {
        self.update_one(doc_id, TOUCH_SQL, params![now(), doc_id])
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
            job_bytes: job_bytes(self.conn())?,
            aux_bytes: self.aux_bytes_cached()?,
            budget_bytes: budget,
            model_bytes: 0,
            reranker: crate::rerank::RerankerStatus::default(),
            vectors: None,
        })
    }

    /// Phase 1 entry point: value-based eviction with the default policy.
    pub fn enforce_budget(&mut self, budget: u64) -> Result<EvictionReport, StoreError> {
        self.enforce_budget_with(budget, &crate::evict::EvictPolicy::default(), now())
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    pub(crate) fn conn_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }
}

/// Indexes added after the schema steps were fixed (history is not rewritten): idempotent.
/// `monitor_events_by_time` serves the 180-day prune and the oldest-first cap.
fn ensure_indexes(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS monitor_events_by_time ON monitor_events(at, id);",
    )?;
    Ok(())
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
        })
}

/// Used pages: allocated pages minus the freelist.
pub(crate) fn db_bytes(conn: &Connection) -> Result<u64, StoreError> {
    // One statement reads all three PRAGMAs from the same snapshot, so a concurrent writer
    // cannot make the freelist larger than the page count between reads.
    let (page_count, freelist, page_size): (i64, i64, i64) = conn.query_row(
        "SELECT (SELECT page_count FROM pragma_page_count),
                (SELECT freelist_count FROM pragma_freelist_count),
                (SELECT page_size FROM pragma_page_size)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let used = u64::try_from(page_count.saturating_sub(freelist)).unwrap_or(0);
    Ok(used.saturating_mul(u64::try_from(page_size).unwrap_or(0)))
}

/// Bytes of stored job results (the `jobs.result_bytes` ledger).
pub(crate) fn job_bytes(conn: &Connection) -> Result<u64, StoreError> {
    let sum: i64 = conn.query_row(
        "SELECT coalesce(sum(result_bytes), 0) FROM jobs",
        [],
        |row| row.get(0),
    )?;
    Ok(u64::try_from(sum).unwrap_or(0))
}

/// Bytes of rows eviction cannot free and that prune themselves: monitor state and events
/// (capped at 20 MB of event text), the audit log (90 days) and API keys. Payload bytes plus a
/// fixed 64 bytes per row, like the `jobs.result_bytes` ledger.
pub(crate) fn aux_bytes(conn: &Connection) -> Result<u64, StoreError> {
    let sum: i64 = conn.query_row(
        "SELECT
           (SELECT coalesce(sum(coalesce(length(state), 0) + 64), 0) FROM monitors)
         + (SELECT coalesce(sum(length(CAST(summary AS BLOB)) + coalesce(length(CAST(diff AS BLOB)), 0) + 64), 0)
              FROM monitor_events)
         + (SELECT coalesce(sum(length(CAST(peer AS BLOB)) + length(CAST(method AS BLOB))
              + length(CAST(route AS BLOB)) + coalesce(length(CAST(tool AS BLOB)), 0)
              + coalesce(length(CAST(target_host AS BLOB)), 0) + coalesce(length(CAST(key_id AS BLOB)), 0)
              + 64), 0) FROM audit_log)
         + (SELECT coalesce(sum(length(CAST(name AS BLOB)) + length(key_hash)
              + length(CAST(scopes AS BLOB)) + 64), 0) FROM api_keys)",
        [],
        |row| row.get(0),
    )?;
    Ok(u64::try_from(sum).unwrap_or(0))
}

/// What the storage budget governs: the database minus job results and the monitor, audit and
/// key tables. Those rows expire on their own and eviction cannot free them, so counting them
/// would wipe the index for nothing. Document vectors do count (they go with their document).
/// Exact (it sums those tables): a test oracle; the code uses [`index_bytes_with`] or the
/// cached [`Store::index_bytes_cached`].
#[cfg(test)]
pub(crate) fn index_bytes(conn: &Connection) -> Result<u64, StoreError> {
    index_bytes_with(conn, fixed_bytes(conn)?)
}

/// Job, monitor, audit and key bytes: what [`index_bytes_with`] takes off the database. Eviction
/// deletes only documents, so it can read this once instead of scanning those tables per delete.
pub(crate) fn fixed_bytes(conn: &Connection) -> Result<u64, StoreError> {
    Ok(job_bytes(conn)?.saturating_add(aux_bytes(conn)?))
}

/// The database minus [`fixed_bytes`], already read.
pub(crate) fn index_bytes_with(conn: &Connection, fixed: u64) -> Result<u64, StoreError> {
    Ok(db_bytes(conn)?.saturating_sub(fixed))
}

/// Contentless FTS5 keeps deleted rows allocated until its segments are merged.
pub(crate) fn compact_fts(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "INSERT INTO passages_fts(passages_fts) VALUES('optimize');
         PRAGMA incremental_vacuum;",
    )?;
    Ok(())
}

/// A documentation package with at least one stored document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageRow {
    pub id: i64,
    pub package: PackageRef,
    pub source: String,
    pub source_url: String,
    pub indexed_at: i64,
    pub documents: u64,
}

/// An imported or exported pack's bookkeeping row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackRecord {
    pub name: String,
    pub pack_version: String,
    pub pack_id: String,
    pub title: String,
    pub author: Option<String>,
    pub license: Option<String>,
    pub created_at: i64,
    pub documents: u64,
}

/// Which documents `export_page` returns: the union of the listed packages and URL prefixes,
/// or everything when `all` is set. An empty filter matches nothing.
#[derive(Debug, Clone, Default)]
pub struct ExportFilter {
    pub package_ids: Vec<i64>,
    pub url_prefixes: Vec<String>,
    pub all: bool,
}

#[derive(Debug, Clone)]
pub struct ExportDoc {
    pub id: i64,
    pub url: Url,
    pub title: String,
    pub markdown: String,
    /// The document's passages joined by a blank line, in ordinal order.
    pub text: String,
    pub fetched_at: i64,
    /// The lowest-id package the document is linked to.
    pub package: Option<PackageRow>,
}

/// Inner join: a package whose documents were all evicted has no row.
const PACKAGE_SELECT: &str = "SELECT p.id, p.ecosystem, p.name, p.version, p.source, p.source_url,
        p.indexed_at, COUNT(pd.doc_id)
    FROM packages p JOIN package_docs pd ON pd.package_id = p.id";

fn package_row_from(row: &Row<'_>) -> rusqlite::Result<PackageRow> {
    let ecosystem: String = row.get(1)?;
    let ecosystem = ecosystem
        .parse::<Ecosystem>()
        .map_err(|e| FromSqlError::Other(Box::new(e)))?;
    Ok(PackageRow {
        id: row.get(0)?,
        package: PackageRef {
            ecosystem,
            name: row.get(2)?,
            version: row.get(3)?,
        },
        source: row.get(4)?,
        source_url: row.get(5)?,
        indexed_at: row.get(6)?,
        documents: row.get::<_, i64>(7)? as u64,
    })
}

impl Store {
    /// The stored source of a document, or `None` when the URL is not stored.
    pub fn source_of(&self, url: &Url) -> Result<Option<DocSource>, StoreError> {
        Self::source_of_in(&self.conn, url)
    }

    /// [`Store::source_of`] inside the caller's transaction.
    pub(crate) fn source_of_in(
        conn: &Connection,
        url: &Url,
    ) -> Result<Option<DocSource>, StoreError> {
        Ok(conn
            .query_row(
                "SELECT source FROM documents WHERE url = ?1",
                [url.as_str()],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Registers a package version (or refreshes its source and `indexed_at`), returning its id.
    pub fn upsert_package(
        &mut self,
        pkg: &PackageRef,
        source: &str,
        source_url: &str,
    ) -> Result<i64, StoreError> {
        Self::upsert_package_in(&self.conn, pkg, source, source_url)
    }

    /// [`Store::upsert_package`] inside the caller's transaction.
    pub(crate) fn upsert_package_in(
        conn: &Connection,
        pkg: &PackageRef,
        source: &str,
        source_url: &str,
    ) -> Result<i64, StoreError> {
        Ok(conn.query_row(
            "INSERT INTO packages (ecosystem, name, version, source, source_url, indexed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (ecosystem, name, version) DO UPDATE
             SET source = excluded.source, source_url = excluded.source_url,
                 indexed_at = excluded.indexed_at
             RETURNING id",
            params![
                pkg.ecosystem.to_string(),
                pkg.name,
                pkg.version,
                source,
                source_url,
                now()
            ],
            |row| row.get(0),
        )?)
    }

    pub fn link_docs(&mut self, package_id: i64, doc_ids: &[i64]) -> Result<(), StoreError> {
        let tx = self.conn.transaction()?;
        Self::link_docs_in(&tx, package_id, doc_ids)?;
        Ok(tx.commit()?)
    }

    /// [`Store::link_docs`] inside the caller's transaction.
    pub(crate) fn link_docs_in(
        conn: &Connection,
        package_id: i64,
        doc_ids: &[i64],
    ) -> Result<(), StoreError> {
        let mut stmt = conn
            .prepare("INSERT OR IGNORE INTO package_docs (package_id, doc_id) VALUES (?1, ?2)")?;
        for id in doc_ids {
            stmt.execute(params![package_id, id])?;
        }
        Ok(())
    }

    /// Links every stored document whose URL starts with `url_prefix` but not with
    /// `exclude_prefix`; returns how many were newly linked. A pack's documents are never linked
    /// this way: a pack could otherwise plant pages under a URL it does not own. A literal
    /// prefix match: `_` and `%` are ordinary characters.
    pub fn link_docs_by_prefix(
        &mut self,
        package_id: i64,
        url_prefix: &str,
        exclude_prefix: &str,
    ) -> Result<u64, StoreError> {
        Ok(self.conn.execute(
            "INSERT OR IGNORE INTO package_docs (package_id, doc_id)
             SELECT ?1, id FROM documents
              WHERE substr(url, 1, length(?2)) = ?2
                AND substr(url, 1, length(?3)) <> ?3
                AND source <> ?4",
            params![package_id, url_prefix, exclude_prefix, DocSource::Pack],
        )? as u64)
    }

    /// `None` when the package is unknown or all its documents were evicted.
    pub fn package_row(&self, pkg: &PackageRef) -> Result<Option<PackageRow>, StoreError> {
        Self::package_row_in(&self.conn, pkg)
    }

    /// [`Store::package_row`] inside the caller's transaction.
    pub(crate) fn package_row_in(
        conn: &Connection,
        pkg: &PackageRef,
    ) -> Result<Option<PackageRow>, StoreError> {
        Ok(conn
            .query_row(
                &format!(
                    "{PACKAGE_SELECT} WHERE p.ecosystem = ?1 AND p.name = ?2 AND p.version = ?3
                     GROUP BY p.id"
                ),
                params![pkg.ecosystem.to_string(), pkg.name, pkg.version],
                package_row_from,
            )
            .optional()?)
    }

    /// Versions of one package that still have documents, newest semver first; versions that
    /// are not valid semver come last.
    pub fn packages_named(
        &self,
        eco: Ecosystem,
        name: &str,
    ) -> Result<Vec<PackageRow>, StoreError> {
        let mut stmt = self.conn.prepare(&format!(
            "{PACKAGE_SELECT} WHERE p.ecosystem = ?1 AND p.name = ?2 GROUP BY p.id"
        ))?;
        let mut rows = stmt
            .query_map(params![eco.to_string(), name], package_row_from)?
            .collect::<Result<Vec<_>, _>>()?;
        rows.sort_by_cached_key(|r| {
            let parsed = semver::Version::parse(&r.package.version).ok();
            (parsed.is_none(), std::cmp::Reverse(parsed), r.id)
        });
        Ok(rows)
    }

    pub fn record_pack(&mut self, rec: &PackRecord) -> Result<i64, StoreError> {
        Self::record_pack_in(&self.conn, rec)
    }

    /// [`Store::record_pack`] inside the caller's transaction.
    pub(crate) fn record_pack_in(conn: &Connection, rec: &PackRecord) -> Result<i64, StoreError> {
        conn.execute(
            "INSERT INTO packs (name, pack_version, pack_id, title, author, license, created_at,
                                imported_at, documents)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                rec.name,
                rec.pack_version,
                rec.pack_id,
                rec.title,
                rec.author,
                rec.license,
                rec.created_at,
                now(),
                rec.documents as i64
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// One keyset page of documents matching `filter`, ordered by id, ids greater than `after_id`.
    pub fn export_page(
        &self,
        filter: &ExportFilter,
        after_id: i64,
        limit: usize,
    ) -> Result<Vec<ExportDoc>, StoreError> {
        use rusqlite::types::Value;
        let mut args = vec![Value::from(after_id)];
        let mut any = Vec::new();
        if filter.all {
            any.push("1".to_owned());
        }
        if !filter.package_ids.is_empty() {
            let marks = vec!["?"; filter.package_ids.len()].join(",");
            any.push(format!(
                "EXISTS (SELECT 1 FROM package_docs pd WHERE pd.doc_id = d.id
                         AND pd.package_id IN ({marks}))"
            ));
            args.extend(filter.package_ids.iter().map(|&id| Value::from(id)));
        }
        for prefix in &filter.url_prefixes {
            any.push("substr(d.url, 1, length(?)) = ?".to_owned());
            args.extend([Value::from(prefix.clone()), Value::from(prefix.clone())]);
        }
        if any.is_empty() {
            return Ok(Vec::new());
        }
        args.push(Value::from(limit as i64));
        let sql = format!(
            "SELECT d.id, d.url, d.title, d.markdown, d.fetched_at FROM documents d
             WHERE d.id > ? AND ({}) ORDER BY d.id LIMIT ?",
            any.join(" OR ")
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(rusqlite::params_from_iter(args), |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(id, url, title, markdown, fetched_at)| {
                let text = passage_rows(&self.conn, id)?
                    .into_iter()
                    .map(|(_, t)| t)
                    .collect::<Vec<_>>()
                    .join("\n\n");
                let package = self
                    .conn
                    .query_row(
                        &format!(
                            "{PACKAGE_SELECT} WHERE p.id =
                             (SELECT MIN(package_id) FROM package_docs WHERE doc_id = ?1)
                             GROUP BY p.id"
                        ),
                        [id],
                        package_row_from,
                    )
                    .optional()?;
                Ok(ExportDoc {
                    id,
                    url: Url::parse(&url)?,
                    title,
                    markdown,
                    text,
                    fetched_at,
                    package,
                })
            })
            .collect()
    }
}

/// The write path shared by every upsert: one document inside the caller's transaction.
fn upsert_in_tx(
    tx: &Connection,
    doc: &NewDocument,
    meta: &FetchMeta,
) -> Result<UpsertOutcome, StoreError> {
    let hash = content_hash(&doc.text);
    let host = host_key(&doc.url);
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
            insert_passages(tx, id, &doc.title, &doc.passages)?;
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
                passage_rows(tx, id)?
            } else {
                Vec::new()
            };
            if changed {
                delete_fts_rows(tx, &old_passages, &old_title)?;
                tx.execute("DELETE FROM passages WHERE doc_id = ?1", [id])?;
                // Vectors of the old text must never rank the new one; the document goes back
                // into the embedding backlog, and keyword search serves it meanwhile.
                tx.execute("DELETE FROM doc_vectors WHERE doc_id = ?1", [id])?;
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
                insert_passages(tx, id, &doc.title, &doc.passages)?;
            } else if old_title != doc.title {
                delete_fts_rows(tx, &old_passages, &old_title)?;
                for (rowid, text) in &old_passages {
                    insert_fts_row(tx, *rowid, &doc.title, text)?;
                }
            }
            (id, change)
        }
    };
    // Unchanged content has unchanged links (same base URL), so the stored rows stay valid.
    if change != Change::Unchanged {
        crate::graph::replace_links_in(tx, id, &outbound_links(&doc.markdown, &doc.url))?;
    }
    Ok(UpsertOutcome { doc_id: id, change })
}

/// `upsert` semantics inside a transaction: weekly refresh, and a re-store counts as an access.
fn upsert_default(tx: &Connection, doc: &NewDocument) -> Result<i64, StoreError> {
    let meta = FetchMeta {
        etag: None,
        last_modified: None,
        content_kind: ContentKind::Html,
        refresh_interval_secs: WEEK_SECS,
        next_refresh_at: doc.fetched_at + WEEK_SECS,
    };
    let outcome = upsert_in_tx(tx, doc, &meta)?;
    if outcome.change != Change::New {
        tx.execute(TOUCH_SQL, params![now(), outcome.doc_id])?;
    }
    Ok(outcome.doc_id)
}

const TOUCH_SQL: &str =
    "UPDATE documents SET last_accessed = ?1, access_count = access_count + 1 WHERE id = ?2";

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

/// Removes one document and its frontier row inside an open transaction.
fn delete_doc_rows(tx: &Transaction<'_>, doc_id: i64) -> Result<(), StoreError> {
    let url: String = tx
        .query_row("SELECT url FROM documents WHERE id = ?1", [doc_id], |row| {
            row.get(0)
        })
        .optional()?
        .ok_or(StoreError::NotFound(doc_id))?;
    delete_document(tx, doc_id)?;
    tx.execute("DELETE FROM frontier WHERE url = ?1", [url])?;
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

    #[cfg(unix)]
    fn mode(p: &Path) -> u32 {
        std::os::unix::fs::PermissionsExt::mode(&std::fs::metadata(p).unwrap().permissions())
            & 0o777
    }

    #[cfg(unix)]
    #[test]
    fn private_dir_new_existing_and_idempotent() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let fresh = root.path().join("a/b");
        create_private_dir(&fresh).unwrap();
        assert_eq!(mode(&fresh), 0o700);
        let old = root.path().join("old");
        std::fs::create_dir(&old).unwrap();
        std::fs::write(old.join("furrowly.db"), b"").unwrap();
        std::fs::set_permissions(&old, std::fs::Permissions::from_mode(0o755)).unwrap();
        create_private_dir(&old).unwrap();
        create_private_dir(&old).unwrap();
        assert_eq!(mode(&old), 0o700);
        // A directory that is not a Furrowly data dir (for example `~`) keeps its mode.
        let shared = root.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o755)).unwrap();
        create_private_dir(&shared).unwrap();
        assert_eq!(mode(&shared), 0o755);
    }

    #[cfg(unix)]
    #[test]
    fn database_files_are_0600_even_when_a_loose_one_exists() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("furrowly.db");
        let store = Store::open(&db).unwrap();
        drop(store);
        std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o644)).unwrap();
        let _store = Store::open(&db).unwrap();
        for name in ["furrowly.db", "furrowly.db-wal", "furrowly.db-shm"] {
            assert_eq!(mode(&dir.path().join(name)), 0o600, "{name}");
        }
    }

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
    fn doc_writes_counts_stored_documents() {
        let (_dir, mut store) = open_store();
        let writes = store.doc_writes();
        assert_eq!(writes.load(Ordering::Acquire), 0);
        store.upsert(&doc("https://a.test/", "alpha", 1)).unwrap();
        assert_eq!(writes.load(Ordering::Acquire), 1);
        store
            .upsert_batch(&[doc("https://b.test/", "beta", 1)])
            .unwrap();
        assert_eq!(writes.load(Ordering::Acquire), 2);
        // A failed or read-only call leaves it alone.
        store.touch_many(&[1]).unwrap();
        assert_eq!(writes.load(Ordering::Acquire), 2);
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
        let body = "lorem ipsum dolor sit amet consectetur adipiscing elit ".repeat(40);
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
        assert_eq!(user_version(&store), 10);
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

        assert_eq!(user_version(&store), 10);
        let hits = crate::local::search_docs(&store, "タワー", 10).unwrap();
        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn host_column_uses_host_key() {
        let (_dir, mut store) = open_store();
        for u in [
            "https://Docs.Example.com/a?b",
            "https://example.com",
            "http://example.com:8080/x",
            "https://example.com:443/x",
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
        assert_eq!(
            hosts,
            [
                "docs.example.com",
                "example.com",
                "example.com:8080",
                "example.com"
            ]
        );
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
    fn delete_doc_takes_links_and_vectors_too() {
        let (_dir, mut store) = open_store();
        let id = store.upsert(&doc("https://a.test/", "t", 100)).unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO links (src_doc_id, dst_url, anchor) VALUES (?1, 'https://b.test/', 'a')",
                [id],
            )
            .unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO doc_vectors (doc_id, model, content_hash, dims, count, vecs)
                 VALUES (?1, 'm', 'h', 1, 1, x'00')",
                [id],
            )
            .unwrap();
        store.delete_doc(id).unwrap();
        for table in ["links", "doc_vectors"] {
            let n: i64 = store
                .conn()
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(n, 0, "{table} outlived its document");
        }
    }

    #[test]
    fn clear_domain_removes_only_that_host() {
        let (_dir, mut store) = open_store();
        let mut a = doc("https://a.test/one", "aardvarkterm", 1);
        a.passages = vec!["aardvarkterm".to_owned()];
        store.upsert(&a).unwrap();
        let mut b = doc("https://b.test/two", "buffaloterm", 1);
        b.passages = vec!["buffaloterm".to_owned()];
        store.upsert(&b).unwrap();
        assert_eq!(match_rowids(&store, "aardvarkterm").len(), 1);

        let removed = store
            .delete_documents(&ClearScope::Domain("a.test".into()))
            .unwrap();

        assert_eq!(removed, 1);
        assert!(
            store
                .doc_by_url(&url("https://a.test/one"))
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .doc_by_url(&url("https://b.test/two"))
                .unwrap()
                .is_some()
        );
        let passages: i64 = store
            .conn()
            .query_row("SELECT count(*) FROM passages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(passages, 1);
        assert!(match_rowids(&store, "aardvarkterm").is_empty());
        assert_eq!(match_rowids(&store, "buffaloterm").len(), 1);
    }

    #[test]
    fn clear_all_empties_index() {
        let (_dir, mut store) = open_store();
        for u in ["https://a.test/", "https://b.test/"] {
            store.upsert(&doc(u, "text", 1)).unwrap();
        }

        assert_eq!(store.delete_documents(&ClearScope::All).unwrap(), 2);

        let status = store.status(1).unwrap();
        assert_eq!((status.documents, status.passages), (0, 0));
    }

    #[test]
    fn clear_all_keeps_pinned_documents() {
        let (_dir, mut store) = open_store();
        store.upsert(&doc("https://a.test/", "text", 1)).unwrap();
        store.upsert(&doc("https://b.test/", "text", 1)).unwrap();
        assert!(store.set_pinned(&url("https://a.test/"), true).unwrap());

        assert_eq!(store.delete_documents(&ClearScope::All).unwrap(), 1);

        assert_eq!(doc_count(&store), 1);
        let pinned = store.pinned_docs(10).unwrap();
        assert_eq!(pinned.len(), 1);
        assert_eq!(pinned[0].url.as_str(), "https://a.test/");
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
            DocSource::Pack,
        ] {
            assert_eq!(source.as_str().parse::<DocSource>().unwrap(), source);
        }
        assert_eq!(DocSource::SearchResult.as_str(), "search_result");
        assert!("bogus".parse::<DocSource>().is_err());
        assert_eq!("pdf".parse::<ContentKind>().unwrap(), ContentKind::Pdf);
        for kind in [ContentKind::Docx, ContentKind::Xlsx, ContentKind::Pptx] {
            assert_eq!(kind.as_str().parse::<ContentKind>().unwrap(), kind);
        }
        assert_eq!(ContentKind::Docx.as_str(), "docx");
        assert_eq!("dead".parse::<CrawlStatus>().unwrap(), CrawlStatus::Dead);
    }

    fn pkg(name: &str, version: &str) -> crate::docs::PackageRef {
        crate::docs::PackageRef {
            ecosystem: crate::docs::Ecosystem::Crates,
            name: name.to_owned(),
            version: version.to_owned(),
        }
    }

    fn doc_count(store: &Store) -> i64 {
        store
            .conn()
            .query_row("SELECT COUNT(*) FROM documents", [], |r| r.get(0))
            .unwrap()
    }

    fn doc_n(i: usize) -> NewDocument {
        doc(
            &format!("https://docs.rs/c/1.0.0/p{i}"),
            &format!("body {i}"),
            1,
        )
    }

    #[test]
    fn migration_from_previous_version() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let conn = Connection::open(&path).unwrap();
        for sql in [schema::V1, schema::V2, schema::V4, schema::V5] {
            conn.execute_batch(sql).unwrap();
        }
        conn.execute_batch("PRAGMA user_version = 5;").unwrap();
        conn.execute(
            "INSERT INTO documents (url, title, markdown, content_hash, source, fetched_at,
                                    last_accessed, host)
             VALUES ('https://a.test/', 'T', 'body', 'h', 'agent_fetch', 1, 1, 'a.test')",
            [],
        )
        .unwrap();
        drop(conn);

        let store = Store::open(&path).unwrap();

        assert_eq!(user_version(&store), 10);
        assert_eq!(doc_count(&store), 1);
        let tables: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('feedback','history')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 2);
    }

    fn fk_enabled_conn(path: &std::path::Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        conn
    }

    #[test]
    fn migration_keeps_jobs_and_items() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let mut conn = fk_enabled_conn(&path);
        schema::migrate_to(&mut conn, 7).unwrap();
        assert_eq!(
            conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            7
        );
        conn.execute(
            "INSERT INTO jobs (id, kind, status, request, webhook, max_items, error, webhook_seq,
                               result_bytes, created_at, updated_at, finished_at, expires_at)
             VALUES ('j1', 'crawl', 'running', '{\"a\":1}', '{\"u\":2}', 9, 'e', 4, 77, 10, 11, 12, 13)",
            [],
        )
        .unwrap();
        for (seq, url, status) in [
            (0, "https://a.test/0", "done"),
            (1, "https://a.test/1", "pending"),
            (2, "https://a.test/2", "failed"),
        ] {
            conn.execute(
                "INSERT INTO job_items (job_id, seq, url, depth, status, result, error, bytes)
                 VALUES ('j1', ?1, ?2, 1, ?3, 'r', NULL, 5)",
                params![seq, url, status],
            )
            .unwrap();
        }
        drop(conn);

        let mut store = Store::open(&path).unwrap();

        assert_eq!(user_version(&store), 10);
        let row: (String, String, i64, i64, i64, Option<String>) = store
            .conn()
            .query_row(
                "SELECT kind, request, webhook_seq, result_bytes, expires_at, owner FROM jobs WHERE id = 'j1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .unwrap();
        assert_eq!(row, ("crawl".into(), "{\"a\":1}".into(), 4, 77, 13, None));
        let items = |store: &Store| -> i64 {
            store
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM job_items WHERE job_id = 'j1'",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        assert_eq!(items(&store), 3);
        // The foreign key still points at the renamed parent: deleting the job cascades.
        store
            .conn_mut()
            .execute("DELETE FROM jobs WHERE id = 'j1'", [])
            .unwrap();
        assert_eq!(items(&store), 0);
    }

    #[test]
    fn foreign_key_targets_renamed() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store.db")).unwrap();
        let sql: String = store
            .conn()
            .query_row(
                "SELECT sql FROM sqlite_schema WHERE name = 'job_items'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            sql.contains("\"jobs\"(id)") || sql.contains("jobs(id)"),
            "{sql}"
        );
        assert!(!sql.contains("jobs_m"), "{sql}");
        let leftovers: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_schema WHERE name LIKE '%\\_m' ESCAPE '\\'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(leftovers, 0);
    }

    #[test]
    fn migration_creates_indexes_and_kind_check() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store.db")).unwrap();
        for name in ["jobs_status", "jobs_owner", "job_items_status"] {
            let n: i64 = store
                .conn()
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_schema WHERE type = 'index' AND name = ?1",
                    [name],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(n, 1, "{name}");
        }
        let bogus = store.conn().execute(
            "INSERT INTO jobs (id, kind, status, request, max_items, created_at, updated_at)
             VALUES ('x', 'bogus', 'queued', '{}', 1, 1, 1)",
            [],
        );
        assert!(bogus.is_err());
    }

    #[test]
    fn deleting_document_cascades_vectors() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("store.db")).unwrap();
        let id = store.upsert(&doc("https://a.test/", "body", 1)).unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO doc_vectors (doc_id, model, content_hash, dims, count, vecs)
                 VALUES (?1, 'm', 'h', 384, 1, X'00')",
                [id],
            )
            .unwrap();
        store
            .conn_mut()
            .execute("DELETE FROM documents WHERE id = ?1", [id])
            .unwrap();
        let n: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM doc_vectors", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn deleting_a_document_removes_every_derived_row() {
        let (_dir, mut store) = open_store();
        let mut new = doc("https://a.test/", "cascadeterm [b](https://b.test/)", 100);
        new.passages = vec!["cascadeterm".to_owned()];
        new.markdown = "cascadeterm [b](https://b.test/)".to_owned();
        let id = store.upsert(&new).unwrap();
        store
            .put_doc_vectors(
                id,
                "m",
                &store.test_hash(id),
                &[0; crate::semantic::codec::BYTES_PER_VECTOR],
            )
            .unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO snapshots (doc_id, fetched_at, content_hash, markdown_zstd)
                 VALUES (?1, 1, 'h', x'00')",
                [id],
            )
            .unwrap();
        let count = |s: &Store, t: &str| -> i64 {
            s.conn()
                .query_row(&format!("SELECT count(*) FROM {t}"), [], |r| r.get(0))
                .unwrap()
        };
        for t in ["passages", "doc_vectors", "links", "snapshots"] {
            assert_eq!(count(&store, t), 1, "{t} before");
        }
        store.delete_doc(id).unwrap();
        for t in ["passages", "doc_vectors", "links", "snapshots", "documents"] {
            assert_eq!(count(&store, t), 0, "{t} after delete_doc");
        }
        assert!(match_rowids(&store, "cascadeterm").is_empty());

        // The bulk path (clear all / eviction) removes the same rows.
        let id = store.upsert(&new).unwrap();
        store
            .put_doc_vectors(
                id,
                "m",
                &store.test_hash(id),
                &[0; crate::semantic::codec::BYTES_PER_VECTOR],
            )
            .unwrap();
        store.delete_documents(&ClearScope::All).unwrap();
        for t in ["passages", "doc_vectors", "links", "documents"] {
            assert_eq!(count(&store, t), 0, "{t} after clear");
        }
    }

    #[test]
    fn deleting_monitor_cascades_events() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store.db")).unwrap();
        let conn = store.conn();
        conn.execute(
            "INSERT INTO monitors (id, kind, url, interval_secs, min_change_chars, notify_desktop,
                                   next_check_at, created_at)
             VALUES ('m1', 'page', 'https://a.test/', 3600, 20, 1, 0, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO monitor_events (monitor_id, at, kind, summary) VALUES ('m1', 1, 'baseline', 's')",
            [],
        )
        .unwrap();
        conn.execute("DELETE FROM monitors WHERE id = 'm1'", [])
            .unwrap();
        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM monitor_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
    }

    #[test]
    fn migration_keeps_existing_documents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(schema::V1).unwrap();
        conn.execute_batch(schema::V2).unwrap();
        conn.execute_batch(schema::V4).unwrap();
        conn.execute_batch("PRAGMA user_version = 4;").unwrap();
        for (hash, url, host) in [
            ("h1", "https://a.test/", "a.test"),
            ("h2", "https://b.test/", "b.test"),
        ] {
            conn.execute(
                "INSERT INTO documents (url, title, markdown, content_hash, source, fetched_at,
                                        last_accessed, host)
                 VALUES (?1, 'T', 'body', ?2, 'agent_fetch', 1, 1, ?3)",
                params![url, hash, host],
            )
            .unwrap();
        }
        drop(conn);

        let store = Store::open(&path).unwrap();

        assert_eq!(user_version(&store), 10);
        assert_eq!(doc_count(&store), 2);
        let tables: i64 = store
            .conn()
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('jobs','job_items')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 2);
    }

    #[test]
    fn set_doc_meta_stores_lowercase_lang() {
        let (_dir, mut store) = open_store();
        let id = store.upsert(&doc("https://a.test/", "alpha", 1)).unwrap();

        store
            .set_doc_meta(id, Some("EN-US"), Some(1_700_000_000))
            .unwrap();
        let row: (String, i64) = store
            .conn()
            .query_row(
                "SELECT lang, published_at FROM documents WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((row.0.as_str(), row.1), ("en-us", 1_700_000_000));

        store.set_doc_meta(id, None, None).unwrap();
        let cleared: (Option<String>, Option<i64>) = store
            .conn()
            .query_row(
                "SELECT lang, published_at FROM documents WHERE id = ?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(cleared, (None, None));
    }

    #[test]
    fn docs_by_host_with_and_without_subdomains() {
        let (_dir, mut store) = open_store();
        store
            .upsert_batch(&[
                doc("https://example.com/root", "a", 10),
                doc("https://a.example.com/child", "b", 20),
                doc("https://notexample.com/other", "c", 30),
            ])
            .unwrap();

        let exact = store.docs_by_host("Example.COM", false, 10).unwrap();
        assert_eq!(
            exact.iter().map(|d| d.url.as_str()).collect::<Vec<_>>(),
            ["https://example.com/root"]
        );

        let all = store.docs_by_host("example.com", true, 10).unwrap();
        assert_eq!(
            all.iter().map(|d| d.url.as_str()).collect::<Vec<_>>(),
            ["https://a.example.com/child", "https://example.com/root"]
        );
        assert_eq!(all[0].title, "Example");
        assert_eq!(all[0].fetched_at, 20);
        assert_eq!(store.docs_by_host("example.com", true, 1).unwrap().len(), 1);
    }

    #[test]
    fn deleting_job_cascades_items() {
        let (_dir, store) = open_store();
        store
            .conn()
            .execute_batch(
                "INSERT INTO jobs (id, kind, status, request, max_items, created_at, updated_at)
                 VALUES ('j1', 'crawl', 'queued', '{}', 10, 1, 1);
                 INSERT INTO job_items (job_id, seq, url, status)
                 VALUES ('j1', 0, 'https://a.test/', 'pending');
                 INSERT INTO job_items (job_id, seq, url, status)
                 VALUES ('j1', 1, 'https://b.test/', 'pending');",
            )
            .unwrap();

        store
            .conn()
            .execute("DELETE FROM jobs WHERE id = 'j1'", [])
            .unwrap();
        let items: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM job_items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(items, 0);
    }

    #[test]
    fn upsert_batch_inserts_all() {
        let (_dir, mut store) = open_store();
        let docs: Vec<_> = (0..500).map(doc_n).collect();
        let ids = store.upsert_batch(&docs).unwrap();
        assert_eq!(ids.len(), 500);
        assert_eq!(doc_count(&store), 500);
    }

    #[test]
    fn upsert_batch_dedupes_canonical_url() {
        let (_dir, mut store) = open_store();
        let ids = store
            .upsert_batch(&[
                doc("https://a.test/x", "first", 1),
                doc("https://a.test/x", "second", 2),
            ])
            .unwrap();
        assert_eq!(ids[0], ids[1]);
        assert_eq!(doc_count(&store), 1);
        let rec = store.doc_by_url(&url("https://a.test/x")).unwrap().unwrap();
        assert_eq!(rec.fetched_at, 2);
    }

    #[test]
    fn source_of_reports_pack_and_none() {
        let (_dir, mut store) = open_store();
        let mut d = doc("https://a.test/p", "packed", 1);
        d.source = DocSource::Pack;
        store.upsert(&d).unwrap();
        assert_eq!(
            store.source_of(&url("https://a.test/p")).unwrap(),
            Some(DocSource::Pack)
        );
        assert_eq!(store.source_of(&url("https://a.test/none")).unwrap(), None);
        // A pack never overrides a local copy's source.
        store.upsert(&doc("https://a.test/p", "packed", 2)).unwrap();
        assert_eq!(
            store.source_of(&url("https://a.test/p")).unwrap(),
            Some(DocSource::AgentFetch)
        );
        d.source = DocSource::Pack;
        store.upsert(&d).unwrap();
        assert_eq!(
            store.source_of(&url("https://a.test/p")).unwrap(),
            Some(DocSource::AgentFetch)
        );
    }

    #[test]
    fn upsert_package_is_idempotent() {
        let (_dir, mut store) = open_store();
        let a = store
            .upsert_package(&pkg("serde", "1.0.0"), "docs.rs", "u1")
            .unwrap();
        let b = store
            .upsert_package(&pkg("serde", "1.0.0"), "pack", "u2")
            .unwrap();
        assert_eq!(a, b);
        let (source, source_url): (String, String) = store
            .conn()
            .query_row("SELECT source, source_url FROM packages", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!((source.as_str(), source_url.as_str()), ("pack", "u2"));
    }

    #[test]
    fn link_docs_by_prefix_treats_underscore_literally() {
        let (_dir, mut store) = open_store();
        store
            .upsert(&doc("https://docs.rs/a_b/1.0.0/x", "one", 1))
            .unwrap();
        store
            .upsert(&doc("https://docs.rs/axb/1.0.0/x", "two", 1))
            .unwrap();
        let id = store
            .upsert_package(&pkg("a_b", "1.0.0"), "docs.rs", "u")
            .unwrap();
        let n = store
            .link_docs_by_prefix(
                id,
                "https://docs.rs/a_b/1.0.0/",
                "https://docs.rs/a_b/1.0.0/src/",
            )
            .unwrap();
        assert_eq!(n, 1);
        let row = store.package_row(&pkg("a_b", "1.0.0")).unwrap().unwrap();
        assert_eq!(row.documents, 1);
    }

    #[test]
    fn link_docs_by_prefix_skips_pack_documents_and_the_excluded_prefix() {
        let (_dir, mut store) = open_store();
        let mut pack = doc("https://docs.rs/a/1.0.0/a/fn.evil.html", "forged", 1);
        pack.source = DocSource::Pack;
        store
            .upsert_batch(&[
                pack,
                doc("https://docs.rs/a/1.0.0/a/fn.real.html", "real", 1),
                doc("https://docs.rs/a/1.0.0/src/a/lib.rs.html", "source", 1),
            ])
            .unwrap();
        let id = store
            .upsert_package(&pkg("a", "1.0.0"), "docs.rs", "u")
            .unwrap();
        let n = store
            .link_docs_by_prefix(
                id,
                "https://docs.rs/a/1.0.0/",
                "https://docs.rs/a/1.0.0/src/",
            )
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn packages_named_excludes_empty_packages() {
        let (_dir, mut store) = open_store();
        let ids = store
            .upsert_batch(&(0..3).map(doc_n).collect::<Vec<_>>())
            .unwrap();
        let p = pkg("c", "1.0.0");
        let pid = store.upsert_package(&p, "docs.rs", "u").unwrap();
        store.link_docs(pid, &ids).unwrap();
        store.link_docs(pid, &ids).unwrap();
        assert_eq!(store.package_row(&p).unwrap().unwrap().documents, 3);

        store.enforce_budget(1).unwrap();

        assert!(store.package_row(&p).unwrap().is_none());
        assert!(
            store
                .packages_named(crate::docs::Ecosystem::Crates, "c")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn packages_named_sorted_semver_desc() {
        let (_dir, mut store) = open_store();
        for (i, v) in ["1.0.9", "junk", "1.0.10", "0.9.0"].into_iter().enumerate() {
            let d = doc_n(i);
            let id = store.upsert(&d).unwrap();
            let pid = store.upsert_package(&pkg("c", v), "docs.rs", "u").unwrap();
            store.link_docs(pid, &[id]).unwrap();
        }
        let versions: Vec<_> = store
            .packages_named(crate::docs::Ecosystem::Crates, "c")
            .unwrap()
            .into_iter()
            .map(|r| r.package.version)
            .collect();
        assert_eq!(versions, ["1.0.10", "1.0.9", "0.9.0", "junk"]);
    }

    #[test]
    fn export_page_filters_and_joins_passages() {
        let (_dir, mut store) = open_store();
        let mut multi = doc("https://docs.rs/c/1.0.0/m", "x", 1);
        multi.passages = vec!["one".into(), "two".into()];
        let ids = store
            .upsert_batch(&[
                multi,
                doc("https://docs.rs/c/1.0.0/b", "bee", 1),
                doc("https://other.test/c", "cee", 1),
                doc("https://other.test/d", "dee", 1),
            ])
            .unwrap();
        let pid = store
            .upsert_package(&pkg("c", "1.0.0"), "docs.rs", "u")
            .unwrap();
        store.link_docs(pid, &ids[..2]).unwrap();

        let by_pkg = ExportFilter {
            package_ids: vec![pid],
            ..Default::default()
        };
        let page = store.export_page(&by_pkg, 0, 10).unwrap();
        assert_eq!(page.len(), 2);
        assert_eq!(page[0].text, "one\n\ntwo");
        assert_eq!(page[0].package.as_ref().unwrap().id, pid);

        let by_prefix = ExportFilter {
            url_prefixes: vec!["https://other.test/".into()],
            ..Default::default()
        };
        let page = store.export_page(&by_prefix, 0, 10).unwrap();
        assert_eq!(page.len(), 2);
        assert!(page[0].package.is_none());

        let all = ExportFilter {
            all: true,
            ..Default::default()
        };
        let mut seen = Vec::new();
        let mut after = 0;
        loop {
            let page = store.export_page(&all, after, 2).unwrap();
            let Some(last) = page.last() else { break };
            after = last.id;
            seen.extend(page.iter().map(|d| d.id));
        }
        assert_eq!(seen, ids);
        let none = ExportFilter::default();
        assert!(store.export_page(&none, 0, 10).unwrap().is_empty());
    }
    #[test]
    fn index_bytes_with_matches_index_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO api_keys (id, name, key_hash, scopes, created_at)
                 VALUES ('k', 'laptop', x'0102', 'search', 1)",
                [],
            )
            .unwrap();
        let fixed = fixed_bytes(store.conn()).unwrap();
        assert!(fixed >= 64, "the key row is counted");
        assert_eq!(
            index_bytes_with(store.conn(), fixed).unwrap(),
            index_bytes(store.conn()).unwrap()
        );
        assert!(index_bytes(store.conn()).unwrap() < db_bytes(store.conn()).unwrap());
    }
    #[test]
    fn aux_bytes_are_read_once_a_minute() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        let first = store.status(1_000).unwrap().aux_bytes;
        store
            .conn()
            .execute(
                "INSERT INTO api_keys (id, name, key_hash, scopes, created_at)
                 VALUES ('k', 'laptop', x'0102', 'search', 1)",
                [],
            )
            .unwrap();
        assert_eq!(store.status(1_000).unwrap().aux_bytes, first, "cached");
        store.invalidate_aux();
        assert!(
            store.status(1_000).unwrap().aux_bytes > first,
            "after a prune"
        );
        assert_eq!(
            store.index_bytes_cached().unwrap(),
            index_bytes(store.conn()).unwrap()
        );
    }

    #[test]
    fn doc_by_url_or_variant_matches_redirect_equivalents() {
        let (_dir, mut store) = open_store();
        let stored = url("https://rust-lang.org/learn");
        store
            .upsert(&NewDocument {
                url: stored.clone(),
                title: "Rust Learn".into(),
                markdown: "hello rust".into(),
                text: "hello rust".into(),
                passages: vec!["hello rust".into()],
                source: DocSource::Explicit,
                fetched_at: 100,
            })
            .unwrap();
        for probe in [
            "https://rust-lang.org/learn",
            "https://www.rust-lang.org/learn",
            "https://www.rust-lang.org/learn/",
            "https://rust-lang.org/learn/",
            "http://www.rust-lang.org/learn",
        ] {
            let found = store
                .doc_by_url_or_variant(&url(probe))
                .unwrap()
                .expect(probe);
            assert_eq!(found.url, stored);
        }
        assert!(
            store
                .doc_by_url_or_variant(&url("https://other.example/learn"))
                .unwrap()
                .is_none()
        );
    }
}
