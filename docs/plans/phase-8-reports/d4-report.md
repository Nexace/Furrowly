# D4 report: H4-A deferred minors N1-N4 (backup/restore)

Branch `phase-8-d4` (cut from phase-8 at c9ca8b0). Commits: 8d57d07 (code + tests), 2136287 (docs), this report.

## Changes
- **N1 (live name absent between the two renames).** `swap` in `crates/furrowly-core/src/backup.rs` now gives the live main file a second name (`fs::hard_link(db, previous)`), moves any `-wal`/`-shm` next to `previous`, then replaces the live name with the verified copy in one atomic `rename(copy, db)`. The live name always holds the old index or the restored one. Rollback before the copy is in: the extra `previous` name is removed only when `same_file(db, previous)` (dev+inode, Unix) proves it is a second name of the still-live file. Rollback after the copy is in (open fails): the restored file gets a second name `.restore-failed-<ts>` (rename fallback), its sidecars move with it, then `rename(previous, db)` atomically puts the old index back, then the old sidecars. Main file is restored before sidecars so an old `-wal` never sits next to another database. Fallback: when `hard_link` fails with `Unsupported` or `PermissionDenied` (FAT/exFAT), the old rename path is used (live name absent for a moment; documented). Any other link error aborts with nothing changed. The swap doc comment no longer claims "no other process can open the live name between the two renames".
- **`Fs` trait** (test seam) gained `hard_link` and `remove_link`; the test `Faulty` counts renames, links and unlinks as one sequence of operations, can simulate a file system without links, and can watch the live path before/after every operation.
- **N2 (Windows lock not held during swap).** Documented in docs/backup-and-recovery.md ("Windows (not tested; only Linux was run)"): the exclusive hold is dropped just before the swap on Windows; crawl/vectors locks and the open-elsewhere check still apply; a rename over an open file fails and rolls back; on Windows a failed restore can leave a redundant `pre-restore` name (inode identity is not checked there). No Windows claim of testing.
- **N3 (IoErr/Full during quiesce).** New `quiesce_failure`: any non-busy, non-corrupt SQLite error while leaving WAL mode now returns `BackupError::Io` (exit 1, still not a refusal) with: "could not fold the index's write-ahead log into <db> before the swap (<sqlite error>); nothing was changed. Free disk space in <dir> (...as much free space as the `-wal` file), check the disk with `furrowly doctor`, then retry". Smallest safe change: behaviour (stop, change nothing) is unchanged, only the message. Docs describe it.
- **N4 (rollback lost sidecar coverage).** New test over a damaged index with junk `-wal`/`-shm`, failing each of the 4 swap operations and the open (also the open plus a failing set-aside link): main, `-wal`, `-shm` bytes are put back exactly, no `pre-restore` file remains.
- Docs: restore steps 2-4, crash recovery sentence, quiesce failure paragraph, Windows paragraph, and a note that a program which opens `furrowly.db` during restore may end up holding the previous index.

## Tests (TDD)
Red first (on the old swap): `the_live_name_is_never_absent_during_a_restore`, `a_failed_restore_puts_a_damaged_index_back_with_its_sidecars` (live absent at op 2), `a_crash_at_any_step_leaves_a_whole_index_at_the_live_name` (crash at op 2 left a fresh 0-row index at the live name: N1 reproduced), `a_full_disk_while_folding_the_wal_says_what_to_do`. Also new: `a_file_system_without_hard_links_still_restores`. Existing tests unchanged in what they assert (comments updated: "rename" -> "operation").

Commands (CARGO_TARGET_DIR=/home/user/cargo-target CARGO_INCREMENTAL=0, via scripts/noproxy.sh):
- `cargo test -p furrowly-core --lib backup::` 14/14
- `cargo test -p furrowly-core --lib` 1097 passed, 1 ignored
- `cargo test -p furrowly-core --test backup --test fault_matrix` 11/11, 9/9
- `cargo test -p furrowly-cli --test cli_ops` 14/14
- `cargo clippy -p furrowly-core -p furrowly-cli --all-targets -- -D warnings` clean
- `node scripts/check-links.mjs` links ok in 34 files
Not run: full core integration suite (only backup-related suites touched), furrowly-rerank (never built).

## Size (R27)
`cargo build --release -p furrowly-cli`, stripped copy: **22,326,384 B** at 8d57d07 (Linux x86_64). Versus the R27 base 22,284,784 B at bb85e94: +41,600 B, but bb85e94 precedes the D1 (+1,408) and D2 (+38,272) merges this branch contains; net D4 delta is therefore about +1,920 B (not measured separately at c9ca8b0).

