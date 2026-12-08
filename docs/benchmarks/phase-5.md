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

Selecting the shipped setting after seeing the sweep is a form of tuning on the evaluation set. The gate thresholds were fixed beforehand, and the live track, run on different queries, was meant to be the check. The live track (below) found no gain over plain hybrid, so this selection is not confirmed on live search.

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

Measured on the live index (171 documents): the `links` table and its `links_dst` index take **737,280 bytes for 2,564 links, about 288 bytes per link, 8.8% of that 8.4 MB database**. `graph rebuild` changed nothing in size, because links are written when a page is indexed. A synthetic estimate with random 50-character URLs gave about 134 bytes per link (`scripts/link-cost-estimate.py`); real URLs are longer and the table is small, so use the measured figure. At the 100-links-per-document cap this is roughly 29 KB per document. The table counts toward the storage budget.

## Research budget

`furrowly research --json` with the default budget (8 fetches, 6,000 tokens, 45 s) on the first 10 live queries, via Tavily, against an index already seeded with most of those pages (so many sources came from the local cache, not new fetches). All 10 stayed within the limits (`used.est_tokens` at most 5,957, wall time at most 31.1 s against the 46 s bound):

| Query | elapsed ms | est_tokens | fetches | sources | comparisons |
| --- | --- | --- | --- | --- | --- |
| rust std collections hashmap documentation | 3,470 | 5,945 | 6 | 10 | 6 |
| python asyncio task group documentation | 2,665 | 5,911 | 4 | 10 | 2 |
| sqlite foreign key pragma documentation | 5,700 | 5,580 | 6 | 10 | 1 |
| git rebase interactive documentation | 4,114 | 5,957 | 3 | 10 | 0 |
| javascript array reduce mdn | 815 | 4,943 | 3 | 10 | 1 |
| kubernetes liveness probe configuration | 1,307 | 5,626 | 4 | 8 | 4 |
| postgresql index types documentation | 7,010 | 5,140 | 1 | 7 | 1 |
| photosynthesis light dependent reactions | 31,039 | 5,789 | 4 | 10 | 0 |
| periodic table atomic number definition | 2,618 | 5,296 | 4 | 10 | 3 |
| plate tectonics subduction zone | 470 | 3,852 | 4 | 10 | 0 |

One run took 31 s; I did not investigate why. Cold-index timings (every page fetched fresh) were not measured.

## Live track (informational, 2026-12-08)

Does the offline gain carry over to real search results? Twenty fixed public queries (`eval/live-queries.txt`: programming docs, science, how-to) were searched live through Tavily, and every result page was fetched and indexed into a throwaway local index (160 pages indexed, 16 skipped, 24 failed, mostly 403s from sites that block automated fetches). Three systems then answered the 20 queries: `metasearch-baseline` (live results only), `furrowly-hybrid` (local index merged with live results) and `furrowly-hybrid-rerank` (the same with the reranker, 10 candidates and 128 tokens). The top 10 of each were pooled (236 distinct query-page pairs, shuffled, no system labels) and graded 0, 1 or 2 by three independent **model** judges: a Claude Sonnet 5.5 subagent, DeepSeek V4.1 Flash (max effort, via OpenCode) and Gemini 4 Neon (medium effort, via the Antigravity CLI). Each judge saw the query, title, URL and a page excerpt of up to 1,500 characters; 90 of the 236 pairs had no page text (their pages could not be fetched), so those were graded from the URL alone. Search went through Tavily only (no other provider was configured); `furrowly-eval live` reads the key from `~/.config/furrowly-eval/tavily.key` or `FURROWLY_EVAL_TAVILY_KEY_FILE`, and the key file used for this run was deleted afterwards.

**Result: the reranker's gain does not show up here.** Against plain hybrid, reranked hybrid is +0.003 to +0.009 nDCG@10 under every judge, and every 95% confidence interval includes zero. Both beat the metasearch baseline by about +0.11 to +0.13 with intervals above zero, but that comparison is flattered: the local index was seeded from the baseline's own results, so hybrid holds the same pages and mainly differs in ranking and merging.

### Scores per judge

#### claude

236 graded pairs.

| system | nDCG@10 | MRR@10 | judged coverage | queries scored | queries excluded |
|---|---|---|---|---|---|
| furrowly-hybrid | 0.930 | 0.967 | 1.000 | 20 | 0 |
| furrowly-hybrid-rerank | 0.937 | 1.000 | 1.000 | 20 | 0 |
| metasearch-baseline | 0.806 | 1.000 | 1.000 | 20 | 0 |

Paired bootstrap of nDCG@10, furrowly-hybrid-rerank minus the system (10000 resamples, seed 42, 95% CI).

