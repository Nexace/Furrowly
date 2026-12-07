//! Ship/fail gate for the reranker: nDCG gain, significance, latency and memory.

use std::collections::BTreeMap;

use crate::metrics::Bootstrap;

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
}

pub fn gate(i: &GateInputs) -> GateVerdict {
    let mut reasons = Vec::new();
    for dataset in GATE_DATASETS {
        match i.ndcg.get(dataset) {
            None => reasons.push(format!("{dataset}: nDCG@10 comparison missing")),
            Some(b) => {
                if b.mean_delta < MIN_NDCG_GAIN {
                    reasons.push(format!(
                        "{dataset}: nDCG@10 gain {:.3} is below {MIN_NDCG_GAIN:.3}",
                        b.mean_delta
                    ));
                }
                // A CI that touches zero is not evidence of a gain.
                if b.ci_low <= 0.0 {
                    reasons.push(format!(
                        "{dataset}: nDCG@10 CI low {:.3} does not clear zero",
                        b.ci_low
                    ));
                }
            }
        }
    }
    match i.p95_added_ms_10k {
        None => reasons.push("nq-10k: p95 added latency not measured".to_string()),
        Some(ms) if ms > MAX_P95_ADDED_MS => reasons.push(format!(
            "nq-10k: p95 added {ms:.1} ms exceeds {MAX_P95_ADDED_MS:.0} ms"
        )),
        Some(_) => {}
    }
    match i.worker_peak_rss {
        None => reasons.push("worker peak RSS not measured".to_string()),
        Some(bytes) if bytes > MAX_WORKER_RSS_BYTES => reasons.push(format!(
            "worker peak RSS {bytes} bytes exceeds {MAX_WORKER_RSS_BYTES} bytes"
        )),
        Some(_) => {}
    }
    GateVerdict {
        pass: reasons.is_empty(),
        reasons,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn gate_fails_latency() {
        let mut i = passing();
        i.p95_added_ms_10k = Some(150.1);
        let v = gate(&i);
        assert!(!v.pass);
        assert!(v.reasons.iter().any(|r| r.contains("p95")));
    }

    #[test]
    fn gate_fails_rss() {
        let mut i = passing();
        i.worker_peak_rss = Some(500_000_001);
        let v = gate(&i);
        assert!(!v.pass);
        assert!(v.reasons.iter().any(|r| r.contains("RSS")));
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
}
