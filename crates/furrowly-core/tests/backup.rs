//! Backup and restore: a consistent snapshot under a writer, and every way a backup can be
//! refused.

mod common;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use common::{doc, hash_of, index_with, stored};
use furrowly_core::eval::Scope;
use furrowly_core::eval::Store;
use furrowly_core::eval::{
    BACKUP_FORMAT, BackupError, BackupManifest as Manifest, KeyCarry, RestoreOptions, backup,
    backup_manifest_path as manifest_path,
};
use furrowly_core::eval::{DoctorOptions as Options, DoctorStatus as Status, doctor};
use rusqlite::Connection;

fn refusal(result: Result<impl std::fmt::Debug, BackupError>) -> String {
    match result {
        Err(BackupError::Refused(message)) => message,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

fn made() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let index = index_with(dir.path(), "furrowly.db", 5);
    let file = dir.path().join("out.backup");
    backup::create(&index, &file).unwrap();
    (dir, index, file)
}

fn rewrite_manifest(file: &Path, edit: impl FnOnce(&mut Manifest)) {
    let path = manifest_path(file);
    let mut manifest: Manifest = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    edit(&mut manifest);
    std::fs::write(path, serde_json::to_vec_pretty(&manifest).unwrap()).unwrap();
}

#[test]
fn a_snapshot_taken_under_a_writer_is_consistent() {
    let dir = tempfile::tempdir().unwrap();
    let index = index_with(dir.path(), "furrowly.db", 20);
    let committed: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (path, committed, stop) = (index.clone(), committed.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut store = Store::open(&path).unwrap();
            let mut i = 0;
            while !stop.load(Ordering::SeqCst) {
                let text = format!("writer text {i}");
                let url = format!("https://docs.synth.test/writer/{i}");
                store.upsert(&doc(&url, &text)).unwrap();
                committed.lock().unwrap().push((url, hash_of(&text)));
                i += 1;
            }
        })
    };
    // Wait until the writer has committed something, so every snapshot below races it.
    while committed.lock().unwrap().is_empty() {
        std::thread::yield_now();
    }
    // Take several snapshots while the writer keeps committing.
    let mut files = Vec::new();
    for n in 0..4 {
        std::thread::sleep(std::time::Duration::from_millis(10));
        let file = dir.path().join(format!("snap{n}.backup"));
        let manifest = backup::create(&index, &file).unwrap();
        files.push((file, manifest));
    }
    stop.store(true, Ordering::SeqCst);
    writer.join().unwrap();

    assert!(
        files.iter().any(|(_, m)| m.documents > 20),
        "the writer must have been running during a snapshot"
    );
    let committed = committed.lock().unwrap().clone();
    let initial: Vec<_> = stored(&index).into_iter().take(20).collect();
    assert_eq!(initial.len(), 20);
    for (file, manifest) in files {
        backup::verify(&file).unwrap();
        // Restore into a fresh data directory and read it as a user would.
        let data = tempfile::tempdir().unwrap();
        let live = data.path().join("furrowly.db");
        backup::restore(&file, &live, RestoreOptions::default()).unwrap();
        let docs = stored(&live);
        assert_eq!(docs.len() as u64, manifest.documents);
        // The snapshot is a prefix of the commit order: the 20 seeded documents, then the
        // writer's first k documents, each with the hash it was committed with.
        let (seeded, written) = docs.split_at(20);
        assert_eq!(seeded, initial.as_slice());
        assert_eq!(
            written,
            &committed[..written.len()],
            "snapshot is a prefix of the commits"
        );
        // Internally consistent: passages and full-text rows match, nothing orphaned.
        let report = doctor::run(
            &live,
            Options {
                deep: true,
                core_running: false,
                ..Default::default()
            },
        );
        assert_eq!(report.status, Status::Ok, "{}", report.render());
        let conn = Connection::open(&live).unwrap();
        let passages: i64 = conn
            .query_row("SELECT count(*) FROM passages", [], |r| r.get(0))
            .unwrap();
        assert_eq!(passages, 2 * docs.len() as i64);
    }
}

#[test]
fn create_writes_a_private_manifested_snapshot_and_leaves_the_index_alone() {
    let dir = tempfile::tempdir().unwrap();
    let index = index_with(dir.path(), "furrowly.db", 5);
    let before = std::fs::read(&index).unwrap();
    let file = dir.path().join("out.backup");
    let manifest = backup::create(&index, &file).unwrap();
    assert_eq!(std::fs::read(&index).unwrap(), before);
    assert_eq!(manifest.backup_format, BACKUP_FORMAT);
    assert_eq!(manifest.schema_version, doctor::expected_schema_version());
    assert_eq!(manifest.documents, 5);
    assert_eq!(manifest.furrowly_version, env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest.sha256.len(), 64);
    for excluded in ["secrets", "credentials.toml", "models", "browser profiles"] {
        assert!(
            manifest.exclusions.iter().any(|e| e == excluded),
            "{excluded}"
        );
    }
    assert_eq!(backup::verify(&file).unwrap(), manifest);
    #[cfg(unix)]
    for path in [file.clone(), manifest_path(&file)] {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{}", path.display());
    }
    let names: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("tmp"))
        .collect();
    assert!(
        names.is_empty(),
        "no temporary files stay behind: {names:?}"
    );
}

