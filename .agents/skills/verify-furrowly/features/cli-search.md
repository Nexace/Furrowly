# CLI search

`furrowly search "<query>" --mode local` runs BM25 full-text search over pages already stored in the local Furrowly index, returning human-readable text or structured JSON.

## Sub-features

- Local keyword hit in default text output
- Local keyword hit in `--json` output
- No-match query returning empty `results` in `--json` output

## How to get to it (user POV)

Run `furrowly search "some phrase" --mode local` to search saved pages offline without calling any external web search provider. Add `--json` when piping into scripts or agents.

## Driving it with scripts/verify.sh

After indexing the fixture page, run:

```sh
target/debug/furrowly --config "$CONFIG_FILE" search "${MARKER}" --mode local
target/debug/furrowly --config "$CONFIG_FILE" search "${MARKER}" --mode local --json
target/debug/furrowly --config "$CONFIG_FILE" search "furrowly-nonexistent-zxq99817263" --mode local --json
```

Assert exit code `0` on all three commands, the fixture URL appears in both hit outputs, and the no-match JSON `results` array has length `0`.

## Gotchas

- The default `--mode` is `hybrid`, which checks the local index plus any configured web provider. Always pass `--mode local` for deterministic offline checks.
- FTS5 tokenizes hyphenated words; using the exact marker phrase matches the indexed fixture page cleanly.
