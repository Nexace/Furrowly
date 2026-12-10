//! Fault-injection matrix: what the index guarantees after a process kill, a failed migration,
//! a full disk, a read-only directory, a held lock and a damaged file. After each fault the
//! doctor's deepest checks must find nothing broken. The interrupted restore is covered by
//! `backup.rs` (H4-A) and is not repeated here. The table of faults is in
//! docs/backup-and-recovery.md.

#![cfg(unix)]

mod common;

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use common::{doc, index_with, stored};
use furrowly_core::doctor::{self, Options, Report, Status};
use furrowly_core::store::{Store, StoreError};
use rusqlite::{Connection, ErrorCode};

const CHILD: &str = "FURROWLY_FAULT_CHILD";
const DB: &str = "FURROWLY_FAULT_DB";
const ARG: &str = "FURROWLY_FAULT_ARG";

fn deep(path: &Path) -> Report {
    doctor::run(
        path,
        Options {
            deep: true,
            core_running: false,
        },
    )
}

/// The doctor finds nothing wrong, in its deepest mode.
fn assert_sound(path: &Path) {
    let report = deep(path);
    assert_eq!(report.exit_code(), 0, "{}", report.render());
}

fn raw(path: &Path) -> Connection {
    Connection::open(path).unwrap()
}

fn count(path: &Path, sql: &str) -> i64 {
    raw(path).query_row(sql, [], |r| r.get(0)).unwrap()
}

fn v(path: &Path) -> i64 {
    count(path, "PRAGMA user_version")
}

fn fixture(n: i64) -> (tempfile::TempDir, PathBuf) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/db")
        .join(format!("v{n}.sqlite"));
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("furrowly.db");
    std::fs::copy(src, &dst).unwrap();
    (dir, dst)
}

/// Everything under `dir`, as (name, bytes), to prove a fault changed nothing.
fn tree(dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                std::fs::read(e.path()).unwrap(),
            )
        })
        .collect();
    files.sort();
    files
}

// ---- the child side: the test binary re-runs itself with these env vars set ----

