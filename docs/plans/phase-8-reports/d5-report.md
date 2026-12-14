# D5 report: small deferred fixes

Branch `phase-8-d5`, cut from `phase-8` at fb28e1d. One commit per item. Linux x86_64, `CARGO_TARGET_DIR=/home/user/cargo-target CARGO_INCREMENTAL=0`, proxy variables unset through `scripts/noproxy.sh`, `furrowly-rerank` never built.

## Items

| # | Status | Commit | Tests |
|---|---|---|---|
| 1 | done | be9fd68 | docs only |
| 2 | done | 2969812 | comment and docs only |
| 3 | done | 158572c | `mcp_config::tests::dry_run_of_a_conflict_says_apply_would_refuse`, `codex_inline_table_forms_are_unmanaged` (both red first); uninstall `--self-test` gets three decoy cases (red first on the old `pgrep -f`) |
| 4 | partial (by design, see notes) | 69c111e | core `h5_budgeted::get_passage_compares_an_expected_content_hash` (new), `bad_ref_and_unsupported_options_are_documented_errors` (now asserts `NotFound` and the exact text); http `h5_contract::native_tools_golden_and_body_ceiling` (502 + `kind`); api `dispatch::tools_call_runs_allowlisted_tools_as_the_local_user` (`UPSTREAM` + `data.kind`); cli `mcp_h5` (`isError` + `structuredContent.kind`) |
| 5 | done | d511a56 | `observability::tests::record_async_writes_the_same_line_off_the_runtime_thread` (red first) |
| 6 | done (+8,064 B, under the 32 KB limit) | 4317ce6 | `quality::tests::signals_off_thread_matches_the_inline_scan_and_leaves_the_runtime_thread` (red first) |
| 7 | done | 6220838 | `backup::tests::a_crash_while_setting_a_failed_restore_aside_never_leaves_sidecars_without_a_main` (red first: crash at op 3 left `-wal` and `-shm` with no main) |
| 8 | done (core-level and `map` test, no process test) | d4604b0 | `backup::tests::a_first_restore_left_at_the_live_name_is_a_failure_not_a_refusal` (new), two existing tests now also assert `BackupError::Io` (red first); cli `ops_cmd::tests::only_a_refusal_maps_to_the_usage_exit_code` |
| 9 | done | 1382e7e | docs only |

## Notes per item

1. Checked in the code: only `furrowly api` spawns `force_exit_on_second_signal` (api_cmd.rs, exit 130). `furrowly serve` stops at the first signal; Tokio keeps the signal handlers installed, so later signals do nothing, and each wait of its drain is a 2 s `timeout` (`STOP_GRACE`). The `expired` sweep (`jobs/store.rs` `expire_jobs`) fails `queued` **and** `interrupted` jobs whose `created_at` is 7 days old, so the docs now say a clean stop does not use up recoveries but does not stop that clock. Both the job-state table and the troubleshooting line were fixed.
2. security.md Accepted risks has an R23 bullet in plain words. The comment in `tools.rs` (`call_tool_as`) and the test doc comment in `furrowly-http/tests/team.rs` no longer say a key "cannot probe"/"cannot learn"; both point to R23. No other "cannot probe" remains (`grep`).
3. - Dry run of a differing JSON entry prints "existing furrowly entry differs; --apply would refuse to overwrite it" with the current and proposed entries, not "(no changes)". Codex dry run of a differing managed block or of an unmanaged entry says the same instead of showing a diff that appends a second block. `--apply` behaviour and messages are unchanged.
   - Codex detection (`codex_defines_furrowly`) now tracks the current table header, so it catches `furrowly = {..}` / `"furrowly".x = ..` under `[mcp_servers]` and a top-level `furrowly` member of an inline `mcp_servers = { .. }` table, besides the old header and dotted forms. Comments are skipped; `furrowly2` and `furrowly` under another table are not matched. A brace inside a string value of the inline table can confuse the depth count; the error is on the safe side (refuse).
   - uninstall.sh: the core check is now "a process named exactly `furrowly` (`pgrep -x`) whose `ps -o args=` matches `(^|/)furrowly serve( |$)`". The self-test runs a copied `sleep` named `furrowly` with argv `…/furrowly serve` (must refuse), a `sleep` with argv `vim notes-on-furrowly serve` and a `furrowly` running `mcp` (must not refuse). Self-test run on Linux only; macOS `pgrep -x` matches the process name the same way but was not run.
   - docs/agent-setup.md and docs/upgrade-and-uninstall.md updated. Not done (not in the D5 list): the h6 note that uninstall rewrites client JSON with `json.dumps`.
