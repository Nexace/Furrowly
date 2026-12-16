//! Backup and restore of the index: `furrowly backup create|verify` and `furrowly restore`.
//!
//! A backup is a SQLite file written by `VACUUM INTO` (a consistent snapshot, even while a core
//! writes to the WAL) plus `<file>.manifest.json` with its SHA-256. Restore never trusts a
//! backup it has not verified, never deletes the previous index (it is renamed to
//! `<index>.pre-restore-<timestamp>` together with its `-wal` and `-shm` files) and puts the
//! previous index back if the restored one does not open.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, ErrorCode, OpenFlags};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::doctor::{expected_schema_version, open_read_only};
use crate::store::Store;

/// Bump when the manifest or the snapshot layout changes in a way an older build cannot read.
pub const BACKUP_FORMAT: u32 = 1;

/// What a backup leaves out on purpose: nothing secret or machine-bound travels in it.
pub const EXCLUSIONS: [&str; 4] = ["secrets", "credentials.toml", "models", "browser profiles"];

/// The sidecar files a WAL-mode index may have next to it.
const SIDECARS: [&str; 3] = ["", "-wal", "-shm"];

#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    /// The request was refused; nothing was changed.
    #[error("{0}")]
    Refused(String),
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("database error: {0}")]
    Db(rusqlite::Error),
}

impl BackupError {
    pub fn is_refusal(&self) -> bool {
        matches!(self, BackupError::Refused(_))
    }
}

fn refused<T>(message: impl Into<String>) -> Result<T, BackupError> {
    Err(BackupError::Refused(message.into()))
}

/// A SQLite failure, with a damaged file reported as a refusal.
fn db_error(error: rusqlite::Error) -> BackupError {
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => BackupError::Refused(
            "the database file is damaged or is not a Furrowly index (run `furrowly doctor`)"
                .to_owned(),
        ),
        _ => BackupError::Db(error),
    }
}

/// `<file>.manifest.json`; its fields are the backup format's stable interface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub backup_format: u32,
    pub schema_version: i64,
    pub furrowly_version: String,
    /// Unix seconds.
    pub created_at: i64,
    pub documents: u64,
    /// Lowercase hex SHA-256 of the snapshot file.
    pub sha256: String,
    pub exclusions: Vec<String>,
}

pub fn manifest_path(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(".manifest.json");
    PathBuf::from(name)
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// `20261231T235959Z`, for file names.
fn stamp(secs: i64) -> String {
    chrono::DateTime::from_timestamp(secs, 0)
        .unwrap_or_default()
        .format("%Y%m%dT%H%M%SZ")
        .to_string()
}

/// A new file, mode 0600 on Unix; fails if it exists.
fn create_new_private(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options.open(path)
}

fn sha256_file(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

/// Refuses a file that is not a rollback-mode SQLite database. `VACUUM INTO` always writes
/// one; a WAL-mode file would make SQLite create `-wal` and `-shm` files next to a backup
/// that is only being read.
fn check_header(path: &Path) -> Result<(), BackupError> {
    let mut head = [0u8; 100];
    let read = File::open(path)?.read_exact(&mut head);
    if read.is_err() || &head[..16] != b"SQLite format 3\0" {
        return refused("the backup is not a SQLite database");
    }
    if head[18] == 2 || head[19] == 2 {
        return refused(
            "the backup is a WAL-mode database; `furrowly backup create` never writes one, so this file was not made by it",
        );
    }
    Ok(())
}

/// What the snapshot itself says, after `quick_check` passed: `(user_version, documents)`.
/// `snapshot` is false for an index that was opened normally and so is in WAL mode.
fn snapshot_facts(path: &Path, snapshot: bool) -> Result<(i64, u64), BackupError> {
    if snapshot {
        check_header(path)?;
    }
    let conn = open_read_only(path).map_err(db_error)?;
    let problems: Vec<String> = {
        let mut stmt = conn.prepare("PRAGMA quick_check").map_err(db_error)?;
        let rows = stmt.query_map([], |row| row.get(0)).map_err(db_error)?;
        rows.collect::<Result<_, _>>().map_err(db_error)?
    };
    if problems != ["ok"] {
        return refused(format!(
            "the backup is damaged: quick_check reported {}",
            problems.into_iter().take(3).collect::<Vec<_>>().join("; ")
        ));
    }
    let version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(db_error)?;
    let has_documents = conn
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'documents'",
            [],
            |row| row.get::<_, i64>(0),
        )
        .map_err(db_error)?
        > 0;
    let documents = if has_documents {
        conn.query_row("SELECT count(*) FROM documents", [], |row| {
            row.get::<_, i64>(0)
        })
        .map_err(db_error)?
    } else {
        0
    };
    Ok((version, u64::try_from(documents).unwrap_or(0)))
}

fn refuse_newer_schema(version: i64) -> Result<(), BackupError> {
    if version > expected_schema_version() {
        return refused(format!(
            "the backup has schema version {version}, newer than this build understands ({}); upgrade furrowly",
            expected_schema_version()
        ));
    }
    Ok(())
}

/// Writes a verified snapshot of the index at `db` to `dest` and its manifest next to it.
/// Neither file may exist. The index is opened read-only and is not changed.
pub fn create(db: &Path, dest: &Path) -> Result<Manifest, BackupError> {
    let manifest_file = manifest_path(dest);
    if dest.exists() || manifest_file.exists() {
        return refused(format!(
            "{} or its manifest already exists; choose a new name (nothing is overwritten)",
            dest.display()
        ));
    }
    if !db.is_file() {
        return refused(format!("there is no index at {}", db.display()));
    }
    let Some(dest_name) = dest.file_name().map(|n| n.to_string_lossy().into_owned()) else {
        return refused("the destination must be a file name");
    };
    let dir = match dest.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let token = format!("{}-{nanos:x}", std::process::id());
    let tmp = dir.join(format!(".{dest_name}.tmp-{token}"));
    let tmp_manifest = dir.join(format!(".{dest_name}.manifest.tmp-{token}"));
    // A failure to create is not ours to clean up: the name may belong to someone else.
    create_new_private(&tmp)?;
    let manifest_handle = match create_new_private(&tmp_manifest) {
        Ok(handle) => handle,
        Err(error) => {
            let _ = std::fs::remove_file(&tmp);
            return Err(error.into());
        }
    };
    let mut published = Vec::new();
    let result = create_in(
        db,
        (&tmp, &tmp_manifest, manifest_handle),
        (dest, &manifest_file),
        &mut published,
    );
    // Only files this call created: its temporaries and whatever it already published.
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_file(&tmp_manifest);
    if result.is_err() {
        for path in published {
            let _ = std::fs::remove_file(path);
        }
    }
    result
}

/// Gives `tmp` its final name without ever replacing an existing file.
fn publish(tmp: &Path, to: &Path) -> Result<(), BackupError> {
    match std::fs::hard_link(tmp, to) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => refused(format!(
            "{} already exists; choose a new name (nothing is overwritten)",
            to.display()
        )),
        // A file system without hard links: fall back to a rename, guarded as well as it can be.
        Err(_) if !to.exists() => Ok(std::fs::rename(tmp, to)?),
        Err(error) => Err(error.into()),
    }
}

fn create_in(
    db: &Path,
    (tmp, tmp_manifest, mut manifest_handle): (&Path, &Path, File),
    (dest, manifest_file): (&Path, &Path),
    published: &mut Vec<PathBuf>,
) -> Result<Manifest, BackupError> {
    let Some(tmp_text) = tmp.to_str() else {
        return refused("the destination path must be valid UTF-8");
    };
    // `VACUUM INTO` accepts an existing empty file, so the snapshot is 0600 from the start.
    let conn = open_read_only(db).map_err(|error| match error.sqlite_error_code() {
        Some(ErrorCode::CannotOpen) => BackupError::Refused(format!(
            "cannot open {} for reading (a WAL index needs a writable directory)",
            db.display()
        )),
        _ => db_error(error),
    })?;
    conn.execute("VACUUM INTO ?1", [tmp_text])
        .map_err(db_error)?;
    drop(conn);
    let (schema_version, documents) = snapshot_facts(tmp, true)?;
    let manifest = Manifest {
        backup_format: BACKUP_FORMAT,
        schema_version,
        furrowly_version: env!("CARGO_PKG_VERSION").to_owned(),
        created_at: now(),
        documents,
        sha256: sha256_file(tmp)?,
        exclusions: EXCLUSIONS.iter().map(|s| (*s).to_owned()).collect(),
    };
    // Windows refuses FlushFileBuffers on a read-only handle (access denied), so open to write.
    OpenOptions::new().write(true).open(tmp)?.sync_all()?;
    manifest_handle.write_all(&serde_json::to_vec_pretty(&manifest).map_err(io::Error::other)?)?;
    manifest_handle.write_all(b"\n")?;
    manifest_handle.sync_all()?;
    drop(manifest_handle);
    publish(tmp_manifest, manifest_file)?;
    published.push(manifest_file.to_path_buf());
    publish(tmp, dest)?;
    published.push(dest.to_path_buf());
    Ok(manifest)
}

