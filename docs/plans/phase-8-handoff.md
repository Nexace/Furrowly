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

## State (2026-12-17, Mac runs, tip of phase-8)

Measured on the user's Mac (Apple M5, 16 GB, macOS 27.2.1 arm64), recorded row by row in `docs/launch-checklist.md`; raw data in `docs/benchmarks/phase-8-runs/`.

| Run | Result |
| --- | --- |
| Binary size (stripped, macOS arm64) | PASS, 17,245,776 B vs 18,000,000 B |
| Models (install, checksum, worker tests) | PASS (lib 8/8, limits 1/1, worker 29/29); worker peak RSS ~371 MB PASS |
| Idle RSS with reranker (`eval.sh idle`) | PARTIAL, 2 of 3 runs within margin, baseline noisy |
| Token savings (Sonnet 5.5, 108 runs) | PASS (scoped): median input tokens -23% cold / -47% warm, correctness 92% in all arms |
| 10K latency (AC power) | PASS: keyword p95 20.7-21.7 ms, semantic p95 28.3-28.5 ms |
| 100K scale | PARTIAL (published, no budget): keyword p95 263.6 ms, semantic p95 304.8 ms, db 287 MB |
| 300-URL live fetch (333 URLs) | PARTIAL: pre-registered proxy 78.7% (misses 95%); my own non-blind review 95.2% |
| 4 h soak | PARTIAL: 0 errors, 0 invariant failures; idle RSS 14.2 to 30.1 MiB, still rising, 30 MB gate not met at hour 4; harness scope narrower than plan |
| Read-only-directory tests as non-root | PASS (doctor 22/22, fault_matrix 9/9) |
| Firecrawl Local comparison | NOT RUN: Docker not installed |
| macOS `migration_progress` test | fixed (afe4144), macos-latest CI green |

Still open: soak RSS growth (cause not investigated, no fix attempted); 24 h soak; Docker comparison; clean macOS install/upgrade/uninstall; OpenCode config-shape check; beta cohort; the 300-URL result needs an independent blind review before it can be called a pass; PR/merge to `main` and any tag or release are the user's call.

### Update, later on 2026-12-17

Added after the table above: 4 h soak found an idle-RSS leak in rmcp 2.2.0, fixed by `vendor/rmcp` (1 h soak flat, PASS for that run); 300-URL fetch judged by Gemini 4 Neon: 88.3%, FAIL against 95%; OpenCode 2.5.1 resolves both config shapes (PARTIAL); macOS install, upgrade, rollback and uninstall in a throwaway HOME (PARTIAL); a bug scan fixed 20 bugs (commits 60a39cb to 870c509); release workspace tests 2,356 passed, `furrowly-cli` debug tests 266 passed, clippy and fmt clean. Details, limits and open items: [overnight-progress.md](overnight-progress.md).

