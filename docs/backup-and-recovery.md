# Backup, recovery and `furrowly doctor`

Your index is one SQLite file, `furrowly.db`, in the data folder (`data_dir` in `furrowly.toml`, or `FURROWLY_DATA_DIR`). This page covers what survives a crash, how to check the file for damage, and how to back it up and restore it.

## What survives a crash (the durability contract)

Furrowly opens the index with these settings, and does not change them per command:

| Setting | Value | Meaning |
|---|---|---|
| `journal_mode` | `WAL` | Writes go to `furrowly.db-wal` first; readers never block the writer. |
| `synchronous` | `NORMAL` | The log is flushed to disk at checkpoints, not at every commit. |
| `busy_timeout` | 5 seconds | A second process waits this long for a lock, then reports the index as busy. |
| `foreign_keys` | `ON` | Passages, vectors, links and job items cannot outlive their document. |

What that means in practice:

- **The program is killed or crashes** (SIGKILL, a panic, out of memory, a closed terminal): every transaction that finished committing is kept, and the one that was open is rolled back. A test kills a writer with SIGKILL in the middle of a transaction and checks exactly this.
- **The computer loses power or the operating system crashes:** the file stays consistent and is not corrupted, but the last few seconds of committed work (everything since the last checkpoint) can be lost. A page you saved just before the power cut may need saving again. Furrowly does not use `synchronous = FULL`, because it makes every crawl write slower for a window that only matters when the whole machine dies.
- **The disk itself fails or the file is damaged on disk** (a bad sector, a copy that stopped half-way, another program writing to it): nothing in SQLite can promise anything. That is what backups are for.

Because of the WAL, three files make up an index: `furrowly.db`, `furrowly.db-wal` and `furrowly.db-shm`. Never copy `furrowly.db` alone while Furrowly runs; use `furrowly backup create`.

## Check the index: `furrowly doctor`

```sh
furrowly doctor            # quick checks, read-only
furrowly doctor --deep     # also the full integrity check, the full-text index check and foreign keys
furrowly doctor --json     # the same report as JSON
```

