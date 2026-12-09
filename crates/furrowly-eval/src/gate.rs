//! Ship/fail gate for the reranker: nDCG gain, significance, latency and memory.

// Gate checks are phrased as `!(good)` so NaN fails closed; that is the point.
#![allow(clippy::neg_cmp_op_on_partial_ord)]

use std::collections::BTreeMap;

use crate::metrics::{Bootstrap, Qrels, Runs};

pub const MIN_NDCG_GAIN: f64 = 0.03;
pub const MAX_P95_ADDED_MS: f64 = 150.0;
pub const MAX_WORKER_RSS_BYTES: u64 = 500_000_000;
pub const GATE_DATASETS: [&str; 2] = ["nq-1k", "nq-10k"];

pub struct GateInputs {
    pub ndcg: BTreeMap<String, Bootstrap>,
    pub p95_added_ms_10k: Option<f64>,
    pub worker_peak_rss: Option<u64>,
}

#[derive(Debug)]
pub struct GateVerdict {
    pub pass: bool,
    pub reasons: Vec<String>,
    pub details: Vec<String>,
}

/// A measured value for a reason line; NaN/inf is named instead of printed.
fn num(value: f64, decimals: usize, suffix: &str) -> String {
    if value.is_finite() {
        format!("{value:.decimals$}{suffix}")
    } else {
        "not a finite number".to_string()
    }
}

/// Decimal MB (10^6 bytes), the unit of [`MAX_WORKER_RSS_BYTES`].
fn mb(bytes: u64) -> String {
    format!("{:.3}", bytes as f64 / 1e6)
}

pub fn gate(i: &GateInputs) -> GateVerdict {
    let mut reasons = Vec::new();
    let mut details = Vec::new();
    for dataset in GATE_DATASETS {
        match i.ndcg.get(dataset) {
            None => reasons.push(format!("{dataset}: nDCG@10 comparison missing")),
            Some(b) => {
                // Written as positive checks so a NaN fails closed.
                if !(b.mean_delta.is_finite() && b.mean_delta >= MIN_NDCG_GAIN) {
                    reasons.push(format!(
                        "{dataset}: nDCG@10 gain {}; need at least {MIN_NDCG_GAIN:.3}",
                        num(b.mean_delta, 3, "")
                    ));
                }
                // A CI that touches zero is not evidence of a gain.
                if !(b.ci_low.is_finite() && b.ci_low > 0.0) {
                    reasons.push(format!(
                        "{dataset}: nDCG@10 CI low {}; must clear zero",
                        num(b.ci_low, 3, "")
                    ));
                }
                details.push(format!(
                    "{dataset}: nDCG@10 gain {}, CI low {}",
                    num(b.mean_delta, 3, ""),
                    num(b.ci_low, 3, "")
                ));
            }
        }
    }
    match i.p95_added_ms_10k {
        None => reasons.push("nq-10k: p95 added latency not measured".to_string()),
        Some(ms) if !(ms.is_finite() && ms <= MAX_P95_ADDED_MS) => reasons.push(format!(
            "nq-10k: p95 added {}; must be at most {MAX_P95_ADDED_MS:.0} ms",
            num(ms, 1, " ms")
        )),
        Some(ms) => details.push(format!("nq-10k: p95 added {}", num(ms, 1, " ms"))),
    }
    match i.worker_peak_rss {
        None => reasons.push("worker peak RSS not measured".to_string()),
        Some(bytes) if !(bytes <= MAX_WORKER_RSS_BYTES) => reasons.push(format!(
            "worker peak RSS {} MB (10^6 bytes); must be at most {} MB (10^6 bytes)",
            mb(bytes),
            mb(MAX_WORKER_RSS_BYTES)
        )),
        Some(bytes) => details.push(format!("worker peak RSS {} MB (10^6 bytes)", mb(bytes))),
    }
    GateVerdict {
        pass: reasons.is_empty(),
        reasons,
        details,
    }
}