/// Does nothing in the parent. As a child it acts out the fault named in `CHILD`.
#[test]
fn fault_child() {
    let Some(mode) = std::env::var_os(CHILD) else {
        return;
    };
    let path = PathBuf::from(std::env::var_os(DB).unwrap());
    let arg = std::env::var(ARG).unwrap_or_default();
    match mode.to_str().unwrap() {
        // Upserts documents numbered from `arg` forever, announcing each committed one.
        "upsert" => {
            let mut store = Store::open(&path).unwrap();
            let body = "synthetic body text about bread and butter. ".repeat(400);
            let mut i: usize = arg.parse().unwrap();
            loop {
                let mut d = doc(&format!("https://docs.synth.test/kill/{i}"), &body);
                d.passages = (0..12)
                    .map(|p| format!("{body} passage {p} of {i}"))
                    .collect();
                store.upsert(&d).unwrap();
                println!("ACK {i}");
                i += 1;
            }
        }
        // Migrates, and stops inside step `arg` once it is about 40 % done.
        "migrate" => {
            let at: i64 = arg.parse().unwrap();
            let _ = Store::open_with_progress(&path, &mut |p| {
                if p.version == at && p.percent >= 40 {
                    println!("READY");
                    std::io::stdout().flush().unwrap();
                    loop {
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
            });
        }
        // Upserts large documents until the file size limit stops it, then reports the error.
        "full" => {
            let mut store = Store::open(&path).unwrap();
            let body = "x".repeat(20_000);
            for i in 0..10_000 {
                let mut d = doc(&format!("https://docs.synth.test/full/{i}"), &body);
                d.passages = (0..4).map(|p| format!("{body} {p}")).collect();
                if let Err(error) = store.upsert(&d) {
                    println!("ERR {error}");
                    return;
                }
            }
            println!("NOERR");
        }
        other => panic!("unknown fault child {other}"),
    }
}

fn spawn(mode: &str, path: &Path, arg: &str, limit_kb: Option<u64>) -> Child {
    let exe = std::env::current_exe().unwrap();
    let args = ["--exact", "fault_child", "--nocapture", "--test-threads=1"];
    let mut cmd = match limit_kb {
        // A file size limit makes writes fail with EFBIG once a file grows past it: a full disk
        // as far as SQLite can tell. The shell ignores SIGXFSZ (the default would kill the
        // process) and the setting survives `exec`.
        Some(kb) => {
            let mut c = Command::new("sh");
            c.args([
                "-c",
                &format!("trap '' XFSZ; ulimit -f {kb}; exec \"$0\" \"$@\""),
            ])
            .arg(exe);
            c
        }
        None => Command::new(exe),
    };
    cmd.args(args)
        .env(CHILD, mode)
        .env(DB, path)
        .env(ARG, arg)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// libtest prints `test fault_child ... ` before the test body runs, so the first line the child
/// prints carries that prefix: callers match line endings.
/// Reads the child's output lines until `until` returns true for one; panics if it ends first.
fn read_until(child: &mut Child, mut until: impl FnMut(&str) -> bool) -> Vec<String> {
    let mut lines = Vec::new();
    let out = child.stdout.as_mut().unwrap();
    for line in BufReader::new(out).lines() {
        let line = line.unwrap();
        let done = until(&line);
        lines.push(line);
        if done {
            return lines;
        }
    }
    panic!("child ended early: {lines:?}");
}

fn kill(mut child: Child) {
    child.kill().unwrap(); // SIGKILL: no destructors, no rollback, no checkpoint
    let status = child.wait().unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(9));
}

// ---- the matrix ----

/// Kill during an upsert, three times in a row, restarting on the same index each time.
#[test]
fn kill_mid_upsert_leaves_whole_documents_and_a_consistent_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("furrowly.db");
    drop(Store::open(&path).unwrap());
    let mut acked = 0usize;
    for round in 0..3 {
        let mut child = spawn("upsert", &path, &acked.to_string(), None);
        // Let it commit a few documents, then kill it while it is (very likely) inside the next.
        let lines = read_until(&mut child, |l| l.ends_with(&format!("ACK {}", acked + 6)));
        acked += lines.iter().filter(|l| l.contains("ACK ")).count();
        kill(child);

        let docs = stored(&path).len();
        assert!(
            (acked..=acked + 1).contains(&docs),
            "round {round}: {acked} committed, {docs} stored"
        );
        // A document is whole or absent: it has all its passages.
        assert_eq!(
            count(
                &path,
                "SELECT COUNT(*) FROM documents d WHERE
                 (SELECT COUNT(*) FROM passages p WHERE p.doc_id = d.id) != 12"
            ),
            0,
            "round {round}: a document is missing passages"
        );
        assert_sound(&path);
        acked = docs; // a kill after the commit but before the ACK still counts
    }
    // The survivors answer searches and the index takes new writes.
    let mut store = Store::open(&path).unwrap();
    assert_eq!(store.status(0).unwrap().documents as usize, acked);
    store
        .upsert(&doc("https://docs.synth.test/after", "after the kills"))
        .unwrap();
    drop(store);
    assert_sound(&path);
}

/// Kill inside a migration step: the step's transaction never committed, so the database
/// is at the last completed version, opens again and the migration reruns to the end.
#[test]
fn kill_mid_migration_keeps_the_old_version_and_the_migration_reruns() {
    // (step killed in, version the database is left at)
    for (at, left_at) in [(2, 1), (3, 2), (7, 6)] {
        let (dir, path) = fixture(1);
        let before = stored(&path);
        let mut child = spawn("migrate", &path, &at.to_string(), None);
        read_until(&mut child, |l| l.ends_with("READY"));
        kill(child);

        assert_eq!(v(&path), left_at, "killed in step {at}");
        assert_eq!(stored(&path), before, "documents changed (step {at})");
        let report = doctor::run(&path, Options::default());
        assert_ne!(report.status, Status::Failed, "{}", report.render());

        // The next open finishes the job; nothing was lost.
        let store = Store::open(&path).unwrap();
        assert_eq!(store.status(0).unwrap().documents as usize, before.len());
        drop(store);
        assert_eq!(v(&path), doctor::expected_schema_version());
        assert_eq!(stored(&path), before);
        assert_sound(&path);
        drop(dir);
    }
}

/// A full disk, as the operating system reports it: no write may grow a file past the limit.
#[test]
fn a_full_disk_gives_an_error_and_keeps_every_committed_document() {
    let dir = tempfile::tempdir().unwrap();
    let path = index_with(dir.path(), "furrowly.db", 20);
    let before = stored(&path);
    let size_kb = std::fs::metadata(&path).unwrap().len().div_ceil(1024);

    let mut child = spawn("full", &path, "", Some(size_kb + 64));
    let lines = read_until(&mut child, |l| l.contains("ERR ") || l.ends_with("NOERR"));
    let status = child.wait().unwrap();
    assert!(
        status.success(),
        "the child must not panic or be killed: {status:?}"
    );
    let last = lines.last().unwrap();
    assert!(last.contains("ERR "), "no write failed: {last}");
    eprintln!("disk full surfaced as: {last}");

    // Every committed document is intact and the index works again once there is room.
    let after = stored(&path);
    assert!(after.len() >= before.len());
    assert_eq!(after[..before.len()], before[..]);
    assert_sound(&path);
    let mut store = Store::open(&path).unwrap();
    store
        .upsert(&doc("https://docs.synth.test/room-again", "space freed"))
        .unwrap();
}

/// The directory refuses new files: opening fails with an error, never a panic, and the index
/// is byte for byte what it was.
#[test]
fn a_read_only_directory_is_a_clear_error_and_leaves_the_index_alone() {
    use std::os::unix::fs::PermissionsExt;
    let id = Command::new("id").arg("-u").output().unwrap().stdout;
    if String::from_utf8_lossy(&id).trim() == "0" {
        eprintln!("NOT RUN as root: permissions do not apply");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let path = index_with(dir.path(), "furrowly.db", 5);
    let before = tree(dir.path());
    let chmod =
        |mode| std::fs::set_permissions(dir.path(), PermissionsExt::from_mode(mode)).unwrap();
    chmod(0o555);
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o444)).unwrap();

    let result = std::panic::catch_unwind(|| Store::open(&path).map(drop));
    let report = deep(&path);
    // Restore write access first so the temp dir can be removed whatever happens next.
    chmod(0o755);
    std::fs::set_permissions(&path, PermissionsExt::from_mode(0o600)).unwrap();

    let error = result
        .expect("Store::open panicked")
        .expect_err("open must fail");
    let text = error.to_string();
    assert!(!text.is_empty());
    eprintln!("read-only directory surfaced as: {text}");
    assert_eq!(
        tree(dir.path()),
        before,
        "the index or its directory changed"
    );
    // The doctor either reads it (the index is fine) or says plainly why not; it never repairs.
    assert!(
        report.exit_code() == 0 || report.checks[0].next_step.is_some(),
        "{}",
        report.render()
    );
}

