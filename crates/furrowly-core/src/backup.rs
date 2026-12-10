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

use rusqlite::ErrorCode;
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

/// What the snapshot itself says, after `quick_check` passed: `(user_version, documents)`.
fn snapshot_facts(path: &Path) -> Result<(i64, u64), BackupError> {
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
    let token = format!("{}-{:x}", std::process::id(), now());
    let tmp = dir.join(format!(".{dest_name}.tmp-{token}"));
    let tmp_manifest = dir.join(format!(".{dest_name}.manifest.tmp-{token}"));
    let result = create_in(db, &tmp, &tmp_manifest, dest, &manifest_file);
    if result.is_err() {
        // Only our own temporary files.
        let _ = std::fs::remove_file(&tmp);
        let _ = std::fs::remove_file(&tmp_manifest);
    }
    result
}

fn create_in(
    db: &Path,
    tmp: &Path,
    tmp_manifest: &Path,
    dest: &Path,
    manifest_file: &Path,
) -> Result<Manifest, BackupError> {
    let Some(tmp_text) = tmp.to_str() else {
        return refused("the destination path must be valid UTF-8");
    };
    // `VACUUM INTO` accepts an existing empty file, so the snapshot is 0600 from the start.
    create_new_private(tmp)?;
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
    let (schema_version, documents) = snapshot_facts(tmp)?;
    let manifest = Manifest {
        backup_format: BACKUP_FORMAT,
        schema_version,
        furrowly_version: env!("CARGO_PKG_VERSION").to_owned(),
        created_at: now(),
        documents,
        sha256: sha256_file(tmp)?,
        exclusions: EXCLUSIONS.iter().map(|s| (*s).to_owned()).collect(),
    };
    File::open(tmp)?.sync_all()?;
    let mut file = create_new_private(tmp_manifest)?;
    file.write_all(&serde_json::to_vec_pretty(&manifest).map_err(io::Error::other)?)?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    std::fs::rename(tmp, dest)?;
    std::fs::rename(tmp_manifest, manifest_file)?;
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
    let (version, documents) = snapshot_facts(path)?;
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

#[derive(Debug, Clone, Copy, Default)]
pub struct RestoreOptions {
    /// Verify and report; change nothing.
    pub dry_run: bool,
}

#[derive(Debug)]
pub struct RestoreOutcome {
    pub manifest: Manifest,
    pub dry_run: bool,
    /// Where the previous index is (or, for a dry run, would be) kept; `None` if there was none.
    pub previous: Option<PathBuf>,
}

/// Replaces the index at `db` with the backup `file`.
///
/// The caller must have refused already when a core runs. This takes the crawl and vectors
/// locks (and refuses while another process holds one) for the length of the swap.
pub fn restore(
    file: &Path,
    db: &Path,
    options: RestoreOptions,
) -> Result<RestoreOutcome, BackupError> {
    restore_with(file, db, options, &RealFs)
}

/// The file operations a restore performs after verification, so a test can make one fail.
pub(crate) trait Fs {
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()>;
    /// Opens the index the way a normal start does; `Err` means it is not usable.
    fn open_index(&self, db: &Path) -> Result<(), BackupError>;
}

struct RealFs;

impl Fs for RealFs {
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        std::fs::rename(from, to)
    }

    fn open_index(&self, db: &Path) -> Result<(), BackupError> {
        match Store::open(db) {
            Ok(store) => {
                drop(store);
                snapshot_facts(db).map(drop)
            }
            Err(error) => refused(format!("the restored index does not open: {error}")),
        }
    }
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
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
    let previous_path = dir.join(format!("{name}.pre-restore-{}", stamp(at)));
    let had_index = db.exists();
    let previous = had_index.then(|| previous_path.clone());
    if options.dry_run {
        return Ok(RestoreOutcome {
            manifest,
            dry_run: true,
            previous,
        });
    }
    if previous_path.exists() {
        return refused("a restore already ran this second; wait a moment and retry");
    }
    std::fs::create_dir_all(dir)?;
    let _crawl = try_lock(dir, "crawl.lock", "a crawl")?;
    let _vectors = try_lock(dir, "vectors.lock", "the semantic indexer")?;

    // Copy into the data directory (same file system, so the final rename is atomic), then
    // verify the copy and not just the source.
    let copy = dir.join(format!("{name}.restore-{}.tmp", stamp(at)));
    let staged = stage_copy(file, &copy, &manifest);
    if let Err(error) = staged {
        let _ = std::fs::remove_file(&copy);
        return Err(error);
    }
    if let Err(error) = swap(db, &copy, &previous_path, fs) {
        let _ = std::fs::remove_file(&copy);
        return Err(error);
    }
    Ok(RestoreOutcome {
        manifest,
        dry_run: false,
        previous,
    })
}

