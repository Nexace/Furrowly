//! Markdown report of every system's effectiveness, latency and memory.

use std::collections::BTreeMap;

use crate::gate::GateVerdict;
use crate::metrics::{Metric, Qrels, Runs, mrr_at, ndcg_at, per_query, recall_at};
use crate::systems::SystemResult;

/// Mean per-query score; `None` when no query can be scored.
pub fn mean_score(metric: Metric, runs: &Runs, qrels: &Qrels, k: usize) -> Option<f64> {
    let scores = per_query(runs, qrels, metric, k);
    if scores.is_empty() {
        return None;
    }
    Some(scores.values().sum::<f64>() / scores.len() as f64)
}

/// Metric cell: three decimals, `n/a` when the metric cannot be scored.
pub fn fmt_score(score: Option<f64>) -> String {
    score.map_or_else(|| "n/a".to_string(), |s| format!("{s:.3}"))
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// Decimal MB (10^6 bytes), matching the gate's RSS limit unit.
fn mb(bytes: u64) -> f64 {
    bytes as f64 / 1e6
}

pub fn render_report(
    results: &[SystemResult],
    qrels: &BTreeMap<String, Qrels>,
    verdict: &GateVerdict,
) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    out.push_str(
        "| system | dataset | nDCG@10 | MRR@10 | R@10 | p50 ms | p95 ms | cold ms | disk MiB | peak RSS MB (10^6 bytes) |\n",
    );
    out.push_str("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |\n");
    for r in results {
        let qrels = qrels.get(&r.dataset);
        let score = |metric: Metric| {
            fmt_score(qrels.and_then(|qrels| mean_score(metric, &r.runs, qrels, 10)))
        };
        let cold = r
            .cold_ms
            .map_or_else(|| "n/a".to_string(), |ms| format!("{ms:.0}"));
        let rss = r
            .peak_rss_bytes
            .map_or_else(|| "n/a".to_string(), |bytes| format!("{:.1}", mb(bytes)));
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {:.1} | {:.1} | {cold} | {:.1} | {rss} |",
            r.system,
            r.dataset,
            score(ndcg_at),
            score(mrr_at),
            score(recall_at),
            r.p50_ms,
            r.p95_ms,
            mib(r.disk_bytes),
        );
    }

    if results.iter().any(|r| r.rerank_candidates.is_some()) {
        out.push('\n');
    }
    for r in results.iter().filter(|r| r.rerank_candidates.is_some()) {
        let candidates = r.rerank_candidates.unwrap_or_default();
        let max_seq_len = r
            .rerank_max_seq_len
            .map_or_else(|| "n/a".to_string(), |n| n.to_string());
        let _ = writeln!(
            out,
            "{} {} settings: candidates {candidates}, max_seq_len {max_seq_len}",
            r.dataset, r.system
        );
    }

    out.push_str("\n## Reranker gate\n\n");
    let _ = writeln!(out, "{}", if verdict.pass { "PASS" } else { "FAIL" });
    for reason in &verdict.reasons {
        let _ = writeln!(out, "- {reason}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(system: &str, runs: Runs, cold_ms: Option<f64>) -> SystemResult {
        SystemResult {
            system: system.into(),
            dataset: "nq-1k".into(),
            runs,
            latency_ms: vec![10.0, 20.0],
            p50_ms: 10.0,
            p95_ms: 20.0,
            cold_ms,
            disk_bytes: 1_048_576,
            worker: None,
            peak_rss_bytes: Some(104_857_600),
            rerank_candidates: None,
            rerank_max_seq_len: None,
        }
    }

    #[test]
    fn report_has_one_row_per_system_with_all_columns() {
        let runs = |docs: &[&str]| {
            BTreeMap::from([(
                "q1".to_string(),
                docs.iter().map(|d| d.to_string()).collect::<Vec<_>>(),
            )])
        };
        let mut results = [
            result("furrowly-bm25", runs(&["d1", "d2"]), None),
            result("furrowly-rerank", runs(&["d1", "d2"]), Some(900.0)),
        ];
        results[1].rerank_candidates = Some(30);
        results[1].rerank_max_seq_len = Some(256);
        let qrels = BTreeMap::from([(
            "nq-1k".to_string(),
            BTreeMap::from([(
                "q1".to_string(),
                BTreeMap::from([("d1".to_string(), 1u8), ("d2".to_string(), 0u8)]),
            )]),
        )]);
        let verdict = GateVerdict {
            pass: true,
            reasons: Vec::new(),
            details: Vec::new(),
        };

        let md = render_report(&results, &qrels, &verdict);
        for col in [
            "nDCG@10", "MRR@10", "R@10", "p50", "p95", "cold", "disk", "peak RSS",
        ] {
            assert!(md.contains(col), "{col} missing from:\n{md}");
        }
        let rows: Vec<&str> = md.lines().filter(|l| l.starts_with("| furrowly")).collect();
        assert_eq!(rows.len(), 2, "{md}");
        assert_eq!(rows[0].split('|').count(), 12, "all columns in {}", rows[0]);
        // d1 is the only relevant doc and ranks first: nDCG@10 = 1.
        assert!(rows[0].contains("1.000"), "{}", rows[0]);
        assert!(rows[1].contains("900"), "cold ms column in {}", rows[1]);
        assert!(
            md.contains("nq-1k furrowly-rerank settings: candidates 30, max_seq_len 256"),
            "{md}"
        );
        assert!(md.contains("PASS"));
    }
}