/// Another process holds the write lock: a writer waits a bounded time, then gets a typed
/// error, and nothing is lost.
#[test]
fn lock_contention_gives_a_bounded_wait_then_a_typed_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = index_with(dir.path(), "furrowly.db", 3);
    let mut store = Store::open(&path).unwrap();

    let holder = raw(&path);
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    let started = Instant::now();
    let error = store
        .upsert(&doc(
            "https://docs.synth.test/blocked",
            "waiting for the lock",
        ))
        .expect_err("the lock is held");
    let waited = started.elapsed();
    assert!(
        matches!(&error, StoreError::Database(rusqlite::Error::SqliteFailure(e, _))
            if e.code == ErrorCode::DatabaseBusy),
        "{error:?}"
    );
    assert!(
        waited < Duration::from_secs(15),
        "unbounded wait: {waited:?}"
    );
    eprintln!("lock contention: waited {waited:?}, then {error}");

    // A reader is not blocked, the doctor runs, and the writer works once the lock is gone.
    assert_eq!(stored(&path).len(), 3);
    holder.execute_batch("ROLLBACK").unwrap();
    store
        .upsert(&doc("https://docs.synth.test/now", "lock released"))
        .unwrap();
    drop(store);
    assert_eq!(stored(&path).len(), 4);
    assert_sound(&path);
}

/// A damaged file: the doctor says FAILED and what to do, opening gives an error, and nothing
/// is repaired or deleted.
#[test]
fn a_corrupt_file_fails_the_doctor_errors_on_open_and_nothing_is_deleted() {
    // Case 1: the header is overwritten, so the file is not a database at all.
    let dir = tempfile::tempdir().unwrap();
    let path = index_with(dir.path(), "furrowly.db", 6);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[..16].copy_from_slice(b"not a database!!");
    std::fs::write(&path, &bytes).unwrap();
    let before = tree(dir.path());

    let report = deep(&path);
    assert_eq!(report.status, Status::Failed, "{}", report.render());
    assert!(report.exit_code() >= 2);
    assert!(
        report.checks.iter().any(|c| c.next_step.is_some()),
        "no guidance: {}",
        report.render()
    );
    let error = Store::open(&path).err().expect("open must fail");
    assert!(
        error.to_string().contains("not a database"),
        "unclear error: {error}"
    );
    assert_eq!(
        tree(dir.path()),
        before,
        "a damaged index was modified or removed"
    );

    // Case 2: pages in the middle are garbage; the header is fine.
    let dir = tempfile::tempdir().unwrap();
    let path = index_with(dir.path(), "furrowly.db", 40);
    let mut bytes = std::fs::read(&path).unwrap();
    let mid = (bytes.len() / 2) & !4095;
    bytes[mid..mid + 8192].fill(0xA5);
    std::fs::write(&path, &bytes).unwrap();
    let before = tree(dir.path());
    let report = deep(&path);
    assert_eq!(report.status, Status::Failed, "{}", report.render());
    assert!(report.exit_code() >= 2);
    // Opening either works or says so; it must not panic or touch the damaged pages.
    let opened = std::panic::catch_unwind(|| Store::open(&path).map(drop));
    assert!(opened.is_ok(), "Store::open panicked on a damaged file");
    let after = tree(dir.path());
    assert_eq!(
        after.iter().map(|(n, _)| n).collect::<Vec<_>>(),
        before.iter().map(|(n, _)| n).collect::<Vec<_>>(),
        "a file was added or removed"
    );
}
