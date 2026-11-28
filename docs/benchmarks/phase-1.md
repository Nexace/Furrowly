# Phase 1 Benchmarks

Measured on the Phase 1 branch before the MCP and CLI fix rounds finished; rerun `scripts/bench.sh` and `cargo bench -p furrowly-core --bench local_search` after the last merge.

| | |
| --- | --- |
| Machine | Apple M5, 16 GB RAM |
| OS | macOS 27.2.1 |
| Rust | rustc 1.99.0 |
| Build | `cargo build --release` (`lto = true`, `codegen-units = 1`, `opt-level = "s"`, `strip = true`, `panic = "abort"`) |
| Index for query benchmark | 1,000 generated documents, 400–1,500 words each, fixed-seed 5,000-word vocabulary, 20 fixed queries |

## Results

| Measurement | Result | Spec target | Pass |
| --- | --- | --- | --- |
| Release binary size | 6.7 MB (7,013,936 bytes) | under 15 MB | pass |
| Startup, warm (`furrowly status`, mean of 20) | 4.8 ms | under 300 ms | pass |
| Startup, cold (first run after build) | 442 ms | under 300 ms | **miss** |
| Local query, `search_docs(q, 10)` at 1,000 pages | 0.251 ms mean, 0.274 ms worst of 20 queries | under 50 ms | pass |
| Local query, `search_passages(q, 2000, 5)` at 1,000 pages | 0.238 ms mean, 0.267 ms worst of 20 queries | under 50 ms | pass |
| Search RAM (`furrowly search --mode local`, peak RSS) | 9.0 MB | 30–70 MB | below range, see caveat |
| Idle core RAM (`furrowly mcp` after 5 s, `footprint`) | 2.9 MB | 10–30 MB | below range, see caveat |

## Caveats

- **Cold start misses the target.** The 442 ms figure is the first execution after a fresh build, which includes macOS first-launch checks on the new binary. The warm figure is 4.8 ms. A cold run on an installed binary has not been measured.
- **RAM was measured on an empty index.** `scripts/bench.sh` uses a fresh data directory, so the 9.0 MB search RSS and the 2.9 MB idle footprint do not include a populated SQLite cache. Re-measure with the 1,000-page index before treating them as spec results.
- **`footprint` is not RSS.** The idle row uses macOS `footprint`, which reports dirty memory, so it is not directly comparable to the RSS target.
- **Query times are in-process.** The criterion numbers run against an open store and exclude process start-up and CLI output.
- **Single machine, single run.** One Apple Silicon laptop; Windows and Linux are not measured (the script skips RSS and footprint there).
