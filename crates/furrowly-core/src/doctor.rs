//! `furrowly doctor`: read-only integrity checks of the index file.
//!
//! The doctor never repairs, never migrates and never touches the network. It opens the index
//! read-only (the one exception: `--deep` opens a second connection read-write for the FTS5
//! `integrity-check` command, which is an `INSERT` in syntax only and stores nothing). A damaged
//! file produces a `FAILED` check with guidance, not a panic and not a deletion.
//!
//! Every check is a plain `fn(&Ctx) -> Check` in [`CHECKS`]; adding one (H8 does) means adding a
//! function and a table row.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde::Serialize;

/// Seconds a check waits for a lock another process holds.
const BUSY_SECS: u64 = 5;
/// Rows quoted in a reason; the rest are counted.
const SAMPLE: usize = 3;

/// How the doctor was asked to run.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// `integrity_check`, the FTS5 `integrity-check` command and `foreign_key_check`.
    pub deep: bool,
    /// A core answers on the local socket, so `running` jobs have a live runner.
    pub core_running: bool,
    pub storage_budget_bytes: u64,
    pub providers: Vec<crate::config::ProviderSummary>,
    pub network_probe: Option<Vec<ProbeOutcome>>,
    pub breaker_states: Option<Vec<crate::provider::BreakerState>>,
    pub counters: Option<crate::observability::CountersSnapshot>,
    pub semantic_model: Option<String>,
    pub rerank_model: Option<String>,
    pub browser_executable: Option<PathBuf>,
    pub probe_browser: bool,
}

/// One small search against each configured provider (the only network the doctor ever
/// makes, and only for `--network`). The provider keys travel on the fetcher's guarded client
/// that follows no redirects (`Fetcher::no_redirect_client()`); it is taken here, so a caller
/// cannot hand the keys to a client that follows redirects. A failure
/// reason is [`ProviderError::public_message`](crate::provider::ProviderError::public_message):
/// reqwest's own text quotes the request URL, query and all.
pub async fn probe_providers(
    providers: &[crate::config::ProviderConfig],
    fetcher: &crate::fetch::Fetcher,
) -> Vec<ProbeOutcome> {
    let client = fetcher.no_redirect_client();
    let mut outcomes = Vec::new();
    for config in providers {
        let provider = crate::provider::Provider::from_config(config, client.clone());
        let (ok, reason) = match tokio::time::timeout(
            std::time::Duration::from_secs(15),
            provider.search("furrowly doctor probe", 1),
        )
        .await
        {
            Ok(Ok(_)) => (true, "answered".to_owned()),
            Ok(Err(e)) => (false, e.public_message()),
            Err(_) => (false, "timed out after 15s".to_owned()),
        };
        outcomes.push(ProbeOutcome {
            name: config.name().to_owned(),
            ok,
            reason,
        });
    }
    outcomes
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProbeOutcome {
    pub name: String,
    pub ok: bool,
    pub reason: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Status {
    Ok,
    Degraded,
    Failed,
    Skipped,
    Untested,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Ok => "OK",
            Status::Degraded => "DEGRADED",
            Status::Failed => "FAILED",
            Status::Skipped => "SKIPPED",
            Status::Untested => "UNTESTED",
        }
    }
}

/// One finished check. The serialized fields are a stable interface.
#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub name: &'static str,
    pub status: Status,
    pub reason: String,
    pub next_step: Option<String>,
}

impl Check {
    fn ok(name: &'static str, reason: impl Into<String>) -> Check {
        Check::new(name, Status::Ok, reason, None)
    }

    fn skipped(name: &'static str, reason: impl Into<String>) -> Check {
        Check::new(name, Status::Skipped, reason, None)
    }

    fn degraded(name: &'static str, reason: impl Into<String>, next: impl Into<String>) -> Check {
        Check::new(name, Status::Degraded, reason, Some(next.into()))
    }

    fn untested(name: &'static str, reason: impl Into<String>, next: impl Into<String>) -> Check {
        Check::new(name, Status::Untested, reason, Some(next.into()))
    }

    fn new(
        name: &'static str,
        status: Status,
        reason: impl Into<String>,
        next_step: Option<String>,
    ) -> Check {
        Check {
            name,
            status,
            reason: reason.into(),
            next_step,
        }
    }