fn stage_copy(file: &Path, copy: &Path, manifest: &Manifest) -> Result<(), BackupError> {
    let mut out = create_new_private(copy)?;
    io::copy(&mut File::open(file)?, &mut out)?;
    out.sync_all()?;
    drop(out);
    check_snapshot(copy, manifest)
}

/// Moves the live index (and its WAL files) to `previous`, moves `copy` in, opens it, and puts
/// everything back if any step fails. Nothing is ever deleted here.
fn swap(db: &Path, copy: &Path, previous: &Path, fs: &dyn Fs) -> Result<(), BackupError> {
    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    let rollback = |moved: &[(PathBuf, PathBuf)]| {
        for (from, to) in moved.iter().rev() {
            let _ = fs.rename(to, from);
        }
    };
    for suffix in SIDECARS {
        let live = sidecar(db, suffix);
        if !live.exists() {
            continue;
        }
        let kept = sidecar(previous, suffix);
        if let Err(error) = fs.rename(&live, &kept) {
            rollback(&moved);
            return Err(error.into());
        }
        moved.push((live, kept));
    }
    if let Err(error) = fs.rename(copy, db) {
        rollback(&moved);
        return Err(error.into());
    }
    if let Err(error) = fs.open_index(db) {
        // Keep the restored file for inspection under another name; never delete it.
        let failed = sidecar(db, &format!(".restore-failed-{}", stamp(now())));
        if fs.rename(db, &failed).is_ok() {
            for suffix in &SIDECARS[1..] {
                let _ = fs.rename(&sidecar(db, suffix), &sidecar(&failed, suffix));
            }
            rollback(&moved);
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    /// Fails the `n`th rename (1-based) or the open, so every step of the swap can be cut.
    struct Faulty {
        fail_rename: Option<usize>,
        fail_open: bool,
        renames: Cell<usize>,
    }

    impl Faulty {
        fn new(fail_rename: Option<usize>, fail_open: bool) -> Faulty {
            Faulty {
                fail_rename,
                fail_open,
                renames: Cell::new(0),
            }
        }
    }

    impl Fs for Faulty {
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            self.renames.set(self.renames.get() + 1);
            if Some(self.renames.get()) == self.fail_rename {
                return Err(io::Error::other("injected rename failure"));
            }
            std::fs::rename(from, to)
        }

        fn open_index(&self, db: &Path) -> Result<(), BackupError> {
            if self.fail_open {
                return refused("injected open failure");
            }
            RealFs.open_index(db)
        }
    }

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
        // Renames: the index, its -wal, its -shm, then the restored copy moving in.
        for failing in 1..=4 {
            let (_dir, file, live) = setup();
            std::fs::write(sidecar(&live, "-wal"), b"").unwrap();
            std::fs::write(sidecar(&live, "-shm"), b"").unwrap();
            let before = std::fs::read(&live).unwrap();
            let result = restore_with(
                &file,
                &live,
                RestoreOptions::default(),
                &Faulty::new(Some(failing), false),
            );
            assert!(result.is_err(), "rename {failing} must fail the restore");
            assert_eq!(std::fs::read(&live).unwrap(), before, "rename {failing}");
            assert_eq!(count(&live), 1);
            assert!(sidecar(&live, "-wal").exists() && sidecar(&live, "-shm").exists());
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

    #[test]
    fn an_index_that_does_not_open_is_replaced_by_the_original() {
        let (_dir, file, live) = setup();
        let before = std::fs::read(&live).unwrap();
        let result = restore_with(
            &file,
            &live,
            RestoreOptions::default(),
            &Faulty::new(None, true),
        );
        assert!(result.is_err());
        assert_eq!(std::fs::read(&live).unwrap(), before);
        assert!(kept(&live).is_empty(), "the previous index moved back");
        let failed = std::fs::read_dir(live.parent().unwrap()).unwrap().any(|e| {
            e.unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".restore-failed-")
        });
        assert!(failed, "the restored file is kept, not deleted");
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
}
