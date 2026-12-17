//! Offline retrieval evaluation: qrels/runs I/O and IR metrics.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use thiserror::Error;

pub type Qrels = BTreeMap<String, BTreeMap<String, u8>>;
pub type Runs = BTreeMap<String, Vec<String>>;

#[derive(Debug, Error)]
pub enum EvalError {
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("parse: {0}")]
    Parse(String),
    #[error("checksum: {0}")]
    Checksum(String),
    #[error("engine: {0}")]
    Engine(String),
    #[error("rerank: {0}")]
    Rerank(String),
    #[error(
        "no search provider: put a Tavily API key in ~/.config/furrowly-eval/tavily.key \
         (or set FURROWLY_EVAL_TAVILY_KEY_FILE to another key file)"
    )]
    NoProvider,
    #[error("cannot read the Tavily key file {path}: {reason}")]
    KeyFileUnreadable { path: String, reason: String },
}

/// Read a TREC qrels file (`qid iter docid rel`). The iterator column is ignored.
pub fn read_qrels(path: &Path) -> Result<Qrels, EvalError> {
    let text = fs::read_to_string(path)?;
    let mut qrels = Qrels::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [qid, _, docid, rel] = fields[..] else {
            return Err(EvalError::Parse(format!(
                "qrels line {}: expected 4 fields",
                i + 1
            )));
        };
        let rel: u8 = rel
            .parse()
            .map_err(|_| EvalError::Parse(format!("qrels line {}: bad relevance", i + 1)))?;
        qrels
            .entry(qid.to_string())
            .or_default()
            .insert(docid.to_string(), rel);
    }
    Ok(qrels)
}

/// Read a TREC run file (`qid Q0 docid rank score system`), ordered by rank.
pub fn read_trec_run(path: &Path) -> Result<Runs, EvalError> {
    let text = fs::read_to_string(path)?;
    let mut ranked: BTreeMap<String, Vec<(u32, String)>> = BTreeMap::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [qid, _, docid, rank, _, _] = fields[..] else {
            return Err(EvalError::Parse(format!(
                "run line {}: expected 6 fields",
                i + 1
            )));
        };
        let rank: u32 = rank
            .parse()
            .map_err(|_| EvalError::Parse(format!("run line {}: bad rank", i + 1)))?;
        ranked
            .entry(qid.to_string())
            .or_default()
            .push((rank, docid.to_string()));
    }
    Ok(ranked
        .into_iter()
        .map(|(qid, mut docs)| {
            docs.sort_by_key(|(rank, _)| *rank);
            (qid, docs.into_iter().map(|(_, doc)| doc).collect())
        })
        .collect())
}

/// Write runs as a TREC run file; score is reciprocal rank.
pub fn write_trec_run(path: &Path, runs: &Runs, system: &str) -> Result<(), EvalError> {
    let mut out = String::new();
    for (qid, docs) in runs {
        for (i, docid) in docs.iter().enumerate() {
            let rank = i + 1;
            out.push_str(&format!(
                "{qid} Q0 {docid} {rank} {:.6} {system}\n",
                1.0 / rank as f64
            ));
        }
    }
    fs::write(path, out)?;
    Ok(())
}

fn gain(rel: u8, rank: usize) -> f64 {
    if rel == 0 {
        0.0
    } else {
        f64::from(rel) / ((rank + 1) as f64).log2()
    }
}

fn judged_relevant(rels: &BTreeMap<String, u8>) -> bool {
    rels.values().any(|&rel| rel > 0)
}

/// nDCG@k with linear gain. `None` when the qrels have no judged-relevant doc.
pub fn ndcg_at(run: &[String], rels: &BTreeMap<String, u8>, k: usize) -> Option<f64> {
    if k == 0 || !judged_relevant(rels) {
        return None;
    }
    let mut ideal: Vec<u8> = rels.values().copied().filter(|&rel| rel > 0).collect();
    ideal.sort_unstable_by(|a, b| b.cmp(a));
    let idcg: f64 = ideal
        .iter()
        .take(k)
        .enumerate()
        .map(|(i, &rel)| gain(rel, i + 1))
        .sum();
    if idcg == 0.0 {
        return None;
    }
    let mut seen = BTreeSet::new();
    let dcg: f64 = run
        .iter()
        .filter(|doc| seen.insert(doc.as_str()))
        .take(k)
        .enumerate()
        .map(|(i, doc)| gain(rels.get(doc.as_str()).copied().unwrap_or(0), i + 1))
        .sum();
    Some(dcg / idcg)
}