    /// The check for a failed SQLite call, with the right advice for the kind of failure.
    fn from_error(name: &'static str, error: &rusqlite::Error) -> Check {
        let code = error.sqlite_error_code();
        match code {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => Check::degraded(
                name,
                "the index is locked by another process",
                "Try again in a moment.",
            ),
            Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => Check::new(
                name,
                Status::Failed,
                format!("the index file is damaged: {error}"),
                Some(CORRUPT_STEP.to_owned()),
            ),
            _ => Check::new(
                name,
                Status::Failed,
                format!("could not read the index: {error}"),
                Some(CORRUPT_STEP.to_owned()),
            ),
        }
    }
}

const CORRUPT_STEP: &str = "Nothing was changed. Restore the newest backup with `furrowly restore <file>` (verify it first with `furrowly backup verify <file>`), or move furrowly.db and its -wal and -shm files aside to start with an empty index. See docs/backup-and-recovery.md.";

/// The whole result. `status` is the worst of the checks (`SKIPPED` counts as `OK`).
#[derive(Debug, Clone, Serialize)]
pub struct Report {
    pub version: String,
    pub status: Status,
    /// What `furrowly doctor` exits with: 0, 1, 2, or 3 when it could not inspect the file at
    /// all (then `status` is `FAILED`, as for 2; this field tells them apart).
    pub exit_code: u8,
    pub checks: Vec<Check>,
    pub counters: crate::observability::CountersSnapshot,
}

impl Report {
    /// 0 all OK, 1 degraded, 2 failed, 3 could not run.
    pub fn exit_code(&self) -> u8 {
        self.exit_code
    }

    fn from_checks(
        checks: Vec<Check>,
        could_not_run: bool,
        counters: crate::observability::CountersSnapshot,
    ) -> Report {
        let status = checks
            .iter()
            .map(|c| c.status)
            .filter(|s| !matches!(s, Status::Skipped | Status::Untested))
            .max()
            .unwrap_or(Status::Ok);
        let exit_code = match (could_not_run, status) {
            (true, _) => 3,
            (_, Status::Ok | Status::Skipped | Status::Untested) => 0,
            (_, Status::Degraded) => 1,
            (_, Status::Failed) => 2,
        };
        Report {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            status,
            exit_code,
            checks,
            counters,
        }
    }
}

/// What a check reads. The connection is read-only.
pub struct Ctx<'a> {
    pub path: &'a Path,
    pub conn: Connection,
    pub opts: Options,
}

impl Ctx<'_> {
    pub fn table_exists(&self, name: &str) -> rusqlite::Result<bool> {
        self.conn.query_row(
            "SELECT count(*) FROM sqlite_master WHERE name = ?1 AND type IN ('table', 'view')",
            [name],
            |row| row.get::<_, i64>(0).map(|n| n > 0),
        )
    }

    pub fn count(&self, sql: &str) -> rusqlite::Result<i64> {
        self.conn.query_row(sql, [], |row| row.get(0))
    }
}

type CheckFn = fn(&Ctx) -> Check;

/// Checks in run order. A `FAILED` check among the first [`STRUCTURAL`] ones means the file
/// cannot be trusted to answer the others, which are then `SKIPPED`.
const CHECKS: &[(&str, CheckFn)] = &[
    ("schema_version", check_schema_version),
    ("integrity", check_integrity),
    ("index_counts", check_counts),
    ("fts_consistency", check_fts),
    ("foreign_keys", check_foreign_keys),
    ("passages_have_documents", check_passages),
    ("vectors_have_documents", check_vectors),
    ("links_have_documents", check_links),
    ("jobs_have_runner", check_jobs),
    ("core_socket", check_core_socket),
    ("vector_backlog", check_vector_backlog),
    ("job_queue", check_job_queue),
    ("storage_budget", check_storage_budget),
    ("providers", check_providers),
    ("provider_probe", check_provider_probe),
    ("provider_breaker", check_provider_breaker),
    ("models_workers", check_models_workers),
    ("browser", check_browser),
];
const STRUCTURAL: usize = 2;

/// The `user_version` this build expects.
pub fn expected_schema_version() -> i64 {
    crate::schema::LATEST
}

/// Opens `path` read-only, never creating it and never writing to it.
pub(crate) fn open_read_only(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(BUSY_SECS))?;
    Ok(conn)
}

