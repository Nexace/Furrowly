# Phase 8 benchmarks and evidence

Every number here has a commit, an OS, hardware, a corpus and a run count next to it. Nothing is claimed that was not measured. Historical Phase 5 to 7 figures live in their own files and are not repeated as acceptance results.

Base: `phase-7` at 229cb66.

## H6 resources — 10-minute smoke (2026-12-11)

Harness: `scripts/h6_measure.py measure` (stdlib only). It seeds a deterministic local corpus via SQLite (the production release binary refuses loopback fetch by SSRF policy, so the fixture-crawl leg records `policy_refused` rather than indexing fixture pages), runs MCP search bursts against `furrowly mcp`, samples RSS/CPU/threads/FDs/children/disk/WAL to CSV, verifies `furrowly serve` idle-reap (restart after `FURROWLY_SERVE_IDLE_SECS=5` exit, no surviving worker children) and shutdown checkpoint (seeded document still searchable after SIGTERM + restart).

| suite | commit | OS | hardware | corpus | runs | metric | value | status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| H6 resources (smoke) | 589ae64 + H6/H7 working tree (pending-commit) | macOS 27.2.1 (26B131) | Apple M5, arm64, 16 GiB | 2,000 seeded docs | 1 × 10 min (265 samples) | core idle RSS (first settled) | 14,448 KiB (14.11 MiB) | measured |
| | | | | | | idle-leg RSS median / max over the smoke | 19,216 KiB (18.77 MiB) / 21,648 KiB (21.14 MiB) | measured |
| | | | | | | peak RSS under search bursts | 21,648 KiB (21.14 MiB) | measured |
| | | | | | | stripped release binary (`cargo build --release -p furrowly-cli`, strip a copy, stat) | 16,881,056 B | measured |
| | | | | | | invariant failures / errors | 0 / 0; serve reaped on idle timeout; checkpoint after restart OK; fixture fetch leg `policy_refused` (expected in release) | measured |

Raw samples: `docs/benchmarks/h6-smoke-2026-12-11.csv` (machine hostname redacted by the coordinator).

Gate reading: idle RSS is under both the 30 MB required gate and the 20 MB stretch target as MiB (first settled 14.11 MiB; post-workload idle plateau ≈18.5–18.8 MiB). Peak RSS under bursts (21.14 MiB) exceeds the 20 MB stretch figure but is under the 30 MB gate; the gate metric is idle core RSS, so both numbers are reported rather than blended. The 4–8 h short soak has NOT RUN: this was a 10-minute harness smoke only. The same script's `soak --hours 4` mode is the runner for the later alone run. Two 1-minute harness-validation runs by the implementer on the pre-H7 binary (idle 11–14.2 MiB) are not acceptance results and are not counted above.

Allocation/duplicate-dependency profile: the size task (`opt-level = "z"` for http/api/cli) already landed on this branch (16.86 MB at its merge; 16,881,056 B now). `cargo tree --duplicates` shows `base64` (0.13/0.22/0.23), `sha2` (0.10/0.11) and `rand` (0.9/0.10) duplicated; no trim was applied in H6 because no safe one-line win was identified and size is now 1,118,944 B under the cap.

## H7 non-UI — macOS install mechanics (2026-12-11)

Not a benchmark; recorded here as measured evidence for the checklist. On this Mac (macOS 27.2.1, arm64), in a temp HOME: `scripts/macos/uninstall.sh --self-test` passed (dry-run deletes nothing; `--yes` removes only Furrowly files/entries and keeps unrelated files and MCP servers, with backups); `scripts/macos/make-release-archive.sh --self-check` passed (layout + SHA256SUMS verify); `furrowly mcp config --client claude --dry-run` wrote nothing and `--apply` preserved an unrelated server, created a backup, and was idempotent on re-apply. A full clean-machine install and Windows/Linux installs are NOT RUN.
