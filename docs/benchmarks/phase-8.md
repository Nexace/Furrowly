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

## Final tree, cloud container (2026-12-15)

Commit 2c15617 (`phase-8`, after the final whole-branch review fixes). Linux x86_64, 4 cores, cloud container, running as root, proxy environment unset (`scripts/noproxy.sh`), `furrowly-rerank` excluded (its ONNX Runtime download is blocked here, R17). Build env: `CARGO_TARGET_DIR=/home/user/cargo-target CARGO_INCREMENTAL=0`. No live network fetch, model download or Mac-only run was made. Per R27 the size cap is a macOS arm64 gate, so every Linux size below is informational only.

| suite | commit | OS | hardware | corpus | runs | metric | value | status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| clippy | 2c15617 | Linux x86_64 | 4 cores, cloud container | n/a | 1 | `cargo clippy --workspace --exclude furrowly-rerank --all-targets -- -D warnings` | clean | measured (coordinator) |
| workspace tests | 2c15617 | Linux x86_64 | 4 cores, cloud container | test fixtures | 1 | `scripts/noproxy.sh cargo test --workspace --exclude furrowly-rerank --no-fail-fast` | 96 suites (90 test executables + doc tests): 2613 passed, 2 failed, 6 ignored | measured (coordinator); the 2 failures are environmental and also fail on the base: `fetch_bytes_respects_cap_without_content_length` (decoding error in this sandbox), `mixed_dns_answer_uses_only_public` (needs IPv6 loopback). Root-skipped: `fault_matrix` and `doctor` read-only directory checks print `SKIPPED (root)` and count as passed (NOT RUN). furrowly-rerank tests NOT RUN |
| targeted gate tests | 2c15617 | Linux x86_64 | 4 cores, cloud container | test fixtures | 1 | per-target runs behind the H1, H2, H3, H4, H5, H8 checklist rows (furrowly-core lib + 25 test targets, furrowly-http lib + 9, furrowly-api lib + 4, furrowly-cli bin + 9, `extensions/browser` `filter.test.js`) | core lib 1118 passed (1 ignored); every other target passed except the 2 environmental failures above; extension 3/3; per-target counts in docs/launch-checklist.md | measured |
| release size (informational, R27) | 2c15617 | Linux x86_64 | 4 cores, cloud container | n/a | 1 | `cargo build --release -p furrowly-cli`, copy, `strip`, `stat -c %s` | 22,456,560 B stripped (29,291,496 B unstripped) | informational; not the 18,000,000 B gate |
| release size (gate, 18,000,000 B) | afe4144 | macOS 27.2.1 arm64 | the user's Mac | n/a | 1 | `cargo build --release -p furrowly-cli`, copy, `strip`, `stat -f %z` | 17,245,776 B stripped (25,022,016 B unstripped) | measured; PASS, 754,224 B under the cap |

Linux x86_64 stripped size history on this branch (same method and machine; from docs/plans/phase-8-ledger.md Step 3 and docs/plans/phase-8-reports/; all informational, R27):

| point | commit | stripped size | delta |
| --- | --- | --- | --- |
| R27 base | bb85e94 | 22,284,784 B | |
| D1 SearXNG redirect guard (fix round 1 tip, b1fc31a..cd54559 per ledger) | not pinned in d1-report.md | 22,286,192 B | +1,408 B vs bb85e94 |
| D2 end-to-end deadline (fix round 1 tip, 7dc2920..575324d per ledger) | not pinned in d2-report.md | 22,323,056 B | +38,272 B vs bb85e94 (before D1 merged) |
| phase-8 before D3 | c9ca8b0 | 22,324,592 B | |
| D3 embed_skip / eligible-id cap | a6b378d | 22,350,320 B | +25,728 B vs c9ca8b0 |
| D4 restore (fix round 1) | 70e8ee4 | 22,334,192 B | +7,808 B vs 8d57d07 (22,326,384 B) |
| D5 small fixes | 1382e7e | 22,382,960 B | about +48,768 B vs the D4 merge |
| F1 final-review fixes, round 1 | bb6e5a2 | 22,424,944 B | +41,984 B vs 16cbea5 (22,382,960 B) |
| F1 round 2 / 3 / 4 / 5 | per f1-report.md | 22,430,960 / 22,434,160 / 22,458,096 / 22,456,560 B | +6,016 / +3,200 / +23,936 / -1,536 B |
| final tree (re-measured here) | 2c15617 | 22,456,560 B | 0 B vs F1 round 5 |

## Real-model checks (macOS arm64, Apple M5, 2026-12-15, tree afe4144)

Both models installed with `furrowly models install` (checksum-verified). Measured results are in the H6 model rows of [docs/launch-checklist.md](../launch-checklist.md): `furrowly-rerank` tests with the real models (38 passed: lib 8, limits 1, worker 29), worker peak RSS about 370 MB for the 64-document stress request (reranker and embedder, 3 runs each), `scripts/eval.sh idle` (3 runs, 1 FAIL and 2 PASS against a noisy baseline), and a 2,000-document synthetic-corpus latency smoke (semantic p95 3.98 ms, keyword p95 1.02 ms). The 10K NQ run is not included.

NOT RUN, need the user's Mac (or approval):

- 10K keyword p95 <= 30 ms and semantic p95 <= 50 ms, warm engine (cold reported separately).
- Idle RSS gate (30 MB required, 20 MB stretch): >= 3 runs on the final tree with the release profile.
- 300-URL live fetch acceptance (>= 95% usable content among accessible pages).
- 100K document scale run (1M skipped unless asked).
- 4 to 8 h short soak.
- Clean macOS install, upgrade and uninstall (and the archive, `codesign` and uninstall scripts on macOS).
- OpenCode MCP config shape check against a real OpenCode install.
- Firecrawl Local comparison: needs Docker and the user's approval.
- Token-savings agent evaluation: approved 2026-12-16; harness in `scripts/token-eval/` (self-test passes, no paid call made). Needs the Mac and a model key; the user chose Sonnet 5.5 through Claude Code with their Claude sign-in, no API key (2026-12-16), about $3.71 at list prices for 108 task runs, capped at $10 by `--max-usd`.