fn read_manifest(file: &Path) -> Result<Manifest, BackupError> {
    let path = manifest_path(file);
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return refused(format!(
                "{} is missing; a backup cannot be verified without its manifest",
                path.display()
            ));
        }
        Err(error) => return Err(error.into()),
    };
    let manifest: Manifest = serde_json::from_slice(&bytes)
        .or_else(|_| refused("the manifest is damaged or is not a Furrowly manifest"))?;
    if manifest.backup_format == 0 || manifest.backup_format > BACKUP_FORMAT {
        return refused(format!(
            "the backup format {} is not one this build reads (it reads up to {BACKUP_FORMAT}); upgrade furrowly",
            manifest.backup_format
        ));
    }
    refuse_newer_schema(manifest.schema_version)?;
    Ok(manifest)
}

/// The snapshot at `path` against its manifest: checksum, schema version, `quick_check`.
fn check_snapshot(path: &Path, manifest: &Manifest) -> Result<(), BackupError> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return refused(format!("{} is not a file", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return refused(format!("{} does not exist", path.display()));
        }
        Err(error) => return Err(error.into()),
    }
    if sha256_file(path)? != manifest.sha256 {
        return refused(
            "the checksum does not match the manifest: the backup is damaged or truncated",
        );
    }
    let (version, documents) = snapshot_facts(path, true)?;
    refuse_newer_schema(version)?;
    if version != manifest.schema_version || documents != manifest.documents {
        return refused(
            "the backup does not match its manifest (schema version or document count)",
        );
    }
    Ok(())
}

/// Checks a backup file against its manifest. Reads only.
pub fn verify(file: &Path) -> Result<Manifest, BackupError> {
    let manifest = read_manifest(file)?;
    check_snapshot(file, &manifest)?;
    Ok(manifest)
}

#[derive(Debug, Clone, Copy)]
pub struct RestoreOptions {
    /// Verify and report; change nothing.
    pub dry_run: bool,
    /// How long jobs cancelled by a carried-over key revocation are kept (`api.job_retention_hours`).
    pub job_retention_secs: i64,
}

impl Default for RestoreOptions {
    fn default() -> Self {
        Self {
            dry_run: false,
            job_retention_secs: 24 * 3600,
        }
    }
}

#[derive(Debug)]
pub struct RestoreOutcome {
    pub manifest: Manifest,
    pub dry_run: bool,
    /// Where the previous index is (or, for a dry run, would be) kept; `None` if there was none.
    pub previous: Option<PathBuf>,
    /// Team key state carried over from the replaced index; `None` for a dry run.
    pub keys: Option<KeyCarry>,
}

/// What a restore did to team keys after the swap (I2). A backup holds the key rows as they
/// were then, so without this a key revoked since would authenticate again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyCarry {
    /// Compared with the replaced index: `revoked` keys were revoked there or did not exist
    /// there, `expiry_carried` keys took its earlier expiry; `live` keys can authenticate now.
    /// `expiry_sweep_failed`: the revocations and expiries above were applied, but tearing
    /// down the work of keys already past their expiry failed (the runners retry it on every
    /// pass; such keys cannot authenticate either way).
    Carried {
        revoked: Vec<String>,
        expiry_carried: Vec<String>,
        live: Vec<String>,
        expiry_sweep_failed: Option<String>,
    },
    /// Not compared (no previous index, or it could not be read, or the update failed):
    /// nothing was revoked. `live` keys can authenticate now; `reason` says why.
    Unchecked { reason: String, live: Vec<String> },
}

/// The key rows of the replaced index, read without writing to it. No `api_keys` table: no
/// keys. Missing `expires_at` (an index older than v10): no expiries.
///
/// The kept index must stay exactly as it was (a damaged one is kept for inspection, sidecars
/// included), so it is opened only when it is a plain SQLite file with no `-wal`, `-shm` or
/// `-journal` next to it, which a read-only connection leaves untouched.
fn read_prior_keys(previous: &Path) -> Result<Vec<crate::team::PriorKey>, String> {
    let mut head = [0u8; 16];
    let is_sqlite = File::open(previous)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok()
        && &head == b"SQLite format 3\0";
    if !is_sqlite {
        return Err("it is not a SQLite database".to_owned());
    }
    if let Some(side) = ["-wal", "-shm", "-journal"]
        .iter()
        .find(|s| sidecar(previous, s).exists())
    {
        return Err(format!(
            "it has a {side} file next to it, so it was left untouched"
        ));
    }
    open_read_only(previous)
        .and_then(|conn| prior_keys_in(&conn))
        .map_err(|e| e.to_string())
}

/// The key rows of the index `conn` is open on (see [`read_prior_keys`]); reads only.
fn prior_keys_in(conn: &Connection) -> rusqlite::Result<Vec<crate::team::PriorKey>> {
    {
        let has = |sql: &str| -> rusqlite::Result<bool> { conn.query_row(sql, [], |r| r.get(0)) };
        if !has(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'api_keys')",
        )? {
            return Ok(Vec::new());
        }
        let expiry = if has(
            "SELECT EXISTS (SELECT 1 FROM pragma_table_info('api_keys') WHERE name = 'expires_at')",
        )? {
            "expires_at"
        } else {
            "NULL"
        };
        let mut stmt = conn.prepare(&format!("SELECT id, revoked_at, {expiry} FROM api_keys"))?;
        stmt.query_map([], |row| {
            Ok(crate::team::PriorKey {
                id: row.get(0)?,
                revoked_at: row.get(1)?,
                expires_at: row.get(2)?,
            })
        })?
        .collect()
    }
}

/// The ids of keys that can authenticate in `db` at `at`.
fn live_keys(db: &Path, at: i64) -> Result<Vec<String>, String> {
    let store = Store::open(db).map_err(|e| e.to_string())?;
    let keys = store.list_api_keys().map_err(|e| e.to_string())?;
    Ok(keys
        .into_iter()
        .filter(|k| k.is_live(at))
        .map(|k| k.id)
        .collect())
}

/// What [`stage_key_carry`] did to the staged copy before the swap.
enum Staged {
    NoPrevious,
    Unreadable(String),
    Failed(String),
    /// The carry committed in the copy, but setting the copy back to journal mode DELETE
    /// failed or left another mode, so it may not be one file: the restore stops before any
    /// rename ([`stage_verdict`]), and the live index is unchanged.
    NotOneFile(String),
    Carried(crate::team::CarriedKeys),
}

/// The staged carry from its two separate steps: `carried`, the committed key update (or the
/// error that committed nothing), then `delete_mode`, which sets the copy back to journal mode
/// DELETE and answers the mode SQLite reports. It runs only after a carry that committed, so
/// after a failed carry the copy stays in the WAL mode `Store::open` set (harmless: a clean
/// close leaves no sidecar, `stage_verdict` still checks that, and the live index runs in WAL).
fn carry_staged(
    carried: Result<crate::team::CarriedKeys, crate::store::StoreError>,
    delete_mode: impl FnOnce() -> rusqlite::Result<String>,
) -> Staged {
    let carried = match carried {
        Ok(carried) => carried,
        Err(e) => return Staged::Failed(e.to_string()),
    };
    match delete_mode() {
        Ok(mode) if mode.eq_ignore_ascii_case("delete") => Staged::Carried(carried),
        Ok(mode) => Staged::NotOneFile(format!("its journal mode stayed {mode}")),
        Err(e) => Staged::NotOneFile(e.to_string()),
    }
}

