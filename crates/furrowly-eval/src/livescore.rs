//! Live track scoring: per-judge metrics, judge agreement and a consensus judge.
//!
//! The judges are models, not humans; the report says so.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use crate::metrics::{EvalError, Metric, Qrels, Runs, mrr_at, ndcg_at, paired_bootstrap};

/// Cutoff of every live metric.
pub const SCORE_K: usize = 10;
pub const BOOTSTRAP_RESAMPLES: usize = 10_000;
pub const BOOTSTRAP_SEED: u64 = 42;
/// The system the paired comparisons are measured for.
pub const TREATMENT: &str = "furrowly-hybrid-rerank";

/// Grades by `(qid, url)`: 0 not relevant, 1 partly relevant, 2 good answer.
pub type Grades = BTreeMap<(String, String), u8>;

/// Read a `qid<TAB>url<TAB>grade` file; a repeated pair keeps its last grade.
pub fn read_grades(path: &Path) -> Result<Grades, EvalError> {
    let text = fs::read_to_string(path)?;
    let mut grades = Grades::new();
    for (n, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let mut fields = line.split('\t');
        let (Some(qid), Some(url), Some(grade)) = (fields.next(), fields.next(), fields.next())
        else {
            return Err(EvalError::Parse(format!(
                "{}:{}: expected qid<TAB>url<TAB>grade",
                path.display(),
                n + 1
            )));
        };
        let grade = match grade.trim() {
            "0" => 0,
            "1" => 1,
            "2" => 2,
            other => {
                return Err(EvalError::Parse(format!(
                    "{}:{}: grade must be 0, 1 or 2, got {other:?}",
                    path.display(),
                    n + 1
                )));
            }
        };
        grades.insert((qid.to_owned(), url.to_owned()), grade);
    }
    Ok(grades)
}

fn qrels_of(grades: &Grades) -> Qrels {
    let mut qrels = Qrels::new();
    for ((qid, url), &grade) in grades {
        qrels
            .entry(qid.clone())
            .or_default()
            .insert(url.clone(), grade);
    }
    qrels
}

/// Cohen's kappa of two equally long grade lists; `None` when chance agreement is total.
pub fn cohen_kappa(a: &[u8], b: &[u8]) -> Option<f64> {
    if a.len() != b.len() || a.iter().chain(b).any(|&grade| grade > 2) {
        return None;
    }
    let n = a.len() as f64;
    if n == 0.0 {
        return None;
    }
    let observed = a.iter().zip(b).filter(|(x, y)| x == y).count() as f64 / n;
    let expected: f64 = (0..=2u8)
        .map(|c| {
            let pa = a.iter().filter(|&&x| x == c).count() as f64 / n;
            let pb = b.iter().filter(|&&x| x == c).count() as f64 / n;
            pa * pb
        })
        .sum();
    (expected < 1.0).then_some((observed - expected) / (1.0 - expected))
}

/// Fleiss' kappa; every row holds one item's grades from the same number (>= 2) of judges.
pub fn fleiss_kappa(items: &[Vec<u8>]) -> Option<f64> {
    let n = items.len() as f64;
    let m = items.first()?.len() as f64;
    if m < 2.0
        || items
            .iter()
            .any(|item| item.len() != m as usize || item.iter().any(|&g| g > 2))
    {
        return None;
    }
    let mut totals = [0.0f64; 3];
    let mut agreement = 0.0;
    for item in items {
        let mut counts = [0.0f64; 3];
        for &grade in item {
            counts[usize::from(grade)] += 1.0;
        }
        agreement += (counts.iter().map(|c| c * c).sum::<f64>() - m) / (m * (m - 1.0));
        for (total, count) in totals.iter_mut().zip(counts) {
            *total += count;
        }
    }
    let expected: f64 = totals.iter().map(|t| (t / (n * m)).powi(2)).sum();
    (expected < 1.0).then_some((agreement / n - expected) / (1.0 - expected))
}

/// Majority grade of the judges that graded a pair. No majority: the median for an odd
/// number of judges, nothing (skip the pair) for an even number.
fn consensus_grade(mut votes: Vec<u8>) -> Option<u8> {
    if votes.len() < 2 {
        return None;
    }
    votes.sort_unstable();
    for &grade in &votes {
        if votes.iter().filter(|&&v| v == grade).count() * 2 > votes.len() {
            return Some(grade);
        }
    }
    (votes.len() % 2 == 1).then(|| votes[votes.len() / 2])
}

