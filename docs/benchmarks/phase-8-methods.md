# Phase 8 benchmark methods

Frozen before any Phase 8 run. Sources: the Phase 8 plan (H1 last bullet, H2 benchmark and acceptance bullets, H6 resources and soak bullets, H9 first two bullets) and `docs/benchmarks/phase-7.md`. No other numbers are used. Historical Phase 7 numbers are not Phase 8 acceptance results.

## 1. Rules for every run

- Record commit, OS, hardware, corpus, configs, model versions, worker state, and run count for every run.
- Freeze versions, concurrency, URLs, network location, allowed access, timeouts, freshness, and input/output format before comparative runs.
- Run compared systems on the same hardware and OS.
- Randomize or interleave runs of compared systems.
- Repeat each run at least 3 times where feasible.
- Report cold and warm results separately.
- Report local cache hit, live fetch, and rendered results separately.
- Make no throughput claim across different workloads.
- Exclude no URL after seeing a competitor result. Count all outcomes.
- Publish raw anonymized results, including misses.
- Mark unsupported capabilities and comparisons not run. Claim no overall winner without comparable data.

## 2. Approval gates

Get the user's explicit approval before running any of these:

- Live fetch of the 300-URL set in H1.
- Firecrawl Local comparison needing Docker.
- Any paid API request. Respect keys, quotas, terms, and cost cap.
- Model downloads.
- Installing tools.
- 24 h soak and 72 h soak.
- Scale above 100,000 documents.

External services, live benchmarks, and model downloads require explicit opt-in. An optional external scraper adapter requires user approval of dependency, licensing, and privacy implications before use.

## 3. Suites

### H1 live acceptance

- Metric: usable-content success rate, with numerator and denominator. Report unconditional success separately. Report p50/p95, bytes, CPU, and browser peak memory.
- Method: Freeze at least 300 permission-appropriate public URLs spanning docs, articles, JS-heavy pages, PDFs, and multilingual content. Separate accessible, blocked, and unavailable pages, with reasons, and count all outcomes. Compare quality with manually annotated text or a licensed reference.
- Acceptance: At least 95% usable-content success among independently verified accessible pages.
- Status: NOT RUN

### H2 relevance

- Metric: nDCG@10, MRR, and recall, with confidence intervals.
- Method: Use frozen held-out queries, not the tuning set. Evaluate RRF fusion, optional reranker, and embeddings separately. Use blinded human judgments where possible. Use model judges only as supplementary evidence, and report disagreement. Include exact identifiers, code, navigation, multilingual, ambiguous, and long-tail queries. Use unfamiliar real corpora.
- Acceptance: Keep only improvements with meaningful relevance gains and acceptable latency. The plan states no numeric relevance threshold for this suite, so none is claimed here.
- Status: NOT RUN

### H2 latency and scale

- Metric: p50/p95/p99 latency. Also record throughput, disk usage, and RSS at each scale.
- Method: Repeat the 10K test on the benchmark Mac with a warm engine, and report cold separately. Publish 100K results. Run 1M only if disk and resource limits permit.
- Acceptance: 10K keyword p95 <= 30 ms and semantic p95 <= 50 ms, warm. At larger scales, publish results and agree budgets before declaring pass.
- Status: NOT RUN

### H6 resources and soak

Resources:

- Metric: Core RSS, bare binary size, and worker, model, desktop, and browser memory recorded separately and combined.
- Status: PARTIAL. A 10-minute, 1-run macOS smoke exists in phase-8.md; it is not a gate result.
- Acceptance: Core RSS <= 30 MB (required gate) and <= 20 MB (stretch target). Bare binary <= 18,000,000 B, per the Phase 7 Gate B update. No sustained idle RSS growth > 10 MB after warm-up.

Soak:

- Metric: Sampled RSS, CPU, file descriptors, threads, child count, disk, queue depth, and WAL size. Also sampled latency, error rate, and cancellation rate.
- Method: Run a 24 h mixed workload before RC, extending to 72 h before stable if resources allow. Mix periodic searches, crawls, refreshes, monitor and dataset jobs, browser sessions, provider failures, model cold and warm periods, and idle windows. Use deterministic local fixtures, with limited opt-in live probes. Sample at intervals and compare like-for-like idle plateaus.
- Acceptance: No sustained idle RSS growth > 10 MB after warm-up, no orphan workers, stuck jobs, or unbounded queue or disk growth, and zero invariant failures.
- Status: NOT RUN

### H9 comparison with Firecrawl Local

- Metric: Usable-success rate and content correctness on matching tasks, crawl coverage, p50/p95/p99, peak RSS and CPU, disk growth, bytes/tokens, and timeout, cancellation, and fallback behavior.
- Method: Run Furrowly native against Firecrawl Local on matching tasks under the frozen conditions in section 1. Label cloud services separately (Tavily and Firecrawl Cloud). Do not equate search provider discovery with local index retrieval. Mark unsupported capabilities and comparisons not run.
- Acceptance: The plan states no numeric threshold for this comparison, so none is claimed here. Never claim an overall winner without comparable data.
- Status: NOT RUN

## 4. Result table template

| suite | commit | OS | hardware | corpus | runs | metric | value | status |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| H1 live acceptance |  |  |  |  |  |  |  | NOT RUN |
| H2 relevance |  |  |  |  |  |  |  | NOT RUN |
| H2 latency and scale |  |  |  |  |  |  |  | NOT RUN |
| H6 resources and soak |  |  |  |  |  |  |  | PARTIAL (smoke only, see phase-8.md); soak NOT RUN |
| H9 Firecrawl Local comparison |  |  |  |  |  |  |  | NOT RUN |