/// Semantic gate: `furrowly-hybrid-vec` over `furrowly-bm25` (Phase 7).
pub const SEMANTIC_MIN_NDCG_GAIN: f64 = 0.03;
pub const SEMANTIC_MAX_P95_ADDED_MS: f64 = 150.0;
/// Brute-force scan of 300,000 synthetic vectors, p95.
pub const MAX_SCAN_P95_MS: f64 = 100.0;
/// Vector bytes over BM25 index bytes on nq-10k.
pub const MAX_VECTOR_INDEX_RATIO: f64 = 1.0;

pub struct SemanticGateInputs {
    pub ndcg: BTreeMap<String, Bootstrap>,
    pub p95_added_ms_10k: Option<f64>,
    pub scan_p95_ms_300k: Option<f64>,
    pub worker_peak_rss: Option<u64>,
    pub vector_bytes_10k: u64,
    /// Zero means not measured.
    pub bm25_bytes_10k: u64,
}

/// A gate reason when the baseline and system runs do not both cover exactly the judged queries.
pub fn incomplete_run(
    dataset: &str,
    qrels: &Qrels,
    baseline: &Runs,
    system: &Runs,
) -> Option<String> {
    let judged: Vec<&String> = qrels.keys().collect();
    let covers = |runs: &Runs| runs.keys().collect::<Vec<_>>() == judged;
    if covers(baseline) && covers(system) {
        return None;
    }
    Some(format!(
        "{dataset}: incomplete run: {} judged queries, baseline ran {}, system ran {} (qid sets differ)",
        judged.len(),
        baseline.len(),
        system.len()
    ))
}

