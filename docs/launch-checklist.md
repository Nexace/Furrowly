# Launch checklist (Phase 8, non-UI)

Status values: PASS, PARTIAL, FAIL, NOT RUN. A row says PASS only when a measurement or test in the evidence column shows it; "PASS with documented ignores" is a PASS whose exceptions are named in the evidence. PARTIAL means some of the check was measured and passed, but not all of it: the evidence column says what was measured and the risk column names what is NOT RUN or not done. PARTIAL is never a PASS. Base commit: 229cb66 (`phase-7`); Phase 8 branch: `phase-8`. Owner of every row: the Phase 8 coordinator until the user takes over. No waivers for data loss, critical or important security findings, broken core search or install, or an invalid licence.

UI-only checks are out of scope for this phase (the user rebuilds the UI separately) and are listed as NOT RUN.

| Gate | Check | Status | Evidence | Risk / note |
| --- | --- | --- | --- | --- |
| H1 | Scrape status, retries, cache-first, provider breaker: fixture tests | PASS | 2c15617, Linux x86_64 (4-core cloud container, root, proxy env unset by `scripts/noproxy.sh`, `furrowly-rerank` excluded), `CARGO_TARGET_DIR=/home/user/cargo-target CARGO_INCREMENTAL=0 scripts/noproxy.sh cargo test -p <crate> --no-fail-fast <targets>`: furrowly-core `--test scrape_reliability` 28/28 (static, multilingual, short page, PDF/Office, JS shell not stored, soft-404/login wall, invalid page never overwrites good copy, fresh copy without a request, 304 restamp, 429 seconds and HTTP-date, Retry-After past deadline, 403 one request, transient-only 5xx retry, attempt cap, malformed, truncated, huge, timeout with/without stale copy, cancellation, redirects/loops, duplicate links, concurrent scrapes, opt-in stale fallback); `--test scrape` 22/22; `--test deadline` 7/7 (`budget_exhausted` counted); lib `status::tests` 4/4 (every status name and retry default), `provider::tests` 21/21 (breaker opens after 3 failures, half-open probe closes/reopens/expires/is shared, 429 seconds and HTTP-date cooldown, auth failure latches, empty result is not a failure, chain fallback) | Deterministic fixtures only. Example D with a real browser render NOT RUN (no browser here); live acceptance is the next row |
| H1 | Live acceptance: 300 URLs, usable-content success >= 95% of accessible pages | NOT RUN | | Needs the user's approval to fetch |
| H2 | Stale-vector, deleted-document and filter violations: zero in deterministic tests | PASS | 2c15617, Linux x86_64 (4-core cloud container, root, proxy env unset by `scripts/noproxy.sh`, `furrowly-rerank` excluded), `CARGO_TARGET_DIR=/home/user/cargo-target CARGO_INCREMENTAL=0 scripts/noproxy.sh cargo test -p <crate> --no-fail-fast <targets>`: furrowly-core `--test semantic` 57/57 (incl. `a_changed_page_never_returns_old_vectors_and_keyword_search_keeps_serving_it`, `vectors_of_an_unknown_generation_are_pending_until_re_embedded`, `a_selective_domain_filter_returns_every_eligible_vector_hit`, `date_filter_applies_to_vector_hits`, `blocked_domain_not_reintroduced_by_vectors`, `a_deleted_failed_document_is_not_counted`); lib `semantic::codec` (`a_content_update_drops_the_vectors_in_the_same_transaction`, `vectors_of_another_generation_never_rank_and_are_pending`, `a_filtered_scan_equals_brute_force_over_the_eligible_documents`, `a_capped_eligible_set_gives_the_same_result`), `store::tests::deleting_a_document_removes_every_derived_row` (passages, vectors, links, snapshots), `graph::tests::deleting_document_cascades_links`, `local::tests::hits_for_docs_*` (3); `--test filters_engine` 7/7; `--test engine_phase2` 22/22 (`forget_*`); `--test upgrade` 12/12 (`v8_vectors_survive_as_stale`); 0 violations | Fake embedding model in tests; real-model runs, latency and scale are separate rows |
| H2 | 10K keyword p95 <= 30 ms, semantic p95 <= 50 ms (warm) | NOT RUN | | |
| H2 | 100K scale run | NOT RUN | | Needs the user's approval; 1M skipped unless asked |
| H3 | Threat model in docs/security.md with a regression test per boundary | PARTIAL | 2c15617, Linux x86_64 (4-core cloud container, root, proxy env unset by `scripts/noproxy.sh`, `furrowly-rerank` excluded), `CARGO_TARGET_DIR=/home/user/cargo-target CARGO_INCREMENTAL=0 scripts/noproxy.sh cargo test -p <crate> --no-fail-fast <targets>`: every regression test named in the docs/security.md threat table (13 boundaries) was run; all passed except one not run (below). Targets: furrowly-core lib 1118 passed (1 ignored: real desktop notification) plus browser 24/24, fetch 50/51, proxy 20/21, outbound_policy 7/7 (1 ignored), research 15/15, models 8/8, backup 13/13, jobs 41/41, monitors 24/24, fault_matrix 9/9, pack_engine 12/12, team_store 24/24, exclusions 14/14; furrowly-http guard 18/18, team 53/53, extension 26/26, native 6/6, firecrawl 20/20, tavily 21/21; furrowly-api `--features server` transport 7/7, session 13/13; furrowly-cli worker 18/18, office_worker 2/2, mcp 19/19, mcp_phase2 9/9, cli_redaction 2/2; `extensions/browser`: `node --test test/filter.test.js` 3/3 (Node 22) | NOT RUN: furrowly-rerank `tests/worker.rs::checksum_mismatch_exits_3` (Model installers; crate not built here, R17). The two environmental failures (fetch, proxy) are not threat-table tests. macOS/Windows NOT RUN |
| H3 | URL policy: private, link-local, metadata, rebinding, redirect cases | PASS with documented ignores | 2c15617, Linux x86_64 (4-core cloud container, root, proxy env unset by `scripts/noproxy.sh`, `furrowly-rerank` excluded), `CARGO_TARGET_DIR=/home/user/cargo-target CARGO_INCREMENTAL=0 scripts/noproxy.sh cargo test -p <crate> --no-fail-fast <targets>` (furrowly-core lib, fetch, proxy, outbound_policy, browser, exclusions): private and link-local `fetch::tests::blocked_ranges` (10.1.2.3, 192.168.1.1, 169.254.169.254, fe80::1, IPv4-mapped), `blocks_loopback_by_default`, `blocks_localhost_name_by_default`, `blocks_obfuscated_ipv4_literals`, proxy `blocked_address_classes_refused`, `ipv4_mapped_ipv6_refused`; metadata `blocks_redirect_to_metadata_ip`, `connect_to_metadata_ip_refused`; rebinding `rebinding_to_a_private_address_is_refused_at_the_next_connect`, `blocks_hostname_resolving_to_loopback`, proxy `rebinding_hostname_blocked_at_connect`, browser `rebinding_hostname_blocked`; redirect `redirects_to_forbidden_targets_are_refused_at_every_hop`, `refuses_redirect_to_non_http_scheme`, `refuses_redirect_carrying_credentials`, `stops_after_max_redirects`, browser `redirect_into_loopback_blocked`, `forbidden_url_forms_are_refused_before_any_connection`, SearXNG redirect tests (6); mixed DNS on the fetcher `mixed_dns_answer_is_fetched_from_the_allowed_address` | Documented ignores: `outbound_policy` `raw_client_refuses_a_literal_private_first_url` is `#[ignore]` (known gap: `Fetcher::client()` users skip the literal-IP first-URL check, see docs/security.md); proxy `mixed_dns_answer_uses_only_public` FAILS here (needs IPv6 loopback, absent; also fails on the base), so mixed DNS through the browser proxy is NOT RUN. macOS/Windows NOT RUN |
| H3 | `cargo audit` / `cargo deny` clean | PASS with documented ignores | cargo deny check: all four sections ok; cargo audit: 0 vulnerabilities, 6 unmaintained-crate warnings (see ledger) | CI audit job has not run on GitHub; OS credential store not built |
| H3 | OS credential store | NOT RUN | | No crate added (ruling R6) |
| H4 | Backup, restore, doctor, fault matrix, upgrade from every schema | PARTIAL | Final tree 2c15617, Linux x86_64 (4-core cloud container, root, `scripts/noproxy.sh cargo test -p <crate> --no-fail-fast <targets>`, `furrowly-rerank` excluded): furrowly-core `backup` 13/13, `doctor` 22/22, `fault_matrix` 9/9, `upgrade` 12/12, `durability` 1/1, `migration_progress` 2/2 (macOS: `a_second_opener_during_a_long_step_is_told_the_index_is_being_upgraded` passed 6 of 6 runs on the dev Mac, M5; it failed on every macos-latest CI run until afe4144 made the first opener hold the lock until the second returns, and passed on macos-latest CI run 49498919893 and 49498918000 after; cause on the runner not measured, see the commit message), `jobs` 41/41, `dataset` 15/15, `monitors` 24/24, lib 1118 passed (1 ignored); furrowly-http `firecrawl_jobs` 19/19 (`recovery_states_are_visible_in_the_status_body`); furrowly-cli `cli_dataset` 9/9 (`jobs_status_shows_recovery_states`). Whole workspace on 2c15617 (coordinator): clippy `-D warnings` clean; 2613 passed, 2 failed (environmental), 6 ignored. Earlier (h4r fix round 1): the crawl-resume test passed 5 of 5 runs. New: 60-page crawl stopped midway at the commit step (leases left `running`) resumes, pages done before the stop are not fetched or rewritten, 61 documents, no duplicates; canonical-URL dedup (`/a`, `/a#x`, `/a?utm_source=x` one document) and two URLs with identical text stay two documents; a dataset's stop reason survives recovery and the final state; a clean stop pauses a job as `interrupted` without counting a recovery (a batch stopped cleanly 5 times completes with 0 recoveries); a job found `running` at start 4 times fails with `interrupted: exceeded 3 recoveries` (kept stop reason in parentheses), visible in CLI `jobs status`, `--json` and the Firecrawl status `furrowly` object; a monitor check killed mid-fetch is redone once after a restart and `fail_count` survives. Plan wording "cancelled/retry/failed states" is read as: job states queued/running/interrupted/completed/failed/cancelled, retry = per-page retry with backoff plus automatic resume of `interrupted` jobs (no user action retries a failed job). Row still PARTIAL: see gaps |  Gaps: the 60-page crawl stop is in-process (step hook), not a SIGKILL of a child (the SIGKILL job test is a 2-item batch); no 500-page run; monitors have no attempt cap (retry with backoff, error event at 3 failures, by design); clean stop tested in-process (runner shutdown token), not by signalling a `furrowly serve` process; Linux disk-full path, power loss, 500 MB fixture, Windows/macOS NOT RUN; the read-only directory checks (`fault_matrix.rs` `a_read_only_directory_is_a_clear_error_and_leaves_the_index_alone`, `doctor.rs` `a_read_only_file_is_checked_and_a_read_only_directory_is_reported`) are NOT RUN on Linux as root: they print `SKIPPED (root)` and return, so `fault_matrix` 9/9 and `doctor` 22/22 count those tests as passed without running them (NOT RUN parts) |
| H5 | Contracts frozen and versioned; old-client fixtures pass | PARTIAL | docs/contracts/{mcp,firecrawl,tavily,native-http,rpc}.md v1 frozen 2026-12-11; final tree 2c15617, Linux x86_64 (cloud container, `scripts/noproxy.sh cargo test`, rerank excluded): furrowly-core `h5_budgeted` 11/11, `deadline` 7/7, lib `tools::` 38/38; furrowly-http `h5_contract` 4/4, `firecrawl` 20/20, `firecrawl_v1` 11/11, `firecrawl_jobs` 19/19, `tavily` 21/21; furrowly-api `--features server` `contract` 11/11, `dispatch` 35/35; furrowly-cli `mcp_h5` 1/1, `mcp` 19/19; whole workspace (coordinator): clippy clean, 2613 passed, 2 failed (environmental) | Budgeted retrieval additive only (search_passages refs/byte budget/cursor/dedupe + get_passage). Live web_search results carry no passage refs/hash (documented). Covered: RPC old-client fixtures, golden asserts for MCP/Firecrawl/Tavily, cursor paging and bad-cursor tests. End-to-end deadline (D2, Linux x86_64, 2026-12-14): optional `deadline_ms` on MCP/native `research`/`web_search`/`search_passages`, end-to-end Firecrawl scrape `timeout` (v1 behaviour change, ruling R25: a late page now gets 408, as in upstream Firecrawl, also under the 60 s default), Tavily `/search` `timeout` (new; numbers clamped to 1-60, non-numbers ignored, never refused) and `/extract` batch deadline; slow-mock tests (3 s delay vs 0.1 s/0.5 s/1 s deadline) pass (counts above; elapsed < deadline + 1 s, `budget_exhausted` notice); crawl/batch/extract jobs unchanged. NOT done: stdio cancel test, local-socket MCP test, MCP old-client fixture sets. Assistant-integration setup docs written (docs/agent-setup.md; formats compared with official docs 2026-12-14, entries checked against `mcp_config.rs`); live verification against Codex/Claude Code/OpenCode/Cursor NOT RUN (no clients installed here); OpenCode writer shape differs from current docs |
| H5 | Official SDK matrix (pinned versions) | PARTIAL | Linux x86_64, 2026-12-14, fix e98c013 + follow-up (phase-8-sdk tip), debug build vs local fixture + stub SearXNG: firecrawl-js 4.60.0, @tavily/core 1.1.0, firecrawl-py 4.62.0, tavily-python 0.8.5; 31 calls: 24 PASS, 7 UNSUPPORTED (documented: Firecrawl search, Tavily crawl/map), 0 FAIL; cancel cells assert status `cancelled` afterwards; one FAIL found and fixed (v1 crawl status `expiresAt`, regression test). Details docs/compat-matrix.md, `scripts/sdk-matrix/run.sh`. The harness last ran at 5e1552c; it was not re-run after D2 (R25: a late Firecrawl scrape now gets 408) or D5, so the matrix does not cover the current scrape route | One fixture, loopback only; macOS and Windows NOT RUN; auth/TLS/error paths, non-markdown formats, other SDK versions NOT RUN; full compatibility is not claimed |
| H5 | Token-savings agent evaluation (with/without cache, parity required) | NOT RUN | | Approved 2026-12-16. Harness `scripts/token-eval/` built and self-tested (fixture site, scripted model; no paid call). Real run needs the Mac and a model key; estimate $7.42 on Opus 5.5, $3.71 on Sonnet 5.5. No token-savings claim made |
| H6 | Binary size <= 18,000,000 B | PASS | 17,245,776 B stripped, macOS 27.2.1 arm64 (the user's Mac), final tree afe4144 (its only change over 776c31a is a test file), 2026-12-15: `cargo build --release -p furrowly-cli`, copy `release/furrowly`, `strip` the copy, `stat -f %z`; 754,224 B under the cap. The unstripped build output is 25,022,016 B. Earlier single stat on a pre-commit tree: 16,881,056 B (+364,720 B since). Informational (R27: the gate is the macOS arm64 build): Linux x86_64 final tree 2c15617, same steps with `stat -c %s`: 22,456,560 B (history in docs/benchmarks/phase-8.md) | One build, one `stat`; Windows NOT RUN |
| H6 | Release-profile RSS <= 30 MB gate / 20 MB stretch | PARTIAL | 10-min smoke, 1 run, macOS arm64 only: first idle 14,448 KiB, idle-leg median 19,160 KiB, max 21,648 KiB (22.2 MB); 20 of 114 idle-leg samples above 20 MiB; csv docs/benchmarks/h6-smoke-2026-12-11.csv | 30 MB met on this smoke only, not a gate result (needs >= 3 runs, release profiles on all OSes, final tree). 20 MB stretch NOT MET on the maximum. Worker, model, browser and combined memory NOT RUN |
| H6 | Models: install, checksum and worker tests with the real models | PASS | 2026-12-15, macOS 27.2.1 arm64, Apple M5, 16 GB, tree afe4144: `furrowly models install minilm-l6-int8 --yes` and `... minilm-l6-embed-int8 --yes` (release build; each downloaded, SHA-256 verified and installed; `furrowly models list` shows both installed, 23.9 MB and 23.5 MB). `FURROWLY_TEST_MODEL_DIR` and `FURROWLY_TEST_EMBED_MODEL_DIR` set to the installed directories, `cargo test -p furrowly-rerank --no-fail-fast`: lib 8/8 (`real_model_matches_the_pinned_manifest`, `real_embed_model_matches_the_pinned_manifest`), `limits` 1/1 (`real_worker_scores_64_docs_under_limits`), `worker` 29/29 (including `checksum_mismatch_exits_3`, `unpinned_model_directory_exits_3`, both peak-RSS tests, both idle/shutdown exits). Without the variables these tests skip and count as passed, so they had not run before this row | One machine, one run; macOS only (Linux and Windows model runs NOT RUN) |
| H6 | Model memory: worker peak RSS <= 500 MB | PASS | 2026-12-15, macOS arm64, Apple M5, release test profile (`cargo test --release -p furrowly-rerank --test worker peak_rss -- --nocapture`), 3 runs, worker reply to `Stats` after one request of 64 documents/texts of 4,000 characters (the stress case): reranker peak 370,262,016 / 371,408,896 / 370,573,312 B, model load 81 / 76 / 67 ms; embedder peak 371,490,816 / 370,917,376 / 370,704,384 B, model load 91 / 115 / 93 ms | Peak of the stress request, not a typical query. Core, worker and model are not summed; combined and browser memory NOT RUN |
| H6 | Idle memory with the reranker on (`scripts/eval.sh idle`) | PARTIAL | 2026-12-15, macOS arm64, release build afe4144, real reranker, 3 runs: core RSS (rerank off, 5 s) 9,680 / 14,896 / 14,656 KiB; worker running 15,456 / 15,328 / 15,456 KiB; after `idle_unload_secs` + 5 s the worker was gone in all 3 runs; post-unload core RSS 15,488 / 9,456 / 15,488 KiB. Criterion post-unload <= rerank-off + 5,120 KiB: run 1 FAIL (15,488 vs 14,800), runs 2 and 3 PASS | The rerank-off baseline varies by 5 MiB between runs (9.5 to 14.5 MB at the same 5 s mark), which is larger than the criterion's margin, so 2 of 3 is a noise-limited result, not a pass of the gate |
| H6 | Real-model hybrid latency smoke (`engine_semantic_latency`) | PARTIAL | 2026-12-15, macOS arm64, release example on afe4144, real embedding model through the real worker, synthetic corpus (2,000 generated 130-word documents, 100 generated queries; not the NQ benchmark corpus): all 2,000 embedded in 11.3 s; semantic on p50 3.64 ms, p95 3.98 ms, 0 queries with a notice; keyword only p50 0.83 ms, p95 1.02 ms (larger of two runs) | Smoke only: 2,000 synthetic documents, not the 10K gate (semantic p95 <= 50 ms warm). The 10K run needs the NQ dataset (a download not covered by the model approval): NOT RUN. Relevance with real models NOT RUN |
| H6 | 24 h soak | NOT RUN | | The user chose a shorter run (4 to 8 h) instead; recorded in the next row |
| H6 | Short soak (4 to 8 h, duration recorded) | NOT RUN | 10-min smoke only (see RSS row). `scripts/h6_measure.py soak` exists but does not yet cover the planned mixed workload (fixture crawls are refused in release; no monitor/dataset, provider-failure, browser or model legs) | Mac must stay awake and plugged in; runs last, alone |
| H6 | UI cold start, keystroke latency, scroll, Tauri memory | NOT RUN | | UI is out of scope |
| H7 | Clean install, upgrade, uninstall on macOS (this Mac only) | NOT RUN | Docs written: docs/install.md, docs/upgrade-and-uninstall.md; commands, flags and paths cross-checked against `main.rs`, `ops_cmd.rs`, `uninstall.sh` (no run) | Full clean-machine install, upgrade and rollback NOT RUN; Windows and Linux NOT RUN, no steps invented (need CI or hardware) |
| H7 | Uninstall script, release-archive script, `furrowly mcp config` (temp HOME) | PARTIAL | macOS temp-HOME runs by the implementer before review (not checkable from the repo); after the review fixes, script self-tests and `furrowly-cli` unit tests passed on Linux only | macOS re-run after the fixes, `codesign` and the stripped binary NOT RUN; unsigned and not notarized; Gatekeeper steps in docs/install.md |
| H7 | Onboarding screens, three-click flow, accessibility of screens | NOT RUN | | UI is out of scope |
| H8 | `furrowly doctor`: human and JSON output, exit codes, offline | PARTIAL | Final tree 2c15617, Linux x86_64 (cloud container, root, `scripts/noproxy.sh cargo test`): furrowly-core `doctor` 22/22 (`the_json_shape_is_stable`, `offline_checks_are_untested_without_affecting_status`, `budget_probe_and_breaker_are_degraded`; `a_read_only_file_is_checked_and_a_read_only_directory_is_reported` prints `SKIPPED (root)`: NOT RUN); furrowly-cli `cli_ops` 14/14 (`doctor_exit_codes_degraded_failed_and_could_not_run`, `doctor_on_a_healthy_index_exits_0_in_text_and_json`, `doctor_offline_untested_and_redacted`, network-probe tests), bin unit tests 57 passed (1 ignored: real login-service install), `acceptance_phase7` 8/8 incl. `team_listener_end_to_end`. RSS NOT RUN | Live-core socket diagnostics exchange NOT RUN as an integration test (DTO + breaker-state units tested). `team_listener_end_to_end` (cli acceptance_phase7) fails with a connection reset when the sandbox proxy variables are set; the ledger attributes this to the proxy environment, and the test is run through `scripts/noproxy.sh`. The excluded-domain log rule is done (merged in h8f): an excluded host is logged as `<refused>` (`scrape.rs`) |
| H8 | Log redaction tests, counters, local diagnostics export | PARTIAL | Final tree 2c15617, Linux x86_64 (cloud container, `scripts/noproxy.sh cargo test`): furrowly-core lib `observability::tests` 6/6 (`redaction`, `redaction_bypasses_are_closed`, `rotation`, `counters_and_ids`, `aggregate`, `record_async_writes_the_same_line_off_the_runtime_thread`), `deadline` `a_scrape_dropped_by_its_deadline_is_counted_as_budget_exhausted`; furrowly-cli `cli_ops` `doctor_export_redacted_and_no_overwrite`, `doctor_export_redacts_secrets_already_in_the_log`, `cli_redaction` 2/2. Covers redaction by key substring, any-case URLs, Authorization rest-of-line, rotation, counters, export 0600 with no overwrite | NOT DONE: request/job correlation IDs (log lines carry a per-event `event_id` only). Not recorded (shown as null / not measured): retries and queue depth in log-sourced counters, model loads/unloads everywhere. Counters cover `Engine::scrape_with` only; no `local_search` bench was run for the new per-search log write (since D5 that write, and the scrape one, run on the blocking pool and are awaited, so they no longer block the async runtime thread; the `local_search` bench calls the store directly and does not include the write). Release size: Linux only (H6 row) |
| H9 | Benchmark suite and methods frozen before running | NOT RUN | | |
| H9 | Firecrawl Local comparison | NOT RUN | | Needs Docker; the user's approval |
| H9 | Beta cohort | NOT RUN | | Needs the user to recruit |

---

## Release-candidate acceptance checklist

This is the release-candidate manual checklist carried over from Phase 7; the Phase 8 table above is the current non-UI status.

Record the version, machine, architecture, and any differences in Notes. Set each Result to Pass, Fail, or Not run. Log every failure below as a fix or known issue. Do not record tokens or API keys.

Install paths have not yet been tested on clean machines, and the release pipeline has not been run on a real tag. Windows and Linux desktop bundles are planned, not present in this branch; test the release artifacts actually available. See [install](install.md) and [known issues](known-issues.md).

### Maintainer pre-flight

| Check / command | Expected result | Result | Notes |
| --- | --- | --- | --- |
| Push a `v*` tag on main history; inspect the release workflow run. | Run produces a draft GitHub Release; a manual run produces only a workflow artifact. | Not run | |
| Inspect draft release assets. | Per-OS artifacts, `SHA256SUMS`, `LICENSE-MIT`, `LICENSE-APACHE`, `NOTICE`, `THIRD_PARTY_LICENSES.md`, `ONNXRUNTIME-LICENSE`, and `ONNXRUNTIME-THIRD-PARTY-NOTICES.txt` are present where applicable. | Not run | |
| Download all assets alongside `SHA256SUMS`; run the checksum command below. | All listed files pass their checksum checks. | Not run | |

```sh
shasum -a 256 -c SHA256SUMS
```

The ONNX Runtime licence files ship in the DMG, zip, tarball, deb and AUR package (the Tauri bundles need the change in the desktop-bundles note). Treat a missing required file as a failure. Checksums from the same release page detect corruption, not who built the files. See [macOS signing](release/macos-signing.md).

### Platform checks

Use a clean machine and the draft artifact. Replace `<version>` with the release version. Run commands in backticks as terminal commands. Use `--help` on monitor and dataset subcommands for their required arguments; the available source text does not specify a full invocation. For the MCP check, connect an MCP client using `furrowly mcp` and attempt a handshake; record its response. For uninstall, record the actual removal method and remaining data without deleting user data just to make the test pass.

For model notices, before installing models, enable `[semantic] enabled = true` and `[rerank] enabled = true` in `furrowly.toml`, then search. The documented missing-model messages are:

```text
notice: semantic search unavailable (embedding model not installed; run: furrowly models install minilm-l6-embed-int8); keyword results only
Reranker enabled but model not installed; run: furrowly models install minilm-l6-int8
```

Install each model, accepting the download prompt, and check `furrowly models list`. Models are optional; macOS Intel cannot run the Apple Silicon-only worker. Restore settings after the test.

#### macOS 14 or 15

| Check / command | Expected result | Result | Notes |
| --- | --- | --- | --- |
| Open `Furrowly-<version>-macos-universal.dmg`; drag Furrowly to Applications. | App installs from the verified DMG. | Not run | |
| Open Furrowly, then use System Settings > Privacy & Security > Open Anyway if blocked. | App opens after the first-run override for an ad-hoc build. | Not run | |
| `furrowly --version` | Version is displayed; compare with the candidate. | Not run | |
| `furrowly status` | Index counts and storage use appear. | Not run | |
| Configure a provider under `[[providers]]` in `furrowly.toml` (searxng, tavily or brave), or use local-only search. | Provider is configured, or a fresh default search shows `notice: No search provider configured; showing local results.` and local-only search works. | Not run | |
| `furrowly search "example domain" --mode local` | Local-only search needs no provider. | Not run | |
| `furrowly fetch https://example.com` | Page prints as Markdown and is saved. | Not run | |
| `furrowly index https://example.com/docs` | Page is saved without printing its content; `indexed` is printed. | Not run | |
| `furrowly search "example domain" --mode local` | Saved page appears with its address and source. | Not run | |
| `furrowly mcp` | MCP client can complete a handshake; record response. | Not run | |
| `furrowly serve --detach`; `furrowly api token`; open `http://127.0.0.1:47615/` and sign in. | Core answers; browser signs in with the token and uses a cookie. | Not run | |
| `furrowly monitor add --help`; `furrowly monitor check --help`; `furrowly monitor log --help` | Add and check a page monitor; inspect its log. Record outcome. | Not run | |
| `furrowly dataset start --help`; `furrowly dataset status --help`; `furrowly dataset export --help` | Start a dataset, check status and export CSV or JSON; record outcome. | Not run | |
| `furrowly search "example domain" --mode local`; `furrowly models install minilm-l6-int8`; `furrowly models install minilm-l6-embed-int8`; `furrowly models list` | Check missing-model notices before install; downloads are checked and worker availability appears in the list. | Not run | |
| Upgrade from a previous build; `furrowly status` | Saved data survives and counts match the pre-upgrade record. | Not run | |
| Uninstall the artifact. | Record what remains on disk; uninstall procedure and retained paths are not specified in the listed sources. | Not run | |

#### macOS 26

| Check / command | Expected result | Result | Notes |
| --- | --- | --- | --- |
| Open `Furrowly-<version>-macos-universal.dmg`; drag Furrowly to Applications. | App installs from the verified DMG. | Not run | |
| Open Furrowly, then use System Settings > Privacy & Security > Open Anyway if blocked. | App opens after the first-run override for an ad-hoc build. | Not run | |
| `furrowly --version` | Version is displayed; compare with the candidate. | Not run | |
| `furrowly status` | Index counts and storage use appear. | Not run | |
| Configure a provider under `[[providers]]` in `furrowly.toml` (searxng, tavily or brave), or use local-only search. | Provider is configured, or a fresh default search shows `notice: No search provider configured; showing local results.` and local-only search works. | Not run | |
| `furrowly search "example domain" --mode local` | Local-only search needs no provider. | Not run | |
| `furrowly fetch https://example.com` | Page prints as Markdown and is saved. | Not run | |
| `furrowly index https://example.com/docs` | Page is saved without printing its content; `indexed` is printed. | Not run | |
| `furrowly search "example domain" --mode local` | Saved page appears with its address and source. | Not run | |
| `furrowly mcp` | MCP client can complete a handshake; record response. | Not run | |
| `furrowly serve --detach`; `furrowly api token`; open `http://127.0.0.1:47615/` and sign in. | Core answers; browser signs in with the token and uses a cookie. | Not run | |
| `furrowly monitor add --help`; `furrowly monitor check --help`; `furrowly monitor log --help` | Add and check a page monitor; inspect its log. Record outcome. | Not run | |
| `furrowly dataset start --help`; `furrowly dataset status --help`; `furrowly dataset export --help` | Start a dataset, check status and export CSV or JSON; record outcome. | Not run | |
| `furrowly search "example domain" --mode local`; `furrowly models install minilm-l6-int8`; `furrowly models install minilm-l6-embed-int8`; `furrowly models list` | Check missing-model notices before install; downloads are checked and worker availability appears in the list. | Not run | |
| Upgrade from a previous build; `furrowly status` | Saved data survives and counts match the pre-upgrade record. | Not run | |
| Uninstall the artifact. | Record what remains on disk; uninstall procedure and retained paths are not specified in the listed sources. | Not run | |

#### Windows 11

| Check / command | Expected result | Result | Notes |
| --- | --- | --- | --- |
| Run `Furrowly-<version>-windows-x64.msi`. | Installer runs from the verified artifact. | Not run | |
| First-run override: macOS Open Anyway is not applicable. | If SmartScreen warns on an unsigned installer, verify the download, then choose More info and Run anyway. | Not run | |
| `furrowly --version` | Version is displayed; compare with the candidate. | Not run | |
| `furrowly status` | Index counts and storage use appear. | Not run | |
| Configure a provider under `[[providers]]` in `furrowly.toml` (searxng, tavily or brave), or use local-only search. | Provider is configured, or a fresh default search shows `notice: No search provider configured; showing local results.` and local-only search works. | Not run | |
| `furrowly search "example domain" --mode local` | Local-only search needs no provider. | Not run | |
| `furrowly fetch https://example.com` | Page prints as Markdown and is saved. | Not run | |
| `furrowly index https://example.com/docs` | Page is saved without printing its content; `indexed` is printed. | Not run | |
| `furrowly search "example domain" --mode local` | Saved page appears with its address and source. | Not run | |
| `furrowly mcp` | MCP client can complete a handshake; record response. | Not run | |
| `furrowly serve --detach`; `furrowly api token`; open `http://127.0.0.1:47615/` and sign in. | Core answers; browser signs in with the token and uses a cookie. | Not run | |
| `furrowly monitor add --help`; `furrowly monitor check --help`; `furrowly monitor log --help` | Add and check a page monitor; inspect its log. Record outcome. | Not run | |
| `furrowly dataset start --help`; `furrowly dataset status --help`; `furrowly dataset export --help` | Start a dataset, check status and export CSV or JSON; record outcome. | Not run | |
| `furrowly search "example domain" --mode local`; `furrowly models install minilm-l6-int8`; `furrowly models install minilm-l6-embed-int8`; `furrowly models list` | Check missing-model notices before install; downloads are checked and worker availability appears in the list. | Not run | |
| Upgrade from a previous build; `furrowly status` | Saved data survives and counts match the pre-upgrade record. | Not run | |
| Uninstall the artifact. | Record what remains on disk; uninstall procedure and retained paths are not specified in the listed sources. | Not run | |

#### Linux: Debian or Ubuntu

| Check / command | Expected result | Result | Notes |
| --- | --- | --- | --- |
| `sudo apt install ./furrowly_<version>_amd64.deb` | Package installs from the verified artifact. | Not run | |
| First-run override: macOS Open Anyway is not applicable. | No macOS override step applies. | Not run | |
| `furrowly --version` | Version is displayed; compare with the candidate. | Not run | |
| `furrowly status` | Index counts and storage use appear. | Not run | |
| Configure a provider under `[[providers]]` in `furrowly.toml` (searxng, tavily or brave), or use local-only search. | Provider is configured, or a fresh default search shows `notice: No search provider configured; showing local results.` and local-only search works. | Not run | |
| `furrowly search "example domain" --mode local` | Local-only search needs no provider. | Not run | |
| `furrowly fetch https://example.com` | Page prints as Markdown and is saved. | Not run | |
| `furrowly index https://example.com/docs` | Page is saved without printing its content; `indexed` is printed. | Not run | |
| `furrowly search "example domain" --mode local` | Saved page appears with its address and source. | Not run | |
| `furrowly mcp` | MCP client can complete a handshake; record response. | Not run | |
| `furrowly serve --detach`; `furrowly api token`; open `http://127.0.0.1:47615/` and sign in. | Core answers; browser signs in with the token and uses a cookie. | Not run | |
| `furrowly monitor add --help`; `furrowly monitor check --help`; `furrowly monitor log --help` | Add and check a page monitor; inspect its log. Record outcome. | Not run | |
| `furrowly dataset start --help`; `furrowly dataset status --help`; `furrowly dataset export --help` | Start a dataset, check status and export CSV or JSON; record outcome. | Not run | |
| `furrowly search "example domain" --mode local`; `furrowly models install minilm-l6-int8`; `furrowly models install minilm-l6-embed-int8`; `furrowly models list` | Check missing-model notices before install; downloads are checked and worker availability appears in the list. | Not run | |
| Upgrade from a previous build; `furrowly status` | Saved data survives and counts match the pre-upgrade record. | Not run | |
| Uninstall the artifact. | Record what remains on disk; uninstall procedure and retained paths are not specified in the listed sources. | Not run | |

### Security smoke checks

The mode and HTTP status checks below are acceptance criteria; the listed source docs do not state those exact values. Socket mode and location are not specified there; record what you observe rather than assuming a value.

| Check / command | Expected result | Result | Notes |
| --- | --- | --- | --- |
| Inspect data directory and database permissions on Unix. | Data directory mode `0700`; database mode `0600`. | Not run | |
| Inspect local API socket permissions on Unix. | Record path and permissions; exact mode is not specified in the listed sources. | Not run | |
| Request the HTTP pages without a cookie. | HTTP `401` without a cookie. | Not run | |
| While a headless scrape runs, run the command below. | No listening DevTools port. Inspect any matches. | Not run | |
| Run gitleaks. | Review findings; no gitleaks command or expected output is specified in the listed sources. | Not run | |
| Check `THIRD_PARTY_LICENSES.md` and `NOTICE`. | Recheck generated third-party licences and terms; see [known issues K21](known-issues.md#park). | Not run | |

```sh
lsof -iTCP -sTCP:LISTEN -n -P | grep -i -E 'chrome|brave|edge'
```

### Failure log

For each failure, choose a fix or a known issue and link the PR or issue.

| Date | Platform | Row | Failure | Fix or known issue | Link / PR |
| --- | --- | --- | --- | --- | --- |
| | | | | | |