/// Reciprocal rank of the first judged-relevant doc within the top k.
pub fn mrr_at(run: &[String], rels: &BTreeMap<String, u8>, k: usize) -> Option<f64> {
    if !judged_relevant(rels) {
        return None;
    }
    Some(
        run.iter()
            .take(k)
            .position(|doc| rels.get(doc).is_some_and(|&rel| rel > 0))
            .map(|i| 1.0 / (i + 1) as f64)
            .unwrap_or(0.0),
    )
}

/// Fraction of judged-relevant docs retrieved within the top k.
pub fn recall_at(run: &[String], rels: &BTreeMap<String, u8>, k: usize) -> Option<f64> {
    let total = rels.values().filter(|&&rel| rel > 0).count();
    if total == 0 {
        return None;
    }
    let mut seen = BTreeSet::new();
    let hits = run
        .iter()
        .filter(|doc| seen.insert(doc.as_str()))
        .take(k)
        .filter(|doc| rels.get(*doc).is_some_and(|&rel| rel > 0))
        .count();
    Some(hits as f64 / total as f64)
}

/// A per-query metric: ranked doc ids, judged relevance, cutoff → score.
pub type Metric = fn(&[String], &BTreeMap<String, u8>, usize) -> Option<f64>;

/// Per-query scores. Queries the metric cannot score are dropped; a qrels query
/// missing from the run is scored on an empty run.
pub fn per_query(runs: &Runs, qrels: &Qrels, metric: Metric, k: usize) -> BTreeMap<String, f64> {
    let empty = Vec::new();
    qrels
        .iter()
        .filter_map(|(qid, rels)| {
            let run = runs.get(qid).unwrap_or(&empty);
            metric(run, rels, k).map(|score| (qid.clone(), score))
        })
        .collect()
}

pub struct Bootstrap {
    pub mean_delta: f64,
    pub ci_low: f64,
    pub ci_high: f64,
}

/// Paired bootstrap of `b - a`; percentile 2.5 / 97.5 confidence interval.
pub fn paired_bootstrap(a: &[f64], b: &[f64], resamples: usize, seed: u64) -> Bootstrap {
    let n = a.len().min(b.len());
    let deltas: Vec<f64> = (0..n).map(|i| b[i] - a[i]).collect();
    if n == 0 || resamples == 0 {
        return Bootstrap {
            mean_delta: 0.0,
            ci_low: 0.0,
            ci_high: 0.0,
        };
    }
    let mean_delta = deltas.iter().sum::<f64>() / n as f64;
    let mut rng = ChaCha8Rng::seed_from_u64(seed);
    let mut samples = Vec::with_capacity(resamples);
    for _ in 0..resamples {
        let mut sum = 0.0;
        for _ in 0..n {
            sum += deltas[rng.random_range(0..n)];
        }
        samples.push(sum / n as f64);
    }
    samples.sort_by(f64::total_cmp);
    Bootstrap {
        mean_delta,
        ci_low: percentile(&samples, 2.5),
        ci_high: percentile(&samples, 97.5),
    }
}

