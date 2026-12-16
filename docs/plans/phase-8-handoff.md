# Phase 8 handoff (updated 2026-12-15, cloud container)

Non-UI production hardening. Never touch `apps/`, SwiftUI, Tauri or icons. Read first: this file, `docs/plans/phase-8-ledger.md` (rulings R1-R20, task log, "Step 1 result", "Step 2 progress"), `docs/plans/phase-8-production-hardening.md` (H1-H9), `docs/launch-checklist.md`. Review and fix reports are in `docs/plans/phase-8-reports/`.

## Rules that still bind

- No force operation, data deletion or live fetch without asking the user. Pushes, PRs and merges were approved on 2026-12-14 (ledger, Step 3).
- Release binary under 18,000,000 B. No new dependencies. PASS/FAIL/NOT RUN only from measurements.
- Subagent-driven: implementers Sonnet, reviewers Sonnet, Opus for security-sensitive review and the final whole-branch review; at most 4 agents; set model and effort on every agent. Review every diff; merge into `phase-8` with `git merge --no-ff` after a clean scoped re-review; clippy `-D warnings` and workspace tests after each merge.
- Do NOT run on the cloud box: idle memory, 10K latency, 300-URL live fetch, 100K scale run, soak, clean macOS install. They need the user's Mac.

## Environment facts (Linux container)

- Build: `CARGO_TARGET_DIR=/home/user/cargo-target CARGO_INCREMENTAL=0`; never build `furrowly-rerank` (ort-sys download blocked by the proxy); use `--workspace --exclude furrowly-rerank`.
- Run tests as `scripts/noproxy.sh cargo test ...` (sandbox proxy variables break the team TLS tests).
- Two tests fail here for environment reasons, also on the base commit: core `fetch_bytes_respects_cap_without_content_length`, core proxy `mixed_dns_answer_uses_only_public` (no IPv6 loopback).
- `graphify` and `opencode` are not installed.

## State (2026-12-15, end of Step 3)

Everything non-UI that can run off the Mac is done. `phase-8` (local, pushed as `claude/quirky-pasteur-ofk0js`) holds:
- H1-H8 work merged in Steps 1-2, plus h4r (H4 job recovery, R19) and h8f (H8 follow-ups).
- Deferred items D1 (SearXNG redirect guard, R26 gap closed), D2 (end-to-end deadline, R25), D3 (vector-state minors), D4 (restore N1-N4), D5 (small fixes).
- Final whole-branch review (Opus high) and its fixes F1 (hidden hosts on every team-key surface, restore carries key revocations, deadline drops counted, R28 contract notes).
- Final tree: clippy `-D warnings` clean; 2613 passed, 2 failed (environmental), 6 ignored (Linux x86_64, rerank excluded).
- Launch checklist and benchmarks hold measured results only.

Parked (R24): H1-A minors N5, O1-O3, m6-m8 have no description in the repo; they were in the Mac session's scratchpad.

## Left to do, needs the user

1. Done 2026-12-16: the user confirmed rulings R19, R25, R27 and R28 as written in the ledger. R24 stays parked.
2. Done on the Mac 2026-12-15 on tree afe4144 (recorded in `f773990`, details in `docs/launch-checklist.md` and `docs/benchmarks/phase-8.md`): final-tree stripped size (17,245,776 B, PASS, 754,224 B under the cap); both models installed and checksum-verified; `furrowly-rerank` tests with the real models (38 passed); worker peak RSS (about 370 MB, PASS); idle memory with the reranker on (PARTIAL, 3 runs, 1 FAIL and 2 PASS against a noisy baseline); real-model hybrid latency smoke (PARTIAL, 2,000 synthetic documents, semantic p95 3.98 ms, keyword p95 1.02 ms); 10-minute RSS smoke (PARTIAL, 1 run). The macOS `migration_progress` test failure is fixed: afe4144 holds the upgrade lock until the second open returns.
3. Still NOT RUN on the Mac, last and alone: 10K keyword/semantic p95 warm; idle RSS gate (30 MB required, 20 MB stretch) with >= 3 runs on the final tree; 300-URL live fetch; 100K scale run; 4-8 h short soak; clean macOS install/upgrade/uninstall and the macOS re-run of the archive, `codesign` and uninstall scripts; OpenCode config-shape check; read-only-directory fault tests as a non-root user.
4. Needs approval or money: Firecrawl Local comparison (Docker; approved 2026-12-16, needs the Mac), token-savings evaluation (approved 2026-12-16; harness ready in `scripts/token-eval/`, run it on the Mac per its README; expected $7.42 on Opus 5.5, stop for a yes before spending more than a few US dollars), beta cohort.
5. Deferred minors: see the ledger entries "deferred minors" (h4r, h8f, D2, D5, F1).
6. Done 2026-12-16: PR #15 merged into `phase-8` (3576c44).
