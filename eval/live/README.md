# Live track data (2026-12-08)

Inputs and outputs of the Phase 5 live track, so the scores in `docs/benchmarks/phase-5.md` can be recomputed:

- `*.run`: top 10 URLs per query for each system (TREC run format).
- `pool.tsv`: the 236 pooled `qid`/`url` pairs, in the shuffled order the judges saw.
- `judgments-<judge>.tsv`: `qid`, `url`, grade (0, 1, 2) from each of the three model judges (Claude Sonnet 5.5 subagent, DeepSeek V4.1 Flash, Gemini 4 Neon medium).
- `live-report.md`: the output of `furrowly-eval live-score` on these files.

Page excerpts shown to the judges are not included (third-party page text). Recompute with:

    furrowly-eval live-score --queries eval/live-queries.txt \
      --runs eval/live/metasearch-baseline.run eval/live/furrowly-hybrid.run eval/live/furrowly-hybrid-rerank.run \
      --judgments claude=eval/live/judgments-claude.tsv deepseek=eval/live/judgments-deepseek.tsv gemini=eval/live/judgments-gemini.tsv