/// Runs the checks against the index at `path`.
pub fn run(path: &Path, opts: Options) -> Report {
    let counters = opts.counters.clone().unwrap_or_else(|| {
        crate::observability::aggregate_log(path.parent().unwrap_or(Path::new(".")))
    });
    let conn = match open_index(path) {
        Ok(conn) => conn,
        Err(check) => return Report::from_checks(vec![check], true, counters),
    };
    let ctx = Ctx { path, conn, opts };
    let mut checks = Vec::new();
    let mut unreadable = false;
    for (index, (name, check)) in CHECKS.iter().enumerate() {
        if unreadable {
            checks.push(Check::skipped(
                name,
                "not run: the index file failed an earlier check",
            ));
            continue;
        }
        let result = check(&ctx);
        if index < STRUCTURAL && result.status == Status::Failed {
            unreadable = true;
        }
        checks.push(result);
    }
    Report::from_checks(checks, false, counters)
}

fn open_index(path: &Path) -> Result<Connection, Check> {
    const NAME: &str = "index_file";
    let could_not = |reason: String, next: &str| {
        Check::new(NAME, Status::Failed, reason, Some(next.to_owned()))
    };
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => {
            return Err(could_not(
                format!("{} is not a file", path.display()),
                "Check data_dir in furrowly.toml or FURROWLY_DATA_DIR.",
            ));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(could_not(
                format!("there is no index at {}", path.display()),
                "Nothing to check yet. Index a page (`furrowly fetch <url>`) to create one, restore a backup with `furrowly restore <file>`, or check data_dir in furrowly.toml and FURROWLY_DATA_DIR.",
            ));
        }
        Err(error) => {
            return Err(could_not(
                format!("cannot read {}: {error}", path.display()),
                "Check that your user can read the data directory.",
            ));
        }
    }
    let unreadable = |error: &rusqlite::Error| {
        let next = if cfg!(windows) && path.to_string_lossy().len() >= 260 {
            "The path is 260 characters or longer, which exceeds the legacy Windows MAX_PATH limit. Use a shorter data_dir or enable Windows long paths."
        } else {
            "The directory may be read-only or unreadable: a WAL index needs its -shm file. Run the doctor as the user that owns the data directory, or copy the directory somewhere writable."
        };
        could_not(
            format!("cannot open {} for reading: {error}", path.display()),
            next,
        )
    };
    let conn = open_read_only(path).map_err(|error| match error.sqlite_error_code() {
        Some(ErrorCode::CannotOpen) => unreadable(&error),
        _ => Check::from_error(NAME, &error),
    })?;
    // The first read is what opens the WAL; a damaged file is the checks' business, not ours.
    match conn.query_row("PRAGMA schema_version", [], |row| row.get::<_, i64>(0)) {
        Err(error)
            if matches!(
                error.sqlite_error_code(),
                Some(ErrorCode::CannotOpen | ErrorCode::ReadOnly)
            ) =>
        {
            Err(unreadable(&error))
        }
        _ => Ok(conn),
    }
}

fn check_schema_version(ctx: &Ctx) -> Check {
    const NAME: &str = "schema_version";
    let found = match ctx.count("PRAGMA user_version") {
        Ok(found) => found,
        Err(error) => return Check::from_error(NAME, &error),
    };
    let expected = expected_schema_version();
    match found.cmp(&expected) {
        std::cmp::Ordering::Equal => Check::ok(NAME, format!("schema version {found}")),
        std::cmp::Ordering::Less => Check::degraded(
            NAME,
            format!("schema version {found}, this build expects {expected}"),
            "Any furrowly command that opens the index upgrades it. Run `furrowly backup create <file>` first.",
        ),
        std::cmp::Ordering::Greater => Check::new(
            NAME,
            Status::Failed,
            format!("schema version {found} is newer than this build understands ({expected})"),
            Some("Upgrade furrowly. Do not open this index with an older build.".to_owned()),
        ),
    }
}

/// The quoted rows of a pragma that lists problems and answers `ok` when there are none.
fn pragma_problems(conn: &Connection, pragma: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA {pragma}"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut rows = rows.collect::<rusqlite::Result<Vec<_>>>()?;
    if rows.len() == 1 && rows[0] == "ok" {
        rows.clear();
    }
    Ok(rows)
}

fn summary(rows: &[String]) -> String {
    let shown = rows
        .iter()
        .take(SAMPLE)
        .cloned()
        .collect::<Vec<_>>()
        .join("; ");
    match rows.len().saturating_sub(SAMPLE) {
        0 => shown,
        more => format!("{shown}; and {more} more"),
    }
}

