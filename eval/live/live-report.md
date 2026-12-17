# Live track scores

Judges are models, not humans: agreement between them is not human inter-annotator agreement.

Grades: 0 not relevant, 1 partly relevant, 2 good answer. Unjudged pairs count as not relevant for nDCG; coverage shows how many of each system's top 10 were graded. Queries with no relevant judged document are excluded.

## Scores per judge

### claude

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

### deepseek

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

### gemini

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

## Judge agreement

| judge A | judge B | pairs graded by both | exact agreement | Cohen's kappa |
|---|---|---|---|---|
| claude | deepseek | 236 | 0.890 | 0.800 |
| claude | gemini | 236 | 0.886 | 0.793 |
| deepseek | gemini | 236 | 0.886 | 0.785 |

All 3 judges, pairs graded by all: n = 236, exact agreement 0.831, Fleiss' kappa 0.792.

## Consensus

Majority grade over the judges that graded a pair (at least two); no majority takes the median for an odd number of voters, and a two-judge disagreement is skipped.

### consensus

236 graded pairs.

| system | nDCG@10 | MRR@10 | judged coverage | queries scored | queries excluded |
|---|---|---|---|---|---|
| furrowly-hybrid | 0.929 | 0.967 | 1.000 | 20 | 0 |
| furrowly-hybrid-rerank | 0.934 | 1.000 | 1.000 | 20 | 0 |
| metasearch-baseline | 0.817 | 1.000 | 1.000 | 20 | 0 |

Paired bootstrap of nDCG@10, furrowly-hybrid-rerank minus the system (10000 resamples, seed 42, 95% CI).

| versus | mean difference | 95% CI |
|---|---|---|
| furrowly-hybrid | +0.005 | [-0.012, +0.028] |
| metasearch-baseline | +0.117 | [+0.062, +0.171] |

