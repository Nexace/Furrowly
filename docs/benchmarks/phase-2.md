# Phase 2 Benchmarks

Measured on the final Phase 2 code with `scripts/bench-phase2.sh`. Rerun it after any later change to the crawler, worker or storage code.

| | |
| --- | --- |
| Machine | Apple M5, 16 GB RAM |
| OS | macOS 27.2 (Darwin 27.2.0, arm64) |
| Rust | rustc 1.99.0 |
| Build | `cargo build --release` (`lto = true`, `codegen-units = 1`, `opt-level = "s"`, `strip = true`; unwinding panics) |
| Page mix | 500 generated HTML pages (5–50 KB) and 20 generated PDFs, spread over 10 path prefixes, served by in-process mock servers |
| Isolation | `Isolation::Process`: the example's own binary re-run as `__worker`, one child, 512 MiB limit |

## Results

| Measurement | Spec target | Result | Pass |
| --- | --- | --- | --- |
| Crawl of 520 documents, pages indexed | 520 | 520 indexed, 0 failed, 1.49 s | pass |
| Crawl peak RSS, parent plus worker (includes the in-process mock servers) | 100–200 MB | 44.0 MB (43.1 MB in an earlier run) | pass |
| Idle process | none resident | no `furrowly` process after a background run | pass |
| `furrowly crawl --background`, nothing due, wall time | under 0.5 s | 0.174 s (0.439 s on the first run after a build; see caveats) | pass, with margin only when warm |
| `furrowly crawl --background`, nothing due, peak RSS | n/a | 11.3 MB | n/a |
| `furrowly crawl --background`, nothing due, pages fetched | 0 | 0 | pass |
| Release binary size | under 15 MB | 11.7 MB (11,699,840 bytes; Phase 1 was 7.8 MB, the PDF, feed, brotli and worker code add 3.9 MB) | pass |
| Simulated week (`refresh_stays_within_budgets_over_simulated_week`) | daily bandwidth <= cap, DB <= budget | passes: peak DB about 2.2 MB of 3 MB, busiest day 276 KB of 2 MB, snapshots recorded for changed pages, unchanged pages answered 304 | pass (see caveats) |

## Caveats

- **The no-op background run is close to its target on a cold start.** The first run after a fresh build took 0.439 s (macOS first-launch checks); warm runs took about 0.17 s. Re-measure on slower disks and on Linux and Windows.
- **The crawl is short (about 1.5 s), so the 200 ms RSS sampler takes roughly seven samples** and could miss a brief spike. The figure also includes the two in-process mock servers, so the crawler alone is smaller.
- **The week simulation does not reach the eviction or daily-cap branches.** Refresh intervals double on every 304, so most days after day 3 fetch almost nothing, and the DB stayed under budget. Those branches are covered by the unit tests in `evict.rs`, `budget.rs` and the crawler tests, not by this scenario. The test starts its manual clock at noon UTC of the real date because `last_accessed` is stamped with the wall clock (open item B in the ledger).
- **Linux and Windows were not measured.** The benchmark script's Linux branch (`/usr/bin/time -v`, `pgrep -P`) has not been run, Windows prints "skipped", and the Linux and Windows code paths (worker limits, power samplers) have only been checked by reading until CI runs.
- **One daily-cap overshoot remains by design:** a download that crosses its byte cap is counted in full, so the 250 MB cap can be exceeded by at most one network chunk.
