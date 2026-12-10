# Phase 7 benchmarks

Measured 2026-12-09 on the benchmark Mac (Apple M5, 10 cores, macOS), with `scripts/eval.sh semantic` and `furrowly-eval`. The last section covers release sizes, resources, Office parsing, end-to-end semantic latency and the team listener.

## Semantic search evaluation and gate

Optional meaning-based search: `sentence-transformers/all-MiniLM-L6-v2` int8 ONNX (manifest `minilm-l6-embed-int8`, 384 dimensions, `max_seq_len` 256, Apache-2.0), run in the `furrowly-rerank` worker in embed mode. Passage vectors are quantized to int8 and scanned brute force in SQLite. Hybrid = reciprocal rank fusion (k 60) of the BM25 top 50 and the vector top 50, cut to 10.

### Runs

| run | when | result |
| --- | --- | --- |
| 1 | 2026-12-09, quiet machine, from empty indexes | **gate PASS** |

This is the only run of the gate. Nothing was tuned on `nq-1k` or `nq-10k`. The settings (RRF k 60, 50 + 50 candidates, 64 passages per document, `max_seq_len` 256) were fixed in the plan before the run. The only tuning that happened before the gate was on the scan kernel (Task 19), and it used synthetic vectors, not these datasets.

### Offline results

| system | dataset | nDCG@10 | MRR@10 | R@10 | p50 ms | p95 ms | cold ms | disk MiB | peak RSS MB (10^6 bytes) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| furrowly-bm25 | nq-10k | 0.690 | 0.631 | 0.900 | 14.3 | 17.2 | n/a | 19.5 | n/a |
| furrowly-hybrid-vec | nq-10k | 0.764 | 0.711 | 0.952 | 20.3 | 25.8 | 91 | 46.1 | 139.2 |
| furrowly-vec | nq-10k | 0.748 | 0.703 | 0.917 | 4.1 | 4.4 | 79 | 46.1 | 139.2 |
| furrowly-bm25 | nq-1k | 0.736 | 0.676 | 0.932 | 1.2 | 1.6 | n/a | 2.2 | n/a |
| furrowly-hybrid-vec | nq-1k | 0.793 | 0.726 | 1.000 | 3.0 | 3.6 | 73 | 25.1 | 123.5 |
| furrowly-vec | nq-1k | 0.792 | 0.735 | 0.968 | 1.2 | 1.4 | 74 | 25.1 | 123.5 |

### Gate: PASS

| Criterion | Required | Measured |
| --- | --- | --- |
| nDCG@10 gain of `furrowly-hybrid-vec` over `furrowly-bm25`, nq-1k | at least +0.030 | +0.057 |
| 95% CI lower bound, nq-1k (10,000 paired resamples, seed 42) | above 0 | +0.016 |
| nDCG@10 gain, nq-10k | at least +0.030 | +0.074 |
| 95% CI lower bound, nq-10k | above 0 | +0.059 |
| warm p95 added latency, nq-10k (proxy, see below) | at most 150 ms | +8.6 ms (25.8 vs 17.2 ms) |
| brute-force scan of 300,000 synthetic vectors, p95 | at most 100 ms | 76.4 ms (300,000 x 1 passage); 55.2 ms (30,000 documents x 10 passages) |
| embedding worker peak RSS | at most 500 MB | 139.2 MB (embed mode, 64 texts of 4,000 chars measured separately at 380.7 MB in the worker test) |
| vector bytes / BM25 index bytes, nq-10k | at most 1.0 | 0.214 (4,382,720 vs 20,475,904 bytes on disk) |

Embedding throughput: 254.6 passages/s on nq-10k (10,097 passages in 39.7 s) and 211.6 passages/s on nq-1k.

### What this does and does not show

