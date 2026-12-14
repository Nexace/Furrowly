# Phase 8 handoff (updated 2026-12-14, cloud container)

Non-UI production hardening. Never touch `apps/`, SwiftUI, Tauri or icons. Read first: this file, `docs/plans/phase-8-ledger.md` (rulings R1-R20, task log, "Step 1 result", "Step 2 progress"), `docs/plans/phase-8-production-hardening.md` (H1-H9), `docs/launch-checklist.md`. Review and fix reports are in `docs/plans/phase-8-reports/`.

## Rules that still bind

- No push, PR, force operation, data deletion or live fetch without asking the user in the chat that runs it. Nothing has been pushed from this container; `phase-8` is ahead of `origin/phase-8`.
- Release binary under 18,000,000 B. No new dependencies. PASS/FAIL/NOT RUN only from measurements.
- Subagent-driven: implementers Sonnet, reviewers Sonnet, Opus for security-sensitive review and the final whole-branch review; at most 4 agents; set model and effort on every agent. Review every diff; merge into `phase-8` with `git merge --no-ff` after a clean scoped re-review; clippy `-D warnings` and workspace tests after each merge.
- Do NOT run on the cloud box: idle memory, 10K latency, 300-URL live fetch, 100K scale run, soak, clean macOS install. They need the user's Mac.

## Environment facts (Linux container)

- Build: `CARGO_TARGET_DIR=/home/user/cargo-target CARGO_INCREMENTAL=0`; never build `furrowly-rerank` (ort-sys download blocked by the proxy); use `--workspace --exclude furrowly-rerank`.
- Run tests as `scripts/noproxy.sh cargo test ...` (sandbox proxy variables break the team TLS tests).
- Two tests fail here for environment reasons, also on the base commit: core `fetch_bytes_respects_cap_without_content_length`, core proxy `mixed_dns_answer_uses_only_public` (no IPv6 loopback).
- `graphify` and `opencode` are not installed.

## State

Merged into `phase-8` (local): H1-A, H1-B, H2-A, H3-A, H3-B, H3-deps, H3-C (h3c), H4-A, H4-B, H5 contracts/budgeted retrieval (h5), H5 SDK matrix (sdk), H5/H7 docs (h7d), H6 (h6), H6-size, H8 (h8). Tests on the merged tree: clippy clean; 99 suites, 2531 passed, 2 failed (environmental).

Not merged, both reviewed and both need a fix round (findings in the ledger and docs/plans/phase-8-reports/): `phase-8-h4r` (H4 job recovery, f14b8ce; 2 Important: flaky `fetched_at` comparison in the crawl-resume test, recovery counter counts every restart, R19) and `phase-8-h8f` (H8 follow-ups, 5a11086; 1 Important: excluded-domain text still reachable by Search-scope team keys on the scrape/map/extract compat routes, `index_url` output and monitor errors; monitor runner replays webhooks before its expiry sweep). The two branches were not pushed; their commits are saved as `git format-patch` files in `docs/plans/phase-8-reports/patches/h4r/` and `.../h8f/` (apply with `git checkout -b phase-8-h4r phase-8 && git am docs/plans/phase-8-reports/patches/h4r/*.patch`, same for h8f; they apply on top of `0e9f605`, which is in this branch's history). Next: fix round, scoped re-review (Opus for h8f), merge, clippy and tests.

## Left to do, in order

1. Fix, re-review and merge h4r and h8f (above).
2. Deferred items in the ledger not yet done: H1-A N4/N5/O1-O3/m6-m8; H2-A embed_skip, eligible-id cap; H4-A N1-N4; SearXNG redirects R26; open Minors from the h5/h6/h8/h3c re-reviews; end-to-end deadline for budgeted retrieval (H5, not implemented).
3. Final whole-branch review on Opus.
4. Update `docs/launch-checklist.md` and `docs/benchmarks/phase-8.md` with measured results only; unmeasured stays NOT RUN. Re-measure the release binary size on the final tree.
5. User's Mac, last: models, 10K latency and idle RSS, 300-URL live fetch, 100K scale run, short soak (4-8 h), clean macOS install, OpenCode config-shape check. Firecrawl Local comparison needs Docker (not approved).

## Needs the user

Push/PR decisions; R19 (should a clean shutdown count as a job recovery?); the OpenCode config shape; every Mac run above.
