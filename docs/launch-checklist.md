# Launch checklist (Phase 8, non-UI)

Status values: PASS, FAIL, NOT RUN. A row says PASS only when a measurement or test in the evidence column shows it. Base commit: 229cb66 (`phase-7`); Phase 8 branch: `phase-8`. Owner of every row: the Phase 8 coordinator until the user takes over. No waivers for data loss, critical or important security findings, broken core search or install, or an invalid licence.

UI-only checks are out of scope for this phase (the user rebuilds the UI separately) and are listed as NOT RUN.

| Gate | Check | Status | Evidence | Risk / note |
| --- | --- | --- | --- | --- |
| H1 | Scrape status, retries, cache-first, provider breaker: fixture tests | NOT RUN | | |
| H1 | Live acceptance: 300 URLs, usable-content success >= 95% of accessible pages | NOT RUN | | Needs the user's approval to fetch |
| H2 | Stale-vector, deleted-document and filter violations: zero in deterministic tests | NOT RUN | | |
| H2 | 10K keyword p95 <= 30 ms, semantic p95 <= 50 ms (warm) | NOT RUN | | |
| H2 | 100K scale run | NOT RUN | | Needs the user's approval; 1M skipped unless asked |
| H3 | Threat model in docs/security.md with a regression test per boundary | NOT RUN | H3-C measured (pending-commit): team-key expiry `verify_expired_key_refused`, domain exclusions `tests/exclusions.rs` (7) + `visit_refused_for_excluded_domain`; full row NOT RUN | Key-expiry and exclusion rows in security.md updated; other boundaries not re-measured in H3-C |
| H3 | URL policy: private, link-local, metadata, rebinding, redirect cases | NOT RUN | | |
| H3 | `cargo audit` / `cargo deny` clean | PASS with documented ignores | cargo deny check: all four sections ok; cargo audit: 0 vulnerabilities after the two documented rmcp ignores, 6 unmaintained-crate warnings (see ledger) | CI audit job has not run on GitHub; OS credential store not built |
| H3 | OS credential store | NOT RUN | | No crate added (ruling R6) |
| H4 | Backup, restore, doctor, fault matrix, upgrade from every schema | NOT RUN | H4 job recovery measured (pending-commit): fault harness `kill_mid_job_recovers_without_duplicates` (SIGKILL mid-job, interrupted+resume, no duplicates), v9→v10 upgrade test, recovery-limit test; full row NOT RUN | Linux disk-full, power loss, 500 MB fixture still NOT RUN (H4-B) |
| H5 | Contracts frozen and versioned; old-client fixtures pass | PASS | docs/contracts/{mcp,firecrawl,tavily,native-http,rpc}.md v1 frozen 2026-12-11 (pending-commit); measured: furrowly-core tests (h5_budgeted 6/6, full suite incl. lib 1067), furrowly-http (h5_contract 4/4 + native/firecrawl/tavily suites), furrowly-api contract fixtures, furrowly-cli mcp_h5 raw-stdio 1/1 (stdout purity, concurrency, restart); cargo clippy --workspace --all-targets -D warnings clean; stripped release binary 16,897,616 B ≤ 18,000,000 B (pending-commit) | Budgeted retrieval additive only (search_passages refs/byte budget/cursor/dedupe + get_passage). Live web_search results carry no passage refs/hash (documented). Assistant-integration setup docs for Codex/Claude Code/OpenCode/Cursor NOT RUN (no clients installed here) |
| H5 | Official SDK matrix (pinned versions) | NOT RUN | | Needs SDK installs (approval) |
| H5 | Token-savings agent evaluation (with/without cache, parity required) | NOT RUN | | Needs paid model runs / approvals; no token-savings claim made |
| H6 | Release-profile RSS, binary size <= 18,000,000 B | PASS | pending-commit; stripped binary 16,881,056 B (macOS arm64, strip + stat); 10-min smoke on 589ae64+H6 tree: first idle RSS 14,448 KiB, idle median 19,216 KiB, peak 21,648 KiB — evidence in docs/benchmarks/phase-8.md and h6-smoke-2026-12-11.csv | Idle RSS passes the 30 MB gate and the 20 MB stretch (MiB); burst peak 21.14 MiB exceeds stretch only; final-tree re-measure still due before release |
| H6 | 24 h soak | NOT RUN | | The user chose a shorter run (4 to 8 h) instead; recorded in the next row |
| H6 | Short soak (4 to 8 h, duration recorded) | NOT RUN | 10-min smoke only (see RSS row); harness `scripts/h6_measure.py soak` ready | Mac must stay awake and plugged in; runs last, alone |
| H6 | UI cold start, keystroke latency, scroll, Tauri memory | NOT RUN | | UI is out of scope |
| H7 | Clean install, upgrade, uninstall on macOS (this Mac only) | PASS | pending-commit; temp-HOME on macOS 27.2.1 arm64: uninstall.sh --self-test ok (dry-run no-op, --yes removes only Furrowly files/entries, unrelated kept, backups made), make-release-archive.sh --self-check ok, `furrowly mcp config` dry-run/apply verified (unrelated servers preserved, backup, idempotent); evidence in docs/benchmarks/phase-8.md | Full clean-machine install NOT RUN; Windows and Linux NOT RUN (need CI or hardware); archive binary stripped/unsigned, Gatekeeper steps documented in docs/install.md |
| H7 | Onboarding screens, three-click flow, accessibility of screens | NOT RUN | | UI is out of scope |
| H8 | `furrowly doctor`: human and JSON output, exit codes, offline | PASS | `cargo test -p furrowly-core --test doctor` 18/18 and `cargo test -p furrowly-cli --test cli_ops` 12/12 (offline UNTESTED checks, exit codes 0/1/2/3, broken DB/provider/worker cases) on the H8 tree; release binary smoke (status/doctor --json) exit 0; commit pending-commit | Live-core socket diagnostics exchange NOT RUN as an integration test (DTO + breaker-state units tested); size evidence in the H8 final report |
| H8 | Log redaction tests, counters, local diagnostics export | PASS | observability unit tests (fixture-secret redaction, 5 MiB rotation, counters/aggregation) + cli_ops export/status tests pass in the touched-crate run (2118 passed, 1 pre-existing proxy timing flake passes alone); release size 16,964,016 B < 18,000,000 B (macOS arm64, strip + stat); commit pending-commit | Retry events are counted in-process but not written to the log, and job-worker retries are not counted; idle worker-process unload outside `engine.rs` is not counted |
| H9 | Benchmark suite and methods frozen before running | NOT RUN | | |
| H9 | Firecrawl Local comparison | NOT RUN | | Needs Docker; the user's approval |
| H9 | Beta cohort | NOT RUN | | Needs the user to recruit |