/// Pairs graded by at least two judges, with their consensus grade.
pub fn consensus(judges: &[(String, Grades)]) -> Grades {
    let mut votes: BTreeMap<&(String, String), Vec<u8>> = BTreeMap::new();
    for (_, grades) in judges {
        for (pair, &grade) in grades {
            votes.entry(pair).or_default().push(grade);
        }
    }
    votes
        .into_iter()
        .filter_map(|(pair, v)| consensus_grade(v).map(|g| (pair.clone(), g)))
        .collect()
}

fn mean(values: &BTreeMap<String, f64>) -> f64 {
    values.values().sum::<f64>() / values.len() as f64
}

fn f3(x: f64) -> String {
    if x.is_nan() {
        "n/a".to_owned()
    } else {
        format!("{x:.3}")
    }
}

fn opt3(x: Option<f64>) -> String {
    x.map_or_else(|| "n/a".to_owned(), f3)
}

/// Per-query scores over the query list; also how many queries had no relevant judged doc.
fn scores(
    queries: &[(String, String)],
    runs: &Runs,
    qrels: &Qrels,
    metric: Metric,
) -> (BTreeMap<String, f64>, usize) {
    let (no_run, no_rels) = (Vec::new(), BTreeMap::new());
    let mut out = BTreeMap::new();
    let mut excluded = 0;
    for (qid, _) in queries {
        let run = runs.get(qid).unwrap_or(&no_run);
        match metric(run, qrels.get(qid).unwrap_or(&no_rels), SCORE_K) {
            Some(score) => {
                out.insert(qid.clone(), score);
            }
            None => excluded += 1,
        }
    }
    (out, excluded)
}

fn coverage(queries: &[(String, String)], runs: &Runs, grades: &Grades) -> f64 {
    let (mut graded, mut total) = (0usize, 0usize);
    for (qid, _) in queries {
        for url in runs.get(qid).into_iter().flatten().take(SCORE_K) {
            total += 1;
            graded += usize::from(grades.contains_key(&(qid.clone(), url.clone())));
        }
    }
    graded as f64 / total as f64
}

fn judge_section(
    out: &mut String,
    name: &str,
    queries: &[(String, String)],
    runs: &[(String, Runs)],
    grades: &Grades,
) {
    let qrels = qrels_of(grades);
    out.push_str(&format!(
        "### {name}\n\n{} graded pairs.\n\n| system | nDCG@10 | MRR@10 | judged coverage | queries scored | queries excluded |\n|---|---|---|---|---|---|\n",
        grades.len()
    ));
    let mut per_system = Vec::new();
    for (system, run) in runs {
        let (ndcg, excluded) = scores(queries, run, &qrels, ndcg_at);
        let (mrr, _) = scores(queries, run, &qrels, mrr_at);
        out.push_str(&format!(
            "| {system} | {} | {} | {} | {} | {excluded} |\n",
            f3(mean(&ndcg)),
            f3(mean(&mrr)),
            f3(coverage(queries, run, grades)),
            ndcg.len()
        ));
        per_system.push((system.as_str(), ndcg));
    }
    let Some((_, treated)) = per_system.iter().find(|(s, _)| *s == TREATMENT) else {
        out.push('\n');
        return;
    };
    out.push_str(&format!(
        "\nPaired bootstrap of nDCG@10, {TREATMENT} minus the system ({BOOTSTRAP_RESAMPLES} resamples, seed {BOOTSTRAP_SEED}, 95% CI).\n\n| versus | mean difference | 95% CI |\n|---|---|---|\n"
    ));
    for (system, base) in per_system.iter().filter(|(s, _)| *s != TREATMENT) {
        let qids: Vec<&String> = treated.keys().filter(|q| base.contains_key(*q)).collect();
        let a: Vec<f64> = qids.iter().map(|q| base[*q]).collect();
        let b: Vec<f64> = qids.iter().map(|q| treated[*q]).collect();
        let boot = paired_bootstrap(&a, &b, BOOTSTRAP_RESAMPLES, BOOTSTRAP_SEED);
        out.push_str(&format!(
            "| {system} | {:+.3} | [{:+.3}, {:+.3}] |\n",
            boot.mean_delta, boot.ci_low, boot.ci_high
        ));
    }
    out.push('\n');
}