## Decisions
- Link fallback only on `Unsupported`/`PermissionDenied`; other link errors fail safe (nothing changed) instead of falling back.
- When the second name for a failed restored file cannot be made, it is renamed aside (old behaviour); that one double-failure path can leave the live name absent briefly; the test documents and excludes it.
- N3 kept as exit 1 (an I/O failure), not a refusal (exit 2), matching the exit-code docs.

## Open risks
- A process that opens `furrowly.db` after the quiesce check but before restore returns gets a handle on the old file (now `pre-restore`); after the lock is released it could write there and create a `furrowly.db-wal` at the live name tied to the old file. This existed before D4 too; documented ("start Furrowly programs only after restore has finished"), not fixed.
- Windows and FAT/exFAT paths are untested on real file systems (fallback is exercised only through the injected `Unsupported` error).
- On non-Unix, a failed restore cannot prove the `pre-restore` name is a duplicate, so it is left in place (harmless, documented).

## Fix round 1 (review /home/user/sdd/d4-review.md)
Commit 70e8ee4 (code, tests, docs), then this report.

- **Important (first restore whose copy does not open left the broken file at `furrowly.db` and `.restore-failed-*`, one inode, two names).** The open-failure branch now uses `SetAside::make`: with a previous index it links then puts the previous back (as before); with no previous index (`Kept::Nothing`) it renames the restored file aside, so `furrowly.db` is absent again, as before the restore. A stray `-wal` with no main file is put back as it was, with no main next to it. Test `a_first_restore_that_does_not_open_leaves_no_index_at_the_live_name` (red before: a restored `-wal` sat at the live name and the main had two names).
- **Minor (restored `-wal`/`-shm` cannot be moved aside).** If any restored sidecar fails to move, the moves are undone, the extra `restore-failed` name is removed (only when `same_file`), the main-file rollback is skipped, and the error names the `pre-restore` path and the manual steps. Test `a_restored_sidecar_that_cannot_be_moved_keeps_the_restored_pair_together` (fails op 4 and op 5; needed a new `Faulty::open_leaves_sidecars` hook that writes a restored `-wal`/`-shm` when the open fails).
- **Minor (rollback itself fails).** When `rename(previous, db)` fails, the set-aside is undone (restored file whole at the live name, no second name) and the error names the previous index (`with_note`, same error kind/exit code; a `Db` error becomes `Io`, exit 1 either way). Test `a_failed_rollback_says_where_the_previous_index_is`.
- **Minor (same-second `restore-failed` overwrite).** `fresh_name(dir, name, "restore-failed", at)` picks `-1`, `-2`... like `fresh_previous` (which now calls it). Test `a_retry_in_the_same_second_never_overwrites_an_earlier_failed_copy` (red before; can pass vacuously if the two runs straddle a second boundary).
- **Minor (quiesce advice / test gap).** The match arm became `quiesce_error`, and `a_full_disk_while_folding_the_wal_says_what_to_do` now goes through it, so reverting the arm turns it red. Message adds "or check that the folder is writable"; docs say so and that the journal mode may already be DELETE (next open restores WAL).
- **Minor (doc crash notes).** docs/backup-and-recovery.md: step 4 rewritten (first restore, unique failed name, what happens when sidecars or rollback fail); crash note covers a crash mid-rollback, `restore-failed` as a second name, and the `ls -l` link-count / `ls -i` check with the warning not to open the second name with SQLite.
- Left: none of the review's Minors. "nothing was changed" in the quiesce message kept (data unchanged; journal-mode nuance is in the docs).

Commands (CARGO_TARGET_DIR=/home/user/cargo-target CARGO_INCREMENTAL=0, via scripts/noproxy.sh):
- `cargo test -p furrowly-core --lib backup::` 18/18 (5 red first: the 4 new tests and the updated quiesce test)
- `cargo test -p furrowly-core --lib` 1101 passed, 1 ignored
- `cargo test -p furrowly-core --test backup --test fault_matrix` 11/11, 9/9
- `cargo test -p furrowly-cli --test cli_ops` 14/14
- `cargo clippy -p furrowly-core -p furrowly-cli --all-targets -- -D warnings` clean; `rustfmt --check` on backup.rs clean
- `node scripts/check-links.mjs` links ok in 34 files

Size: `cargo build --release -p furrowly-cli`, stripped copy, Linux x86_64 at 70e8ee4: **22,334,192 B** (+7,808 B vs 22,326,384 B at 8d57d07). Above the common brief's 18,000,000 B line, as the branch base already was; tracked against R27 per the ledger.