fn check_integrity(ctx: &Ctx) -> Check {
    const NAME: &str = "integrity";
    let pragma = if ctx.opts.deep {
        "integrity_check"
    } else {
        "quick_check"
    };
    match pragma_problems(&ctx.conn, pragma) {
        Ok(rows) if rows.is_empty() => {
            Check::ok(NAME, format!("PRAGMA {pragma} found no problems"))
        }
        Ok(rows) => Check::new(
            NAME,
            Status::Failed,
            format!("PRAGMA {pragma} reported: {}", summary(&rows)),
            Some(CORRUPT_STEP.to_owned()),
        ),
        Err(error) => Check::from_error(NAME, &error),
    }
}

fn check_counts(ctx: &Ctx) -> Check {
    const NAME: &str = "index_counts";
    let counts = || -> rusqlite::Result<Check> {
        let mut parts = Vec::new();
        for (table, label) in [
            ("documents", "documents"),
            ("passages", "passages"),
            ("doc_vectors", "vectors"),
            ("links", "links"),
        ] {
            if ctx.table_exists(table)? {
                let n = ctx.count(&format!("SELECT count(*) FROM {table}"))?;
                parts.push(format!("{n} {label}"));
            }
        }
        if parts.is_empty() {
            return Ok(Check::skipped(NAME, "the index has no tables yet"));
        }
        Ok(Check::ok(NAME, parts.join(", ")))
    };
    counts().unwrap_or_else(|e| Check::from_error(NAME, &e))
}

/// The FTS5 table holds one row per passage; `deep` also runs FTS5's own consistency command.
fn check_fts(ctx: &Ctx) -> Check {
    const NAME: &str = "fts_consistency";
    let inner = || -> rusqlite::Result<Check> {
        if !ctx.table_exists("passages")? || !ctx.table_exists("passages_fts_docsize")? {
            return Ok(Check::skipped(NAME, "the index has no search tables yet"));
        }
        let passages = ctx.count("SELECT count(*) FROM passages")?;
        let fts = ctx.count("SELECT count(*) FROM passages_fts_docsize")?;
        if passages != fts {
            return Ok(Check::degraded(
                NAME,
                format!("{passages} passages but {fts} full-text rows; searches may miss pages"),
                "Back up the index, then re-index the affected pages. Nothing was changed.",
            ));
        }
        if !ctx.opts.deep {
            return Ok(Check::ok(
                NAME,
                format!(
                    "{passages} passages, {fts} full-text rows (run with --deep for the FTS5 check)"
                ),
            ));
        }
        fts_integrity(ctx.path)?;
        Ok(Check::ok(
            NAME,
            format!("{passages} passages, {fts} full-text rows, FTS5 integrity-check passed"),
        ))
    };
    match inner() {
        Ok(check) => check,
        // `integrity-check` reports a damaged FTS index as a "malformed" error.
        Err(error) if error.sqlite_error_code() == Some(ErrorCode::DatabaseCorrupt) => Check::new(
            NAME,
            Status::Failed,
            format!("the full-text index is inconsistent: {error}"),
            Some(CORRUPT_STEP.to_owned()),
        ),
        Err(error)
            if error.sqlite_error_code() == Some(ErrorCode::ReadOnly)
                || error.sqlite_error_code() == Some(ErrorCode::CannotOpen) =>
        {
            Check::skipped(
                NAME,
                "the FTS5 integrity-check command needs a writable index; the directory is read-only",
            )
        }
        Err(error) => Check::from_error(NAME, &error),
    }
}

/// FTS5's `integrity-check` is an `INSERT` in syntax, so it needs a writable connection. It
/// changes nothing; a failed command leaves the file as it was.
fn fts_integrity(path: &Path) -> rusqlite::Result<()> {
    // `ctx.conn` (a WAL reader) is still open while this runs, so closing this connection is not
    // the last close and cannot checkpoint, that is write to the main file.
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(BUSY_SECS))?;
    conn.execute(
        "INSERT INTO passages_fts(passages_fts) VALUES('integrity-check')",
        [],
    )
    .map(drop)
}