fn agreement_section(out: &mut String, judges: &[(String, Grades)]) {
    out.push_str("## Judge agreement\n\n| judge A | judge B | pairs graded by both | exact agreement | Cohen's kappa |\n|---|---|---|---|---|\n");
    for (i, (name_a, a)) in judges.iter().enumerate() {
        for (name_b, b) in &judges[i + 1..] {
            let both: Vec<(u8, u8)> = a
                .iter()
                .filter_map(|(pair, &x)| b.get(pair).map(|&y| (x, y)))
                .collect();
            let (xs, ys): (Vec<u8>, Vec<u8>) = both.iter().copied().unzip();
            let exact = both.iter().filter(|(x, y)| x == y).count() as f64 / both.len() as f64;
            out.push_str(&format!(
                "| {name_a} | {name_b} | {} | {} | {} |\n",
                both.len(),
                f3(exact),
                opt3(cohen_kappa(&xs, &ys))
            ));
        }
    }
    let shared: BTreeSet<&(String, String)> = judges
        .first()
        .map(|(_, g)| {
            g.keys()
                .filter(|p| judges.iter().all(|(_, o)| o.contains_key(*p)))
                .collect()
        })
        .unwrap_or_default();
    let items: Vec<Vec<u8>> = shared
        .iter()
        .map(|p| judges.iter().map(|(_, g)| g[*p]).collect())
        .collect();
    let all_agree = items
        .iter()
        .filter(|v| v.iter().all(|&g| g == v[0]))
        .count() as f64
        / items.len() as f64;
    out.push_str(&format!(
        "\nAll {} judges, pairs graded by all: n = {}, exact agreement {}, Fleiss' kappa {}.\n\n",
        judges.len(),
        items.len(),
        f3(all_agree),
        opt3(fleiss_kappa(&items))
    ));
}

