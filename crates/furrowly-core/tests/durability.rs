//! Durability contract: rows committed before a SIGKILL survive it; a transaction that was open
//! at the time does not. (Power loss is a different failure: see docs/backup-and-recovery.md.)

#![cfg(unix)]

mod common;

use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};

use common::{doc, stored};
use furrowly_core::eval::Store;
use furrowly_core::eval::{DoctorOptions as Options, DoctorStatus as Status, doctor};

const CHILD_ENV: &str = "FURROWLY_DURABILITY_CHILD_DB";
const COMMITTED: usize = 5;

/// Runs as the child: commits some documents, opens a transaction, writes a row into it, says
/// `READY` and waits to be killed.
fn child(path: PathBuf) -> ! {
    {
        let mut store = Store::open(&path).unwrap();
        for i in 0..COMMITTED {
            store
                .upsert(&doc(
                    &format!("https://docs.synth.test/committed/{i}"),
                    &format!("committed {i}"),
                ))
                .unwrap();
        }
    }
    let conn = rusqlite::Connection::open(&path).unwrap();
    // A tiny page cache makes SQLite spill the open transaction's dirty pages into the WAL
    // before it commits, so the kill leaves uncommitted frames in `-wal`.
    conn.execute_batch(
        "PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL; PRAGMA cache_size = 10; BEGIN IMMEDIATE;",
    )
    .unwrap();
    let wal = format!("{}-wal", path.display());
    let before = std::fs::metadata(&wal).map_or(0, |m| m.len());
    let body = "x".repeat(2000);
    for i in 0..400 {
        conn.execute(
            "INSERT INTO documents (url, title, markdown, content_hash, source, fetched_at, last_accessed)
             VALUES (?1, 't', ?2, 'h', 'agent_fetch', 1, 1)",
            rusqlite::params![format!("https://docs.synth.test/uncommitted/{i}"), body],
        )
        .unwrap();
    }
    let after = std::fs::metadata(&wal).map_or(0, |m| m.len());
    println!("READY {before} {after}");
    loop {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
}

#[test]
fn sigkill_keeps_committed_rows_and_drops_the_open_transaction() {
    if let Some(path) = std::env::var_os(CHILD_ENV) {
        child(PathBuf::from(path));
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("furrowly.db");
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "sigkill_keeps_committed_rows_and_drops_the_open_transaction",
            "--nocapture",
        ])
        .env(CHILD_ENV, &path)
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = child.stdout.take().unwrap();
    let mut seen = String::new();
    let mut byte = [0u8; 1];
    while !(seen.contains("READY") && seen.ends_with('\n')) {
        assert_eq!(
            out.read(&mut byte).unwrap(),
            1,
            "child exited early: {seen}"
        );
        seen.push(byte[0] as char);
    }
    child.kill().unwrap(); // SIGKILL on Unix: no destructors, no checkpoint, no rollback
    let status = child.wait().unwrap();
    assert!(!status.success());
    let sizes: Vec<u64> = seen
        .split_whitespace()
        .skip_while(|w| *w != "READY")
        .skip(1)
        .take(2)
        .map(|w| w.parse().unwrap())
        .collect();
    assert!(
        sizes[1] > sizes[0],
        "the uncommitted rows must have reached the WAL: {sizes:?}"
    );
    {
        use std::os::unix::process::ExitStatusExt;
        assert_eq!(status.signal(), Some(9));
    }

    let docs = stored(&path);
    assert_eq!(docs.len(), COMMITTED, "{docs:?}");
    assert!(docs.iter().all(|(url, _)| url.contains("/committed/")));
    // A normal open recovers from the WAL; the index is whole and writable again.
    let mut store = Store::open(&path).unwrap();
    store
        .upsert(&doc("https://docs.synth.test/after", "after the crash"))
        .unwrap();
    drop(store);
    assert_eq!(stored(&path).len(), COMMITTED + 1);
    let report = doctor::run(
        &path,
        Options {
            deep: true,
            core_running: false,
            ..Default::default()
        },
    );
    assert_eq!(report.status, Status::Ok, "{}", report.render());
}