- **Offline only.** The gate is measured on Natural Questions subsets, which are natural-language questions over Wikipedia passages, the kind of query dense retrievers are strongest on. **No live check was run**: nothing here confirms the gain on real agent queries or on a user's own index. The Phase 5 reranker's live track did not confirm its offline gain; treat the semantic gain the same way until a live run says otherwise.
- **Latency is a proxy.** The "added latency" in the table above is hybrid p95 minus BM25 p95 from two separate runs, over the retrieval path only (query embedding, vector scan, fusion), after one full warm-up pass. It excludes Engine overhead (the embed timeout wrapper, queueing behind backlog embedding batches, cold model reload after the 60 s idle unload). The end-to-end re-measurement through the Engine is in the last section: +6.7 ms added p95, in Local mode without live results.
- **Engine fusion pool.** The Engine fuses the BM25 top 50 with the vector top `semantic.candidates` (default 50), cut to twice the limit (deeper when the reranker's pool is). For a limit above 25 the BM25 side stays at 50, a smaller pool than keyword search alone returns; deeper pools were not evaluated.
- **Production differs from the measured system.** (1) Vectors match on model and dimensions only, not on the page's current content, so a changed page keeps scoring with its old vectors until the backlog re-embeds it. (2) The backlog loop runs only in `furrowly serve`; stdio `furrowly mcp` embeds each query but scans whatever vectors exist, which may be few or none. (3) Date, domain and language filters prune the vector hits after the top `semantic.candidates` are taken, so a narrow filter can leave fewer vector hits than that (BM25 filters inside SQL). (4) The reranker on the hybrid pool was not evaluated.
- **Small corpora.** The datasets hold 1,000 and 10,000 documents, about one passage each. The scan gate is measured on synthetic vectors at 300,000 passages; real indexes with many passages per document were not measured.
- **Worker RSS.** The 139.2 MB peak is from the evaluation embedding pass; the stricter worker test (64 texts of 4,000 characters at the default `--max-len` 256) peaked at 380.7 MB, also under the 500 MB limit.
- **Worker shipping.** The embedding worker is `furrowly-rerank` in embed mode. Per README.md (commit 1f8b22e), release archives ship `furrowly-rerank` next to `furrowly` (on macOS for Apple Silicon only; ONNX Runtime has no Intel Mac build), so semantic search needs the model install (`furrowly models install minilm-l6-embed-int8`) but not a source build. Source builds must build the worker themselves (`cargo build --release -p furrowly-rerank`).
- **Decision.** `SEMANTIC_GATE_PASSED` is set to true, so `semantic.enabled = true` is accepted by `Config::validate`. Semantic search stays off by default.

Scan kernel measurements (Task 19, synthetic vectors, several machine loads, including the slow runs) are in the doc comment of `crates/furrowly-core/benches/vector_scan.rs`.

## Release sizes, resources, parsing, latency, team listener

Measured with the Phase 7 benchmark script (`bench-phase7.md` in the final run's output directory). The table is the script's output, verbatim.

| Measurement | Target | Value | Result |
| --- | --- | --- | --- |
| Release binary size, `furrowly` | under 15 MB (15,000,000 B); Phase 6 end 14,744,736 B; Phase 5 end 16,086,576 B | 17824560 B, +3079824 B (+20.9%) vs Phase 6, +1737984 B (+10.8%) vs Phase 5 | MISS |
| Release binary size, `furrowly-rerank` (source-build worker) | n/a | 21163376 B | n/a |
| `furrowly serve`, idle RSS after 5 s, bare | 30-70 MB (spec search RAM) | 15.0 MB | PASS |
| `furrowly serve`, idle RSS after 5 s, 10 monitors (checks refused by the SSRF guard) | 30-70 MB | 16.8 MB | PASS |
| `furrowly serve`, idle RSS after 5 s, `team.bind` set (TLS) | 30-70 MB | 14.9 MB | PASS |
| Monitor check, CPU time per check (in-process, 20 KB page, parse included) | n/a | 0.70 ms CPU, 1.01 ms wall | n/a |
| Parse time, 200-page .docx (196040 bytes), cold / warm | under 30 s (worker timeout) | 25 ms / 6 ms | PASS |
| Worker peak RSS, 200-page .docx (sampled) | under 512 MiB (worker limit) | 13.0 MiB | PASS |
| Parse time, 5 MB .xlsx (5000000 bytes, 1 notice), cold / warm | under 30 s (worker timeout) | 107 ms / 92 ms | PASS |
| Worker peak RSS, 5 MB .xlsx (sampled) | under 512 MiB (worker limit) | 82.3 MiB | PASS |
| Embedding throughput, nq-10k (from eval.sh semantic) | n/a | 254.6 passages/s | n/a |
| Embedding backlog, worker peak RSS, nq-10k (from eval.sh semantic) | under 500 MB | 139.2 MB | PASS |
| Engine local search p50, semantic off, larger of 2 runs (10000 docs, 964 queries) | n/a | 17.20 ms | n/a |
| Engine local search p95, semantic off, larger of 2 runs | under 50 ms (Phase 1 local query target, set at 1,000 pages) | 21.40 ms | PASS |
| Engine local search p50, semantic on | n/a | 23.57 ms | n/a |
| Engine local search p95, semantic on (0 queries with a notice) | n/a (gate: added p95 <= 150 ms) | 28.10 ms | n/a |
| Added p95 latency of semantic search, end to end | at most 150 ms (semantic gate) | 6.70 ms | PASS |
| Team listener, TLS handshake (incl. TCP connect), first / median of 10 | n/a | 32.5 ms / 0.7 ms | n/a |
| Team listener, first search after the handshake, first / median of 10 | n/a | 1.2 ms / 0.3 ms | n/a |

### The one miss: `furrowly` binary size

**Update (Part 2, Gate B, 2026-12-10):** the project owner moved the size target from 15 MB to **18 MB (18,000,000 B)** and decided team mode stays in the default build. Against the new target the final Phase 7 build (17,907,328 B) passes by about 93 KB. The text below records the miss against the original 15 MB target as measured; no size reduction was done. `scripts/bench-phase7.sh` and `scripts/eval.sh` now use the 18 MB figure.

The release `furrowly` binary is 17,824,560 B against the 15,000,000 B target (2,824,560 B over). That is +1,737,984 B (+10.8%) over the 16,086,576 B Phase 5 figure and +3,079,824 B over the 14,744,736 B Phase 6 doc figure. The two baselines come from different commits, so they are not one series.

What grew it, per `cargo bloat --crates` (text section): `furrowly_core` 3.9 MiB, `furrowly_http` 525 KiB, the TLS stack for the team listener (rustls 243 KiB and `aws_lc_sys` 296 KiB) and the server side of hyper-util. The CLI dependency graph has no second TLS stack.

Cheap next steps from the final review, none done yet:

1. Diff `cargo bloat` at 9965acc against HEAD to see which crate's share moved.
2. Try `opt-level = "z"` for `furrowly-core` and `furrowly-http`, and check the result against the search benchmark before keeping it.
3. Later: a default-off `team` cargo feature, so a build without team mode carries no listener or TLS server code.

### Semantic latency through the Engine

The re-measurement owed above is done. Through `Engine::search_filtered` over nq-10k (10,000 documents, 964 queries), p95 is 28.10 ms with semantic search on against 21.40 ms with it off: +6.70 ms added p95, against the 150 ms limit. Caveat: this is Local mode without live results, so it does not cover a hybrid search that also waits on a search provider.
