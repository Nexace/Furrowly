//! Fault-injection matrix: what the index guarantees after a process kill, a failed migration,
//! a full disk, a read-only directory, a held lock and a damaged file. After each fault the
//! doctor's deepest checks must find nothing broken. The interrupted restore is covered by
//! `backup.rs` (H4-A) and is not repeated here. The table of faults is in
//! docs/backup-and-recovery.md.

#![cfg(unix)]

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

use common::{doc, index_with, stored};
use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::eval::Caller;
use furrowly_core::eval::FetchLimits;
use furrowly_core::eval::JobRunner;
use furrowly_core::eval::Url;
use furrowly_core::eval::{BatchSpec, ItemStatus, JobKind, JobStatus, NewJob};
use furrowly_core::eval::{
    DoctorOptions as Options, DoctorReport as Report, DoctorStatus as Status, doctor,
};
use furrowly_core::eval::{Store, StoreError};
use rusqlite::{Connection, ErrorCode};
use serde_json::json;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const CHILD: &str = "FURROWLY_FAULT_CHILD";
const DB: &str = "FURROWLY_FAULT_DB";
const ARG: &str = "FURROWLY_FAULT_ARG";

fn deep(path: &Path) -> Report {
    doctor::run(
        path,
        Options {
            deep: true,
            core_running: false,
            ..Default::default()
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

/// Exit codes of the `full` child, so the parent can tell a write error from a crash.
const EXIT_WRITE_FAILED: i32 = 42;
const EXIT_NO_ERROR: i32 = 43;
const EXIT_OPEN_FAILED: i32 = 44;
/// Upper bounds, so a child whose parent vanished cannot run forever.
const MAX_DOCS: usize = 3000;
const MAX_WAIT_SECS: u64 = 120;

/// Does nothing in the parent. As a child it acts out the fault named in `CHILD`.
#[test]
fn fault_child() {
    let Some(mode) = std::env::var_os(CHILD) else {
        return;
    };
    // The parent holds our stdin open; when it dies (or drops us) the pipe closes and we leave.
    std::thread::spawn(|| {
        let mut byte = [0u8; 1];
        while matches!(std::io::stdin().read(&mut byte), Ok(n) if n > 0) {}
        std::process::exit(0);
    });
    let path = PathBuf::from(std::env::var_os(DB).unwrap());
    let arg = std::env::var(ARG).unwrap_or_default();
    match mode.to_str().unwrap() {
        "job" => {
            let mut store = Store::open(&path).unwrap();
            let urls: Vec<Url> = ["/one", "/two"]
                .iter()
                .map(|p| Url::parse(&format!("http://127.0.0.1:{arg}{p}")).unwrap())
                .collect();
            let spec = BatchSpec::new(urls.clone());
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs() as i64;
            let id = store
                .create_job(
                    &NewJob {
                        kind: JobKind::BatchScrape,
                        request: serde_json::to_value(&spec).unwrap(),
                        webhook: None,
                        max_items: 2,
                        owner: None,
                    },
                    now,
                )
                .unwrap();
            store
                .add_job_items(&id, &urls.into_iter().map(|u| (u, 0)).collect::<Vec<_>>())
                .unwrap();
            store
                .set_job_status(&id, JobStatus::Running, None, now, 60)
                .unwrap();
            let first = store.next_job_items(&id, 1).unwrap();
            store
                .finish_item(
                    &id,
                    first[0].seq,
                    ItemStatus::Done,
                    Some(&json!({"original": true})),
                    None,
                )
                .unwrap();
            assert_eq!(store.next_job_items(&id, 1).unwrap().len(), 1);
            println!("READY");
            std::io::stdout().flush().unwrap();
            // The stdin watcher above exits when the parent closes its pipe.
            loop {
                std::thread::park();
            }
        }
        // Upserts documents numbered from `arg`, announcing each committed one.
        "upsert" => {
            let mut store = Store::open(&path).unwrap();
            let body = "synthetic body text about bread and butter. ".repeat(400);
            let first: usize = arg.parse().unwrap();
            for i in first..first + MAX_DOCS {
                let mut d = doc(&format!("https://docs.synth.test/kill/{i}"), &body);
                d.passages = (0..12)
                    .map(|p| format!("{body} passage {p} of {i}"))
                    .collect();
                store.upsert(&d).unwrap();
                println!("ACK {i}");
            }
        }
        // Migrates, and stops inside step `arg` once it is about 40 % done.
        "migrate" => {
            let at: i64 = arg.parse().unwrap();
            let _ = Store::open_with_progress(&path, &mut |p| {
                if p.version == at && p.percent >= 40 {
                    println!("READY");
                    std::io::stdout().flush().unwrap();
                    for _ in 0..MAX_WAIT_SECS {
                        std::thread::sleep(Duration::from_secs(1));
                    }
                }
            });
        }
        // Opens the index, then limits the size any file may grow to (the OS answers a write
        // past it with EFBIG, which SQLite reports as it would a full disk) and upserts large
        // documents until a write fails.
        "full" => {
            let Ok(mut store) = Store::open(&path) else {
                std::process::exit(EXIT_OPEN_FAILED);
            };
            let limit = std::fs::metadata(&path).unwrap().len() + 64 * 1024;
            let rlim = libc::rlimit {
                rlim_cur: limit as libc::rlim_t,
                rlim_max: limit as libc::rlim_t,
            };
            // SAFETY: plain syscalls with valid arguments; SIGXFSZ would otherwise kill us.
            unsafe {
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &rlim), 0);
            }
            let body = "x".repeat(20_000);
            for i in 0..MAX_DOCS {
                let mut d = doc(&format!("https://docs.synth.test/full/{i}"), &body);
                d.passages = (0..4).map(|p| format!("{body} {p}")).collect();
                if let Err(error) = store.upsert(&d) {
                    println!("ERR {error}");
                    std::io::stdout().flush().unwrap();
                    std::process::exit(EXIT_WRITE_FAILED);
                }
            }
            std::process::exit(EXIT_NO_ERROR);
        }
        other => panic!("unknown fault child {other}"),
    }
}

/// A running child that is killed and reaped when this goes out of scope, so a panicking test
/// (or a harness timeout) cannot leave it writing.
struct Kid {
    child: Child,
    lines: Receiver<String>,
    _stdin: ChildStdin,
}

impl Drop for Kid {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn spawn(mode: &str, path: &Path, arg: &str) -> Kid {
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "fault_child", "--nocapture", "--test-threads=1"])
        .env(CHILD, mode)
        .env(DB, path)
        .env(ARG, arg)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let out = child.stdout.take().unwrap();
    let (tx, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(out).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let _stdin = child.stdin.take().unwrap();
    Kid {
        child,
        lines,
        _stdin,
    }
}

/// libtest prints `test fault_child ... ` before the test body runs, so the first line the child
/// prints carries that prefix: callers match line endings.
/// Reads the child's output lines until `until` returns true for one; panics if it ends first
/// or says nothing for a minute.
fn read_until(kid: &mut Kid, mut until: impl FnMut(&str) -> bool) -> Vec<String> {
    let mut lines = Vec::new();
    loop {
        match kid.lines.recv_timeout(Duration::from_secs(60)) {
            Ok(line) => {
                let done = until(&line);
                lines.push(line);
                if done {
                    return lines;
                }
            }
            Err(e) => panic!("child ended early or stalled ({e}): {lines:?}"),
        }
    }
}

fn kill(mut kid: Kid) {
    kid.child.kill().unwrap(); // SIGKILL: no destructors, no rollback, no checkpoint
    let status = kid.child.wait().unwrap();
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(status.signal(), Some(9));
}

// ---- the matrix ----

#[tokio::test]
async fn import_rerun_after_reopen_skips_duplicates() {
    use furrowly_core::eval::{ImportItem, ImportKind};
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    let item = ImportItem {
        url: "https://example.org/reopen".into(),
        title: None,
        tags: vec![],
        added_at: None,
        kind: ImportKind::Bookmark,
    };
    let engine = Engine::open(config.clone()).await.unwrap();
    assert_eq!(engine.import(vec![item.clone()]).await.unwrap().enqueued, 1);
    drop(engine);
    let engine = Engine::open(config).await.unwrap();
    let report = engine.import(vec![item]).await.unwrap();
    assert_eq!(report.enqueued, 0);
    assert_eq!(report.duplicates, 1);
    assert_eq!(engine.crawl_queue(10).await.unwrap().len(), 1);
}

#[tokio::test]
async fn kill_mid_job_recovers_without_duplicates() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    config.providers.clear();
    config.crawl.per_host_delay_ms = 0;
    let path = config.db_path();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let mut child = spawn("job", &path, &port.to_string());
    read_until(&mut child, |line| line.ends_with("READY"));
    kill(child);

    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let stop_server = Arc::new(AtomicBool::new(false));
    let server_stop = Arc::clone(&stop_server);
    let server = std::thread::spawn(move || {
        while !server_stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let mut buf = [0; 4096];
                    let _ = stream.read(&mut buf);
                    let body = "<html><body><article><h1>Second page</h1><p>Second page content has many useful words. This page contains enough text to index reliably. The reader can find this document after recovery.</p></article></body></html>";
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes());
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("server: {e}"),
            }
        }
    });
    let mut store = Store::open(&path).unwrap();
    let id = store.jobs(1, None).unwrap()[0].id.clone();
    assert_eq!(store.recover_jobs().unwrap(), 1);
    let row = store.job(&id).unwrap().unwrap();
    assert_eq!(row.status, JobStatus::Interrupted);
    assert_eq!(
        (row.counts.done, row.counts.pending, row.counts.running),
        (1, 1, 0)
    );
    assert_eq!(
        store.job_results(&id, 0, 10, 10000).unwrap().items[0].result,
        Some(json!({"original": true}))
    );
    assert_eq!(count(&path, "SELECT recoveries FROM jobs"), 1);
    drop(store);

    let options = EngineOptions {
        limits: FetchLimits {
            allow_private: true,
            timeout: Duration::from_secs(5),
            ..FetchLimits::default()
        },
        ..EngineOptions::default()
    };
    let engine = Arc::new(Engine::open_with_options(config, options).await.unwrap());
    let stop = CancellationToken::new();
    let notify = Arc::new(Notify::new());
    let runner = JobRunner::start(Arc::clone(&engine), Arc::clone(&notify), stop.clone()).unwrap();
    notify.notify_one();
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let job = engine.job(&id, &Caller::local()).await.unwrap().unwrap();
        if job.status == JobStatus::Completed {
            break;
        }
        assert_ne!(job.status, JobStatus::Failed, "job failed: {:?}", job.error);
        assert!(Instant::now() < deadline, "job timed out: {job:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    stop.cancel();
    runner.join().await;
    stop_server.store(true, Ordering::Relaxed);
    server.join().unwrap();
    let store = Store::open(&path).unwrap();
    let row = store.job(&id).unwrap().unwrap();
    assert_eq!(row.counts.done, 2);
    let results = store.job_results(&id, 0, 10, 100000).unwrap();
    assert_eq!(results.items[0].result, Some(json!({"original": true})));
    assert_eq!(results.items[1].status, ItemStatus::Done);
    assert_eq!(count(&path, "SELECT recoveries FROM jobs"), 1);
    let docs: i64 = raw(&path)
        .query_row(
            "SELECT count(*) FROM documents WHERE url=?1",
            [format!("http://127.0.0.1:{port}/two")],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(docs, 1);
}

/// Kill during an upsert, three times in a row, restarting on the same index each time.
#[test]
fn kill_mid_upsert_leaves_whole_documents_and_a_consistent_index() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("furrowly.db");
    drop(Store::open(&path).unwrap());
    let mut acked = 0usize;
    for round in 0..3 {
        let mut child = spawn("upsert", &path, &acked.to_string());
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
        let mut child = spawn("migrate", &path, &at.to_string());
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

    let mut kid = spawn("full", &path, "");
    let lines = read_until(&mut kid, |l| l.contains("ERR "));
    let status = kid.child.wait().unwrap();
    assert_eq!(
        status.code(),
        Some(EXIT_WRITE_FAILED),
        "the child must report a failed write, not panic or be killed: {status:?}"
    );
    let last = lines.last().unwrap();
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
        eprintln!(
            "SKIPPED (root): a_read_only_directory_is_a_clear_error_and_leaves_the_index_alone; root ignores directory permissions, so this check did not run"
        );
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

    // A plain lock on a current index is never reported as an upgrade.
    assert!(!matches!(error, StoreError::Upgrading));
    let open_error = Store::open(&path).err().expect("the lock is held");
    assert!(
        matches!(&open_error, StoreError::Database(rusqlite::Error::SqliteFailure(e, _))
            if e.code == ErrorCode::DatabaseBusy)
            && open_error.to_string().contains("locked")
            && !open_error.to_string().contains("upgrad"),
        "{open_error:?}"
    );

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
    let report = deep(&path);
    assert_eq!(report.status, Status::Failed, "{}", report.render());
    assert!(report.exit_code() >= 2);
    let before = tree(dir.path());
    // Opening either works or says so; it must not panic or touch the damaged pages.
    let opened = std::panic::catch_unwind(|| Store::open(&path).map(drop));
    assert!(opened.is_ok(), "Store::open panicked on a damaged file");
    let after = tree(dir.path());
    // An open may write (a checkpoint touches the main file), but it must not repair, shrink
    // or move the damage: same length, same garbage pages.
    let main = |t: &[(String, Vec<u8>)]| {
        t.iter()
            .find(|(n, _)| n == "furrowly.db")
            .unwrap()
            .1
            .clone()
    };
    let (b, a) = (main(&before), main(&after));
    assert_eq!(a.len(), b.len(), "the damaged file changed size");
    assert_eq!(
        a[mid..mid + 8192],
        b[mid..mid + 8192],
        "the damaged pages were rewritten"
    );
}