/// Nearest-rank percentile of `samples` (which must be sorted).
pub fn percentile(samples: &[f64], p: f64) -> f64 {
    if samples.is_empty() {
        return f64::NAN;
    }
    let idx = (p / 100.0 * samples.len() as f64).ceil() as isize - 1;
    samples[idx.clamp(0, samples.len() as isize - 1) as usize]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ndcg_known_value() {
        let rels = BTreeMap::from([("d1".into(), 1), ("d2".into(), 1)]);
        let v = ndcg_at(&["d3".into(), "d1".into(), "d2".into()], &rels, 10).unwrap();
        assert!((v - 0.6934).abs() < 1e-4);
    }

    #[test]
    fn ndcg_perfect_is_one() {
        let rels = BTreeMap::from([("d1".into(), 1), ("d2".into(), 1)]);
        let v = ndcg_at(&["d1".into(), "d2".into()], &rels, 10).unwrap();
        assert!((v - 1.0).abs() < 1e-12);
    }

    #[test]
    fn ndcg_none_without_relevant() {
        let rels = BTreeMap::from([("d1".into(), 0)]);
        assert_eq!(ndcg_at(&["d1".into()], &rels, 10), None);
        assert_eq!(ndcg_at(&[], &BTreeMap::new(), 10), None);
    }

    #[test]
    fn ndcg_cuts_at_k() {
        let rels = BTreeMap::from([("d1".into(), 1)]);
        let mut run: Vec<String> = (0..10).map(|i| format!("x{i}")).collect();
        run.push("d1".into());
        assert_eq!(ndcg_at(&run, &rels, 10), Some(0.0));
        assert!(ndcg_at(&run, &rels, 11).unwrap() > 0.0);
    }

    #[test]
    fn mrr_and_recall_known_values() {
        let rels = BTreeMap::from([("d1".into(), 1), ("d2".into(), 1)]);
        let run = ["x".to_string(), "d1".to_string(), "d2".to_string()];
        assert!((mrr_at(&run, &rels, 10).unwrap() - 0.5).abs() < 1e-12);
        assert!((recall_at(&run, &rels, 10).unwrap() - 1.0).abs() < 1e-12);
        assert_eq!(mrr_at(&run, &rels, 1), Some(0.0));
        assert_eq!(recall_at(&run, &rels, 1), Some(0.0));
        assert_eq!(mrr_at(&run, &BTreeMap::from([("z".into(), 0)]), 10), None);
    }

    #[test]
    fn missing_query_in_run_scores_zero() {
        let rels = BTreeMap::from([("q1".into(), BTreeMap::from([("d1".into(), 1)]))]);
        let scores = per_query(&BTreeMap::new(), &rels, mrr_at, 10);
        assert_eq!(scores.get("q1"), Some(&0.0));
    }

    #[test]
    fn bootstrap_identical_is_zero() {
        let a = [0.1, 0.5, 0.9];
        let b = paired_bootstrap(&a, &a, 1000, 7);
        assert_eq!(b.mean_delta, 0.0);
        assert_eq!(b.ci_low, 0.0);
        assert_eq!(b.ci_high, 0.0);
    }

    #[test]
    fn duplicate_docs_do_not_inflate_scores_and_zero_k_is_none() {
        let rels = BTreeMap::from([("d1".to_string(), 1u8)]);
        let run = vec!["d1".to_string(), "d1".to_string(), "d1".to_string()];
        let ndcg = ndcg_at(&run, &rels, 10).unwrap();
        assert!((ndcg - 1.0).abs() < 1e-12, "{ndcg}");
        assert_eq!(recall_at(&run, &rels, 10), Some(1.0));
        assert_eq!(ndcg_at(&run, &rels, 0), None);
    }

    #[test]
    fn bootstrap_constant_shift() {
        let a = [0.0, 0.2, 0.4, 0.6];
        let b: Vec<f64> = a.iter().map(|x| x + 0.1).collect();
        let r = paired_bootstrap(&a, &b, 500, 42);
        assert!((r.mean_delta - 0.1).abs() < 1e-9);
        assert!((r.ci_low - 0.1).abs() < 1e-9);
        assert!((r.ci_high - 0.1).abs() < 1e-9);
    }

    #[test]
    fn bootstrap_deterministic_for_seed() {
        let a = [0.0, 0.1, 0.2, 0.3, 0.4, 0.5];
        let b = [0.1, 0.0, 0.4, 0.2, 0.3, 0.6];
        let x = paired_bootstrap(&a, &b, 200, 11);
        let y = paired_bootstrap(&a, &b, 200, 11);
        assert_eq!(
            (x.mean_delta, x.ci_low, x.ci_high),
            (y.mean_delta, y.ci_low, y.ci_high)
        );
    }

    #[test]
    fn percentile_nearest_rank() {
        let v: Vec<f64> = (1..=100).map(|x| x as f64).collect();
        assert_eq!(percentile(&v, 50.0), 50.0);
        assert_eq!(percentile(&v, 95.0), 95.0);
        assert_eq!(percentile(&[7.0], 2.5), 7.0);
        assert_eq!(percentile(&[7.0], 97.5), 7.0);
    }

    #[test]
    fn trec_run_roundtrip() {
        let runs = BTreeMap::from([
            ("q1".to_string(), vec!["d2".to_string(), "d1".to_string()]),
            ("q2".to_string(), vec!["d3".to_string()]),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("run.trec");
        write_trec_run(&path, &runs, "sys").unwrap();
        assert_eq!(read_trec_run(&path).unwrap(), runs);
    }
}
