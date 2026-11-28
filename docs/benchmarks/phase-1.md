# Phase 1 Benchmarks

Measured on the final Phase 1 code (after the whole-branch fix wave). Rerun `scripts/bench.sh` and `cargo bench -p furrowly-core --bench local_search` after any later change.

| | |
| --- | --- |
| Machine | Apple M5, 16 GB RAM |
| OS | macOS 27.2.1 |
| Rust | rustc 1.99.0 |
| Build | `cargo build --release` (`lto = true`, `codegen-units = 1`, `opt-level = "s"`, `strip = true`; unwinding panics) |
| Index for query benchmark | 1,000 generated documents, 400–1,500 words each, fixed-seed 5,000-word vocabulary, 22 fixed queries |

## Results

| Measurement | Result | Spec target | Pass |
| --- | --- | --- | --- |
| Release binary size | 7.8 MB (8,204,336 bytes; `panic = "abort"` was dropped so a panic on a hostile page cannot kill the MCP server) | under 15 MB | pass |
| Startup, warm (`furrowly status`, mean of 20) | 4.8 ms | under 300 ms | pass |
| Startup, cold (first run of a fresh binary copy, 3 runs, quiet machine) | 417 ms, 122 ms, 115 ms | under 300 ms | pass on 2 of 3; the first-ever run of a binary is slow (macOS first-launch checks) |
| Local query, `search_docs(q, 10)` at 1,000 pages | about 0.25 ms mean, 0.285 ms worst of 22 queries (2 use the most common words) | under 50 ms | pass |
| Local query, `search_passages(q, 2000, 5)` at 1,000 pages | about 0.24 ms mean, 0.277 ms worst of 22 queries | under 50 ms | pass |
| Search RAM (`furrowly search --mode local`, peak RSS) | 14.0 MB on a 1,000-document, 3,701-passage, 28 MB index (9.3 MB on an empty index) | 30–70 MB | pass (under range) |
| Idle core RAM (`furrowly mcp` after 5 s, `footprint`) | 3.0 MB | 10–30 MB | below range, see caveat |

## Caveats

- **First-ever launch of a binary can miss the cold-start target.** The first run of a never-launched binary took 417 ms, which includes macOS first-launch checks; later fresh copies took about 120 ms and warm runs 4.8–13 ms. The 702 ms figure from `scripts/bench.sh` overlapped a review subagent and is not representative.
- **Idle RAM was measured on an empty index.** `scripts/bench.sh` uses a fresh data directory, so the 3.0 MB idle `footprint` excludes a populated SQLite cache. Search RSS was also measured on a populated 1,000-document index (14.0 MB).
- **`footprint` is not RSS.** The idle row uses macOS `footprint`, which reports dirty memory, so it is not directly comparable to the RSS target.
- **Query times are in-process.** The criterion numbers run against an open store and exclude process start-up and CLI output.
- **Single machine, single run.** One Apple Silicon laptop; Windows and Linux are not measured (the script skips RSS and footprint there).