fn check_foreign_keys(ctx: &Ctx) -> Check {
    const NAME: &str = "foreign_keys";
    if !ctx.opts.deep {
        return Check::skipped(NAME, "only with --deep");
    }
    let rows = (|| -> rusqlite::Result<Vec<String>> {
        let mut stmt = ctx.conn.prepare("PRAGMA foreign_key_check")?;
        let rows = stmt.query_map([], |row| {
            Ok(format!(
                "{} row {} has no {}",
                row.get::<_, String>(0)?,
                row.get::<_, Option<i64>>(1)?.unwrap_or_default(),
                row.get::<_, String>(2)?
            ))
        })?;
        rows.collect()
    })();
    match rows {
        Ok(rows) if rows.is_empty() => Check::ok(NAME, "no foreign key violations"),
        Ok(rows) => Check::degraded(
            NAME,
            format!("{} foreign key violations: {}", rows.len(), summary(&rows)),
            "Back up the index first. Nothing was changed; a restore from a backup is the safe repair.",
        ),
        Err(error) => Check::from_error(NAME, &error),
    }
}

/// A check that counts offending rows of a query and reports them with fixed wording.
fn orphan_check(ctx: &Ctx, name: &'static str, tables: &[&str], sql: &str, problem: &str) -> Check {
    let inner = || -> rusqlite::Result<Check> {
        for table in tables {
            if !ctx.table_exists(table)? {
                return Ok(Check::skipped(
                    name,
                    format!("the index has no {table} table at its schema version"),
                ));
            }
        }
        Ok(match ctx.count(sql)? {
            0 => Check::ok(name, "none found"),
            n => Check::degraded(
                name,
                format!("{n} {problem}"),
                "Back up the index first. Nothing was changed; a restore from a backup is the safe repair.",
            ),
        })
    };
    inner().unwrap_or_else(|e| Check::from_error(name, &e))
}

fn check_passages(ctx: &Ctx) -> Check {
    orphan_check(
        ctx,
        "passages_have_documents",
        &["passages", "documents"],
        "SELECT count(*) FROM passages p WHERE NOT EXISTS (SELECT 1 FROM documents d WHERE d.id = p.doc_id)",
        "passages belong to no document",
    )
}

