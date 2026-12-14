# Phase 8 handoff (2026-12-14)

Non-UI production hardening. The UI is built separately (branch `ui-nebula`); never touch `apps/`, SwiftUI, Tauri or icons.
Read first, in this order: this file, `docs/plans/phase-8-ledger.md` (rulings R1-R13, task log, approvals), `docs/plans/phase-8-production-hardening.md` (H1-H9), `docs/launch-checklist.md`.

## Branches (all on origin)

| Branch | State |
| --- | --- |
| `phase-8` | Integration branch, reviewed and merged work: H1-A, H1-B, H2-A, H3-A, H3-B, H3-deps, H4-A, H4-B, H6-size. Tests: 99 suites, 2497 passed, 0 failed (macOS). Clippy clean. |
| `phase-8-h3c` | WIP, UNREVIEWED: team key `expires_at` (schema v10) and domain exclusions. |
| `phase-8-h5` | WIP, UNREVIEWED: frozen contracts (`docs/contracts/`), budgeted retrieval, contract tests. |
| `phase-8-h6` | WIP, UNREVIEWED: macOS release archive, uninstall script, MCP config, `scripts/h6_measure.py`. |
| `phase-8-h8` | WIP, UNREVIEWED: observability counters, doctor rows, troubleshooting docs. |
| `phase-8-wip-merged` | `phase-8` plus the four WIP branches merged (7322242). The merges and the `docs/launch-checklist.md` conflict resolution were made by a process outside the ledger, not reviewed. Use it only to see how the four fit together; the reviewed line is `phase-8`. |
| `plan/phase-8` | The original plan (H1-H9) and parent plan. |

The four WIP branches each start at `phase-8` 589ae64 and hold one `wip(...)` commit. They are not in the ledger. They are probably output of OpenCode runs started before a context reset. Review each diff against its plan item, run its tests, then merge into `phase-8` with `git merge --no-ff`. Schema ownership: v9 is merged (H2-A); H3-C owns v10; check for migration number clashes between branches.

## Rules that still bind

- Build with one shared target dir: `CARGO_TARGET_DIR=~/projects/.cargo-target` (on a cloud box use one dir for all worktrees). Never a per-worktree target dir. Workspace crates share artifact hashes across worktrees, so a shared dir can run another tree's test binary: give each crate a unique profile override (`--config 'profile.dev.package.<crate>.debug="line-tables-only"'`) and check the new tests appear in the output.
- Release binary cap 18,000,000 B (last measured 16,880,992 B on macOS arm64). No new dependency without asking.
- Licence MIT OR Apache-2.0. Ad-hoc signed macOS DMG, no paid signing, no auto-update.
- Mark results PASS/FAIL/NOT RUN in `docs/launch-checklist.md`; never claim a gate that was not measured. Benchmarks: record commit, OS, hardware, corpus, run counts in `docs/benchmarks/phase-8.md`.
- Review every diff; each merge needs a clean scoped re-review. Security-sensitive reviews (untrusted input, auth, unsafe) on the strongest model.
- Push, PRs, force operations, deleting data, live fetching, model downloads, scale runs and soaks need the user's approval in the chat that runs them.

## Open work, in order

1. Review and merge `phase-8-h3c`, then `-h5`, `-h6`, `-h8` (see above). Re-run clippy and the workspace tests after each merge.
2. H4 job-state recovery (interrupted crawl, monitor and dataset resume, bounded attempts).
3. H5 SDK compat matrix (pinned official Firecrawl and Tavily SDKs in a temp dir) and setup docs for Codex, Claude Code, OpenCode, Cursor.
4. H7 non-UI: macOS clean install, upgrade, uninstall docs. Windows and Linux stay NOT RUN unless run on those systems.
5. Deferred minors listed in the ledger (H1-A N4/N5/O1-O3/m6-m8; H2-A embed_skip, eligible-id cap; H4-A N1-N4; SearXNG redirects R26).
6. Whole-branch review on the strongest model.
7. Measured runs, last: models (embedding and reranker, SHA-256 checked), 10K latency and idle RSS, 300-URL live fetch, 100K scale run, short soak (4-8 h). These need the user's Mac (Apple M5 numbers are the reference) and stay NOT RUN anywhere else. Firecrawl Local comparison needs Docker: NOT RUN. No 1M scale. No paid API.

## Not verified yet

Idle RSS, 10K p95 latency, 100K scale, relevance (nDCG/MRR), live 300-URL fetch, soak, clean-macOS install, SDK matrix, Windows and Linux CI results for Phase 8 code, CI `audit` job on GitHub.
