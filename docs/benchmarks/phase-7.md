# Phase 7 benchmarks

Measured 2026-12-09 on the benchmark Mac (Apple M5, 10 cores, macOS), with `scripts/eval.sh semantic` and `furrowly-eval`. Task 40 adds the remaining sections (release sizes, monitors, Office parsing, team listener) to this file.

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
- **Latency is a proxy.** The "added latency" is hybrid p95 minus BM25 p95 from two separate runs, over the retrieval path only (query embedding, vector scan, fusion), after one full warm-up pass. It excludes Engine overhead (the embed timeout wrapper, queueing behind backlog embedding batches, cold model reload after the 60 s idle unload). It has not been re-measured end to end through the Engine yet; the Task 40 bench script measures it, and no number is claimed here.
- **Engine fusion pool.** The Engine fuses the BM25 top 50 with the vector top `semantic.candidates` (default 50), cut to twice the limit (deeper when the reranker's pool is). For a limit above 25 the BM25 side stays at 50, a smaller pool than keyword search alone returns; deeper pools were not evaluated.
- **Production differs from the measured system.** (1) Vectors match on model and dimensions only, not on the page's current content, so a changed page keeps scoring with its old vectors until the backlog re-embeds it. (2) The backlog loop runs only in `furrowly serve`; stdio `furrowly mcp` embeds each query but scans whatever vectors exist, which may be few or none. (3) Date, domain and language filters prune the vector hits after the top `semantic.candidates` are taken, so a narrow filter can leave fewer vector hits than that (BM25 filters inside SQL). (4) The reranker on the hybrid pool was not evaluated.
- **Small corpora.** The datasets hold 1,000 and 10,000 documents, about one passage each. The scan gate is measured on synthetic vectors at 300,000 passages; real indexes with many passages per document were not measured.
- **Worker RSS.** The 139.2 MB peak is from the evaluation embedding pass; the stricter worker test (64 texts of 4,000 characters at the default `--max-len` 256) peaked at 380.7 MB, also under the 500 MB limit.
- **Source-build only.** `furrowly-rerank` is not in the release downloads of the default install, so semantic search is available to source builds and installs that add the worker.
- **Decision.** `SEMANTIC_GATE_PASSED` is set to true, so `semantic.enabled = true` is accepted by `Config::validate`. Semantic search stays off by default.

Scan kernel measurements (Task 19, synthetic vectors, several machine loads, including the slow runs) are in the doc comment of `crates/furrowly-core/benches/vector_scan.rs`.
