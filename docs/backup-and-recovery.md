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
  "version": "0.1.0",
  "status": "OK",
  "checks": [
    {"name": "schema_version", "status": "OK", "reason": "schema version 8", "next_step": null}
  ]
}
```

`version` is the furrowly version, `status` is the worst check, and `next_step` is `null` when there is nothing to do. These field names are stable; new checks may be added to `checks`.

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

`restore` refuses a backup that is damaged, truncated, has no manifest, or has a newer schema than this build. It refuses while a core is running (stop the core, a background service, `furrowly mcp` and `furrowly api` first; a core exits by itself when idle), and while a crawl or the semantic indexer holds its lock. Then it:

1. copies the backup into the data folder and verifies the copy;
2. renames the current `furrowly.db`, `-wal` and `-shm` to `furrowly.db.pre-restore-<UTC timestamp>` (and `-wal`, `-shm` with the same suffix), then renames the copy into place;
3. opens the restored index the way a normal start does. If that fails, it puts the previous index back and keeps the restored file as `furrowly.db.restore-failed-<timestamp>`.

Furrowly never deletes the previous index. Delete the `pre-restore` files yourself once you are happy. A backup from an older schema is upgraded when it is first opened. If a restore is interrupted by a power cut between steps 2 and 3, the previous index is still there as `furrowly.db.pre-restore-*`: rename it back to `furrowly.db` (and its `-wal`, `-shm`).

`--dry-run` verifies the backup and reports what it would do; it changes nothing.

Another process that had the index open (an old `furrowly mcp`, for example) keeps working on the previous file after a restore. Restart such processes.

## If the index is damaged

1. Do not run commands that write. Run `furrowly doctor --deep` and note the output.
2. Copy `furrowly.db` and any `-wal`, `-shm` files somewhere safe before trying anything.
3. If you have a backup: `furrowly backup verify <file>`, then `furrowly restore <file>`.
4. If you have none: move `furrowly.db`, `furrowly.db-wal` and `furrowly.db-shm` out of the data folder. Furrowly starts with an empty index, and you can re-index what you need. `sqlite3 furrowly.db ".recover"` can sometimes salvage rows from a damaged file into a new one; that is a manual step and Furrowly does not do it for you.

Back up regularly if the index matters to you; nothing creates backups automatically.
