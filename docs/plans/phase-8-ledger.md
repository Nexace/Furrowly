# SDD ledger — plan: docs/plans/phase-8-production-hardening.md

Phase 8 (non-UI): production hardening and launch acceptance, H1 to H9. Branch `phase-8`, cut from `phase-7` at 229cb66 (2026-12-11). Plan files come from `plan/phase-8`: `phase-8-production-hardening.md` (main plan) and `phase-8.md` (parent plan; its UI parts are out of scope). Briefs and reports live in the git-ignored `.superpowers/sdd/phase-8/`.

## Plan patch list (checked against code at 229cb66; the patch list wins over the plan text)

1. The plan says "start after UI Tasks 1-15 are complete". Ignored: the UI is dropped from this phase. UI-only checks are marked NOT RUN: H6 (UI cold start, keystroke-to-results, 500-row scroll, Tauri and native UI memory), H7 (onboarding screens, three-click flow, accessibility of screens), H8 (dashboard reading counters). The user redoes the UI separately; do not build, restore or touch SwiftUI, Tauri, icons or design tokens.
2. Already in the code (reuse, do not duplicate): conditional fetch with ETag and Last-Modified (`store.rs`, `fetch.rs`), `documents.content_hash`, `Engine::embed_backlog` and `semantic/`, a `RateLimited` error and `Retry-After` parsing (`fetch.rs`, `provider/mod.rs` seconds only, K6), schema migrations v1 to v8 (`schema.rs`), WAL with `synchronous = NORMAL` and a 5 s busy timeout (`store.rs:383-387`), URL policy with redirect checks (`urlpolicy.rs`), team keys with rate limits (`furrowly-http/src/team/`), redaction in `config.rs`, `urlpolicy.rs`, `furrowly-api/src/dispatch.rs`.
3. Missing (new work): shared scrape result status (success, unchanged, skipped_policy, access_denied, rate_limited, network_error, extraction_failed, budget_exhausted, cancelled) with retryability; provider cooldown and circuit breaker with half-open probe; `furrowly doctor`; backup and restore; FTS and vector integrity checks; OS credential store; `deny.toml` and any `cargo audit` or `cargo deny` run (neither tool is installed); local structured counters and redacted log export; `docs/launch-checklist.md`; `docs/benchmarks/phase-8.md`.
4. Constraint: no new runtime dependency in the core, and `furrowly` is 17,907,328 B against an 18,000,000 B target (92,672 B of headroom). Check the size after each H gate. An OS credential store would need a crate (for example `keyring`) or shelling out; shelling out puts the secret on a command line, which is refused. Ruling R6.
5. Windows DevTools still uses a loopback port (docs/security.md accepted risk). A pipe transport cannot be built or verified here (no Windows). It stays an accepted risk, marked NOT RUN, unless the user sets up a Windows check.
6. K4 (migration progress hook) and K11 (stale vectors, MCP-only embeds, filters pruning after top candidates, keyword pool 50 above limit 25) are real and are inputs to H4 and H2.
7. `docs/known-issues.md` is read at 56 lines; its K-items are the parked list the user named (24).
8. The plan's Phase 7 numbers (15.0 MB idle RSS, 21.4 ms keyword and 28.1 ms semantic p95 on 10K NQ) are historical. Fresh numbers go in `docs/benchmarks/phase-8.md` with commit, OS, hardware, corpus and run count.

## Needs the user's approval (do not do before asking)

Live fetching of the 300-URL set; any Firecrawl Local comparison (Docker); paid API use; model downloads; installing tools (`cargo-audit`, `cargo-deny`); a 24 or 72 hour soak; scale runs above 100,000 documents; pushing; opening PRs; force operations; deleting data. Harnesses, manifests and scripts may be built without the run.

## Rulings

Format: ruling, why, cost if wrong.