4. Additive only, as the contracts require. New `ToolError::NotFound`, used for an unknown `get_passage` ref. Every surface keeps its frozen status/code and text and adds a machine-readable kind: native HTTP 502 `{"error": "no passage for ref …", "kind": "not_found"}`; MCP `isError` with the same text block plus `structuredContent: {"kind":"not_found"}`; RPC `UPSTREAM` with `data: {"kind":"not_found"}`. Remote callers get the text through `public_text_for` like `Failed`. **Not done: an actual HTTP 404.** That would change a frozen status (native-http.md "failed tool run → 502", mcp.md "`Failed` no passage for ref") and needs a ruling like R25; native-http.md says so. `get_passage` already returned `content_hash`; it now also takes an optional `content_hash` and, when given, adds `content_changed` (the passage is returned either way). mcp.md has a new "Response size" section: no global ceiling on a stdio result; each tool's clamped budgets bound it; `page_changes` multiplies its budget by `limit`; screenshots have no byte cap. Contract docs (mcp.md, native-http.md, rpc.md) name every addition as D5 additive.
5. `observability::record_async` runs the existing `record` on `spawn_blocking` and awaits it, so the line is identical (same function, same redaction), one caller's lines keep their order, and tests that read the log right after a search or scrape still see it. Used for the per-search line (`Engine::record_search_latency`, now async; 3 call sites) and also for the per-scrape line in `scrape.rs`, which had the same problem. A runtime that is shutting down may drop a line (best-effort log, documented in the doc comment). No bench: the `local_search` bench calls the store directly and never included the write; launch-checklist H8 row says so.
6. `quality::signals_off_thread(html)` moves the page into `spawn_blocking`, scans it and hands it back (no copy). Used in `Engine::parse_body` and the crawler; a `JoinError` maps to `EngineError::Join`. Size measured, see below.
7. `SetAside::make` moves the restored `-wal`/`-shm` first, then links or renames the main; a failure of the main step puts the sidecars back. `undo` is unchanged (main first, then sidecars). The op numbers in `a_restored_sidecar_that_cannot_be_moved_keeps_the_restored_pair_together` changed with the order (sidecars are now ops 3 and 4, was 4 and 5); the test still covers both sidecar failures with the same assertions. The fault harness's `crash_from(n)` orders the crash: the new test runs n = 1..8 for a first restore and for a file system without links. docs/backup-and-recovery.md step 4 and the crash note were updated, including moving a stray `furrowly.db-wal`/`-shm` with no `furrowly.db` aside first.
8. Both `left_in_place` returns go through `changed(..)`, which turns a `Refused` into `BackupError::Io` with the same message (`Io` and `Db` were already exit 1). The CLI output gains the `I/O error: ` prefix that `Io` errors print. A real `furrowly restore` process cannot be driven into this path without fault injection, so the exit code is tested at the `map` level (refusal → `UsageError` → 2, `Io` → 1) and the error kind at the core level. docs: exit-code paragraph says this case exits 1.
9. Part 2 of d3-report.md no longer claims an `id BETWEEN` bound on the first probe; the old `## Size` estimate now points to the measured figures of fix round 1.

## Size (Linux x86_64, `cargo build --release -p furrowly-cli`, copy, `strip`, `stat -c %s`)

- before item 6 (HEAD d511a56, items 1-5 in): 22,379,504 B
- after item 6 (4317ce6): 22,387,568 B, **+8,064 B** (limit was +32 KB, so item 6 was kept)
- final (1382e7e): 22,382,960 B
- phase-8 base for reference (from the ledger's D4 merge entry, not re-measured here): 22,334,192 B, so this branch is about +48,768 B. The 18,000,000 B gate is the macOS measurement (R27).

## Commands and results (final tree)

- `cargo clippy --workspace --exclude furrowly-rerank --all-targets --all-features -- -D warnings`: clean.
- `scripts/noproxy.sh cargo test -q -p furrowly-core --no-fail-fast`: 41 suites, 1850 passed, 2 failed, 4 ignored. The 2 failures are the known environment ones (`fetch_bytes_respects_cap_without_content_length`, `mixed_dns_answer_uses_only_public`).
- `scripts/noproxy.sh cargo test -q -p furrowly-http --no-fail-fast`: 13 suites, 284 passed.
- `scripts/noproxy.sh cargo test -q -p furrowly-api --all-features --no-fail-fast`: 7 suites, 109 passed.
- `scripts/noproxy.sh cargo test -q -p furrowly-cli --no-fail-fast`: 24 suites, 265 passed, 1 ignored.
- `bash scripts/macos/uninstall.sh --self-test`: ok (Linux).

## Formatting

No `cargo fmt` on whole crates. Several files were already not rustfmt-clean on the base (for example `tools.rs`, `mcp_h5.rs`, `ops_cmd.rs`); for those only the touched lines were formatted by hand and the rustfmt diff count was compared against the base. Files that were clean on the base (`mcp_config.rs`, `observability.rs`, `backup.rs`, `quality.rs`, `engine.rs`, `crawler.rs`, `scrape.rs`, `native.rs`, `mcp.rs`, api `dispatch.rs`) are still clean.

## Risks

- Item 4: clients only see "not found" if they read the new `kind`; the 404 status waits for a ruling.
- Item 5/6: each search, scrape and parsed HTML page now takes one blocking-pool hop (tens of microseconds). Not benchmarked.
- Item 3: the uninstall check now misses a core whose process name is not exactly `furrowly` (for example a renamed binary). Before it refused too often; now it can refuse too rarely in that case.