/// Orphan vectors are damage; vectors of changed documents are only pending a re-embed.
fn check_vectors(ctx: &Ctx) -> Check {
    const NAME: &str = "vectors_have_documents";
    let orphans = orphan_check(
        ctx,
        NAME,
        &["doc_vectors", "documents"],
        "SELECT count(*) FROM doc_vectors v WHERE NOT EXISTS (SELECT 1 FROM documents d WHERE d.id = v.doc_id)",
        "vectors belong to no document",
    );
    if orphans.status != Status::Ok {
        return orphans;
    }
    // A database from before schema 9 has no generation columns; doctor never migrates it.
    let has_generation = ctx
        .count(
            "SELECT count(*) FROM pragma_table_info('doc_vectors') WHERE name = 'chunker_version'",
        )
        .unwrap_or(0)
        > 0;
    let generation = if has_generation {
        format!(" OR v.chunker_version != {}", crate::chunk::CHUNKER_VERSION)
    } else {
        String::new()
    };
    let stale = ctx.count(&format!(
        "SELECT count(*) FROM doc_vectors v JOIN documents d ON d.id = v.doc_id
         WHERE v.content_hash != d.content_hash{generation}"
    ));
    // Rows made by another model revision than the one this build pins (counted once: only
    // those not already stale for content or chunker reasons).
    let revision = |stale: i64| -> rusqlite::Result<i64> {
        if !has_generation {
            return Ok(stale);
        }
        let mut stmt = ctx.conn.prepare(
            "SELECT v.model, v.model_version, count(*) FROM doc_vectors v
             JOIN documents d ON d.id = v.doc_id
             WHERE v.content_hash = d.content_hash AND v.chunker_version = ?1
             GROUP BY v.model, v.model_version",
        )?;
        let groups = stmt
            .query_map([crate::chunk::CHUNKER_VERSION], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(stale
            + groups
                .into_iter()
                .filter(|(model, version, _)| {
                    *version != crate::semantic::codec::model_version(model)
                })
                .map(|(_, _, n)| n)
                .sum::<i64>())
    };
    match stale.and_then(revision) {
        Ok(0) => Check::ok(NAME, "every vector matches its document"),
        Ok(n) => Check::ok(
            NAME,
            format!(
                "{n} vectors are pending re-embedding (their document, the model or the chunker changed since); this is not damage"
            ),
        ),
        Err(error) => Check::from_error(NAME, &error),
    }
}

fn check_links(ctx: &Ctx) -> Check {
    orphan_check(
        ctx,
        "links_have_documents",
        &["links", "documents"],
        "SELECT count(*) FROM links l WHERE NOT EXISTS (SELECT 1 FROM documents d WHERE d.id = l.src_doc_id)",
        "links come from no document",
    )
}

fn check_jobs(ctx: &Ctx) -> Check {
    const NAME: &str = "jobs_have_runner";
    let inner = || -> rusqlite::Result<Check> {
        if !ctx.table_exists("jobs")? {
            return Ok(Check::skipped(
                NAME,
                "the index has no jobs table at its schema version",
            ));
        }
        let running = ctx.count("SELECT count(*) FROM jobs WHERE status = 'running'")?;
        Ok(match (running, ctx.opts.core_running) {
            (0, _) => Check::ok(NAME, "no job is marked running"),
            (n, true) => Check::ok(NAME, format!("{n} jobs running; a core is up")),
            (n, false) => Check::degraded(
                NAME,
                format!("{n} jobs are marked running but no core is running"),
                "Start the core (`furrowly serve`): it puts them back in the queue. Nothing was changed.",
            ),
        })
    };
    inner().unwrap_or_else(|e| Check::from_error(NAME, &e))
}

fn check_core_socket(ctx: &Ctx) -> Check {
    const NAME: &str = "core_socket";
    let endpoint = if cfg!(windows) {
        "named pipe"
    } else {
        "local socket"
    };
    if ctx.opts.core_running {
        Check::ok(NAME, format!("core answers on the {endpoint}"))
    } else {
        Check::untested(
            NAME,
            format!("no core answered the {endpoint} probe; doctor did not start one"),
            "Start the core (`furrowly serve`) for live breaker/counter state; the checks below ran read-only.",
        )
    }
}

fn check_vector_backlog(ctx: &Ctx) -> Check {
    const NAME: &str = "vector_backlog";
    let Some(model) = &ctx.opts.semantic_model else {
        return Check::skipped(NAME, "semantic search is not enabled");
    };
    let inner = || -> rusqlite::Result<Check> {
        if !ctx.table_exists("documents")? || !ctx.table_exists("doc_vectors")? {
            return Ok(Check::skipped(
                NAME,
                "the index has no documents or vectors table",
            ));
        }
        // A database from before schema 9 has no generation columns and doctor never migrates
        // it: the backlog is not measurable until the upgrade, and that is not damage.
        let has_generation = ctx.count(
            "SELECT count(*) FROM pragma_table_info('doc_vectors') WHERE name = 'chunker_version'",
        )? > 0;
        if !has_generation {
            return Ok(Check::untested(
                NAME,
                "this index predates schema 9, which tracks vector generations; the backlog cannot be measured until it is upgraded",
                "Back up (`furrowly backup create <file>`), then run any furrowly command that opens the index to upgrade it, and re-run doctor.",
            ));
        }
        let pending: i64 = ctx.conn.query_row(
            "SELECT count(*) FROM documents d LEFT JOIN doc_vectors v ON v.doc_id = d.id
             WHERE v.doc_id IS NULL OR v.model != ?1 OR v.dims != ?2
                OR v.content_hash != d.content_hash
                OR v.model_version != ?3 OR v.chunker_version != ?4",
            rusqlite::params![
                model,
                crate::semantic::codec::DIMS as i64,
                crate::semantic::codec::model_version(model),
                crate::chunk::CHUNKER_VERSION
            ],
            |row| row.get(0),
        )?;
        let total = ctx.count("SELECT count(*) FROM documents")?;
        Ok(if pending == 0 {
            Check::ok(NAME, "every document has a current vector")
        } else {
            Check::degraded(
                NAME,
                format!(
                    "{pending} of {total} documents pending embedding; keyword search still works"
                ),
                "Start the core (`furrowly serve`) so the background embedder drains the backlog.",
            )
        })
    };
    inner().unwrap_or_else(|e| Check::from_error(NAME, &e))
}

fn check_job_queue(ctx: &Ctx) -> Check {
    const NAME: &str = "job_queue";
    let inner = || -> rusqlite::Result<Check> {
        if !ctx.table_exists("jobs")? {
            return Ok(Check::skipped(
                NAME,
                "the index has no jobs table at its schema version",
            ));
        }
        let mut stmt = ctx
            .conn
            .prepare("SELECT status, count(*) FROM jobs GROUP BY status ORDER BY status")?;
        let counts = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let count = |status: &str| {
            counts
                .iter()
                .find(|(s, _)| s == status)
                .map_or(0, |(_, n)| *n)
        };
        let queued = count("queued");
        let mut parts = vec![
            format!("queued {queued}"),
            format!("running {}", count("running")),
        ];
        parts.extend(
            counts
                .iter()
                .filter(|(s, _)| s != "queued" && s != "running")
                .map(|(s, n)| format!("{s} {n}")),
        );
        Ok(Check::ok(NAME, parts.join(", ")))
    };
    inner().unwrap_or_else(|e| Check::from_error(NAME, &e))
}

fn check_storage_budget(ctx: &Ctx) -> Check {
    const NAME: &str = "storage_budget";
    let budget = ctx.opts.storage_budget_bytes;
    if budget == 0 {
        return Check::untested(
            NAME,
            "no storage budget was supplied to this run",
            "Run `furrowly doctor` from the CLI with your normal config.",
        );
    }
    let used: u64 = ["", "-wal", "-shm"]
        .iter()
        .map(|suffix| {
            let mut path = ctx.path.as_os_str().to_os_string();
            path.push(suffix);
            std::fs::metadata(path).map_or(0, |m| m.len())
        })
        .sum();
    let size = |n: u64| {
        if n >= 1_000_000 {
            format!("{:.1} MB", n as f64 / 1_000_000.0)
        } else {
            format!("{n} bytes")
        }
    };
    let reason = format!("{} of the {} storage budget used", size(used), size(budget));
    if used > budget {
        Check::degraded(
            NAME,
            reason,
            "Free space or raise storage_budget_bytes in furrowly.toml; doctor changed nothing.",
        )
    } else {
        Check::ok(NAME, reason)
    }
}

fn check_providers(ctx: &Ctx) -> Check {
    const NAME: &str = "providers";
    if ctx.opts.providers.is_empty() {
        return Check::ok(NAME, "no live providers configured (local-only mode)");
    }
    let detail = ctx
        .opts
        .providers
        .iter()
        .map(|p| format!("{}: {}", p.name, p.detail))
        .collect::<Vec<_>>()
        .join(", ");
    // Brave and Tavily cannot answer without a key (Marginalia has a public fallback key and
    // SearXNG needs none), so a missing key is a provider that will fail, not a healthy one.
    let keyless = ctx
        .opts
        .providers
        .iter()
        .filter(|p| matches!(p.name, "brave" | "tavily") && !p.key_configured)
        .map(|p| p.name)
        .collect::<Vec<_>>();
    if keyless.is_empty() {
        Check::ok(NAME, detail)
    } else {
        Check::degraded(
            NAME,
            format!("{detail}; every search to {} will fail", keyless.join(", ")),
            "Add the api key under [[providers]] in furrowly.toml, or remove the provider.",
        )
    }
}

fn check_provider_probe(ctx: &Ctx) -> Check {
    const NAME: &str = "provider_probe";
    let Some(probes) = &ctx.opts.network_probe else {
        return Check::untested(
            NAME,
            "not probed: doctor makes no network calls by default",
            "Re-run with --network to probe configured providers (this uses provider quota).",
        );
    };
    if probes.is_empty() {
        return Check::ok(NAME, "no providers to probe");
    }
    let failures = probes
        .iter()
        .filter(|p| !p.ok)
        .map(|p| format!("{}: {}", p.name, p.reason))
        .collect::<Vec<_>>();
    if failures.is_empty() {
        Check::ok(NAME, "all configured providers answered")
    } else {
        Check::degraded(
            NAME,
            failures.join("; "),
            "Check provider configuration in furrowly.toml. Local search still works; nothing was changed.",
        )
    }
}

fn check_provider_breaker(ctx: &Ctx) -> Check {
    const NAME: &str = "provider_breaker";
    let Some(states) = &ctx.opts.breaker_states else {
        return Check::untested(
            NAME,
            "circuit-breaker state lives in the running core, and no core answered",
            "Start the core (`furrowly serve`), then re-run doctor.",
        );
    };
    if states.is_empty() {
        return Check::ok(NAME, "no providers configured");
    }
    let problems = states
        .iter()
        .filter(|s| s.state == "open" || s.auth_failed)
        .map(|s| {
            if s.auth_failed {
                format!("{} breaker open (auth failed)", s.name)
            } else {
                format!(
                    "{} breaker open (cooldown {}s)",
                    s.name, s.cooldown_remaining_secs
                )
            }
        })
        .collect::<Vec<_>>();
    if problems.is_empty() {
        Check::ok(
            NAME,
            format!("all {} provider breakers closed", states.len()),
        )
    } else {
        Check::degraded(
            NAME,
            problems.join("; "),
            "Wait for the cooldown (a half-open probe runs automatically) or fix the provider key/config.",
        )
    }
}

fn check_models_workers(ctx: &Ctx) -> Check {
    const NAME: &str = "models_workers";
    if ctx.opts.semantic_model.is_none() && ctx.opts.rerank_model.is_none() {
        return Check::skipped(NAME, "semantic search and reranker are not enabled");
    }
    let models_dir = ctx.path.parent().unwrap_or(Path::new(".")).join("models");
    let mut parts = Vec::new();
    let mut missing = false;
    for (label, model) in [
        ("embedding", &ctx.opts.semantic_model),
        ("reranker", &ctx.opts.rerank_model),
    ] {
        if let Some(model) = model {
            let installed = matches!(
                crate::models::model_state(&models_dir, model),
                crate::models::ModelState::Installed { .. }
            );
            missing |= !installed;
            parts.push(format!(
                "{label} model {model} {}",
                if installed {
                    "installed"
                } else {
                    "not installed"
                }
            ));
        }
    }
    // The embedder and the reranker both run in the one worker binary.
    let present = crate::rerank::worker_exe().is_some_and(|p| p.is_file());
    missing |= !present;
    parts.push(
        if present {
            "model worker present"
        } else {
            "model worker (furrowly-rerank) not found next to the furrowly binary"
        }
        .to_owned(),
    );
    if missing {
        Check::degraded(
            NAME,
            parts.join(", "),
            "Install missing models with `furrowly models install <name>`; nothing was changed.",
        )
    } else {
        Check::ok(NAME, parts.join(", "))
    }
}

fn check_browser(ctx: &Ctx) -> Check {
    const NAME: &str = "browser";
    if !ctx.opts.probe_browser {
        return Check::untested(
            NAME,
            "browser not probed in this run",
            "Run `furrowly doctor` from the CLI to probe for a Chromium-family browser.",
        );
    }
    match crate::browser::discover::discover(ctx.opts.browser_executable.as_deref()) {
        Some(found) => Check::ok(
            NAME,
            format!("{:?} found at {}", found.kind, found.path.display()),
        ),
        None if ctx.opts.browser_executable.is_some() => Check::degraded(
            NAME,
            "browser.executable is set but no file exists there; JS rendering unavailable (native fetch still works)",
            "Fix browser.executable in furrowly.toml, or remove it to search for an installed browser.",
        ),
        // Probed and not found: a result, so not UNTESTED, and optional, so not degraded.
        None => Check::skipped(
            NAME,
            "no Chromium-family browser found; JS rendering unavailable (native fetch still works)",
        ),
    }
}

impl Report {
    /// The plain-text form: one line per check, then the next steps.
    pub fn render(&self) -> String {
        let mut out = format!(
            "furrowly doctor {}: {}\n",
            self.version,
            self.status.as_str()
        );
        for check in &self.checks {
            out.push_str(&format!(
                "  [{:<8}] {}: {}\n",
                check.status.as_str(),
                check.name,
                check.reason
            ));
            if let (Some(next), true) = (&check.next_step, check.status != Status::Ok) {
                out.push_str(&format!("             next: {next}\n"));
            }
        }
        let c = &self.counters;
        if c.source == "none" {
            out.push_str("  counters: none recorded yet (no structured log found)\n");
        } else {
            let known = |v: Option<u64>| v.map_or("not recorded".to_owned(), |n| n.to_string());
            let ratio = c
                .cache_hit_ratio
                .map_or("n/a".to_owned(), |r| format!("{:.1}%", r * 100.0));
            out.push_str(&format!(
                "  counters ({}): cache-hit ratio {} ({}/{}), retries {}, budget exhausted {}, queue depth {}; model loads/unloads not measured\n",
                c.source,
                ratio,
                c.cache_hits,
                c.cache_hits.saturating_add(c.cache_misses),
                known(c.retries),
                c.budget_exhausted,
                known(c.queue_depth),
            ));
        }
        out
    }
}