R1. Order: H3 policy and fetch audit first, then H1; H4 in parallel with H3 (disjoint files); then H2; then H5; H6, H7, H8 non-UI parts; H9 harness and checklist last. Why: the plan's dependency order. Cost: rework if H1 changes what H3 audited; H3 audits first, so low.
R2. Schema ownership: H4 owns `schema.rs` and every migration (v9 and later). H2 requests columns through this ledger; H4 lands one migration covering both. Why: the plan says H2 and H4 coordinate, and two writers on one migration file break the upgrade tests. Cost: H2 waits on H4 for its schema.
R3. `furrowly doctor` is built once, in H4 (integrity and recovery checks), and extended in H8 (counters, providers, workers, JSON). One owner of the command file. Cost: none.
R4. The shared scrape status enum lives in core and is added to CLI, MCP, HTTP and RPC only as additive fields, so H5 can freeze contracts afterwards. Cost: a later rename breaks clients; avoided by freezing after H1.
R5. Worktrees: one per branch under `~/projects/furrowly-wt/`, all builds with `CARGO_TARGET_DIR=~/projects/.cargo-target`. Two agents at most at a time, each on its own branch cut from `phase-8`, merged into `phase-8` after review. Cost: merge conflicts in shared files; the file lists in each brief prevent overlap.
R6. OS credential store (H3): not built. No crate is added, and shelling out to `security` or `secret-tool` would put secrets in a process argument. Provider keys stay in `furrowly.toml` at 0600 with the existing warning; the gap is documented in docs/security.md as an accepted risk with the upgrade path, and the user is asked to approve a crate if they want it. Cost if wrong: plain-text keys remain.
R7. Models: implementers on Sonnet (effort medium); reviewers on Sonnet medium, Opus for H3 and anything touching untrusted input, auth or `unsafe`. Simple work (docs, small tests, scripts, mechanical edits) goes to OpenCode run from my shell, diffs reviewed by me, never for security-sensitive or performance-critical code.
R8. Evidence rules: never claim a gate that was not measured. Each gate result is PASS, FAIL or NOT RUN in `docs/launch-checklist.md`, with commit, OS, hardware, corpus and run count in `docs/benchmarks/phase-8.md`.
R9. Disk: `df -h /System/Volumes/Data` showed 262 GiB free at start (the user wants 300 GB free when done; the machine was already below that before this phase). Builds share one target dir; worktrees and build output are deleted after each merge. Corpora go in a temp dir that is deleted afterwards.

## Counters

OpenCode runs: 0. Claude subagents: 2 (H3-A, H4-A implementers, Sonnet high).

## Task log

(appended as gates close)
- H3-A (outbound URL policy audit): implementer Sonnet high, commits ed20978, d7e4f5b; Opus review: Spec FAIL on one Important (docs said secret-carrying calls follow no redirects, but Brave and Marginalia keys were re-sent on a cross-host 302); fix round 1/5 (00383a9): Brave, Tavily, Marginalia, test_provider, GitHub stars and Raindrop now use the no-redirect client; scoped re-review: all ADDRESSED, no new findings. Merged d43acf0. Gaps recorded, not fixed (all need config or no untrusted input): literal-IP first URL in `Fetcher::client()` (`#[ignore]` test), `is_crawlable` accepts literal private IPs (fetcher refuses at connect), SearXNG client follows 5 unguarded redirects (R26), no port allow-list (M4). Deferred minors: none open.
- H4-A (doctor, backup create|verify, restore): implementer Sonnet high, commits 46b6988..a45941b on phase-8-h4 (+49,696 B release size; no TDD red phase). Opus review: Spec PASS, Quality CHANGES: 2 Important (restore swaps without checkpointing so a crash between renames orphans the old WAL; restore cannot see mcp/api/CLI processes holding the index) and 9 Minor. Fix round 1/5 dispatched; the agent hit the 5-hour usage limit (resets 04:40 Asia/Calcutta) before reporting. On resume: check `git status` and `git log` in phase-8-h4 for partial work, then resume agent a803cb2627c0749a3 or re-dispatch with the review file.
- H1-A (scrape status, cache-first, quality gate, retries): implementer Sonnet medium, commits 9a8907a, 966346a on phase-8-h1, DONE_WITH_CONCERNS (behavior change: empty page, login wall, soft-404 now error; example D with a real browser not run; size not measured; status fields missing on message-only error objects; stale fallback only for markdown-only default-shape requests). Review not yet dispatched (usage limit).
- Worktree note: the shared CARGO_TARGET_DIR collides across worktrees (same artifact hash); use `--config profile.dev.package.furrowly-<crate>.debug=1` per workspace crate and check the test count.
- Counters: OpenCode runs 0; Claude subagents 6 (H3-A impl + Opus review + Sonnet re-review, H4-A impl + Opus review, H1-A impl). Efforts: H3-A and H4-A used `high` (the user asked for medium); H1-A medium.