#[test]
fn create_never_overwrites_and_needs_an_index() {
    let (dir, index, file) = made();
    assert!(refusal(backup::create(&index, &file)).contains("already exists"));
    let new = dir.path().join("second.backup");
    assert!(refusal(backup::create(&dir.path().join("none.db"), &new)).contains("no index"));
    assert!(!new.exists() && !manifest_path(&new).exists());
}

#[test]
fn a_corrupt_backup_is_refused_by_verify_and_restore() {
    let (dir, index, file) = made();
    let mut bytes = std::fs::read(&file).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0xFF;
    std::fs::write(&file, &bytes).unwrap();
    assert!(refusal(backup::verify(&file)).contains("checksum"));
    let live = dir.path().join("furrowly.db");
    let before = std::fs::read(&index).unwrap();
    assert!(refusal(backup::restore(&file, &live, RestoreOptions::default())).contains("checksum"));
    assert_eq!(std::fs::read(&live).unwrap(), before);
}

#[test]
fn a_truncated_backup_is_refused() {
    let (dir, index, file) = made();
    let bytes = std::fs::read(&file).unwrap();
    std::fs::write(&file, &bytes[..bytes.len() / 2]).unwrap();
    assert!(refusal(backup::verify(&file)).contains("checksum"));
    let before = std::fs::read(&index).unwrap();
    assert!(backup::restore(&file, &index, RestoreOptions::default()).is_err());
    assert_eq!(std::fs::read(&index).unwrap(), before);
    assert!(std::fs::read_dir(dir.path()).unwrap().all(|e| {
        let name = e.unwrap().file_name().to_string_lossy().into_owned();
        !name.contains("pre-restore") && !name.contains(".tmp")
    }));
}

#[test]
fn a_backup_without_a_manifest_or_with_a_bad_one_is_refused() {
    let (_dir, _index, file) = made();
    let manifest = manifest_path(&file);
    let good = std::fs::read(&manifest).unwrap();
    std::fs::write(&manifest, b"{ not json").unwrap();
    assert!(refusal(backup::verify(&file)).contains("manifest"));
    std::fs::remove_file(&manifest).unwrap();
    assert!(refusal(backup::verify(&file)).contains("manifest"));
    std::fs::write(&manifest, good).unwrap();
    backup::verify(&file).unwrap();
    rewrite_manifest(&file, |m| m.backup_format = BACKUP_FORMAT + 1);
    assert!(refusal(backup::verify(&file)).contains("upgrade furrowly"));
}

#[test]
fn a_newer_schema_backup_is_refused_even_with_a_valid_checksum() {
    let dir = tempfile::tempdir().unwrap();
    let index = index_with(dir.path(), "furrowly.db", 3);
    Connection::open(&index)
        .unwrap()
        .pragma_update(None, "user_version", doctor::expected_schema_version() + 1)
        .unwrap();
    let file = dir.path().join("newer.backup");
    // Backing up an index a newer build wrote is allowed (it saves the data) ...
    let manifest = backup::create(&index, &file).unwrap();
    assert_eq!(
        manifest.schema_version,
        doctor::expected_schema_version() + 1
    );
    // ... restoring or verifying it with this build is not.
    assert!(refusal(backup::verify(&file)).contains("newer"));
    let live = dir.path().join("data.db");
    assert!(refusal(backup::restore(&file, &live, RestoreOptions::default())).contains("newer"));
    assert!(!live.exists());
    // A manifest that lies about the version is caught by the snapshot's own header.
    rewrite_manifest(&file, |m| {
        m.schema_version = doctor::expected_schema_version()
    });
    assert!(backup::verify(&file).is_err());
}

#[test]
fn restore_dry_run_changes_nothing_and_a_real_restore_keeps_the_old_index() {
    let (dir, _index, file) = made();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let live = index_with(&data, "furrowly.db", 2);
    let before = std::fs::read(&live).unwrap();
    let index_copy = data.join("copy.db");
    std::fs::copy(&live, &index_copy).unwrap();
    let listing = |p: &Path| {
        let mut names: Vec<_> = std::fs::read_dir(p)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        names.sort();
        names
    };
    let files = listing(&data);
    let dry = backup::restore(
        &file,
        &live,
        RestoreOptions {
            dry_run: true,
            ..RestoreOptions::default()
        },
    )
    .unwrap();
    assert!(dry.dry_run && dry.previous.is_some());
    assert_eq!(std::fs::read(&live).unwrap(), before);
    assert_eq!(listing(&data), files, "a dry run writes nothing");

    let outcome = backup::restore(&file, &live, RestoreOptions::default()).unwrap();
    let previous = outcome.previous.unwrap();
    assert_eq!(
        stored(&previous),
        stored(&index_copy),
        "the old index is kept with all its rows"
    );

    assert_eq!(stored(&live).len(), 5);
    // The restored index opens and works like any other.
    let store = Store::open(&live).unwrap();
    drop(store);
    assert_eq!(doctor::run(&live, Options::default()).status, Status::Ok);
}