/// Whether the staged `copy` may move in: the team key state must have been carried (or there
/// must have been no previous index), and the copy must be one file, as it was staged and
/// verified. A carry that could not read the replaced index or update the copy, a copy the
/// carry could not set back to journal mode DELETE, or one that kept a sidecar stops the
/// restore here, before anything was renamed.
fn stage_verdict(copy: &Path, staged: &Staged) -> Result<(), BackupError> {
    match staged {
        Staged::NoPrevious | Staged::Carried(_) => {}
        Staged::Unreadable(e) => {
            return Err(BackupError::Io(io::Error::other(format!(
                "the team key state of the index being replaced could not be read ({e}), so keys revoked since the backup was made could become live again; nothing was changed. To restore anyway, move the existing index and any -wal, -shm or -journal files aside first, then revoke any team keys that should not work"
            ))));
        }
        Staged::Failed(e) => {
            return Err(BackupError::Io(io::Error::other(format!(
                "the restored copy's team keys could not be updated from the index being replaced ({e}), so keys revoked since the backup was made could become live again; nothing was changed. Check free disk space and the index, then retry"
            ))));
        }
        Staged::NotOneFile(e) => {
            return Err(BackupError::Io(io::Error::other(format!(
                "the restored copy's team keys were updated, but it could not be set back to one file ({e}); nothing was changed"
            ))));
        }
    }
    match ["-wal", "-shm", "-journal"]
        .iter()
        .find(|s| sidecar(copy, s).exists())
    {
        Some(side) => Err(BackupError::Io(io::Error::other(format!(
            "the restored copy kept a {side} file after its team keys were updated; nothing was changed"
        )))),
        None => Ok(()),
    }
}

/// Applies the key state of the index being replaced to the staged `copy` (I2, N3), before the
/// copy moves in, so the restored index never sits at the live name with a revoked key live.
/// Called by [`swap`] right after it quiesced the live index: `held` is the connection holding
/// its exclusive lock (`None`: no index, or one too damaged to open, read read-only as
/// [`read_prior_keys`] does). Only the staged copy is written; the live index is only read.
/// The copy is opened for writing only when a key row would change (otherwise it stays
/// byte-exact), and is then left as one file (journal mode DELETE), as it was staged.
fn stage_key_carry(
    db: &Path,
    copy: &Path,
    held: Option<&Connection>,
    job_retention_secs: i64,
) -> Staged {
    let prior = match held {
        Some(conn) => prior_keys_in(conn).map_err(|e| e.to_string()),
        None if !db.exists() => return Staged::NoPrevious,
        None => read_prior_keys(db),
    };
    let prior = match prior {
        Ok(prior) => prior,
        Err(e) => return Staged::Unreadable(e),
    };
    // Nothing to change: the copy stays byte-exact as staged (and verified).
    match open_read_only(copy).and_then(|conn| prior_keys_in(&conn)) {
        Ok(restored) if !crate::team::carry_needed(&prior, &restored) => {
            return Staged::Carried(crate::team::CarriedKeys::default());
        }
        Ok(_) => {}
        Err(e) => return Staged::Failed(e.to_string()),
    }
    // Store::open migrates an older backup here, under the live index's lock; `open_index`
    // would migrate it after the swap anyway, so only the lock is held a little longer.
    match Store::open(copy) {
        Err(e) => Staged::Failed(e.to_string()),
        Ok(mut store) => {
            let carried = store.carry_key_state(&prior, now(), job_retention_secs);
            // One complete file again before it moves in (Store::open left it in WAL mode).
            carry_staged(carried, || {
                store
                    .conn()
                    .query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))
            })
        }
    }
}

/// The outcome of the staged carry, with the keys that can authenticate in `db` now.
/// `previous` is where the replaced index is kept since the swap.
fn key_outcome(db: &Path, previous: &Path, staged: Staged) -> KeyCarry {
    let at = now();
    let unchecked = |reason: String| {
        let (reason, live) = match live_keys(db, at) {
            Ok(live) => (reason, live),
            Err(e) => (
                format!("{reason}; the live keys could not be listed either ({e})"),
                Vec::new(),
            ),
        };
        KeyCarry::Unchecked { reason, live }
    };
    match staged {
        Staged::NoPrevious => unchecked(
            "there was no previous index to compare with, so no key was revoked".to_owned(),
        ),
        Staged::Unreadable(e) => unchecked(format!(
            "the index being replaced (now kept at {}) could not be read ({e}), so no key was revoked",
            previous.display()
        )),
        Staged::Failed(e) => unchecked(format!(
            "updating the restored keys failed ({e}), so no key was revoked"
        )),
        // `stage_verdict` stops the restore before the swap for this one.
        Staged::NotOneFile(e) => unchecked(format!(
            "the restored keys were updated, but the copy could not be set back to one file ({e})"
        )),
        Staged::Carried(carried) => match live_keys(db, at) {
            Ok(live) => KeyCarry::Carried {
                revoked: carried.revoked,
                expiry_carried: carried.expiry_carried,
                live,
                expiry_sweep_failed: carried.expiry_sweep_failed,
            },
            Err(e) => KeyCarry::Unchecked {
                reason: format!(
                    "revocations were carried over ({} revoked) but the live keys could not be listed ({e})",
                    carried.revoked.len()
                ),
                live: Vec::new(),
            },
        },
    }
}

/// Replaces the index at `db` with the backup `file`.
///
/// The caller must have refused already when a core runs. This takes the crawl and vectors
/// locks, and refuses while any other connection has the index open, for the length of the swap.
pub fn restore(
    file: &Path,
    db: &Path,
    options: RestoreOptions,
) -> Result<RestoreOutcome, BackupError> {
    restore_with(file, db, options, &RealFs)
}

const IN_USE: &str = "another process has the index open (`furrowly mcp`, `furrowly api`, an agent or another command); close it and retry";

/// The file operations a restore performs after verification, so a test can make one fail.
pub(crate) trait Fs {
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    /// A second name for the file at `from`; fails when `to` exists.
    fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()>;
    /// Removes one name of a file that has another name (never the last one).
    fn remove_link(&self, path: &Path) -> io::Result<()>;
    /// Turns the live index into one complete file (WAL folded in, journal mode DELETE) and
    /// holds an exclusive lock on it. `Err` means someone else has it open. `None`: nothing to
    /// hold (no index, or one too damaged to open, which restore exists to replace).
    fn quiesce(&self, db: &Path) -> Result<Option<Connection>, BackupError>;
    /// Opens the index the way a normal start does; `Err` means it is not usable.
    fn open_index(&self, db: &Path) -> Result<(), BackupError>;
}

struct RealFs;

impl Fs for RealFs {
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::hard_link(from, to)
    }

    fn remove_link(&self, path: &Path) -> io::Result<()> {
        std::fs::remove_file(path)
    }

    fn quiesce(&self, db: &Path) -> Result<Option<Connection>, BackupError> {
        if !db.exists() {
            return Ok(None);
        }
        // Opening a file that is not a database can make SQLite delete its `-wal`; a damaged
        // index is kept exactly as it is, sidecars included.
        let mut head = [0u8; 16];
        if File::open(db)?.read_exact(&mut head).is_err() || &head != b"SQLite format 3\0" {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(
            db,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(db_error)?;
        conn.busy_timeout(std::time::Duration::from_secs(1))
            .map_err(db_error)?;
        let run = || -> rusqlite::Result<bool> {
            // Leaving WAL mode needs the only connection (SQLite answers BUSY otherwise) and
            // checkpoints the whole WAL into the main file first; nothing changes on a refusal.
            let mode: String = conn.query_row("PRAGMA journal_mode = DELETE", [], |r| r.get(0))?;
            conn.execute_batch("BEGIN EXCLUSIVE")?;
            Ok(mode == "delete")
        };
        match run() {
            Ok(true) => Ok(Some(conn)),
            Ok(false) => refused(IN_USE),
            Err(error) => quiesce_error(db, error).map(|()| None),
        }
    }

    fn open_index(&self, db: &Path) -> Result<(), BackupError> {
        match Store::open(db) {
            Ok(store) => {
                drop(store);
                snapshot_facts(db, false).map(drop)
            }
            Err(error) => refused(format!("the restored index does not open: {error}")),
        }
    }
}

/// What a SQLite error while leaving WAL mode means: another connection (a refusal), a damaged
/// index (`Ok`: it is swapped as it is), or a failure that stops the restore.
fn quiesce_error(db: &Path, error: rusqlite::Error) -> Result<(), BackupError> {
    match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => refused(IN_USE),
        Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase) => Ok(()),
        _ => Err(quiesce_failure(db, error)),
    }
}

