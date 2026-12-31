# Persistence, doctor, and backup

Verifies that indexed documents persist across separate CLI invocations, that read-only health checks report a healthy index, and that snapshot backups can be created and verified.

## Sub-features

- Cross-process search persistence (`furrowly search --mode local` in a new process)
- Initial and post-index read-only health checks (`furrowly doctor`)
- Consistent snapshot backup and manifest verification (`furrowly backup create` and `furrowly backup verify`)

## How to get to it (user POV)

Run `furrowly doctor` to inspect index health without modifying it, `furrowly backup create <file>` to snapshot the index alongside `<file>.manifest.json`, and `furrowly backup verify <file>` to check the snapshot's checksum, schema version, and SQLite `quick_check`.

## Driving it with scripts/verify.sh

After stopping `furrowly api` and closing the MCP server, run:

```sh
target/debug/furrowly --config "$CONFIG_FILE" search "${MARKER}" --mode local
target/debug/furrowly --config "$CONFIG_FILE" doctor
target/debug/furrowly --config "$CONFIG_FILE" backup create "${SCRATCH}/furrowly-backup.db"
target/debug/furrowly --config "$CONFIG_FILE" backup verify "${SCRATCH}/furrowly-backup.db"
```

Assert the persistence search returns the fixture URL, `doctor` exits `0`, and both backup commands exit `0`.

## Gotchas

- `furrowly doctor` exit codes are `0` (all OK), `1` (degraded), `2` (failed), and `3` (could not run). On a brand-new empty isolated data dir before the first fetch, `doctor` exits `3` with `there is no index at <FURROWLY_DATA_DIR>/furrowly.db`, confirming isolation.
- `furrowly backup create` never overwrites an existing file; write backups into the unique scratch dir.
