# Phase 5 benchmarks

Offline evaluation of the optional local reranker (`furrowly-rerank`, MS MARCO MiniLM-L6 int8 cross-encoder) against Furrowly's BM25 and Tantivy. Produced by `scripts/eval.sh` and `furrowly-eval`, measured 2026-12-07/08. The shipped-settings rows below come from one clean end-to-end `scripts/eval.sh` run; the first run, the sweep and the earlier 10/128 runs (which measured +52.0 ms and +63.4 ms added p95; ranking is deterministic and only latency varies) are kept for the record.

## Offline results (shipped settings: 10 candidates, 128 tokens)

One clean `scripts/eval.sh` run from empty indexes (the script's defaults are the shipped settings).

| system | dataset | nDCG@10 | MRR@10 | R@10 | p50 ms | p95 ms | cold ms | disk MiB | peak RSS MB (10^6 bytes) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| furrowly-bm25 | nq-10k | 0.690 | 0.631 | 0.900 | 31.6 | 38.1 | n/a | 19.5 | n/a |
| furrowly-rerank | nq-10k | 0.817 | 0.804 | 0.900 | 84.7 | 92.3 | 250 | 42.3 | 137.4 |
| tantivy-bm25 | nq-10k | 0.680 | 0.619 | 0.889 | 0.8 | 1.1 | n/a | 3.5 | n/a |
| furrowly-bm25 | nq-1k | 0.736 | 0.676 | 0.932 | 2.4 | 3.1 | n/a | 2.2 | n/a |
| furrowly-rerank | nq-1k | 0.821 | 0.798 | 0.932 | 64.4 | 68.3 | 762 | 25.0 | 137.4 |
| tantivy-bm25 | nq-1k | 0.740 | 0.667 | 0.984 | 0.2 | 0.3 | n/a | 0.5 | n/a |

nq-10k furrowly-rerank settings: candidates 10, max_seq_len 128
nq-1k furrowly-rerank settings: candidates 10, max_seq_len 128

## Reranker gate: PASS

| Criterion | Required | Measured |
| --- | --- | --- |
| nDCG@10 gain over `furrowly-bm25`, nq-1k | at least +0.030 | +0.085 |
| 95% CI lower bound of that gain, nq-1k (10,000 paired resamples, seed 42) | above 0 | +0.041 |
| nDCG@10 gain over `furrowly-bm25`, nq-10k | at least +0.030 | +0.127 |
| 95% CI lower bound of that gain, nq-10k | above 0 | +0.112 |
| warm p95 latency added over `furrowly-bm25`, nq-10k | at most 150 ms | +54.2 ms (92.3 vs 38.1 ms) |
| worker peak RSS | at most 500 MB (10^6 bytes) | 137.4 MB |

Cold start (spawn, model load, first call) is reported, not gated: 250 ms on nq-10k and 762 ms on nq-1k (it varied between 246 and 762 ms across runs, including the earlier ones).

### How the settings were chosen

The plan's defaults (30 candidates, 256-token cap) beat the quality criteria but failed latency, so a tuning sweep followed. Only the latency knobs changed; the gate thresholds did not. The shipped config is the largest candidate count whose p95 stays at least about 30% under the 150 ms limit.

First run, 30 candidates and 256 tokens: **gate FAIL** on latency.

| system | dataset | nDCG@10 | MRR@10 | R@10 | p50 ms | p95 ms | cold ms | disk MiB | peak RSS MB (10^6 bytes) |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| furrowly-bm25 | nq-10k | 0.690 | 0.631 | 0.900 | 29.1 | 35.7 | n/a | 19.5 | n/a |
| furrowly-rerank | nq-10k | 0.859 | 0.844 | 0.942 | 385.3 | 428.4 | 555 | 42.3 | 403.7 |
| tantivy-bm25 | nq-10k | 0.680 | 0.619 | 0.889 | 0.7 | 1.0 | n/a | 3.5 | n/a |
| furrowly-bm25 | nq-1k | 0.736 | 0.676 | 0.932 | 2.5 | 3.2 | n/a | 2.2 | n/a |
| furrowly-rerank | nq-1k | 0.856 | 0.832 | 0.968 | 385.5 | 401.8 | 1055 | 25.0 | 385.0 |
| tantivy-bm25 | nq-1k | 0.740 | 0.667 | 0.984 | 0.2 | 0.3 | n/a | 0.5 | n/a |

Failed criterion: nq-10k p95 added +392.7 ms (limit 150 ms). Quality criteria passed (nDCG@10 gain +0.120 on nq-1k and +0.169 on nq-10k; CI lower bounds +0.072 and +0.153), and worker peak RSS was 403.7 MB.

Sweep on nq-10k (128-token cap, same index and queries):

| Candidates | p50 ms | p95 ms | p95 added | nDCG@10 gain (95% CI) | Worker RSS |
| --- | --- | --- | --- | --- | --- |
| 20 | 142.8 | 206.4 | +170.7 ms (fails) | +0.146 [0.130, 0.164] | 185 MB |
| 15 | 101.2 | 165.8 | +130.1 ms (thin margin) | +0.140 [0.124, 0.157] | 167 MB |
| 10 | 72.1 | 87.7 | +52.0 ms | +0.127 [0.112, 0.142] | 138 MB |

Selecting the shipped setting after seeing the sweep is a form of tuning on the evaluation set. The gate thresholds were fixed beforehand, and the live track, run on different queries, was meant to be the check. It has not run (see Live track), so this selection is unchecked.

## Environment

- Machine: Apple M5, 10 cores, 16 GB RAM, macOS 27.2.1 (arm64).
- Rust 1.99.0, `cargo build --release` with the workspace profile (`lto = true`, `codegen-units = 1`, `opt-level = "s"`, dependencies `opt-level = "z"`).
- Reranker: ONNX Runtime through `ort` 2.0.0-rc.15, 4 intra-op threads, int8 model `model_qint8_arm64.onnx`.
- Datasets: BEIR Natural Questions subsets built by `furrowly-eval build-dataset` (algorithm: Task 7 in [docs/plans/phase-5.md](../plans/phase-5.md); seed 42; archive SHA-256 `2553bf7bfbab47b1436ca00a34bce57320e18e611fd00999a2a3a1b4714be752`, pinned from the first download). The committed manifests in `eval/datasets/` reproduce byte for byte: both datasets were rebuilt and matched.
- Timing: one discarded warm-up pass over all queries, then one timed pass. Only the retrieval call (plus rerank) is timed.

## Idle memory

`scripts/eval.sh idle` starts `furrowly mcp` over stdio against a small temporary index (3 documents), measures `ps` RSS, and checks that the worker process is gone after the unload window.

| State | RSS | Criterion |
| --- | --- | --- |
| Rerank disabled, 5 s after start | 13.3 MiB | baseline |
| Rerank enabled, one `search_local_index` call made, worker running | 14.4 MiB | n/a |
| Rerank enabled, after `idle_unload_secs + 5 s` (worker gone) | 14.4 MiB (+1.1 MiB over disabled) | at most disabled + 5 MiB: pass |

The test sets `idle_unload_secs = 5` (the default is 60), so the wait was 10 s. The +1.1 MiB includes the memory of one search as well as the reranker's own footprint. The `furrowly-rerank` process was alive after the search and gone after the idle window (checked by pid). The `phys_footprint` figure is 4.6 to 4.7 MB in both states. The index is tiny, so this says little about memory on a large index.

## Install sizes

| Artifact | Bytes | MB (10^6) |
| --- | --- | --- |
| `furrowly` (release) | 16,086,576 | 16.1 (15.3 MiB) |
| `furrowly-rerank` (release) | 21,013,856 | 21.0 |
| model `minilm-l6-int8` (installed files) | 23,912,270 | 23.9 |

**`furrowly` is over its 15 MB release target, and was before this phase.** Built from the commit Phase 5 started on (`a441a2e`, the merged Phase 2 to 6 work) with the same profile, `furrowly` was 15,506,896 bytes. Phase 6 had measured 14,744,736 bytes at its own commit, so the overage came in with later merges, not with Phase 5. Phase 5 adds 579,680 bytes (+3.7%) to reach 16,086,576. `ort`, `tokenizers` and `tantivy` are not in `furrowly`'s dependency tree. Which Phase 5 code accounts for the 0.58 MB has not been measured. Not fixed in this phase; see Known limitations.

## Link table disk cost

The live index was not available (see Live track), so there is no measurement on a real index. A synthetic estimate with the real schema (`WITHOUT ROWID`, primary key `(src_doc_id, dst_url)`, plus the `links_dst` index): 80,000 links over 2,000 documents, random URLs of about 50 characters and 1 to 4 short anchor words, came to **about 134 bytes per link** in total (`scripts/link-cost-estimate.py`). At the 100-links-per-document cap that is roughly 13 KB per document for URLs of that length, and more for longer URLs. The table counts toward the storage budget.

## Research budget

Not measured with live search (see Live track). The budget invariants are covered by wiremock tests: `max_tokens` holds for the final `to_agent_text()` at budgets from 500 to 16,000 (including a 500-character escape-heavy query), `max_fetches` is never exceeded, and a 5 s budget returned within 6 s (the test's bound). The `max_tokens` cases are unit tests and the others use wiremock. These test the loop, not the real web.

## Live track

Not run. DuckDuckGo, the default search provider, blocked this machine's requests ("provider blocked the request"), so `furrowly-eval live seed` indexed 0 pages from the 20 queries. Because of that, the live-index link cost, the research budget on real queries and the three-judge comparison are all missing from this report. 

## Known limitations

- Reranking only reorders the top 10 candidates, so recall@10 equals BM25's (0.900 on nq-10k, 0.932 on nq-1k). The gain is in ranking within the top 10 (nDCG@10, MRR@10), not in finding documents BM25 missed.
- Unjudged sibling documents are counted as non-relevant, so absolute nDCG values are not comparable with published BEIR numbers.
- The random filler documents are easier than real web noise, and Wikipedia passages stand in for web pages.
- The shipped setting was chosen on the same data it was measured on (see above).
- The release binary is over its 15 MB target (see Install sizes).
- Numbers come from one machine. Windows and Linux are not measured. The worker's 600 MiB address-space limit on Linux has not been tested with the real model.
- p95 varies between runs (the same config measured +52.0, +54.2 and +63.4 ms added).