/// Any other failure while folding the WAL in (a full disk, an I/O error). Leaving WAL mode
/// failed, so the index is as it was; say so and what to fix. Not a refusal (exit 1).
fn quiesce_failure(db: &Path, error: rusqlite::Error) -> BackupError {
    let dir = db.parent().unwrap_or(Path::new("."));
    BackupError::Io(io::Error::other(format!(
        "could not fold the index's write-ahead log into {} before the swap ({error}); nothing was changed. \
         Free disk space in {} (folding the log in can need about as much free space as the `-wal` file) \
         or check that the folder is writable, check the disk with `furrowly doctor`, then retry",
        db.display(),
        dir.display()
    )))
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Makes the renames durable (Unix; Windows cannot open a directory).
fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(handle) = File::open(dir) {
        let _ = handle.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

/// `<name>.pre-restore-<stamp>`, or with `-1`, `-2`... when that, or its `-wal` or `-shm`,
/// already exists: an earlier pre-restore index is never overwritten.
fn fresh_previous(dir: &Path, name: &str, at: i64) -> PathBuf {
    fresh_name(dir, name, "pre-restore", at)
}

/// `<name>.<kind>-<stamp>`, made unique the same way as [`fresh_previous`].
fn fresh_name(dir: &Path, name: &str, kind: &str, at: i64) -> PathBuf {
    let base = format!("{name}.{kind}-{}", stamp(at));
    (0..)
        .map(|n| match n {
            0 => dir.join(&base),
            n => dir.join(format!("{base}-{n}")),
        })
        .find(|candidate| SIDECARS.iter().all(|s| !sidecar(candidate, s).exists()))
        .expect("an unused name exists")
}

fn try_lock(dir: &Path, name: &str, holder: &str) -> Result<File, BackupError> {
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join(name))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => refused(format!(
            "{holder} is running ({name} is held); try again shortly"
        )),
        Err(std::fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

pub(crate) fn restore_with(
    file: &Path,
    db: &Path,
    options: RestoreOptions,
    fs: &dyn Fs,
) -> Result<RestoreOutcome, BackupError> {
    let manifest = verify(file)?;
    let Some(dir) = db.parent() else {
        return refused("the index path has no directory");
    };
    let at = now();
    let name = db.file_name().map_or_else(
        || "index.db".to_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    if options.dry_run {
        return Ok(RestoreOutcome {
            manifest,
            dry_run: true,
            previous: db.exists().then(|| fresh_previous(dir, &name, at)),
            keys: None,
        });
    }
    std::fs::create_dir_all(dir)?;
    let _crawl = try_lock(dir, "crawl.lock", "a crawl")?;
    let _vectors = try_lock(dir, "vectors.lock", "the semantic indexer")?;
    let previous_path = fresh_previous(dir, &name, at);
    let previous = db.exists().then(|| previous_path.clone());

    // Copy into the data directory (same file system, so the final rename is atomic), then
    // verify the copy and not just the source.
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let copy = dir.join(format!("{name}.restore-{}-{nanos:x}.tmp", stamp(at)));
    // A failure to create is not ours to clean up.
    let out = create_new_private(&copy)?;
    if let Err(error) = stage_copy(file, out, &copy, &manifest) {
        let _ = std::fs::remove_file(&copy);
        return Err(error);
    }
    let mut staged = None;
    let mut stage = |held: Option<&Connection>| {
        let carry = stage_key_carry(db, &copy, held, options.job_retention_secs);
        let verdict = stage_verdict(&copy, &carry);
        staged = Some(carry);
        verdict
    };
    if let Err(error) = swap(db, &copy, &previous_path, fs, &mut stage) {
        // The copy and anything the carry left next to it are ours.
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = std::fs::remove_file(sidecar(&copy, suffix));
        }
        return Err(error);
    }
    // The swap succeeded and the restored index opened, already carried; the locks are held.
    let keys = key_outcome(db, &previous_path, staged.unwrap_or(Staged::NoPrevious));
    Ok(RestoreOutcome {
        manifest,
        dry_run: false,
        previous,
        keys: Some(keys),
    })
}

fn stage_copy(
    file: &Path,
    mut out: File,
    copy: &Path,
    manifest: &Manifest,
) -> Result<(), BackupError> {
    io::copy(&mut File::open(file)?, &mut out)?;
    out.sync_all()?;
    drop(out);
    check_snapshot(copy, manifest)
}

/// Whether `a` and `b` are two names of one file. Unknown (false) where it cannot be told.
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::metadata(a), std::fs::metadata(b)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }
    #[cfg(windows)]
    {
        // The volume serial number and file index name a file the way dev and inode do.
        fn id(path: &Path) -> Option<(u32, u32, u32)> {
            use std::os::windows::io::AsRawHandle;
            use windows_sys::Win32::Storage::FileSystem::{
                BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
            };
            let file = File::open(path).ok()?;
            // SAFETY: BY_HANDLE_FILE_INFORMATION is plain data; zeroed is a valid value.
            let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
            // SAFETY: the handle stays open while `file` lives; `info` is valid and writable.
            let ok = unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) };
            (ok != 0).then_some((
                info.dwVolumeSerialNumber,
                info.nFileIndexHigh,
                info.nFileIndexLow,
            ))
        }
        matches!((id(a), id(b)), (Some(x), Some(y)) if x == y)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (a, b);
        false
    }
}

/// A file system that cannot make hard links (FAT and exFAT answer like this).
fn links_unsupported(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
    )
}

/// How the previous index's main file was set aside.
#[derive(Clone, Copy, PartialEq)]
enum Kept {
    /// No live index.
    Nothing,
    /// `previous` is a second name for it; the live name still points at it.
    Linked,
    /// Renamed to `previous` (no hard links here): the live name is absent until the copy
    /// moves in.
    Renamed,
}

/// Quiesces the live index and, under its exclusive lock and before any rename, calls `stage`
/// (which may change only `copy`; an error from it ends the swap with nothing changed).
/// Then sets the previous index aside as `previous`, moves `copy` in, opens it, and puts everything
/// back if any step fails. No data is ever deleted here: the only removal is of a second name
/// of a file that still has its first one.
///
/// The live index is first made one complete file under an exclusive lock held to the end, so
/// no `-wal` of the old index can sit under the live name next to another database. Its main
/// file then gets a second name (`previous`), its sidecars (a damaged index's, which cannot be
/// quiesced) move next to that name, and the copy replaces the live name in one atomic rename:
/// the live name always holds the old index or the restored one, so no other process can
/// create a fresh index there mid-swap. Only where hard links are unsupported is the main file
/// renamed instead, which leaves the live name absent between that rename and the next.
///
/// If the restored copy does not open it is set aside (see [`SetAside`]) and the previous
/// index put back; with no previous index the live name ends absent, as it started. When
/// that cannot be done cleanly the restored file stays whole at the live name and the error
/// says where the previous index is.
fn swap(
    db: &Path,
    copy: &Path,
    previous: &Path,
    fs: &dyn Fs,
    stage: &mut dyn FnMut(Option<&Connection>) -> Result<(), BackupError>,
) -> Result<(), BackupError> {
    let held = fs.quiesce(db)?;
    // Under the exclusive lock and before any rename: an error here changes nothing.
    stage(held.as_ref())?;
    // Windows cannot replace a file that is open (see docs/backup-and-recovery.md), so close
    // it there now. A value moved in only one branch is otherwise dropped at the end of the
    // function, after the renames, which is what made every Windows restore fail.
    let _held = if cfg!(windows) {
        drop(held);
        None
    } else {
        held
    };
    let dir = db.parent().unwrap_or(Path::new("."));
    let mut kept = Kept::Nothing;
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    // Puts the previous index back: the main file first, so its sidecars never sit next to
    // another database under the live name. `installed`: the copy is at the live name.
    let rollback = |kept: Kept, moved: &[(PathBuf, PathBuf)], installed: bool| {
        let main_back = match kept {
            Kept::Nothing => true,
            Kept::Linked if !installed => {
                // The live name still holds it; drop only the second name, and only when it
                // is provably the same file.
                if same_file(db, previous) {
                    let _ = fs.remove_link(previous);
                }
                true
            }
            Kept::Linked | Kept::Renamed => fs.rename(previous, db).is_ok(),
        };
        if main_back {
            for (from, to) in moved.iter().rev() {
                let _ = fs.rename(to, from);
            }
        }
        sync_dir(dir);
        main_back
    };
    if db.exists() {
        match fs.hard_link(db, previous) {
            Ok(()) => kept = Kept::Linked,
            Err(error) if links_unsupported(&error) => {
                fs.rename(db, previous)?;
                kept = Kept::Renamed;
            }
            Err(error) => return Err(error.into()),
        }
    }
    for suffix in &SIDECARS[1..] {
        let live = sidecar(db, suffix);
        if !live.exists() {
            continue;
        }
        let aside = sidecar(previous, suffix);
        if let Err(error) = fs.rename(&live, &aside) {
            rollback(kept, &moved, false);
            return Err(error.into());
        }
        moved.push((live, aside));
    }
    if let Err(error) = fs.rename(copy, db) {
        rollback(kept, &moved, false);
        return Err(error.into());
    }
    sync_dir(dir);
    if let Err(error) = fs.open_index(db) {
        // Keep the restored file for inspection under another name; never delete it.
        let name = db
            .file_name()
            .map_or_else(|| "index.db".into(), |n| n.to_string_lossy().into_owned());
        let failed = fresh_name(dir, &name, "restore-failed", now());
        let Some(aside) = SetAside::make(db, &failed, kept, fs) else {
            sync_dir(dir);
            return Err(changed(with_note(
                error,
                &left_in_place(db, kept, previous),
            )));
        };
        if !rollback(kept, &moved, true) {
            // The previous index did not go back: keep the restored file whole at the live
            // name rather than leave it with two names or without its sidecars.
            aside.undo(db, &failed, fs);
            sync_dir(dir);
            return Err(changed(with_note(
                error,
                &left_in_place(db, kept, previous),
            )));
        }
        return Err(error);
    }
    Ok(())
}