#[test]
fn restoring_an_older_schema_backup_opens_and_migrates() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("v3.db");
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/db/v3.sqlite"),
        &old,
    )
    .unwrap();
    let file = dir.path().join("v3.backup");
    let manifest = backup::create(&old, &file).unwrap();
    assert_eq!(manifest.schema_version, 3);
    let live = dir.path().join("data").join("furrowly.db");
    backup::restore(&file, &live, RestoreOptions::default()).unwrap();
    let version: i64 = Connection::open(&live)
        .unwrap()
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    assert_eq!(version, doctor::expected_schema_version());
}

#[test]
fn restore_refuses_while_another_process_holds_the_crawl_lock() {
    let (dir, _index, file) = made();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let live = index_with(&data, "furrowly.db", 1);
    let before = std::fs::read(&live).unwrap();
    let held = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(data.join("crawl.lock"))
        .unwrap();
    held.try_lock().unwrap();
    assert!(refusal(backup::restore(&file, &live, RestoreOptions::default())).contains("crawl"));
    assert_eq!(std::fs::read(&live).unwrap(), before);
}

#[test]
fn restore_refuses_while_any_connection_has_the_index_open() {
    let (dir, _index, file) = made();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let live = index_with(&data, "furrowly.db", 2);
    // Another process (an MCP server, the API, an agent's CLI call) holds the index.
    let mut other = Store::open(&live).unwrap();
    other
        .upsert(&doc("https://docs.synth.test/held", "held"))
        .unwrap();
    let before = stored(&live);
    let message = refusal(backup::restore(&file, &live, RestoreOptions::default()));
    assert!(message.contains("open"), "{message}");
    assert_eq!(stored(&live), before);
    let names: Vec<_> = std::fs::read_dir(&data)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(
        names
            .iter()
            .all(|n| !n.contains("pre-restore") && !n.contains(".tmp")),
        "{names:?}"
    );
    // The holder is unharmed, and once it lets go the restore goes through.
    other
        .upsert(&doc("https://docs.synth.test/held2", "held again"))
        .unwrap();
    drop(other);
    backup::restore(&file, &live, RestoreOptions::default()).unwrap();
    assert_eq!(stored(&live).len(), 5);
}

/// A key in `index` (the time is the real clock, as restore uses it).
fn key_in(index: &Path, name: &str) -> (String, String) {
    let now = now_secs();
    let new = Store::open(index)
        .unwrap()
        .create_api_key(name, Scope::Search, None, None, now)
        .unwrap();
    (new.id, new.key)
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn verifies(index: &Path, key: &str) -> bool {
    Store::open(index)
        .unwrap()
        .verify_api_key(key, now_secs())
        .unwrap()
        .is_some()
}

fn enabled_monitors(index: &Path, owner: &str) -> i64 {
    Connection::open(index)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM monitors WHERE owner = ?1 AND enabled = 1",
            [owner],
            |r| r.get(0),
        )
        .unwrap()
}

