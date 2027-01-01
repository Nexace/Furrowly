---
name: verify-furrowly
description: Build Furrowly and verify its CLI (`furrowly`), local HTTP API (`furrowly api` Tavily/Firecrawl-compatible routes), MCP stdio server (`furrowly mcp`), and doctor/backup flows end to end with isolated scratch dirs and saved evidence. Run before calling any code change done. Desktop apps (macOS SwiftUI in `apps/macos`, Tauri in `apps/desktop`) require a display/OS and are marked SKIP on headless Linux.
---

# verify-furrowly

End-to-end verification skill for Furrowly on this repository. It runs isolated against a scratch directory and ephemeral loopback ports so two runs can execute side by side without touching the user's real index, config, or secrets.

Run the full suite with:

```sh
.agents/skills/verify-furrowly/scripts/verify.sh
```

## Launch

- **Build (debug, not release):** `cargo build -p furrowly-cli`. Debug is required because the local loopback fixture fetch uses the debug-only hook `FURROWLY_TEST_ALLOW_PRIVATE=1` in `crates/furrowly-cli/src/main.rs` (`open_engine`). Release builds always keep the SSRF guard active and cannot fetch `127.0.0.1` fixtures.
- **Isolation:** Create a scratch dir (`mktemp -d`) with `data/`, `cfg/`, and `home/` subdirectories and export:
  - `FURROWLY_DATA_DIR="$SCRATCH/data"`
  - `FURROWLY_CONFIG_DIR="$SCRATCH/cfg"`
  - `HOME="$SCRATCH/home"` and `USERPROFILE="$SCRATCH/home"`
  - Unset `FURROWLY_API_TOKEN`, `FURROWLY_LLM_API_KEY`, `FURROWLY_RAINDROP_TOKEN`, `FURROWLY_GITHUB_TOKEN`, `XDG_CONFIG_HOME`, `APPDATA`, `LOCALAPPDATA`.
  - Pass `--config "$SCRATCH/furrowly.toml"` with `[crawl]\nper_host_delay_ms = 0` so local fixture fetches do not wait on per-host crawl delays.
- **Verification scaffolding (explicit):** Export `FURROWLY_TEST_ALLOW_PRIVATE=1` only when fetching the loopback fixture server. The public fetch check (`https://example.com`) explicitly unsets `FURROWLY_TEST_ALLOW_PRIVATE` so the real SSRF guard stays active.
- **Fixture server:** Launch `.agents/skills/verify-furrowly/scripts/fixture_server.py 0` in the background, read `PORT=<port>` from stdout, and record `FIXTURE_PID`.
- **HTTP API server:** Pick a free loopback port, read the token via `furrowly --config "$CONFIG_FILE" api token`, start `furrowly --config "$CONFIG_FILE" api --port "$API_PORT"`, record `API_PID`, and poll `GET http://127.0.0.1:$API_PORT/api/v1/ping` until ready.
- **Parallel safety:** Two runs can execute side by side because each creates its own `mktemp -d` scratch dir, binds free ephemeral ports (`0`), and writes to a timestamp+PID evidence dir.

## Doctor

Read-only baseline checks against the isolated directories before indexing:

```sh
target/debug/furrowly --version
target/debug/furrowly --config "$CONFIG_FILE" doctor
```

On an empty isolated data dir before the first fetch, `doctor` exits `3` with `there is no index at <FURROWLY_DATA_DIR>/furrowly.db`, which confirms the isolated directory is in use. After fetching and indexing the fixture page, run `doctor` again to confirm the index is healthy (`exit 0`).

## Drive

See [features/README.md](features/README.md) for the full feature map, preconditions, and proof standards.

1. **CLI fetch + index** ([features/cli-fetch-index.md](features/cli-fetch-index.md)): fetch the local fixture URL (`FURROWLY_TEST_ALLOW_PRIVATE=1`) and verify the unique marker phrase is returned and indexed. Also attempt `fetch https://example.com --no-index --format md` with `FURROWLY_TEST_ALLOW_PRIVATE` unset; report `SKIP` (never `PASS`) if there is no network.
2. **CLI search** ([features/cli-search.md](features/cli-search.md)): search `--mode local` (plain text and `--json`) for the marker phrase and assert the fixture URL is present; search a nonsense string with `--mode local --json` and assert an empty `results` array.
3. **Local HTTP API** ([features/http-api.md](features/http-api.md)): check `GET /api/v1/ping`, reject unauthenticated `POST /search` with `401`, check Tavily-compatible `POST /search` with `Authorization: Bearer <token>`, and check Firecrawl-compatible `POST /v2/scrape` with `Authorization: Bearer <token>`.
4. **MCP stdio server** ([features/mcp.md](features/mcp.md)): speak newline-delimited JSON-RPC to `furrowly mcp` (`initialize`, `notifications/initialized`, `tools/list` asserting 37 tools, and `tools/call` `search_local_index` returning the fixture URL).
5. **Persistence, doctor, backup** ([features/doctor-backup.md](features/doctor-backup.md)): confirm a fresh `furrowly search` process still finds the fixture URL, `furrowly doctor` exits `0`, and `furrowly backup create` + `backup verify` pass.
6. **Desktop apps (not run on Linux):** `apps/macos` (SwiftUI) and `apps/desktop` (Tauri) require a display/target OS and are always reported as `SKIP` on headless Linux. Do not fabricate screenshots or claim them verified here.

## Evidence

By default, evidence is written outside the repo so the working tree stays clean:

- Default path: `${TMPDIR:-/tmp}/furrowly-verify-evidence/<UTC timestamp>-<pid>`
- Override: `VERIFY_EVIDENCE_DIR=/path/to/dir .agents/skills/verify-furrowly/scripts/verify.sh`

Contents:

- `summary.txt`: one `PASS` / `FAIL` / `SKIP` line per check
- `version.txt`: binary path, `furrowly --version`, git revision, branch, dirty file count, UTC timestamp, isolated env dirs, PIDs, and ports
- `00-build.txt`, `01-doctor-initial.txt`, `02-cli-fetch-fixture.txt`, `02b-cli-fetch-public.txt`, `03-cli-search.txt`, `04-http-api.txt`, `05-mcp.txt`, `06-persistence-doctor-backup.txt`, `fixture-server.log`

Bearer tokens are redacted in `04-http-api.txt`. Evidence always survives cleanup.

## Cleanup

Stop only the PIDs recorded during Launch (`API_PID` and `FIXTURE_PID`) with `SIGTERM`, escalating to `SIGKILL` only if still alive after 3 seconds. Never kill by process name. Remove `$SCRATCH` after processes exit, and leave `$EVIDENCE_DIR` intact. `verify.sh` enforces this via `trap cleanup EXIT INT TERM`.

## Helpers

- [scripts/verify.sh](scripts/verify.sh): executable end-to-end runner (build, doctor, fixture server, all checks, evidence capture, cleanup). Supports `VERIFY_SKIP_BUILD=1`, `VERIFY_EVIDENCE_DIR`, `VERIFY_MARKER`, and `VERIFY_PUBLIC_URL`.
- [scripts/fixture_server.py](scripts/fixture_server.py): zero-dependency Python 3 loopback HTTP server serving `/`, `/fixture.html`, `/robots.txt`, and `/health` with the deterministic marker phrase. Prints `PORT=<port>` once ready.

## Linux release minimum

Prebuilt Linux packages require glibc 2.39 or newer (Ubuntu 24.04+, Debian 13+). The CLI verification above builds from source on the local machine. To check the release workflow runners, run `python3 scripts/check-linux-runners.py`.