/// The restored file that did not open, moved to `failed` with its sidecars.
struct SetAside {
    /// `failed` is a second name; the live name still holds the restored file.
    linked: bool,
    /// Restored sidecars moved next to `failed`, as (live name, new name).
    sidecars: Vec<(PathBuf, PathBuf)>,
}

impl SetAside {
    /// With a previous index to put back, `failed` is first a second name, so the live name
    /// stays present until the previous index replaces it (a rename where links fail). With
    /// none, the live name was absent before the restore: a plain rename makes it so again
    /// and never leaves one file with two names. `None` when the restored file and all its
    /// sidecars cannot be moved: it is then left whole at the live name.
    ///
    /// The sidecars move before the main file, so a crash in between leaves the restored main
    /// at the live name without (some of) its sidecars, never a `-wal` or `-shm` at the live
    /// name with no main next to it.
    fn make(db: &Path, failed: &Path, kept: Kept, fs: &dyn Fs) -> Option<SetAside> {
        let mut sidecars = Vec::new();
        let put_back = |sidecars: &[(PathBuf, PathBuf)]| {
            for (from, to) in sidecars.iter().rev() {
                let _ = fs.rename(to, from);
            }
        };
        for suffix in &SIDECARS[1..] {
            let restored = sidecar(db, suffix);
            if !restored.exists() {
                continue;
            }
            let to = sidecar(failed, suffix);
            if fs.rename(&restored, &to).is_err() {
                put_back(&sidecars);
                return None;
            }
            sidecars.push((restored, to));
        }
        let linked = kept != Kept::Nothing && fs.hard_link(db, failed).is_ok();
        if !linked && fs.rename(db, failed).is_err() {
            put_back(&sidecars);
            return None;
        }
        Some(SetAside { linked, sidecars })
    }

    /// Puts the restored file back at the live name: the main file first, then its sidecars,
    /// then drops the extra name once it is provably a second name with no sidecars of its own.
    fn undo(&self, db: &Path, failed: &Path, fs: &dyn Fs) {
        if !self.linked && fs.rename(failed, db).is_err() {
            return;
        }
        let mut all_back = true;
        for (from, to) in self.sidecars.iter().rev() {
            all_back &= fs.rename(to, from).is_ok();
        }
        if self.linked && all_back && same_file(db, failed) {
            let _ = fs.remove_link(failed);
        }
    }
}

/// Where things are when a failed restore could not put the previous index back.
fn left_in_place(db: &Path, kept: Kept, previous: &Path) -> String {
    let db = db.display();
    if kept == Kept::Nothing {
        return format!(
            "; the restored index was left at {db}: move it and its -wal and -shm files aside \
             to start without an index"
        );
    }
    let previous = previous.display();
    format!(
        "; the restored index was left at {db} and the previous index is kept at {previous}. \
         To go back, stop every Furrowly program, move {db} and its -wal and -shm files aside, \
         then rename {previous} (and its -wal and -shm, if any) to {db}"
    )
}

/// A failed restore that left the restored file at the live name changed the index, so it
/// is never a refusal ("nothing was changed", exit 2): a refusal becomes an I/O failure
/// (exit 1) with the same message.
fn changed(error: BackupError) -> BackupError {
    match error {
        BackupError::Refused(message) => BackupError::Io(io::Error::other(message)),
        other => other,
    }
}