pub fn semantic_gate(i: &SemanticGateInputs) -> GateVerdict {
    let mut reasons = Vec::new();
    let mut details = Vec::new();
    for dataset in GATE_DATASETS {
        match i.ndcg.get(dataset) {
            None => reasons.push(format!("{dataset}: nDCG@10 comparison missing")),
            Some(b) => {
                if !(b.mean_delta.is_finite() && b.mean_delta >= SEMANTIC_MIN_NDCG_GAIN) {
                    reasons.push(format!(
                        "{dataset}: nDCG@10 gain {}; need at least {SEMANTIC_MIN_NDCG_GAIN:.3}",
                        num(b.mean_delta, 3, "")
                    ));
                }
                if !(b.ci_low.is_finite() && b.ci_low > 0.0) {
                    reasons.push(format!(
                        "{dataset}: nDCG@10 CI low {}; must clear zero",
                        num(b.ci_low, 3, "")
                    ));
                }
                details.push(format!(
                    "{dataset}: nDCG@10 gain {}, CI low {}",
                    num(b.mean_delta, 3, ""),
                    num(b.ci_low, 3, "")
                ));
            }
        }
    }
    match i.p95_added_ms_10k {
        None => reasons.push("nq-10k: p95 added latency not measured".to_string()),
        Some(ms) if !(ms.is_finite() && ms <= SEMANTIC_MAX_P95_ADDED_MS) => reasons.push(format!(
            "nq-10k: p95 added {}; must be at most {SEMANTIC_MAX_P95_ADDED_MS:.0} ms",
            num(ms, 1, " ms")
        )),
        Some(ms) => details.push(format!("nq-10k: p95 added {}", num(ms, 1, " ms"))),
    }
    match i.scan_p95_ms_300k {
        None => reasons.push("300,000-vector scan p95 not measured".to_string()),
        Some(ms) if !(ms.is_finite() && ms <= MAX_SCAN_P95_MS) => reasons.push(format!(
            "300,000-vector scan p95 {}; must be at most {MAX_SCAN_P95_MS:.0} ms",
            num(ms, 1, " ms")
        )),
        Some(ms) => details.push(format!("300,000-vector scan p95 {}", num(ms, 1, " ms"))),
    }
    match i.worker_peak_rss {
        None => reasons.push("worker peak RSS not measured".to_string()),
        Some(bytes) if !(bytes <= MAX_WORKER_RSS_BYTES) => reasons.push(format!(
            "worker peak RSS {} MB (10^6 bytes); must be at most {} MB (10^6 bytes)",
            mb(bytes),
            mb(MAX_WORKER_RSS_BYTES)
        )),
        Some(bytes) => details.push(format!("worker peak RSS {} MB (10^6 bytes)", mb(bytes))),
    }
    if i.bm25_bytes_10k == 0 {
        reasons.push("nq-10k: vector and BM25 index bytes not measured".to_string());
    } else {
        let ratio = i.vector_bytes_10k as f64 / i.bm25_bytes_10k as f64;
        let line = format!(
            "nq-10k: vector bytes {} = {ratio:.3} x BM25 index bytes {}",
            i.vector_bytes_10k, i.bm25_bytes_10k
        );
        if ratio <= MAX_VECTOR_INDEX_RATIO {
            details.push(line);
        } else {
            reasons.push(format!(
                "{line}; must be at most {MAX_VECTOR_INDEX_RATIO:.1} x"
            ));
        }
    }
    GateVerdict {
        pass: reasons.is_empty(),
        reasons,
        details,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn semantic_passing() -> SemanticGateInputs {
        SemanticGateInputs {
            ndcg: BTreeMap::from([
                ("nq-1k".to_string(), boot(0.031, 0.004)),
                ("nq-10k".to_string(), boot(0.031, 0.004)),
            ]),
            p95_added_ms_10k: Some(120.0),
            scan_p95_ms_300k: Some(80.0),
            worker_peak_rss: Some(300_000_000),
            vector_bytes_10k: 60,
            bm25_bytes_10k: 100,
        }
    }

    #[test]
    fn gate_passes_only_when_all_hold() {
        let v = semantic_gate(&semantic_passing());
        assert!(v.pass, "{:?}", v.reasons);
        assert_eq!(v.details.len(), 6, "{:?}", v.details);

        let mut i = semantic_passing();
        i.ndcg.get_mut("nq-1k").unwrap().mean_delta = 0.029;
        let v = semantic_gate(&i);
        assert!(!v.pass);
        assert_eq!(v.reasons.len(), 1, "{:?}", v.reasons);
        assert!(v.reasons[0].contains("nq-1k") && v.reasons[0].contains("nDCG"));

        // Every failing condition at once is listed, one reason each.
        let i = SemanticGateInputs {
            ndcg: BTreeMap::from([
                ("nq-1k".to_string(), boot(0.01, -0.01)),
                ("nq-10k".to_string(), boot(0.02, 0.0)),
            ]),
            p95_added_ms_10k: Some(150.1),
            scan_p95_ms_300k: Some(100.1),
            worker_peak_rss: Some(MAX_WORKER_RSS_BYTES + 1),
            vector_bytes_10k: 101,
            bm25_bytes_10k: 100,
        };
        let v = semantic_gate(&i);
        assert!(!v.pass);
        assert_eq!(v.reasons.len(), 8, "{:?}", v.reasons);
        for needle in [
            "nq-1k: nDCG@10 gain",
            "nq-10k: nDCG@10 CI",
            "p95 added",
            "scan p95",
            "RSS",
            "x BM25",
        ] {
            assert!(
                v.reasons.iter().any(|r| r.contains(needle)),
                "{needle}: {:?}",
                v.reasons
            );
        }

        // Limits are inclusive.
        let mut i = semantic_passing();
        i.p95_added_ms_10k = Some(SEMANTIC_MAX_P95_ADDED_MS);
        i.scan_p95_ms_300k = Some(MAX_SCAN_P95_MS);
        i.vector_bytes_10k = i.bm25_bytes_10k;
        assert!(semantic_gate(&i).pass);
    }

    #[test]
    fn incomplete_run_is_named() {
        let qrels: Qrels = BTreeMap::from([
            ("q1".to_string(), BTreeMap::from([("d1".to_string(), 1u8)])),
            ("q2".to_string(), BTreeMap::from([("d2".to_string(), 1u8)])),
        ]);
        let runs =
            |qids: &[&str]| -> Runs { qids.iter().map(|q| (q.to_string(), Vec::new())).collect() };
        assert_eq!(
            incomplete_run("nq-1k", &qrels, &runs(&["q1", "q2"]), &runs(&["q1", "q2"])),
            None
        );
        for (a, b) in [
            (&["q1"][..], &["q1", "q2"][..]),
            (&["q1", "q2"], &["q1", "q3"]),
        ] {
            let reason = incomplete_run("nq-1k", &qrels, &runs(a), &runs(b)).unwrap();
            assert!(reason.starts_with("nq-1k: incomplete run"), "{reason}");
        }
    }

    #[test]
    fn missing_measurement_fails() {
        type Unset = fn(&mut SemanticGateInputs);
        let cases: [(Unset, &str); 6] = [
            (
                |i| {
                    i.ndcg.remove("nq-10k");
                },
                "nq-10k: nDCG@10 comparison missing",
            ),
            (
                |i| i.p95_added_ms_10k = None,
                "p95 added latency not measured",
            ),
            (|i| i.scan_p95_ms_300k = None, "scan p95 not measured"),
            (|i| i.worker_peak_rss = None, "worker peak RSS not measured"),
            (|i| i.bm25_bytes_10k = 0, "index bytes not measured"),
            (
                |i| i.scan_p95_ms_300k = Some(f64::NAN),
                "not a finite number",
            ),
        ];
        for (unset, reason) in cases {
            let mut i = semantic_passing();
            unset(&mut i);
            let v = semantic_gate(&i);
            assert!(!v.pass, "{reason}");
            assert!(
                v.reasons.iter().any(|r| r.contains(reason)),
                "{reason}: {:?}",
                v.reasons
            );
        }
    }

    fn boot(mean_delta: f64, ci_low: f64) -> Bootstrap {
        Bootstrap {
            mean_delta,
            ci_low,
            ci_high: ci_low + 0.05,
        }
    }

    fn passing() -> GateInputs {
        GateInputs {
            ndcg: BTreeMap::from([
                ("nq-1k".to_string(), boot(0.05, 0.01)),
                ("nq-10k".to_string(), boot(0.04, 0.005)),
            ]),
            p95_added_ms_10k: Some(120.0),
            worker_peak_rss: Some(450_000_000),
        }
    }

    #[test]
    fn gate_passes_when_all_met() {
        let v = gate(&passing());
        assert!(v.pass, "{:?}", v.reasons);
        assert!(v.reasons.is_empty());
    }

    #[test]
    fn gate_details_carry_the_measured_numbers() {
        let v = gate(&passing());
        assert_eq!(v.details.len(), 4, "{:?}", v.details);
        assert!(
            v.details
                .iter()
                .any(|d| d.starts_with("nq-1k: nDCG@10 gain"))
        );
        assert!(
            v.details
                .iter()
                .any(|d| d.starts_with("nq-10k: nDCG@10 gain"))
        );
        assert!(v.details.iter().any(|d| d == "nq-10k: p95 added 120.0 ms"));
        assert!(
            v.details
                .iter()
                .any(|d| d == "worker peak RSS 450.000 MB (10^6 bytes)")
        );
    }

    #[test]
    fn gate_fails_small_gain() {
        let mut i = passing();
        i.ndcg.get_mut("nq-10k").unwrap().mean_delta = 0.029;
        let v = gate(&i);
        assert!(!v.pass);
        assert!(
            v.reasons
                .iter()
                .any(|r| r.contains("nq-10k") && r.contains("nDCG"))
        );
    }

    #[test]
    fn gate_mean_delta_at_the_minimum_passes() {
        let mut i = passing();
        i.ndcg.get_mut("nq-1k").unwrap().mean_delta = MIN_NDCG_GAIN;
        assert!(gate(&i).pass);
    }

    #[test]
    fn gate_fails_ci_crossing_zero() {
        let mut i = passing();
        i.ndcg.get_mut("nq-1k").unwrap().ci_low = -0.001;
        let v = gate(&i);
        assert!(!v.pass);
        assert!(
            v.reasons
                .iter()
                .any(|r| r.contains("nq-1k") && r.contains("CI"))
        );
    }

    #[test]
    fn gate_ci_low_at_zero_fails() {
        let mut i = passing();
        i.ndcg.get_mut("nq-1k").unwrap().ci_low = 0.0;
        let v = gate(&i);
        assert!(!v.pass);
        assert!(
            v.reasons
                .iter()
                .any(|r| r.contains("nq-1k") && r.contains("CI"))
        );
    }

    #[test]
    fn gate_p95_at_the_limit_passes() {
        let mut i = passing();
        i.p95_added_ms_10k = Some(MAX_P95_ADDED_MS);
        assert!(gate(&i).pass);
    }

    #[test]
    fn gate_fails_latency() {
        let mut i = passing();
        i.p95_added_ms_10k = Some(150.1);
        let v = gate(&i);
        assert!(!v.pass);
        assert!(v.reasons.iter().any(|r| r.contains("p95")));
    }

    #[test]
    fn gate_fails_when_p95_missing() {
        let mut i = passing();
        i.p95_added_ms_10k = None;
        let v = gate(&i);
        assert!(!v.pass);
        assert!(
            v.reasons
                .iter()
                .any(|r| r.contains("p95 added latency not measured"))
        );
    }

    #[test]
    fn gate_rss_at_the_limit_passes() {
        let mut i = passing();
        i.worker_peak_rss = Some(MAX_WORKER_RSS_BYTES);
        assert!(gate(&i).pass);
    }

    #[test]
    fn gate_fails_rss() {
        let mut i = passing();
        i.worker_peak_rss = Some(500_000_001);
        let v = gate(&i);
        assert!(!v.pass);
        let reason = v.reasons.iter().find(|r| r.contains("RSS")).unwrap();
        assert!(reason.contains("MB (10^6 bytes)"), "{reason}");
    }

    #[test]
    fn gate_rejects_non_finite_values() {
        let cases: [fn(&mut GateInputs); 3] = [
            |i| i.ndcg.get_mut("nq-1k").unwrap().mean_delta = f64::NAN,
            |i| i.ndcg.get_mut("nq-10k").unwrap().ci_low = f64::NAN,
            |i| i.p95_added_ms_10k = Some(f64::NAN),
        ];
        for set in cases {
            let mut i = passing();
            set(&mut i);
            let v = gate(&i);
            assert!(!v.pass, "NaN must fail closed");
            assert!(
                v.reasons.iter().any(|r| r.contains("not a finite number")),
                "{:?}",
                v.reasons
            );
        }
    }

    #[test]
    fn gate_requires_both_datasets() {
        let mut i = passing();
        i.ndcg.remove("nq-10k");
        let v = gate(&i);
        assert!(!v.pass);
        assert!(v.reasons.iter().any(|r| r.contains("nq-10k")));
    }

    #[test]
    fn gate_missing_rss_is_reported_not_passed_silently() {
        let mut i = passing();
        i.worker_peak_rss = None;
        let v = gate(&i);
        assert!(!v.pass);
        assert!(
            v.reasons
                .iter()
                .any(|r| r.contains("worker peak RSS not measured"))
        );
    }

    #[test]
    fn gate_infinite_values_fail_closed() {
        let mut i = passing();
        i.ndcg.get_mut("nq-1k").unwrap().mean_delta = f64::INFINITY;
        i.ndcg.get_mut("nq-10k").unwrap().ci_low = f64::INFINITY;
        i.p95_added_ms_10k = Some(f64::NEG_INFINITY);
        let v = gate(&i);
        assert!(!v.pass);
        assert_eq!(v.reasons.len(), 3, "{:?}", v.reasons);
    }
}
