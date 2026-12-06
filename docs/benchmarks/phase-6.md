# Phase 6 Benchmarks

Measured on the final Phase 6 code with `scripts/bench-phase6.sh` (binary size, idle and batch RSS, browser timings) and `scripts/compat-smoke.sh` (official Firecrawl and Tavily SDKs against a local `furrowly api`). Rerun both after any later change to the API, browser, jobs or extraction code.

| | |
| --- | --- |
| Machine | Apple M5, 16 GB RAM |
| OS | macOS 27.2 (Darwin 27.2.0, arm64) |
| Rust | rustc 1.99.0 |
| Build | `cargo build --release` (`lto = true`, `codegen-units = 1`, `opt-level = "s"` for the workspace crates and `"z"` for every dependency, `strip = true`; unwinding panics) |
| Browser | Brave 158.1.100.59 (the only Chromium-family browser installed; Chrome itself was not run) |
| Batch scrape | 20 URLs from a local mock site, in-process router (`crates/furrowly-http/examples/api_bench.rs`) |

## Results

| Measurement | Target | Result | Pass |
| --- | --- | --- | --- |
| Release binary size | under 15 MB (Phase 2: 11.7 MB) | 14.7 MB (14,728,160 bytes) | pass |
| `furrowly api`, idle RSS after 5 s | 30–70 MB (spec search RAM) | 13.4 MB | pass |
| 20-URL batch scrape, peak RSS (includes the mock site) | 100–200 MB (Phase 2 crawl) | 19.1 MB; 20 of 20 pages in 0.99 s | pass |
| Browser cold launch to first rendered page | n/a | 0.63 s | n/a |
| 10 rendered scrapes, wall time | n/a | 1.41 s | n/a |
| 10 plain scrapes, wall time | n/a | 0.02 s | n/a |
| Browser processes, RSS (external to `furrowly`) | n/a | 408.9 MB | n/a |

### Compatibility smoke (`firecrawl-py==4.59.0`, `tavily-python==0.8.5`)

| Call | Result |
| --- | --- |
| firecrawl scrape | PASS (958 chars) |
| firecrawl map | PASS (1 link) |
| firecrawl crawl (limit 3, wait) | PASS (1 page) |
| firecrawl batch scrape | PASS (1 page) |
| firecrawl extract | PASS |
| tavily search | PASS, but 0 results (see caveats) |
| tavily extract | PASS (1 result) |

## Caveats

- **The release binary size needed work to meet its 15 MB target.** The first Phase 6 build was 16.0 MB (16,799,216 bytes; Phase 1 was 7.8 MB, Phase 2 11.7 MB). Building every dependency at `opt-level = "z"` (workspace crates stay at `"s"`) brought it to 14.83 MB, and `zstd` without its default features (`legacy`, `arrays`, `zdict_builder`) took it to 14.73 MB. Rejected: `rustls` with `ring` instead of `aws-lc-rs` saved only 0.49 MB and needs a manual provider install in `main`; `chrono` and `jsonschema` were already at `default-features = false`. The local search benchmark (`cargo bench -p furrowly-core --bench local_search`) showed no measurable difference between SQLite at `"z"` and at `"s"` (median ratio 0.995 over 44 queries).
- **The first smoke run failed crawl and batch scrape.** `firecrawl-py` raises "Unknown error occurred" when a status body lacks `success: true`. Furrowly's job status omitted it. Fixed in 43e4f88 with a regression test; the table above is the run after the fix.
- **Tavily search returned 0 results because DuckDuckGo rate-limited and then blocked this machine** ("rate limited" then "provider blocked the request"), not because of a Furrowly bug. The Tavily route drops provider notices, so an SDK user cannot see why a result list is empty.
- **The DuckDuckGo date-range check (Task 13, `live_date_range_is_honored`) was not run**: DuckDuckGo blocked this machine. Until it runs, treat DuckDuckGo date ranges as unverified.
- **Memory numbers are small because the workloads are small** (20 local pages, no JavaScript-heavy sites). The browser's own 409 MB is a separate process that exists only while a render or session is open and exits after `idle_secs`.
- **Linux and Windows were not measured.** CI has not run for this branch. The Windows-only drive-path test and the mixed-DNS proxy test (needs `::1`) have never run on those platforms.
- **Rendered-page timings use a local fixture**, so they exclude real network latency and heavy sites.