/// `error` with `note` appended to its message, of the same kind (exit code unchanged).
fn with_note(error: BackupError, note: &str) -> BackupError {
    match error {
        BackupError::Refused(message) => BackupError::Refused(format!("{message}{note}")),
        BackupError::Io(error) => {
            BackupError::Io(io::Error::new(error.kind(), format!("{error}{note}")))
        }
        BackupError::Db(error) => {
            BackupError::Io(io::Error::other(format!("database error: {error}{note}")))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    /// N6: the carry's own result says what was committed; switching the copy back to one
    /// file is judged on its own, and a failure there stops the restore with a true message.
    #[test]
    fn a_journal_mode_failure_after_the_carry_is_not_reported_as_nothing_revoked() {
        let carried = || {
            Ok(crate::team::CarriedKeys {
                revoked: vec!["k1".to_owned()],
                ..Default::default()
            })
        };
        let copy = Path::new("/tmp/furrowly.db.restore-x.tmp");
        for mode in [Err(rusqlite::Error::InvalidQuery), Ok("wal".to_owned())] {
            let staged = carry_staged(carried(), || mode);
            assert!(matches!(staged, Staged::NotOneFile(_)));
            let Err(error) = stage_verdict(copy, &staged) else {
                panic!("a copy that is not one file must stop the restore");
            };
            let text = error.to_string();
            assert!(text.contains("were updated"), "{text}");
            assert!(text.contains("nothing was changed"), "{text}");
            assert!(!text.contains("no key was revoked"), "{text}");
        }
        let Staged::Carried(keys) = carry_staged(carried(), || Ok("delete".to_owned())) else {
            panic!("a carried copy back in journal mode DELETE is carried");
        };
        assert_eq!(keys.revoked, ["k1"]);
        // A failed carry committed nothing, and the journal mode is then not touched.
        let failed = carry_staged(
            Err(crate::store::StoreError::Database(
                rusqlite::Error::InvalidQuery,
            )),
            || -> rusqlite::Result<String> { panic!("not asked after a failed carry") },
        );
        assert!(matches!(failed, Staged::Failed(_)));
    }

    #[test]
    fn an_unreadable_or_failed_carry_stops_the_restore_with_a_clear_error() {
        let copy = Path::new("/tmp/furrowly.db.restore-x.tmp");
        for staged in [
            Staged::Unreadable("not a SQLite database".to_owned()),
            Staged::Failed("disk I/O error".to_owned()),
        ] {
            let Err(error) = stage_verdict(copy, &staged) else {
                panic!("a key carry that did not happen must stop the restore");
            };
            let text = error.to_string();
            assert!(text.contains("team key"), "{text}");
            assert!(text.contains("nothing was changed"), "{text}");
            assert!(text.contains("revoked since the backup"), "{text}");
        }
        stage_verdict(copy, &Staged::NoPrevious).unwrap();
        stage_verdict(copy, &Staged::Carried(Default::default())).unwrap();
    }

    /// Fails the `n`th file operation (1-based; renames, links and unlinks count alike) or the
    /// open, so every step of the swap can be cut.
    struct Faulty {
        fail_rename: Option<usize>,
        fail_open: bool,
        /// Every operation from this one on fails too: the process "died" there.
        crash_from: Option<usize>,
        /// `hard_link` answers "not supported", as on FAT or exFAT.
        no_links: bool,
        /// A failing open leaves `-wal` and `-shm` next to the restored file, as a `Store`
        /// that got part way would.
        open_leaves_sidecars: bool,
        renames: Cell<usize>,
        /// When set, every operation checks that this path (the live index) exists before and
        /// after it runs, and `absent` records any moment it did not.
        watch: Option<PathBuf>,
        absent: Cell<bool>,
    }

    impl Faulty {
        fn new(fail_rename: Option<usize>, fail_open: bool) -> Faulty {
            Faulty {
                fail_rename,
                fail_open,
                crash_from: None,
                no_links: false,
                open_leaves_sidecars: false,
                renames: Cell::new(0),
                watch: None,
                absent: Cell::new(false),
            }
        }

        fn crash_from(n: usize) -> Faulty {
            Faulty {
                crash_from: Some(n),
                ..Faulty::new(None, false)
            }
        }

        fn watching(mut self, live: &Path) -> Faulty {
            self.watch = Some(live.to_path_buf());
            self
        }

        fn look(&self) {
            if let Some(live) = &self.watch
                && !live.exists()
            {
                self.absent.set(true);
            }
        }

        /// Counts one operation and says whether it fails.
        fn step(&self) -> io::Result<()> {
            self.look();
            self.renames.set(self.renames.get() + 1);
            if Some(self.renames.get()) == self.fail_rename
                || self.crash_from.is_some_and(|n| self.renames.get() >= n)
            {
                return Err(io::Error::other("injected failure"));
            }
            Ok(())
        }
    }

    impl Fs for Faulty {
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.step()?;
            std::fs::rename(from, to)?;
            self.look();
            Ok(())
        }

        fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.step()?;
            if self.no_links {
                return Err(io::Error::from(io::ErrorKind::Unsupported));
            }
            std::fs::hard_link(from, to)?;
            self.look();
            Ok(())
        }

        fn remove_link(&self, path: &Path) -> io::Result<()> {
            self.step()?;
            std::fs::remove_file(path)?;
            self.look();
            Ok(())
        }

        fn quiesce(&self, db: &Path) -> Result<Option<Connection>, BackupError> {
            RealFs.quiesce(db)
        }

        fn open_index(&self, db: &Path) -> Result<(), BackupError> {
            self.look();
            if self.fail_open {
                if self.open_leaves_sidecars {
                    std::fs::write(sidecar(db, "-wal"), RESTORED_WAL).unwrap();
                    std::fs::write(sidecar(db, "-shm"), RESTORED_SHM).unwrap();
                }
                return refused("injected open failure");
            }
            RealFs.open_index(db)
        }
    }

    const RESTORED_WAL: &[u8] = b"restored wal";
    const RESTORED_SHM: &[u8] = b"restored shm";

    fn index_with(dir: &Path, name: &str, docs: usize) -> PathBuf {
        let path = dir.join(name);
        let mut store = Store::open(&path).unwrap();
        for i in 0..docs {
            store
                .upsert(&crate::store::NewDocument {
                    url: crate::urlnorm::Url::parse(&format!("https://x.test/{name}/{i}")).unwrap(),
                    title: format!("t{i}"),
                    markdown: format!("body {i}"),
                    text: format!("body {i}"),
                    passages: vec![format!("body {i}")],
                    fetched_at: 1,
                    source: crate::store::DocSource::AgentFetch,
                })
                .unwrap();
        }
        path
    }

    /// The live index and the backup's contents, for "unchanged" assertions.
    fn count(path: &Path) -> i64 {
        let conn = open_read_only(path).unwrap();
        conn.query_row("SELECT count(*) FROM documents", [], |r| r.get(0))
            .unwrap()
    }

    fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let backup_dir = dir.path().join("b");
        std::fs::create_dir(&backup_dir).unwrap();
        let source = index_with(&backup_dir, "source.db", 3);
        let file = dir.path().join("backup.db");
        create(&source, &file).unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let live = index_with(&data, "furrowly.db", 1);
        (dir, file, live)
    }

    fn refusal<T: std::fmt::Debug>(result: Result<T, BackupError>) -> String {
        match result {
            Err(BackupError::Refused(message)) => message,
            other => panic!("expected a refusal, got {other:?}"),
        }
    }

    fn kept(live: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(live.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| {
                let name = p.file_name().unwrap().to_string_lossy();
                name.contains(".pre-restore-") && !name.ends_with("-wal") && !name.ends_with("-shm")
            })
            .collect()
    }

    #[test]
    fn a_failing_swap_at_any_rename_leaves_the_original_intact() {
        // Operations: a second name for the index (one complete file after quiescing), then
        // the copy moving in over the live name.
        for failing in 1..=2 {
            let (_dir, file, live) = setup();

            let result = restore_with(
                &file,
                &live,
                RestoreOptions::default(),
                &Faulty::new(Some(failing), false),
            );
            assert!(result.is_err(), "rename {failing} must fail the restore");
            assert_eq!(count(&live), 1, "rename {failing}");
            assert!(
                kept(&live).is_empty(),
                "rename {failing} leaves no stray file"
            );
            let leftovers: Vec<_> = std::fs::read_dir(live.parent().unwrap())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|n| n.contains(".tmp"))
                .collect();
            assert!(leftovers.is_empty(), "{leftovers:?}");
        }
    }

    /// A live index whose newest commits exist only in its `-wal` (a copy of the files of a
    /// running writer, i.e. what a crash leaves behind). Returns the live path and its rows.
    fn live_with_frames_only_in_the_wal(data: &Path, docs: usize) -> PathBuf {
        let scratch = data.join("scratch");
        std::fs::create_dir(&scratch).unwrap();
        let writer = index_with(&scratch, "furrowly.db", docs);
        let live = data.join("furrowly.db");
        // `index_with` closed its store, which checkpointed; reopen and write without closing.
        let mut store = Store::open(&writer).unwrap();
        store
            .upsert(&crate::store::NewDocument {
                url: crate::urlnorm::Url::parse("https://x.test/wal-only").unwrap(),
                title: "t".into(),
                markdown: "wal only".into(),
                text: "wal only".into(),
                passages: vec!["wal only".into()],
                fetched_at: 1,
                source: crate::store::DocSource::AgentFetch,
            })
            .unwrap();
        for suffix in SIDECARS {
            std::fs::copy(sidecar(&writer, suffix), sidecar(&live, suffix)).unwrap();
        }
        drop(store);
        assert!(std::fs::metadata(sidecar(&live, "-wal")).unwrap().len() > 0);
        live
    }

    #[test]
    fn a_crash_between_the_renames_keeps_the_previous_indexs_wal_rows() {
        let (dir, file, _) = setup();
        let data = dir.path().join("wal");
        std::fs::create_dir(&data).unwrap();
        let live = live_with_frames_only_in_the_wal(&data, 2);
        // The process dies after the first step.
        let result = restore_with(
            &file,
            &live,
            RestoreOptions::default(),
            &Faulty::crash_from(2),
        );
        assert!(result.is_err());
        // The next command to run opens the live name; it must not eat the old index's WAL.
        drop(Store::open(&live).unwrap());
        let previous = kept(&live);
        assert_eq!(previous.len(), 1, "{previous:?}");
        assert_eq!(
            count(&previous[0]),
            3,
            "the rows that were only in the WAL are kept"
        );
    }

    #[test]
    fn restore_refuses_while_another_connection_has_the_index_open() {
        let (dir, file, _) = setup();
        let data = dir.path().join("busy");
        std::fs::create_dir(&data).unwrap();
        let live = index_with(&data, "furrowly.db", 1);
        let held = Store::open(&live).unwrap();
        let before = std::fs::read(&live).unwrap();
        let message = refusal(restore(&file, &live, RestoreOptions::default()));
        assert!(message.contains("open"), "{message}");
        assert_eq!(std::fs::read(&live).unwrap(), before);
        assert!(kept(&live).is_empty());
        drop(held);
        restore(&file, &live, RestoreOptions::default()).unwrap();
    }

    #[test]
    fn a_damaged_live_index_is_refused_and_kept_with_its_sidecars() {
        let (_dir, file, live) = setup();
        let damaged = b"not a database at all, ".repeat(200);
        std::fs::write(&live, &damaged).unwrap();
        std::fs::write(sidecar(&live, "-wal"), b"junk wal").unwrap();
        std::fs::write(sidecar(&live, "-shm"), b"junk shm").unwrap();
        let error = restore(&file, &live, RestoreOptions::default()).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("team key"), "{message}");
        assert!(message.contains("nothing was changed"), "{message}");
        assert_eq!(std::fs::read(&live).unwrap(), damaged);
        assert_eq!(std::fs::read(sidecar(&live, "-wal")).unwrap(), b"junk wal");
        assert_eq!(std::fs::read(sidecar(&live, "-shm")).unwrap(), b"junk shm");
        assert!(kept(&live).is_empty());
    }

    #[test]
    fn an_earlier_pre_restore_index_or_its_sidecar_is_never_overwritten() {
        let (_dir, file, live) = setup();
        let dir = live.parent().unwrap();
        let first = restore(&file, &live, RestoreOptions::default())
            .unwrap()
            .previous
            .unwrap();
        // The user deleted the first pre-restore main file but left its -wal behind.
        std::fs::remove_file(&first).unwrap();
        std::fs::write(sidecar(&first, "-wal"), b"keep me").unwrap();
        // Same second: the stamp repeats, so the name must change.
        let second = restore(&file, &live, RestoreOptions::default())
            .unwrap()
            .previous
            .unwrap();
        assert_ne!(second, first);
        assert_eq!(std::fs::read(sidecar(&first, "-wal")).unwrap(), b"keep me");
        assert_eq!(kept(&live), [second]);
        let _ = dir;
    }

    #[test]
    fn publish_never_replaces_an_existing_file() {
        let dir = tempfile::tempdir().unwrap();
        let (tmp, to) = (dir.path().join("tmp"), dir.path().join("to"));
        std::fs::write(&tmp, b"new").unwrap();
        std::fs::write(&to, b"someone else's").unwrap();
        assert!(refusal(publish(&tmp, &to)).contains("already exists"));
        assert_eq!(std::fs::read(&to).unwrap(), b"someone else's");
        std::fs::remove_file(&to).unwrap();
        publish(&tmp, &to).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"new");
    }

    #[test]
    fn verify_and_dry_run_leave_no_wal_files_next_to_a_wal_mode_backup() {
        let (dir, file, live) = setup();
        // A hostile backup: a WAL-mode database with a manifest that matches it.
        let hostile = dir.path().join("hostile.backup");
        let wal_db = index_with(dir.path(), "wal.db", 2);
        std::fs::copy(&wal_db, &hostile).unwrap();
        let mut manifest = read_manifest(&file).unwrap();
        manifest.sha256 = sha256_file(&hostile).unwrap();
        std::fs::write(
            manifest_path(&hostile),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();
        assert!(refusal(verify(&hostile)).contains("WAL-mode"));
        assert!(
            refusal(restore(
                &hostile,
                &live,
                RestoreOptions {
                    dry_run: true,
                    ..RestoreOptions::default()
                }
            ))
            .contains("WAL-mode")
        );
        for suffix in ["-wal", "-shm"] {
            assert!(!sidecar(&hostile, suffix).exists(), "{suffix}");
        }
        assert_eq!(count(&live), 1);
    }

    #[test]
    fn an_index_that_does_not_open_is_replaced_by_the_original() {
        let (_dir, file, live) = setup();
        let result = restore_with(
            &file,
            &live,
            RestoreOptions::default(),
            &Faulty::new(None, true),
        );
        assert!(result.is_err());
        assert_eq!(count(&live), 1);
        assert!(kept(&live).is_empty(), "the previous index moved back");
        let failed = std::fs::read_dir(live.parent().unwrap()).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".restore-failed-")
        });
        assert!(failed, "the restored file is kept, not deleted");
    }

    /// Records, at the moment the restored copy is renamed over the live name, whether the
    /// key `id` is already revoked in it and whether the copy has sidecars.
    struct PeekKeys {
        db: PathBuf,
        id: String,
        seen: std::cell::RefCell<Option<(Option<i64>, bool)>>,
    }

    impl Fs for PeekKeys {
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            if to == self.db && from.to_string_lossy().contains(".restore-") {
                let sidecars = ["-wal", "-shm", "-journal"]
                    .iter()
                    .any(|s| sidecar(from, s).exists());
                let revoked = open_read_only(from)
                    .unwrap()
                    .query_row(
                        "SELECT revoked_at FROM api_keys WHERE id = ?1",
                        [&self.id],
                        |r| r.get(0),
                    )
                    .unwrap();
                *self.seen.borrow_mut() = Some((revoked, sidecars));
            }
            RealFs.rename(from, to)
        }

        fn hard_link(&self, from: &Path, to: &Path) -> io::Result<()> {
            RealFs.hard_link(from, to)
        }

        fn remove_link(&self, path: &Path) -> io::Result<()> {
            RealFs.remove_link(path)
        }

        fn quiesce(&self, db: &Path) -> Result<Option<Connection>, BackupError> {
            RealFs.quiesce(db)
        }

        fn open_index(&self, db: &Path) -> Result<(), BackupError> {
            RealFs.open_index(db)
        }
    }

    /// N3: the key carry is applied to the staged copy before it moves in, so the restored
    /// index never sits at the live name with a revoked key live (no window for a core that
    /// starts mid-restore), and the copy moves in as one file.
    #[test]
    fn the_restored_copy_is_already_carried_when_it_reaches_the_live_name() {
        let dir = tempfile::tempdir().unwrap();
        let data = dir.path().join("data");
        std::fs::create_dir(&data).unwrap();
        let live = index_with(&data, "furrowly.db", 1);
        let now = now();
        let leaked = Store::open(&live)
            .unwrap()
            .create_api_key("leaked", crate::team::Scope::Search, None, None, now)
            .unwrap()
            .id;
        let file = dir.path().join("keys.backup");
        create(&live, &file).unwrap();
        assert!(
            Store::open(&live)
                .unwrap()
                .revoke_api_key(&leaked, now - 5, 3600)
                .unwrap()
        );
        let fs = PeekKeys {
            db: live.clone(),
            id: leaked.clone(),
            seen: std::cell::RefCell::new(None),
        };
        let outcome = restore_with(&file, &live, RestoreOptions::default(), &fs).unwrap();
        let (revoked, sidecars) = fs.seen.borrow().expect("the copy moved in");
        assert_eq!(revoked, Some(now - 5), "revoked at its original time");
        assert!(!sidecars, "the copy moves in as one file");
        let Some(KeyCarry::Carried { revoked, live, .. }) = outcome.keys else {
            panic!("{:?}", outcome.keys);
        };
        assert_eq!(revoked, [leaked]);
        assert!(live.is_empty(), "{live:?}");
    }

    #[test]
    fn a_good_restore_keeps_the_previous_index() {
        let (_dir, file, live) = setup();
        let outcome = restore(&file, &live, RestoreOptions::default()).unwrap();
        assert_eq!(count(&live), 3);
        let previous = outcome.previous.unwrap();
        assert_eq!(count(&previous), 1);
        assert_eq!(kept(&live), [previous]);
    }

    /// The damaged index, `-wal` and `-shm` bytes of `live`, for "put back exactly" checks.
    fn damage(live: &Path) -> [Vec<u8>; 3] {
        std::fs::write(live, b"not a database at all, ".repeat(200)).unwrap();
        std::fs::write(sidecar(live, "-wal"), b"junk wal").unwrap();
        std::fs::write(sidecar(live, "-shm"), b"junk shm").unwrap();
        SIDECARS.map(|s| std::fs::read(sidecar(live, s)).unwrap())
    }

    #[test]
    fn a_damaged_index_with_sidecars_is_left_alone_before_any_rename() {
        for (failing, fail_open) in [(Some(1), false), (None, true)] {
            let (_dir, file, live) = setup();
            let before = damage(&live);
            let faulty = Faulty::new(failing, fail_open).watching(&live);
            let result = restore_with(&file, &live, RestoreOptions::default(), &faulty);
            let case = format!("op {failing:?}, open fails: {fail_open}");
            let error = result.unwrap_err().to_string();
            assert!(error.contains("team key"), "{case}: {error}");
            let after = SIDECARS.map(|s| std::fs::read(sidecar(&live, s)).unwrap());
            assert_eq!(after, before, "{case}");
            assert_eq!(faulty.renames.get(), 0, "{case}");
            assert!(kept(&live).is_empty(), "{case}: {:?}", kept(&live));
            assert!(!faulty.absent.get(), "{case}: the live name was absent");
        }
    }

    #[test]
    fn the_live_name_is_never_absent_during_a_restore() {
        // A good restore, and one whose open fails.
        for fail_open in [false, true] {
            let (_dir, file, live) = setup();
            let faulty = Faulty::new(None, fail_open).watching(&live);
            let result = restore_with(&file, &live, RestoreOptions::default(), &faulty);
            assert_eq!(result.is_ok(), !fail_open);
            assert!(!faulty.absent.get(), "open fails: {fail_open}");
        }
    }

    #[test]
    fn a_crash_at_any_step_leaves_a_whole_index_at_the_live_name() {
        // The backup holds 3 documents; the live index 5, the last one only in its WAL.
        // Operations: link the index, move the copy in; a crash at op 3 is after the swap.
        for n in 1..=3 {
            let (dir, file, _) = setup();
            let data = dir.path().join("wal");
            std::fs::create_dir(&data).unwrap();
            let live = live_with_frames_only_in_the_wal(&data, 4);
            let result = restore_with(
                &file,
                &live,
                RestoreOptions::default(),
                &Faulty::crash_from(n),
            );
            assert_eq!(result.is_err(), n <= 2, "crash at op {n}");
            // What the next command sees: the old index or the restored one, never a new one.
            drop(Store::open(&live).unwrap());
            let rows = count(&live);
            assert!(rows == 5 || rows == 3, "crash at op {n}: {rows} rows");
            if rows != 5 {
                let previous = kept(&live);
                assert_eq!(previous.len(), 1, "crash at op {n}");
                assert_eq!(count(&previous[0]), 5, "crash at op {n}");
            }
        }
    }

    #[test]
    fn a_file_system_without_hard_links_still_restores() {
        let (_dir, file, live) = setup();
        let faulty = Faulty {
            no_links: true,
            ..Faulty::new(None, false)
        };
        let outcome = restore_with(&file, &live, RestoreOptions::default(), &faulty).unwrap();
        assert_eq!(count(&live), 3);
        assert_eq!(count(&outcome.previous.unwrap()), 1);
    }

    #[test]
    fn a_full_disk_while_folding_the_wal_says_what_to_do() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("furrowly.db");
        for code in [rusqlite::ffi::SQLITE_FULL, rusqlite::ffi::SQLITE_IOERR] {
            let error = rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
            let failure = quiesce_error(&db, error).unwrap_err();
            assert!(!failure.is_refusal(), "an I/O failure is not a refusal");
            let message = failure.to_string();
            assert!(message.contains("nothing was changed"), "{message}");
            assert!(message.contains("disk space"), "{message}");
            assert!(message.contains("writable"), "{message}");
            assert!(
                message.contains(&dir.path().display().to_string()),
                "{message}"
            );
        }
    }

    fn restore_failed(live: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(live.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.to_string_lossy().contains(".restore-failed-"))
            .collect()
    }

    #[test]
    fn a_first_restore_that_does_not_open_leaves_no_index_at_the_live_name() {
        // No live index (a new machine). The restored copy does not open: the state before
        // the restore was "no index", so the live name must be absent again, with the failed
        // copy (one name only) and its sidecars kept for inspection.
        let (_dir, file, live) = setup();
        std::fs::remove_file(&live).unwrap();
        let faulty = Faulty {
            open_leaves_sidecars: true,
            ..Faulty::new(None, true)
        };
        let result = restore_with(&file, &live, RestoreOptions::default(), &faulty);
        assert!(result.is_err());
        for suffix in SIDECARS {
            assert!(
                !sidecar(&live, suffix).exists(),
                "{suffix} at the live name"
            );
        }
        let failed: Vec<_> = restore_failed(&live)
            .into_iter()
            .filter(|p| {
                !p.to_string_lossy().ends_with("-wal") && !p.to_string_lossy().ends_with("-shm")
            })
            .collect();
        assert_eq!(failed.len(), 1, "{failed:?}");
        assert_eq!(
            std::fs::read(&failed[0]).unwrap(),
            std::fs::read(&file).unwrap()
        );
        assert_eq!(
            std::fs::read(sidecar(&failed[0], "-wal")).unwrap(),
            RESTORED_WAL
        );
        assert_eq!(
            std::fs::read(sidecar(&failed[0], "-shm")).unwrap(),
            RESTORED_SHM
        );
        assert!(kept(&live).is_empty());
    }

    #[test]
    fn a_crash_while_setting_a_failed_restore_aside_never_leaves_sidecars_without_a_main() {
        // A first restore (no live index) or a file system without hard links: the restored
        // file that did not open is renamed away, not linked. Its -wal and -shm move first,
        // so a crash at any step leaves the restored main at the live name (with some or all
        // of its sidecars) or no live name at all, never a lone -wal or -shm that the next
        // start would pair with a fresh or the previous index.
        for no_links in [false, true] {
            for n in 1..=8 {
                let (_dir, file, live) = setup();
                if !no_links {
                    std::fs::remove_file(&live).unwrap();
                }
                let faulty = Faulty {
                    open_leaves_sidecars: true,
                    no_links,
                    crash_from: Some(n),
                    ..Faulty::new(None, true)
                };
                let _ = restore_with(&file, &live, RestoreOptions::default(), &faulty);
                let lone = SIDECARS[1..]
                    .iter()
                    .filter(|suffix| sidecar(&live, suffix).exists())
                    .collect::<Vec<_>>();
                assert!(
                    live.exists() || lone.is_empty(),
                    "no links: {no_links}, crash at op {n}: {lone:?} without a main"
                );
            }
        }
    }

    #[test]
    fn a_restored_sidecar_that_cannot_be_moved_keeps_the_restored_pair_together() {
        // Operations: link the index, move the copy in; the open fails and leaves -wal and
        // -shm; then move the restored -wal (op 3), its -shm (op 4), and link the restored
        // file aside (op 5). If a restored sidecar cannot move, putting the old main back
        // would pair it with the restored -wal: the restored file stays whole at the live
        // name instead, and the error says where the previous index is.
        for failing in [3, 4] {
            let (_dir, file, live) = setup();
            let faulty = Faulty {
                open_leaves_sidecars: true,
                ..Faulty::new(Some(failing), true)
            };
            let error = restore_with(&file, &live, RestoreOptions::default(), &faulty).unwrap_err();
            let case = format!("op {failing}");
            assert!(matches!(error, BackupError::Io(_)), "{case}: {error:?}");
            let message = error.to_string();
            assert_eq!(
                std::fs::read(&live).unwrap(),
                std::fs::read(&file).unwrap(),
                "{case}"
            );
            assert_eq!(
                std::fs::read(sidecar(&live, "-wal")).unwrap(),
                RESTORED_WAL,
                "{case}"
            );
            assert_eq!(
                std::fs::read(sidecar(&live, "-shm")).unwrap(),
                RESTORED_SHM,
                "{case}"
            );
            let previous = kept(&live);
            assert_eq!(previous.len(), 1, "{case}");
            assert_eq!(count(&previous[0]), 1, "{case}: the previous index is kept");
            assert!(
                message.contains(&previous[0].display().to_string()),
                "{case}: {message}"
            );
            assert!(
                restore_failed(&live).is_empty(),
                "{case}: {:?}",
                restore_failed(&live)
            );
        }
    }

    #[test]
    fn a_failed_rollback_says_where_the_previous_index_is() {
        // Link the index (1), move the copy in (2), open fails, link the restored file aside
        // (3), put the previous index back (4): op 4 fails.
        let (_dir, file, live) = setup();
        let error = restore_with(
            &file,
            &live,
            RestoreOptions::default(),
            &Faulty::new(Some(4), true),
        )
        .unwrap_err();
        // The live index changed (it holds the restored file): a failure, not a refusal.
        assert!(matches!(error, BackupError::Io(_)), "{error:?}");
        let message = error.to_string();
        assert!(message.contains("injected open failure"), "{message}");
        let previous = kept(&live);
        assert_eq!(previous.len(), 1);
        assert_eq!(count(&previous[0]), 1);
        assert!(
            message.contains(&previous[0].display().to_string()),
            "{message}"
        );
        // The restored file is not left with two names.
        assert!(
            restore_failed(&live).is_empty(),
            "{:?}",
            restore_failed(&live)
        );
    }

    #[test]
    fn a_first_restore_left_at_the_live_name_is_a_failure_not_a_refusal() {
        // No live index. Move the copy in (1), the open fails, renaming the restored file
        // aside (2) fails: it stays at the live name, so the restore changed something.
        let (_dir, file, live) = setup();
        std::fs::remove_file(&live).unwrap();
        let error = restore_with(
            &file,
            &live,
            RestoreOptions::default(),
            &Faulty::new(Some(2), true),
        )
        .unwrap_err();
        assert!(matches!(error, BackupError::Io(_)), "{error:?}");
        assert!(!error.is_refusal());
        let message = error.to_string();
        assert!(message.contains("injected open failure"), "{message}");
        assert!(
            message.contains("the restored index was left at"),
            "{message}"
        );
        assert_eq!(std::fs::read(&live).unwrap(), std::fs::read(&file).unwrap());
    }

    #[test]
    fn a_retry_in_the_same_second_never_overwrites_an_earlier_failed_copy() {
        let (_dir, file, live) = setup();
        let open_fails = Faulty::new(None, true);
        assert!(restore_with(&file, &live, RestoreOptions::default(), &open_fails).is_err());
        let first = restore_failed(&live);
        assert_eq!(first.len(), 1);
        std::fs::write(&first[0], b"inspected").unwrap();
        assert!(restore_with(&file, &live, RestoreOptions::default(), &open_fails).is_err());
        assert_eq!(std::fs::read(&first[0]).unwrap(), b"inspected");
        assert_eq!(restore_failed(&live).len(), 2);
    }
}