| versus | mean difference | 95% CI |
|---|---|---|
| furrowly-hybrid | +0.007 | [-0.009, +0.029] |
| metasearch-baseline | +0.132 | [+0.079, +0.184] |

#### deepseek

236 graded pairs.

| system | nDCG@10 | MRR@10 | judged coverage | queries scored | queries excluded |
|---|---|---|---|---|---|
| furrowly-hybrid | 0.915 | 0.967 | 1.000 | 20 | 0 |
| furrowly-hybrid-rerank | 0.925 | 1.000 | 1.000 | 20 | 0 |
| metasearch-baseline | 0.819 | 1.000 | 1.000 | 20 | 0 |

Paired bootstrap of nDCG@10, furrowly-hybrid-rerank minus the system (10000 resamples, seed 42, 95% CI).

| versus | mean difference | 95% CI |
|---|---|---|
| furrowly-hybrid | +0.009 | [-0.013, +0.036] |
| metasearch-baseline | +0.106 | [+0.053, +0.158] |

#### gemini

236 graded pairs.

| system | nDCG@10 | MRR@10 | judged coverage | queries scored | queries excluded |
|---|---|---|---|---|---|
| furrowly-hybrid | 0.930 | 0.967 | 1.000 | 20 | 0 |
| furrowly-hybrid-rerank | 0.934 | 1.000 | 1.000 | 20 | 0 |
| metasearch-baseline | 0.827 | 1.000 | 1.000 | 20 | 0 |

Paired bootstrap of nDCG@10, furrowly-hybrid-rerank minus the system (10000 resamples, seed 42, 95% CI).

| versus | mean difference | 95% CI |
|---|---|---|
| furrowly-hybrid | +0.003 | [-0.013, +0.026] |
| metasearch-baseline | +0.107 | [+0.054, +0.157] |

#### consensus (majority grade over the three judges)

| system | nDCG@10 | MRR@10 | judged coverage |
|---|---|---|---|
| furrowly-hybrid | 0.929 | 0.967 | 1.000 |
| furrowly-hybrid-rerank | 0.934 | 1.000 | 1.000 |
| metasearch-baseline | 0.817 | 1.000 | 1.000 |

Reranked minus hybrid: +0.005, 95% CI [-0.012, +0.028]. Reranked minus baseline: +0.117, [+0.062, +0.171].

### Judge agreement

| judge A | judge B | pairs graded by both | exact agreement | Cohen's kappa |
|---|---|---|---|---|
| claude | deepseek | 236 | 0.890 | 0.800 |
| claude | gemini | 236 | 0.886 | 0.793 |
| deepseek | gemini | 236 | 0.886 | 0.785 |

All 3 judges, pairs graded by all: n = 236, exact agreement 0.831, Fleiss' kappa 0.792.

The judges are models and often share training data, so their agreement is not human inter-annotator agreement.

Caveats: only 20 queries; most grades are 1 or 2, so nDCG@10 sits near its ceiling (0.92 to 0.94) and has little room to separate the two Furrowly systems; the pool contains only pages returned by these three systems, so it cannot show gains from pages none of them returned; the 90 URL-only pairs are weaker evidence; and the three systems ran their live searches minutes apart, so live results may differ between runs. Because the offline gate passed and this check shows no gain on real results, treat the reranker as a measured improvement on a controlled benchmark that has not been confirmed on live search.

## Known limitations

- Reranking only reorders the top 10 candidates, so recall@10 equals BM25's (0.900 on nq-10k, 0.932 on nq-1k). The gain is in ranking within the top 10 (nDCG@10, MRR@10), not in finding documents BM25 missed.
- Unjudged sibling documents are counted as non-relevant, so absolute nDCG values are not comparable with published BEIR numbers.
- The random filler documents are easier than real web noise, and Wikipedia passages stand in for web pages.
- The shipped setting was chosen on the same data it was measured on (see above).
- The release binary is over its 15 MB target (see Install sizes).
- Release downloads ship `furrowly-rerank` next to `furrowly` (not the model; `furrowly models install` downloads and checksums it). On macOS the worker is Apple Silicon only: ort publishes no x86_64-apple-darwin runtime, so an Intel Mac has the file but cannot run it. A source build must run `cargo build --release -p furrowly-rerank` for `furrowly models install` to proceed.
- Numbers come from one machine. Windows and Linux are not measured. The worker's 600 MiB address-space limit (`RLIMIT_AS`, Linux only) is exercised by the model-gated test `crates/furrowly-rerank/tests/limits.rs` (64 documents through the real client and child limits), which enforces that limit only when it runs on Linux CI; CI has not run yet.
- p95 varies between runs (the same config measured +52.0, +54.2 and +63.4 ms added).
