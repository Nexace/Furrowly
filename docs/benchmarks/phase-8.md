# Phase 8 benchmarks and evidence

Every number here has a commit, an OS, hardware, a corpus and a run count next to it. Nothing is claimed that was not measured. Historical Phase 5 to 7 figures live in their own files and are not repeated as acceptance results.

Base: `phase-7` at 229cb66.

## H6 resources — 10-minute smoke (2026-12-11)

Harness: `scripts/h6_measure.py measure` (stdlib only). It seeds a deterministic local corpus via SQLite (the production release binary refuses loopback fetch by SSRF policy, so the fixture-crawl leg records `policy_refused` rather than indexing fixture pages), runs MCP search bursts against `furrowly mcp`, samples RSS/CPU/threads/FDs/children/disk/WAL to CSV, verifies `furrowly serve` idle-reap (restart after `FURROWLY_SERVE_IDLE_SECS=5` exit, no surviving worker children) and shutdown checkpoint (seeded document still searchable after SIGTERM + restart).

Status: **smoke only, not a gate result.** 1 run, macOS arm64 only, release binary built from the working tree before this commit (CSV records commit 589ae64, tree dirty at the time; the binary sha256 is in the CSV header and is not tied to a final commit). Worker, model, browser and combined memory rows are NOT RUN (the CSV browser, rerank_worker and mcp_fetch legs are `not_available` or policy-refused). Windows and Linux are NOT RUN. The harness measured `furrowly mcp` and `furrowly serve` only.

| suite | commit | OS | hardware | corpus | runs | metric | value | status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| H6 resources (smoke) | 589ae64 + uncommitted H6/H7 tree | macOS 27.2.1 (26B131) | Apple M5, arm64, 16 GiB | 2,000 seeded docs | 1 x 10 min (265 samples; 114 in the idle leg) | first idle-leg sample RSS | 14,448 KiB (14.11 MiB, 14.8 MB) | measured, smoke |
| | | | | | | idle-leg RSS median / max (n=114; the idle leg is sampled after search bursts) | 19,160 KiB (18.71 MiB) / 21,648 KiB (21.14 MiB, 22.2 MB) | measured, smoke |
| | | | | | | idle-leg samples above 20 MiB | 20 of 114 | measured, smoke |
| | | | | | | peak RSS in search-burst samples | see CSV (`search` leg); the overall maximum 21,648 KiB is an idle-leg sample | measured, smoke |
| | | | | | | unstripped binary run by the harness (CSV header `binary_bytes`) | 24,536,096 B | measured |
| | | | | | | stripped release binary (single manual `strip` of a copy + `stat`, not in the CSV) | 16,881,056 B | single manual stat |
| | | | | | | invariant failures / errors | 0 / 0; serve reaped on idle timeout; checkpoint after restart OK; fixture fetch leg `policy_refused` (expected in release) | measured, smoke |
| 30 MB gate | | | | | 1 | core RSS (`furrowly mcp`) <= 30 MB | 22.2 MB maximum, 1 run | met on this smoke on macOS only; not a gate result (needs release profiles on all OSes and >= 3 runs) |
| 20 MB stretch | | | | | 1 | core RSS <= 20 MB | max 22.2 MB (21.14 MiB); 20 of 114 idle-leg samples above 20 MiB | NOT MET on the maximum; inconclusive for a settled idle plateau |

Raw samples: `docs/benchmarks/h6-smoke-2026-12-11.csv` (machine hostname redacted by the coordinator).

Reading: the 10-minute smoke shows `furrowly mcp` first idle RSS of 14.11 MiB and a maximum of 21.14 MiB (22.2 MB). That is under the 30 MB required limit on this one run and above the 20 MB stretch figure at its maximum; whether MB or MiB is used changes the stretch verdict for the lower samples, so no stretch claim is made. The size and RSS rows are separate: binary size is checked against 18,000,000 B (16,881,056 B stripped, single manual stat on a pre-commit tree; re-measure on the final tree). The 4-8 h short soak has NOT RUN: this was a 10-minute harness smoke only. The `soak --hours 4` mode exists but its fixture crawl/refresh legs are refused by SSRF policy in the release binary, and it has no monitor/dataset, provider-failure, browser or model cold/warm workload, so it does not yet cover the planned mixed workload. Two 1-minute harness-validation runs by the implementer on the pre-H7 binary (idle 11-14.2 MiB) are not acceptance results and are not counted above. Harness fixes made after this smoke (stripped-size and sha256 recorded in the CSV header, `failed` vs `policy_refused` labelling, locked error counter) are not reflected in the CSV; `%cpu` is a lifetime average from `ps` and `lsof` fd counts include non-descriptor lines.

Allocation/duplicate-dependency profile: the size task (`opt-level = "z"` for http/api/cli) already landed on this branch (16,864,320 B at its merge; 16,881,056 B on the single manual stat above). `cargo tree --duplicates` shows `base64` (0.13/0.22/0.23), `sha2` (0.10/0.11) and `rand` (0.9/0.10) duplicated; no trim was applied in H6 because no safe one-line win was identified and the stripped size is 1,118,944 B under the cap on the single manual stat above.

## H7 non-UI - macOS install mechanics (2026-12-11, updated after review)

Not a benchmark; recorded as evidence for the checklist. Run on macOS 27.2.1 arm64 in a temp HOME by the implementer (not independently checkable from the repo): `scripts/macos/uninstall.sh --self-test` and `scripts/macos/make-release-archive.sh --self-check`, plus `furrowly mcp config --client claude` dry-run/apply by hand. After review, both scripts and `mcp_config.rs` were changed (uninstall keeps data unless `--yes --delete-data`; the archive adds licences, the worker, ad-hoc signing and a `.tar.gz`; the config writer edits the file text in place, keeps key order and permissions and writes atomically). The reviewed changes were verified on Linux only: the two script self-tests and the `furrowly-cli` unit tests passed there; they have NOT been re-run on macOS, `codesign` was not exercised, and the macOS binary was never run after strip. A full clean-machine install, an upgrade, and Windows/Linux installs are NOT RUN. Nothing is notarized.
