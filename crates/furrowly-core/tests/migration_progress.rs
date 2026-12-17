//! Migration progress (known issue K4): the callback sees each step, the slow ones report
//! percentages, and a second process opening during a long step gets a clear error.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use furrowly_core::MigrationProgress;
use furrowly_core::store::{Store, StoreError};

fn fixture(n: i64) -> (tempfile::TempDir, PathBuf) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/db")
        .join(format!("v{n}.sqlite"));
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("store.db");
    std::fs::copy(src, &dst).unwrap();
    (dir, dst)
}

#[test]
fn every_step_reports_and_the_slow_ones_report_percentages() {
    let (_dir, path) = fixture(1);
    let mut seen: Vec<MigrationProgress> = Vec::new();
    Store::open_with_progress(&path, &mut |p| seen.push(*p)).unwrap();
    // Each of the steps 2 to 10 starts at 0 % and ends at 100 %, in order.
    for version in 2..=10 {
        let steps: Vec<u8> = seen
            .iter()
            .filter(|p| p.version == version)
            .map(|p| p.percent)
            .collect();
        assert_eq!(steps.first(), Some(&0), "step {version}: {steps:?}");
        assert_eq!(steps.last(), Some(&100), "step {version}: {steps:?}");
        assert!(steps.windows(2).all(|w| w[0] < w[1]), "{steps:?}");
    }
    assert!(seen.iter().all(|p| p.target == 10));
    // The three loops report in between (5 fixture documents give 20 % steps).
    for (version, what) in [
        (2, "host backfill"),
        (3, "text re-index"),
        (7, "link backfill"),
    ] {
        let n = seen.iter().filter(|p| p.version == version).count();
        assert!(n > 2, "step {version} reported {n} times");
        assert!(seen.iter().any(|p| p.version == version && p.what == what));
    }
    // An up-to-date index reports nothing.
    let mut again = 0;
    Store::open_with_progress(&path, &mut |_| again += 1).unwrap();
    assert_eq!(again, 0);
}

#[test]
fn a_second_opener_during_a_long_step_is_told_the_index_is_being_upgraded() {
    let (_dir, path) = fixture(6);
    let (started_tx, started_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel::<()>();
    let first = {
        let path = path.clone();
        std::thread::spawn(move || {
            // The callback is the delay seam: it runs inside the step's write transaction. It holds
            // the lock until the second open has returned, not for a fixed time: SQLite counts its
            // 5 s busy timeout in requested sleeps, and a slow-timer CI runner stretches that past
            // any fixed hold.
            Store::open_with_progress(&path, &mut |p| {
                if p.version == 7 && p.percent == 0 {
                    started_tx.send(()).unwrap();
                    let _ = done_rx.recv_timeout(Duration::from_secs(60));
                }
            })
            .map(|_| ())
        })
    };
    started_rx.recv_timeout(Duration::from_secs(20)).unwrap();
    // The 5 s busy timeout expires while the first process still holds the lock.
    let started = std::time::Instant::now();
    let second = Store::open(&path);
    let waited = started.elapsed();
    done_tx.send(()).unwrap();
    let error = second
        .err()
        .unwrap_or_else(|| panic!("the second open must fail (waited {waited:?})"));
    assert!(matches!(error, StoreError::Upgrading), "{error:?}");
    assert!(
        error
            .to_string()
            .contains("the index is locked, possibly being upgraded by another process"),
        "{error}"
    );
    first.join().unwrap().unwrap();
    // Once the first is done, the index opens and is current.
    Store::open(&path).unwrap();
}