/// The Markdown report. `runs` are `(system, run)`; `judges` are `(name, grades)`.
pub fn render(
    queries: &[(String, String)],
    runs: &[(String, Runs)],
    judges: &[(String, Grades)],
) -> String {
    let mut runs = runs.to_vec();
    runs.sort_by(|a, b| a.0.cmp(&b.0));
    let mut out = String::from(
        "# Live track scores\n\nJudges are models, not humans: agreement between them is not human inter-annotator agreement.\n\nGrades: 0 not relevant, 1 partly relevant, 2 good answer. Unjudged pairs count as not relevant for nDCG; coverage shows how many of each system's top 10 were graded. Queries with no relevant judged document are excluded.\n\n## Scores per judge\n\n",
    );
    for (name, grades) in judges {
        judge_section(&mut out, name, queries, &runs, grades);
    }
    if judges.len() >= 2 {
        agreement_section(&mut out, judges);
        let merged = consensus(judges);
        out.push_str("## Consensus\n\nMajority grade over the judges that graded a pair (at least two); no majority takes the median for an odd number of voters, and a two-judge disagreement is skipped.\n\n");
        judge_section(&mut out, "consensus", queries, &runs, &merged);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn grades(rows: &[(&str, &str, u8)]) -> Grades {
        rows.iter()
            .map(|(q, u, g)| ((q.to_string(), u.to_string()), *g))
            .collect()
    }

    #[test]
    fn cohen_kappa_matches_the_hand_computed_case() {
        // 20 both good, 5 A good / B not, 10 A not / B good, 15 both not: po 0.7, pe 0.5.
        let mut a = vec![2u8; 20];
        let mut b = vec![2u8; 20];
        a.extend([2; 5]);
        b.extend([0; 5]);
        a.extend([0; 10]);
        b.extend([2; 10]);
        a.extend([0; 15]);
        b.extend([0; 15]);
        let kappa = cohen_kappa(&a, &b).unwrap();
        assert!((kappa - 0.4).abs() < 1e-12, "{kappa}");
        assert_eq!(cohen_kappa(&[1, 1], &[1, 1]), None);
    }

    #[test]
    fn fleiss_kappa_matches_the_hand_computed_case() {
        let items = vec![vec![0, 0, 0], vec![2, 2, 2], vec![0, 0, 2], vec![0, 2, 2]];
        let kappa = fleiss_kappa(&items).unwrap();
        assert!((kappa - 1.0 / 3.0).abs() < 1e-12, "{kappa}");
    }

    #[test]
    fn kappa_rejects_ragged_and_out_of_range_grades() {
        assert_eq!(cohen_kappa(&[0, 1], &[0, 1, 2]), None);
        assert_eq!(cohen_kappa(&[0, 3], &[0, 3]), None);
        assert_eq!(fleiss_kappa(&[vec![0, 1], vec![0, 1, 2]]), None);
        assert_eq!(fleiss_kappa(&[vec![0, 3], vec![0, 1]]), None);
    }

    #[test]
    fn consensus_majority_median_and_skips() {
        let judges = vec![
            (
                "a".to_owned(),
                grades(&[
                    ("q", "split", 0),
                    ("q", "major", 2),
                    ("q", "pair-tie", 0),
                    ("q", "pair-same", 1),
                    ("q", "solo", 2),
                ]),
            ),
            (
                "b".to_owned(),
                grades(&[
                    ("q", "split", 1),
                    ("q", "major", 2),
                    ("q", "pair-tie", 2),
                    ("q", "pair-same", 1),
                ]),
            ),
            (
                "c".to_owned(),
                grades(&[("q", "split", 2), ("q", "major", 0)]),
            ),
        ];
        let merged = consensus(&judges);
        assert_eq!(merged[&("q".into(), "split".into())], 1);
        assert_eq!(merged[&("q".into(), "major".into())], 2);
        assert_eq!(merged[&("q".into(), "pair-same".into())], 1);
        assert!(!merged.contains_key(&("q".into(), "pair-tie".into())));
        assert!(!merged.contains_key(&("q".into(), "solo".into())));
    }

    #[test]
    fn read_grades_rejects_bad_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("j.tsv");
        fs::write(
            &path,
            "L01\thttps://e.com/a\t2\n\nL01\thttps://e.com/b\t0\n",
        )
        .unwrap();
        assert_eq!(read_grades(&path).unwrap().len(), 2);
        fs::write(&path, "L01\thttps://e.com/a\t3\n").unwrap();
        assert!(read_grades(&path).is_err());
        fs::write(&path, "L01\thttps://e.com/a\n").unwrap();
        assert!(read_grades(&path).is_err());
    }

    #[test]
    fn render_scores_systems_and_states_judges_are_models() {
        let queries = vec![
            ("L01".to_owned(), "one".to_owned()),
            ("L02".to_owned(), "two".to_owned()),
        ];
        let run = |docs: &[&str]| {
            let mut r = Runs::new();
            for q in ["L01", "L02"] {
                r.insert(q.to_owned(), docs.iter().map(|d| d.to_string()).collect());
            }
            r
        };
        let runs = vec![
            (TREATMENT.to_owned(), run(&["good", "bad"])),
            ("furrowly-hybrid".to_owned(), run(&["bad", "good"])),
            ("metasearch-baseline".to_owned(), run(&["bad"])),
        ];
        // L02 has no relevant doc for judge x: excluded.
        let x = grades(&[("L01", "good", 2), ("L01", "bad", 0), ("L02", "bad", 0)]);
        let y = grades(&[("L01", "good", 2), ("L02", "good", 1)]);
        let report = render(&queries, &runs, &[("x".to_owned(), x), ("y".to_owned(), y)]);
        assert!(report.contains("Judges are models, not humans"));
        assert!(report.contains("### x"));
        assert!(report.contains("### consensus"));
        assert!(report.contains("| furrowly-hybrid-rerank | 1.000 | 1.000 |"));
        assert!(report.contains("| furrowly-hybrid | 0.631 | 0.500 |"));
        assert!(
            report.contains("| 1 | 1 |"),
            "scored 1, excluded 1:\n{report}"
        );
        assert!(report.contains("Cohen's kappa"));
        assert!(report.contains("Fleiss' kappa"));
        assert_eq!(
            report,
            render(
                &queries,
                &runs,
                &[
                    (
                        "x".to_owned(),
                        grades(&[("L01", "good", 2), ("L01", "bad", 0), ("L02", "bad", 0)])
                    ),
                    (
                        "y".to_owned(),
                        grades(&[("L01", "good", 2), ("L02", "good", 1)])
                    )
                ]
            )
        );
    }
}
