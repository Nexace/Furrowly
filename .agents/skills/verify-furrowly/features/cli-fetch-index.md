# CLI fetch and indexing

`furrowly fetch <url>` fetches a web page, extracts readable Markdown/text/JSON, and stores it in the local SQLite FTS5 index unless `--no-index` is passed.

## Sub-features

- Local loopback fixture fetch and indexing (`--format md`)
- Public URL fetch with the SSRF guard active (`https://example.com --no-index --format md`)

## How to get to it (user POV)

Run `furrowly fetch https://example.com` from a shell to read a page as Markdown and automatically add it to your private index. Pass `--no-index` to inspect a page without storing it.

## Driving it with scripts/verify.sh

Start `scripts/fixture_server.py 0` (which prints `PORT=<port>`), then run:

```sh
# Verification scaffolding: FURROWLY_TEST_ALLOW_PRIVATE=1 (debug build only)
FURROWLY_TEST_ALLOW_PRIVATE=1 target/debug/furrowly --config "$CONFIG_FILE" \
  fetch "http://127.0.0.1:${FIXTURE_PORT}/fixture.html" --format md

# Real SSRF guard check (unsets FURROWLY_TEST_ALLOW_PRIVATE)
env -u FURROWLY_TEST_ALLOW_PRIVATE target/debug/furrowly --config "$CONFIG_FILE" \
  fetch "https://example.com" --no-index --format md
```

Assert exit code `0` and the unique marker phrase in stdout for the fixture fetch. For `https://example.com`, assert `Example Domain` on success, or record `SKIP` if the host has no network / DNS / TLS access, or if DNS resolves the host to an address the SSRF guard blocks (some sandboxes use 198.18.0.0/15).

## Gotchas

- `FURROWLY_TEST_ALLOW_PRIVATE=1` is compiled only under `#[cfg(debug_assertions)]` in `crates/furrowly-cli/src/main.rs` (`open_engine`). Running this check with a release binary will be blocked by the SSRF guard.
- Set `[crawl]\nper_host_delay_ms = 0` in the scratch config so repeat fetches against the fixture host do not sleep.
- Never mark the public fetch `PASS` when offline; report `SKIP` with the transcript path.
