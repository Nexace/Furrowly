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
| H3 | Threat model in docs/security.md with a regression test per boundary | NOT RUN | | |
| H3 | URL policy: private, link-local, metadata, rebinding, redirect cases | NOT RUN | | |
| H3 | `cargo audit` / `cargo deny` clean | PASS with documented ignores | cargo deny check: all four sections ok; cargo audit: 0 vulnerabilities after the two documented rmcp ignores, 6 unmaintained-crate warnings (see ledger) | CI audit job has not run on GitHub; OS credential store not built |
| H3 | OS credential store | NOT RUN | | No crate added (ruling R6) |
| H4 | Backup, restore, doctor, fault matrix, upgrade from every schema | NOT RUN | | |
| H5 | Contracts frozen and versioned; old-client fixtures pass | PARTIAL | docs/contracts/{mcp,firecrawl,tavily,native-http,rpc}.md v1 frozen 2026-12-11 (pending-commit); measured on the branch (Linux, fix pass): furrowly-core h5_budgeted 10/10, furrowly-http h5_contract 4/4, furrowly-core lib tools 33/33; clippy and the full suites are re-run on the merged tree (see ledger), binary size is re-measured at the end | Budgeted retrieval additive only (search_passages refs/byte budget/cursor/dedupe + get_passage). Live web_search results carry no passage refs/hash (documented). Covered: RPC old-client fixtures, golden asserts for MCP/Firecrawl/Tavily, cursor paging and bad-cursor tests. NOT done: end-to-end deadline (documented as absent in mcp.md), stdio cancel test, local-socket MCP test, MCP old-client fixture sets; furrowly-cli mcp_h5 not run in the fix pass. Assistant-integration setup docs for Codex/Claude Code/OpenCode/Cursor NOT RUN (no clients installed here) |
| H5 | Official SDK matrix (pinned versions) | NOT RUN | | Needs SDK installs (approval) |
| H5 | Token-savings agent evaluation (with/without cache, parity required) | NOT RUN | | Needs paid model runs / approvals; no token-savings claim made |
| H6 | Binary size <= 18,000,000 B | PARTIAL | 16,881,056 B stripped (single manual strip + stat, macOS arm64, pre-commit tree); not recorded in the CSV; release profile on other OSes NOT RUN | Final-tree re-measure still due; see docs/benchmarks/phase-8.md |
| H6 | Release-profile RSS <= 30 MB gate / 20 MB stretch | PARTIAL | 10-min smoke, 1 run, macOS arm64 only: first idle 14,448 KiB, idle-leg median 19,160 KiB, max 21,648 KiB (22.2 MB); 20 of 114 idle-leg samples above 20 MiB; csv docs/benchmarks/h6-smoke-2026-12-11.csv | 30 MB met on this smoke only, not a gate result (needs >= 3 runs, release profiles on all OSes, final tree). 20 MB stretch NOT MET on the maximum. Worker, model, browser and combined memory NOT RUN |
| H6 | 24 h soak | NOT RUN | | The user chose a shorter run (4 to 8 h) instead; recorded in the next row |
| H6 | Short soak (4 to 8 h, duration recorded) | NOT RUN | 10-min smoke only (see RSS row). `scripts/h6_measure.py soak` exists but does not yet cover the planned mixed workload (fixture crawls are refused in release; no monitor/dataset, provider-failure, browser or model legs) | Mac must stay awake and plugged in; runs last, alone |
| H6 | UI cold start, keystroke latency, scroll, Tauri memory | NOT RUN | | UI is out of scope |
| H7 | Clean install, upgrade, uninstall on macOS (this Mac only) | NOT RUN | | Full clean-machine install and upgrade NOT RUN; Windows and Linux NOT RUN (need CI or hardware) |
| H7 | Uninstall script, release-archive script, `furrowly mcp config` (temp HOME) | PARTIAL | macOS temp-HOME runs by the implementer before review (not checkable from the repo); after the review fixes, script self-tests and `furrowly-cli` unit tests passed on Linux only | macOS re-run after the fixes, `codesign` and the stripped binary NOT RUN; unsigned and not notarized; Gatekeeper steps in docs/install.md |
| H7 | Onboarding screens, three-click flow, accessibility of screens | NOT RUN | | UI is out of scope |
| H8 | `furrowly doctor`: human and JSON output, exit codes, offline | PARTIAL | Review round 1 fixes applied; evidence in the H8 fix report, to be re-measured by the coordinator. Not re-measured here: release size, RSS, full-workspace run | Live-core socket diagnostics exchange NOT RUN as an integration test (DTO + breaker-state units tested). `team_listener_end_to_end` (cli acceptance_phase7) fails with a connection reset on this tree and on its pre-fix commit; cause not investigated. The excluded-domain log rule is deferred until h3c merges |
| H8 | Log redaction tests, counters, local diagnostics export | PARTIAL | Redaction by key substring, any-case URLs, Authorization rest-of-line, whitespace kept (unit tests with fixture secrets); rotation; counters; export 0600 with no overwrite | NOT DONE: request/job correlation IDs (log lines carry a per-event `event_id` only). Not recorded (shown as null / not measured): retries and queue depth in log-sourced counters, model loads/unloads everywhere. Counters cover `Engine::scrape_with` only; no `local_search` bench was run for the new per-search log write. Release size not re-measured |
| H9 | Benchmark suite and methods frozen before running | NOT RUN | | |
| H9 | Firecrawl Local comparison | NOT RUN | | Needs Docker; the user's approval |
| H9 | Beta cohort | NOT RUN | | Needs the user to recruit |