/// I2: a key revoked after the backup stays revoked after restoring it, its work stays torn
/// down, an earlier expiry is kept, and a key the replaced index never had is revoked.
#[test]
fn restore_carries_key_revocations_over_from_the_replaced_index() {
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let live = index_with(&data, "furrowly.db", 2);
    let (leaked_id, leaked) = key_in(&live, "leaked");
    let (kept_id, kept) = key_in(&live, "kept");
    let (expiring_id, expiring) = key_in(&live, "expiring");
    // The leaked key had a monitor; a revoke disables it.
    Connection::open(&live)
        .unwrap()
        .execute(
            "INSERT INTO monitors (id, owner, kind, url, interval_secs, min_change_chars,
             notify_desktop, next_check_at, created_at)
             VALUES ('m1', ?1, 'page', 'https://example.com/', 3600, 1, 0, 0, 0)",
            [&leaked_id],
        )
        .unwrap();
    let file = dir.path().join("keys.backup");
    backup::create(&live, &file).unwrap();

    // After the backup: revoke one, expire one early, and add one that the backup lacks.
    let now = now_secs();
    assert!(
        Store::open(&live)
            .unwrap()
            .revoke_api_key(&leaked_id, now, 3600)
            .unwrap()
    );
    Connection::open(&live)
        .unwrap()
        .execute(
            "UPDATE api_keys SET expires_at = ?2 WHERE id = ?1",
            rusqlite::params![expiring_id, now - 1],
        )
        .unwrap();
    let (_, later) = key_in(&live, "later");
    assert!(!verifies(&live, &leaked) && !verifies(&live, &expiring) && verifies(&live, &later));

    let outcome = backup::restore(&file, &live, RestoreOptions::default()).unwrap();
    assert!(!verifies(&live, &leaked), "a revoked key must stay revoked");
    assert_eq!(enabled_monitors(&live, &leaked_id), 0, "its work stays off");
    assert!(
        !verifies(&live, &expiring),
        "an earlier expiry is carried over"
    );
    assert!(
        !verifies(&live, &later),
        "a key made after the backup is absent"
    );
    assert!(verifies(&live, &kept), "an untouched key still works");
    let Some(KeyCarry::Carried {
        revoked,
        expiry_carried,
        live: live_ids,
        expiry_sweep_failed: None,
    }) = outcome.keys
    else {
        panic!("{:?}", outcome.keys);
    };
    assert_eq!(revoked, std::slice::from_ref(&leaked_id));
    assert_eq!(expiry_carried, [expiring_id]);
    assert_eq!(live_ids, std::slice::from_ref(&kept_id));

    // Restoring the same backup over an index that never had these keys revokes them all.
    let other = dir.path().join("other");
    std::fs::create_dir(&other).unwrap();
    let other_live = index_with(&other, "furrowly.db", 1);
    let outcome = backup::restore(&file, &other_live, RestoreOptions::default()).unwrap();
    assert!(!verifies(&other_live, &kept) && !verifies(&other_live, &leaked));
    let Some(KeyCarry::Carried { revoked, live, .. }) = outcome.keys else {
        panic!("{:?}", outcome.keys);
    };
    assert_eq!(revoked.len(), 3, "{revoked:?}");
    assert!(live.is_empty(), "{live:?}");
}

/// I2: with no replaced index to compare with, nothing is revoked and the outcome says so.
/// A replaced index whose team keys cannot be read stops the restore with nothing changed.
#[test]
fn restore_without_a_previous_index_says_keys_were_not_checked() {
    let dir = tempfile::tempdir().unwrap();
    let source = index_with(dir.path(), "src.db", 1);
    let (kept_id, kept) = key_in(&source, "kept");
    let file = dir.path().join("keys.backup");
    backup::create(&source, &file).unwrap();

    // No previous index (a fresh data folder).
    let fresh = dir.path().join("fresh").join("furrowly.db");
    let outcome = backup::restore(&file, &fresh, RestoreOptions::default()).unwrap();
    let Some(KeyCarry::Unchecked { reason, live }) = outcome.keys else {
        panic!("{:?}", outcome.keys);
    };
    assert!(reason.contains("no previous index"), "{reason}");
    assert_eq!(live, std::slice::from_ref(&kept_id));
    assert!(verifies(&fresh, &kept));

    // A previous index that is not a database: its team key state cannot be read, so restore
    // aborts with nothing changed (keys revoked after the backup was made would come back).
    let damaged_dir = dir.path().join("damaged");
    std::fs::create_dir(&damaged_dir).unwrap();
    let damaged = damaged_dir.join("furrowly.db");
    let bytes = b"not a database at all, just bytes";
    std::fs::write(&damaged, bytes).unwrap();
    let error = backup::restore(&file, &damaged, RestoreOptions::default()).unwrap_err();
    let message = error.to_string();
    assert!(message.contains("team key"), "{message}");
    assert!(message.contains("nothing was changed"), "{message}");
    assert_eq!(std::fs::read(&damaged).unwrap(), bytes);
    let leftovers: Vec<_> = std::fs::read_dir(&damaged_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| !matches!(n.as_str(), "furrowly.db" | "crawl.lock" | "vectors.lock"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");

    // Moving the damaged index aside lets the restore run without a previous index to compare
    // with; the restored keys are listed so the user can revoke any that should not work.
    std::fs::remove_file(&damaged).unwrap();
    let outcome = backup::restore(&file, &damaged, RestoreOptions::default()).unwrap();
    let Some(KeyCarry::Unchecked { reason, live }) = outcome.keys else {
        panic!("{:?}", outcome.keys);
    };
    assert!(reason.contains("no previous index"), "{reason}");
    assert_eq!(live, [kept_id]);
    assert!(verifies(&damaged, &kept));

    // A dry run checks nothing.
    let dry = backup::restore(
        &file,
        &fresh,
        RestoreOptions {
            dry_run: true,
            ..RestoreOptions::default()
        },
    )
    .unwrap();
    assert!(dry.keys.is_none());
}
