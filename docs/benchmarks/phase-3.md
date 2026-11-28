# Phase 3 Benchmarks

Measured on the final Phase 3 code with `scripts/bench-phase3.sh` (live docs.rs index, 10,000-document pack round trip) and `cargo bench -p furrowly-core --bench docs_pack` (criterion). Rerun both after any later change to docs indexing, pack, search or storage code.

| | |
| --- | --- |
| Machine | Apple M5, 16 GB RAM |
| OS | macOS 27.2 (Darwin 27.2.0, arm64) |
| Rust | rustc 1.99.0 |
| Build | `cargo build --release` (`lto = true`, `codegen-units = 1`, `opt-level = "s"`, `strip = true`; unwinding panics) |
| Live index | `crates:tokio@1.47.1` from docs.rs (rustdoc JSON format 54), one run, real network |
| Generated pack | 10,000 documents of 2–6 KB, one package (`crates:benchdemo@1.0.0`), fixed-seed generator |

## Results

| Measurement | Target | Result | Pass |
| --- | --- | --- | --- |
| `furrowly docs index crates:tokio@1.47.1`, peak RSS (live) | spec normal search 30–70 MB (indexing is not normal search) | 39.3 MB; 335 documents in about 1.4 s | n/a (inside the normal-search range) |
| Pack export, 10,000 documents | 10,000 | 10,000 documents, 93.5 MB uncompressed, 12.8 MB file (13,387,589 bytes) | pass |
| Pack import into an empty data dir, wall time | n/a | 2.74 s | n/a |
| Pack import, peak RSS | n/a | 36.3 MB | n/a |
| Pack import, `db_bytes` | n/a | 131.1 MB (137,482,240 bytes) | n/a |
| Import factor, `db_bytes / uncompressed_bytes` | `IMPORT_SIZE_FACTOR` 1.5 ± 20% | 1.47 | pass; the constant stays 1.5 |
| `search_package_passages`, 1,000 documents in 10 packages, 20 queries | n/a | 117–166 µs per query (Phase 1 unscoped search: about 250 µs on 1,000 documents) | n/a |
| `rustdoc_documents`, itoa 1.0.19 fixture (format 61) | n/a | 0.64 ms | n/a |
| Write and fully read back a 10,000-document pack (`PackWriter` then `read_documents`) | n/a | 1.74 s | n/a |

## Caveats

- **Rustdoc JSON format range.** docs.rs serves JSON only for builds since 2025-05-23, in formats that differ by build date: tokio 1.47.1 is format 54, itoa 1.0.19 is format 61. The first version of the reader refused anything below 61 and silently fell back to the 500-page crawl for every older-format crate; this benchmark found it. `MIN_RUSTDOC_FORMAT` is now 45 and both formats are checked against real docs.rs output, but formats 45–53 and anything above 61 are untested. A document the reader cannot parse still falls back to the crawl.
- **Versions built before 2025-05-23 have no JSON.** `crates:tokio@1.40.0` returns 404 and takes the polite crawl fallback (500 pages, per-host delay), which runs for many minutes; the benchmark pins a newer version for that reason.
- **The tokio RSS is one live run.** It includes HTTP, zstd decoding of a 5.9 MB JSON document and SQLite writes. Crates with much larger rustdoc JSON (up to the 128 MiB decoded cap) were not measured; the parser holds the whole JSON in memory, so those would use far more.
- **The package-scoped search benchmark uses a small corpus.** The scoped query filters after FTS ranking (`ranked()` has no `LIMIT`), so time grows with the number of matching passages across the whole index, not with the package size. Re-measure at 100,000 passages before relying on it.
- **Generated documents compress well.** The 7.3× pack compression (93.5 MB to 12.8 MB) reflects the generator's limited vocabulary; real documentation will compress less. The import factor (1.47) is a ratio of database size to uncompressed text and is less sensitive to this.
- **Linux and Windows were not measured.** The script's Linux branch (`/usr/bin/time -v`) has not been run and the script exits early on Windows.
- **One unexplained test failure.** A single `scripts/check.sh` run during development printed `CHECK FAILED: test`; its output was cut off and three later runs were green. It may be a timing-sensitive test under load.