The doctor never repairs anything, never uses the network, never deletes a file and never runs by itself. It reads the index with a read-only connection, so it works while the core runs. It does not migrate an older index. (Two side effects of how SQLite reads a WAL file: it may create `furrowly.db-shm` and `furrowly.db-wal` next to the index, and `--deep` briefly opens the index for writing to run the full-text index's own check, which stores nothing. If the directory or file is read-only, that one check is `SKIPPED`.)

Each check reports `OK`, `DEGRADED` (works, but needs attention), `FAILED` (damaged or unusable) or `SKIPPED` (not applicable, or not run), with a reason and, if it is not `OK`, a next step.

| Check | What it looks at |
|---|---|
| `schema_version` | The file's schema version against this build. Older is `DEGRADED` (the next open upgrades it); newer is `FAILED` (upgrade furrowly). |
| `integrity` | `PRAGMA quick_check`; with `--deep`, `PRAGMA integrity_check`. Any problem is `FAILED`. |
| `index_counts` | Documents, passages, vectors and links stored. |
| `fts_consistency` | One full-text row per passage; with `--deep`, FTS5's own `integrity-check`. |
| `foreign_keys` | `--deep` only: `PRAGMA foreign_key_check`. |
| `passages_have_documents` | Every passage belongs to a document. |
| `vectors_have_documents` | Every stored vector belongs to a document. A vector whose document changed since is reported as pending re-embedding, which is normal and not damage. |
| `links_have_documents` | Every link comes from a stored document. |
| `jobs_have_runner` | No job is marked `running` unless a core is up. The next core start puts such jobs back in the queue. |

A damaged index file gives a `FAILED` check with guidance, never a crash. Furrowly does not delete or "fix" it; see [If the index is damaged](#if-the-index-is-damaged).

### Exit codes

| Code | Meaning |
|---|---|
| 0 | Every check is `OK` (or `SKIPPED`). |
| 1 | At least one check is `DEGRADED`, none `FAILED`. |
| 2 | At least one check is `FAILED`. |
| 3 | The doctor could not run: no index at the expected path, the path is not a file, the configuration did not load, or the index is in a read-only directory without its `-shm` file. |

### JSON

```json
{
  "version": "1.2.1",
  "status": "OK",
  "exit_code": 0,
  "checks": [
    {"name": "schema_version", "status": "OK", "reason": "schema version 10", "next_step": null}
  ]
}
```

`version` is the furrowly version, `status` is the worst check, `exit_code` is what the command exits with (`status` is `FAILED` for both 2 and 3; `exit_code` tells them apart), and `next_step` is `null` when there is nothing to do. These field names are stable; new checks may be added to `checks`.

## Back up: `furrowly backup`

```sh
furrowly backup create ~/furrowly-2026-12-11.backup
furrowly backup verify ~/furrowly-2026-12-11.backup
```

`create` writes a consistent snapshot of the index with SQLite's `VACUUM INTO`, so it is safe while the core crawls and writes. It opens the index read-only, writes to a temporary file in the destination folder, and renames it into place when it is complete. It never overwrites: if the file or its manifest already exists it stops. The files are readable only by you (mode 0600 on macOS and Linux).

Next to the backup it writes `<file>.manifest.json`: the backup format version, the schema version, the furrowly version, when it was made, the document count, the SHA-256 of the snapshot and the list of what is not in it. Keep the two files together.

`verify` checks the backup against its manifest (checksum, schema version known and not newer than this build, SQLite `quick_check`). It reads only.

**Not in a backup:** your secrets and API keys, `credentials.toml`, downloaded models (`furrowly models` installs them again) and browser profiles. A backup holds what you indexed (pages, passages, links, vectors, feedback, monitors, jobs, team key hashes and the audit log), which is private to you: store it where you would store the index.

## Restore: `furrowly restore`

```sh
furrowly restore ~/furrowly-2026-12-11.backup --dry-run   # verify and show what would happen
furrowly restore ~/furrowly-2026-12-11.backup
```

`restore` refuses a backup that is damaged, truncated, has no manifest, is a WAL-mode database (Furrowly never writes one), or has a newer schema than this build. It refuses while a core is running (stop the core and any background service first; a core exits by itself when idle). It also refuses while **any other process has the index open**: `furrowly mcp`, `furrowly api` and an agent's CLI call all count, and so does another `furrowly` command. It finds out by folding the index's WAL into its main file and leaving WAL mode, which SQLite only allows to the sole connection; close those programs and retry. It also refuses while a crawl or the semantic indexer holds its lock. Then it:

1. copies the backup into the data folder and verifies the copy;
2. folds the live index into one complete file and holds an exclusive lock on it until the swap is done (on macOS and Linux; see Windows below), so no other program can read or write it or leave a `-wal` behind during the swap (a damaged index that cannot be opened is left exactly as it is, sidecars included). A program that opens `furrowly.db` while restore runs waits on that lock and may then be holding the previous index: start Furrowly programs only after `restore` has finished;
3. gives the current `furrowly.db` a second name, `furrowly.db.pre-restore-<UTC timestamp>` (a hard link, so `furrowly.db` itself never goes missing), picking a different name when that one or its sidecars exist; moves its `-wal` and `-shm`, if it has any, to that name; then replaces `furrowly.db` with the copy in one atomic rename and syncs the folder. At every moment `furrowly.db` is either the old index or the restored one, so no other program can create a fresh, empty index there mid-swap. On a file system without hard links (FAT, exFAT) the current index is renamed instead, and `furrowly.db` is absent for the moment between that rename and the next;
4. opens the restored index the way a normal start does. If that fails, it keeps the restored file and its `-wal` and `-shm` as `furrowly.db.restore-failed-<timestamp>` (a different name when that one exists, so an earlier failed copy is never overwritten). The restored `-wal` and `-shm` move to that name first, before the restored file itself. When there was a previous index, the restored file then gets that as a second name (a rename where links are not supported), then the previous index goes back over `furrowly.db` in one atomic rename, then its sidecars. When there was no index before the restore (a first restore), the restored file is renamed, so `furrowly.db` is absent again, as it was before. If the restored `-wal` or `-shm` cannot be moved, or the previous index cannot be put back, the restored file is left whole at `furrowly.db` with its own sidecars (an old index is never paired with the restored `-wal`), and the error says where the previous index is kept and how to put it back by hand.

5. carries team key state over from the index being replaced into the restored copy. This runs between steps 2 and 3, while the exclusive lock of step 2 is held and before anything is renamed, so the restored index never sits at `furrowly.db` with a key live that the index it replaces had revoked (a program that starts mid-restore cannot use such a key). Every key revoked in the index being replaced is revoked again (at its original time), a key that index did not have is revoked, and an earlier expiry there replaces a later or missing one. Revoking here also disables the key's monitors and cancels its queued, running and interrupted jobs, as `team key revoke` does. The index being replaced is only read: through the connection that holds its lock, or, when it is too damaged to be locked, read-only and only when it is a plain SQLite file with no `-wal`, `-shm` or `-journal` next to it. The copy is written only when a key row changes (otherwise it moves in byte-exact as verified) and is left as one complete file. `restore` stops before step 3 with nothing changed when the copy could not be set back to one file or kept a sidecar, when the team key state of the index being replaced cannot be read (a damaged index, or one whose sidecars prevent reading it), or when updating the restored copy fails. There is no override flag: restoring over an index whose key state was not carried would let keys revoked after the backup was made work again. To restore over a damaged index anyway, move the index and its sidecars aside first (see [If the index is damaged](#if-the-index-is-damaged)); the restore then sees no previous index. Opening the copy to write it also upgrades a backup from an older Furrowly version, which step 4 would do anyway; for a large old backup that keeps the live index locked a little longer. If the restored copy then fails to open in step 4, it is set aside with the carried keys and the previous index goes back as usual. When there was no previous index, nothing is revoked: `restore` prints a warning saying so and why, and keys revoked after the backup was made work again until you revoke them. If only the expiry sweep after the update failed, the revocations stand and `restore` says so; the job and monitor runners retry the sweep on every pass. Either way it prints the ids of the keys that work now; check them with `furrowly team key list` and revoke any that should not work.

**Jobs, monitors and webhooks resume from the backup.** A backup holds jobs, monitors and webhook delivery state as they were when it was made. At the next start, jobs that were queued, running or interrupted in the backup run again, monitors that were enabled in it run again, and final webhook events it had not yet marked as sent are delivered (again, if they were sent after the backup was made). Work of keys revoked by step 5 stays off. If you do not want that, revoke or remove the work (`team key revoke`, `monitor_remove`, cancel the job) before starting a core, or start from a newer backup.

Furrowly never deletes the previous index. Delete the `pre-restore` files yourself once you are happy. A backup from an older schema is upgraded when it is first opened. If the computer dies during step 3 or 4, `furrowly.db` is either the previous index (then the `pre-restore` file may be just a second name for the same file) or the restored one; the previous index is complete (one file), as `furrowly.db.pre-restore-*` or, after a crash in the middle of putting it back in step 4, already back as `furrowly.db`. To go back, rename the `pre-restore` file over `furrowly.db`. A crash in step 4 can likewise leave `furrowly.db.restore-failed-*` as a second name of `furrowly.db`. If `ls -l` shows a link count of 2 on both names (or `ls -i` the same inode), they are one file: delete the `pre-restore` or `restore-failed` name and do not open it with SQLite (for example `sqlite3`) while Furrowly uses `furrowly.db`, because each name gets its own `-wal` and `-shm` and that can corrupt the index. Because the restored `-wal` and `-shm` move before the restored file in step 4, a crash there leaves the restored file at `furrowly.db` without some of its sidecars, not sidecars alone. If you still find a `furrowly.db-wal` or `furrowly.db-shm` with no `furrowly.db` next to it (from an older version, or after moving files by hand), move those sidecars out of the data folder before you start Furrowly or rename anything over `furrowly.db`: SQLite would otherwise apply that stray `-wal` to whatever index appears at `furrowly.db` and can damage it. A crash during step 1 can leave a `furrowly.db.restore-*.tmp` file; delete it. The live index is left in rollback-journal mode by step 2; the next open switches it back to WAL.

If folding the WAL in fails for another reason (the disk is full, an I/O error), `restore` stops with "could not fold the index's write-ahead log ... nothing was changed" and exits 1: the index's data stays as it was (in WAL mode, or rarely already in rollback-journal mode, which the next open switches back to WAL). Free disk space in the data folder (folding the log in can need about as much free space as `furrowly.db-wal`) or, for a read-only or permission error, check that the data folder is writable; run `furrowly doctor` to check the disk and the file, and retry.

**Windows (not tested; only Linux was run):** Windows cannot replace a file that is open, so on Windows `restore` closes its own exclusive hold on the index just before the swap instead of keeping it to the end. The crawl and semantic-indexer locks are still held, and the check that no other process had the index open still ran, but a program that opens `furrowly.db` in that short gap is not stopped by restore's lock; if it has the file open when the copy moves in, the rename fails and the previous index is put back. For the same reason, on Windows a `team key revoke` committed to the live index between step 5's read of its keys and the rename lands in the `pre-restore` file and is not carried into the restored index (run `team key revoke` again after the restore). Close every Furrowly program before you restore on Windows. Also on Windows, a restore that fails after step 3 started leaves the `pre-restore` name in place even when it is only a second name for the live index (restore cannot tell there that the two names are one file); delete it once `furrowly.db` opens.

`--dry-run` verifies the backup and reports what it would do; it changes nothing and leaves no files next to the backup. It cannot tell you whether another process has the index open.

`restore`, `backup create` and `backup verify` exit 0 on success, 2 when they refuse (a damaged, newer or missing backup, a destination that exists, a running core or another process holding the index) and 1 on any other error (an I/O failure, for example). A restore whose copy did not open and that had to leave the restored file at `furrowly.db` (step 4) exits 1, not 2, because the live index did change; its message says where the previous index is.

## Fault matrix: what is guaranteed

Each row is a fault a test injects. After every one the test runs the doctor's deepest checks (`furrowly doctor --deep`) and requires them to find nothing broken. Tests live in `crates/furrowly-core/tests/`.

| Fault | What is guaranteed | Proved by |
|---|---|---|
| Process killed (SIGKILL) while saving documents, three times in a row | Every committed document is kept; a document is whole (all its passages and search entries) or absent; the index opens, searches and takes new writes | `fault_matrix.rs`: `kill_mid_upsert_leaves_whole_documents_and_a_consistent_index` |
| Process killed inside a schema upgrade step (steps 2, 3 and 7 tested) | The step never committed: the index stays at the last finished version with all its documents, opens again, and the upgrade reruns to the end | `fault_matrix.rs`: `kill_mid_migration_keeps_the_old_version_and_the_migration_reruns` |
| Disk full (a file size limit stands in for it; SQLite sees the same I/O error) | The save fails with an error (`disk I/O error`), no panic; every committed document is kept; the index works again when there is room | `fault_matrix.rs`: `a_full_disk_gives_an_error_and_keeps_every_committed_document` |
| Data folder is read-only | `Store::open` returns an error (`Permission denied`), no panic; the index and its folder are byte for byte unchanged | `fault_matrix.rs`: `a_read_only_directory_is_a_clear_error_and_leaves_the_index_alone` (NOT RUN on Linux as root: root ignores permissions, so the test prints `SKIPPED (root)` and returns; it has not been measured in the root sandbox, and the doctor's read-only test in `doctor.rs` skips the same way) |
| Another process holds the write lock | A writer waits 5 seconds, then gets a "database is locked" error; nothing is lost; readers and the doctor are not blocked; the writer works once the lock is released | `fault_matrix.rs`: `lock_contention_gives_a_bounded_wait_then_a_typed_error` |
| Another process is upgrading an old index | The second process waits 5 seconds, then reports "the index is locked, possibly being upgraded by another process; try again in a moment" instead of "could not open the index store" | `migration_progress.rs`: `a_second_opener_during_a_long_step_is_told_the_index_is_being_upgraded` |
| Damaged file (bad header, or garbage pages) | `doctor` reports FAILED (exit 2 or 3) with a next step; opening the index returns an error (`file is not a database`); no file is repaired, moved or deleted | `fault_matrix.rs`: `a_corrupt_file_fails_the_doctor_errors_on_open_and_nothing_is_deleted` |
| Process killed (SIGKILL) mid-job (batch scrape) | The finished item and its stored result are kept; the leased item goes back to the queue; the job resumes and finishes with one document per URL | `fault_matrix.rs`: `kill_mid_job_recovers_without_duplicates` |
| Crawl of 60 pages killed midway (the runner stops at the commit step, leases left `running`) | Finished pages are not fetched or rewritten again; the rest finish; one document per canonical URL | `jobs.rs`: `a_crawl_killed_midway_resumes_the_remaining_pages_and_commits_none_twice` |
| Restore interrupted or refused half-way | The previous index is kept (see "Restore" above) | `backup.rs` (restore tests) |
| Power loss | Not simulated by any test. The file stays consistent; the last few seconds of commits can be lost (see the durability contract above) | none |

### Background jobs after a restart

Crawl, batch scrape, extract and dataset jobs share one job table in the index; monitors have their own rows. All of it is stored, so a restart loses no state. These are the states you can see in `furrowly jobs status <id>` (add `--json` for `recoveries` and `max_recoveries`), in the Firecrawl-compatible job status (`status`, plus a `furrowly` object with `state`, `recoveries`, `maxRecoveries` and `error` once a job has been interrupted or has an error) and in `dataset status`.

| State | Meaning | What happens next |
|---|---|---|
| `queued` | Waiting for a runner | Runs when a core is up. Fails as `expired` once it is 7 days old (counted from when it was created). |
| `running` | A runner is working on it | A clean stop of the core (Ctrl-C, SIGTERM or SIGHUP) moves it to `interrupted` when the runner stops. If the core crashes or is killed, the next start finds it `running` and moves it to `interrupted`, counting one recovery. |
| `interrupted` | The core stopped while it ran (a clean stop, or a restart after a crash). Its leased pages went back to the queue; finished pages stay finished | Resumes by itself at the next runner pass and only does the remaining pages. Reads as still in progress (`scraping` in the Firecrawl status). Like `queued`, it fails as `expired` once it is 7 days old. |
| `completed` | Done. A dataset's stop reason (`stopped: max_rows reached` and so on) stays in `error` | Kept for the retention period, then deleted. |
| `failed` | A job error (for example `invalid job request`, `expired`, a store error), or the recovery limit | Final. |
| `cancelled` | You cancelled it. Pending pages are skipped | Final. |

Each page of a job has its own state (`pending`, `running`, `done`, `failed`, `skipped`). A page's result is committed when it is marked `done`; a crawl stores the links it found on a page before it marks the page done, so a crash costs one page fetched again, not its subtree.

**Bounded attempts.**
- A clean stop is not a crash: it pauses the job as `interrupted` without counting a recovery, so stopping and restarting the core cleanly any number of times never uses up its recoveries. It does not stop the clock: a job that is still `queued` or `interrupted` 7 days after it was created fails as `expired`, however it was stopped. With `furrowly api`, a second signal during the shutdown drain ends the process at once (exit code 130), which counts like a crash. `furrowly serve` ignores further signals during its drain; every wait in its drain is bounded (2 seconds per part), so it ends by itself. Only a job still found `running` when a core starts (a crash, a kill or a power loss) counts as a recovery, and that count never resets. Such a job is recovered at most 3 times. The 4th time, the job is failed with `interrupted: exceeded 3 recoveries`; its leased pages fail with `interrupted: recovery limit` and its pending pages are skipped. Start the job again to redo the rest.
- A job that already recorded a reason keeps it: a dataset that had stopped at `max_rows` and then runs out of recoveries reads `interrupted: exceeded 3 recoveries (stopped: max_rows reached)`.
- A page that fails with a timeout, 429 or 502 to 504 is tried up to 4 times within 5 minutes (backoff, `Retry-After` honored) and then fails with the server's reason. A busy browser gets 20 tries.
- A page that was being fetched when the process stopped (crash or clean stop) is fetched again when the job resumes; that is at-least-once, not exactly-once.

**Duplicates and merging.** A document is identified by its canonical URL (lowercase host, no default port, no fragment, no tracking parameters such as `utm_*` or `gclid`, query sorted; path case and trailing slashes are kept). A crawl queues each canonical URL once, so `/a`, `/a#top` and `/a?utm_source=x` are one page and one document. Saving a document again with the same text changes nothing (same content hash, no new passages, no new embeddings); changed text replaces the passages. The content hash is never used to merge two documents: two URLs with identical text stay two documents with their own source URL. Tests: `jobs.rs` (`a_resumed_crawl_dedups_by_canonical_url_and_keeps_distinct_sources`).

**Monitors** keep no "running" state: a check commits its result, its events and its next time in one transaction, or nothing. A check killed mid-fetch commits nothing, the monitor stays due and is checked again after the restart, once. Failures in a row are stored (`fail_count`, `last_error`) and survive restarts; checks are retried at the monitor's interval with a growing delay of up to one hour, and the third failure in a row raises one `error` event. A monitor is not failed permanently; remove or pause it to stop it. Tests: `monitors.rs` (`a_check_killed_mid_fetch_is_redone_after_a_restart_and_commits_once`, `failures_in_a_row_are_counted_across_a_restart`).

**Not covered by a test in this section:** webhook replay after a restart (monitor events from the last 24 hours, at most 50, are re-sent once at the next start), the Windows and macOS paths (only Linux was run), and a crawl of 500 pages (the crawl test uses 60).

Upgrades from every schema version (1 to 8) are tested on fixtures in `tests/upgrade.rs`: document counts, content hashes, URLs, pins, history, settings tables and the link graph are compared before and after, and the doctor must report OK.

### Upgrade progress

The first start after an update can upgrade the index. Most upgrades take milliseconds. Upgrading an index from before schema 3 can take a minute on a large index. In a terminal, `furrowly` prints `upgrading the index (step 7 of 8, link backfill): 40%` to stderr when a step runs longer than 2 seconds. Nothing is printed when stderr is not a terminal.

## If the index is damaged

1. Do not run commands that write. Run `furrowly doctor --deep` and note the output.
2. Copy `furrowly.db` and any `-wal`, `-shm` files somewhere safe before trying anything.
3. If you have a backup: `furrowly backup verify <file>`, move `furrowly.db` and any `furrowly.db-wal` and `furrowly.db-shm` files out of the data folder (keep them; do not delete them), then `furrowly restore <file>`. `restore` refuses to replace an index whose team key state it cannot read, so that keys revoked after the backup was made cannot come back; with the damaged index moved aside it restores without a previous index to compare with, warns that keys were not carried over, and lists the keys that work now. Revoke any of those that should not with `furrowly team key revoke <id>`.
4. If you have none: move `furrowly.db`, `furrowly.db-wal` and `furrowly.db-shm` out of the data folder. Furrowly starts with an empty index, and you can re-index what you need. `sqlite3 furrowly.db ".recover"` can sometimes salvage rows from a damaged file into a new one; that is a manual step and Furrowly does not do it for you.

Back up regularly if the index matters to you; nothing creates backups automatically.
