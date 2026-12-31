# Furrowly verification feature map

Index of user-facing surfaces covered by the `verify-furrowly` skill.

## Baseline preconditions

- Linux host with Rust toolchain (`cargo`), `python3`, `curl`, and `bash`.
- Debug build of `furrowly-cli` (`target/debug/furrowly`). Debug is required for `FURROWLY_TEST_ALLOW_PRIVATE=1` loopback fixture fetching; release builds always enforce the SSRF guard.
- Isolated `FURROWLY_DATA_DIR`, `FURROWLY_CONFIG_DIR`, `HOME`, and `USERPROFILE` under a fresh scratch directory.
- No internet access required for core checks; public fetch (`https://example.com`) runs as a separate check and reports `SKIP` if unreachable.

## Driving conventions

- Run `.agents/skills/verify-furrowly/scripts/verify.sh` for the full pass.
- Pass `--config "$CONFIG_FILE"` to every `furrowly` command.
- Pick free loopback ports (`0`) for `fixture_server.py` and `furrowly api`.
- Record server PIDs and tear down only those PIDs; never kill by process name.
- Redact API bearer tokens before saving transcripts.

## Proof standards

- Every check writes its command, stdout, stderr, and exit code to a transcript file inside the evidence directory.
- `summary.txt` lists exactly one `PASS`, `FAIL`, or `SKIP` line per check.
- `version.txt` records the binary version and git revision.
- `SKIP` is used honestly for unreachable network checks and desktop apps on headless Linux; never mark an unrun check as `PASS`.

## Features

| Feature | File | Surface | Status on headless Linux |
| --- | --- | --- | --- |
| CLI fetch and indexing | [cli-fetch-index.md](cli-fetch-index.md) | `furrowly fetch` | Verified (loopback fixture); public URL `PASS` or `SKIP` |
| CLI local search | [cli-search.md](cli-search.md) | `furrowly search --mode local` | Verified |
| Local HTTP API | [http-api.md](http-api.md) | `furrowly api` (ping, auth, Tavily `/search`, Firecrawl `/v2/scrape`) | Verified |
| MCP stdio server | [mcp.md](mcp.md) | `furrowly mcp` (JSON-RPC over stdio) | Verified |
| Persistence, doctor, backup | [doctor-backup.md](doctor-backup.md) | `furrowly doctor`, `furrowly backup create|verify` | Verified |
| Desktop apps (`apps/macos`, `apps/desktop`) | — | SwiftUI (macOS), Tauri | Not runnable headless on Linux (`SKIP`) |
