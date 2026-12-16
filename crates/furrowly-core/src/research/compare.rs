//! Heuristic agreement, conflict and duplicate flags across sources.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde::Serialize;

use super::rank::{BundlePassage, tokenize};

/// Shown next to flags: they are heuristics, not verdicts.
pub const COMPARE_NOTE: &str =
    "Heuristic flags from word overlap and numbers; verify before relying on them.";

/// Detail for a passage pair whose text is near-identical.
const DUPLICATE_DETAIL: &str = "near-identical text; likely the same source republished";

/// English function words dropped before overlap counting.
pub(crate) const STOPWORDS: &[&str] = &[
    "a", "about", "after", "again", "against", "all", "also", "an", "and", "any", "are", "as",
    "at", "be", "because", "been", "before", "being", "between", "both", "but", "by", "can",
    "could", "did", "do", "does", "down", "during", "each", "for", "from", "had", "has", "have",
    "he", "her", "here", "his", "how", "if", "in", "into", "is", "it", "its", "just", "may",
    "more", "most", "must", "my", "no", "not", "of", "off", "on", "only", "or", "other", "our",
    "out", "over", "said", "same", "shall", "she", "should", "so", "some", "such", "than", "that",
    "the", "their", "them", "then", "there", "these", "they", "this", "those", "through", "to",
    "under", "up", "very", "was", "we", "were", "what", "when", "where", "which", "while", "who",
    "whom", "why", "will", "with", "would", "you", "your",
];

/// What a comparison found. Serialized lowercase.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CompareKind {
    Conflict,
    Agree,
    Duplicate,
}

/// One side of a comparison.
#[derive(Debug, PartialEq, Serialize)]
pub struct Claim {
    pub source: String,
    pub text: String,
}

/// One flagged relation between two claims.
#[derive(Debug, PartialEq, Serialize)]
pub struct Comparison {
    pub kind: CompareKind,
    pub a: Claim,
    pub b: Claim,
    pub detail: String,
}

struct Sentence {
    text: String,
    content: HashSet<String>,
    numbers: BTreeSet<String>,
}

struct Prepared {
    sentences: Vec<Sentence>,
    shingles: HashSet<Vec<String>>,
}

struct Candidate {
    kind: CompareKind,
    score: f64,
    a: Claim,
    b: Claim,
    detail: String,
}

/// Flags agreement, numeric conflict and duplication between passages from
/// different origins. At most two flags per source pair and kind, twelve overall.
pub fn compare(passages: &[BundlePassage], origin_of: &HashMap<String, String>) -> Vec<Comparison> {
    let prepared: Vec<Prepared> = passages.iter().map(|p| prepare(&p.text)).collect();
    let mut candidates = Vec::new();
    let mut suppressed: HashSet<(String, String)> = HashSet::new();

    for (i, pa) in passages.iter().enumerate() {
        for (j, pb) in passages.iter().enumerate().skip(i + 1) {
            if pa.source == pb.source || origin(pa, origin_of) == origin(pb, origin_of) {
                continue;
            }
            let (a, b) = canonical(i, j, pa, pb);
            let (ca, cb) = (&passages[a], &passages[b]);
            let overlap = jaccard(&prepared[a].shingles, &prepared[b].shingles);
            if overlap >= 0.8 {
                suppressed.insert((ca.source.clone(), cb.source.clone()));
                candidates.push(Candidate {
                    kind: CompareKind::Duplicate,
                    score: overlap,
                    a: claim(ca),
                    b: claim(cb),
                    detail: DUPLICATE_DETAIL.to_string(),
                });
            }
        }
    }

    for (i, pa) in passages.iter().enumerate() {
        for (j, pb) in passages.iter().enumerate().skip(i + 1) {
            if pa.source == pb.source || origin(pa, origin_of) == origin(pb, origin_of) {
                continue;
            }
            let (a, b) = canonical(i, j, pa, pb);
            let (ca, cb) = (&passages[a], &passages[b]);
            if suppressed.contains(&(ca.source.clone(), cb.source.clone())) {
                continue;
            }
            for sa in &prepared[a].sentences {
                for sb in &prepared[b].sentences {
                    let overlap = jaccard(&sa.content, &sb.content);
                    let detail = match kind(sa, sb, overlap) {
                        Some(kind) => kind,
                        None => continue,
                    };
                    candidates.push(Candidate {
                        kind: detail.0,
                        score: overlap,
                        a: Claim {
                            source: ca.source.clone(),
                            text: sa.text.clone(),
                        },
                        b: Claim {
                            source: cb.source.clone(),
                            text: sb.text.clone(),
                        },
                        detail: detail.1,
                    });
                }
            }
        }
    }

    candidates.sort_by(|x, y| {
        x.kind
            .cmp(&y.kind)
            .then(y.score.total_cmp(&x.score))
            .then(x.a.source.cmp(&y.a.source))
            .then(x.b.source.cmp(&y.b.source))
    });

    let mut per_pair: HashMap<(CompareKind, String, String), usize> = HashMap::new();
    let mut out = Vec::new();
    for candidate in candidates {
        let key = (
            candidate.kind,
            candidate.a.source.clone(),
            candidate.b.source.clone(),
        );
        let count = per_pair.entry(key).or_default();
        if *count >= 2 {
            continue;
        }
        *count += 1;
        out.push(Comparison {
            kind: candidate.kind,
            a: candidate.a,
            b: candidate.b,
            detail: candidate.detail,
        });
        if out.len() == 12 {
            break;
        }
    }
    out
}

fn origin<'a>(passage: &'a BundlePassage, origin_of: &'a HashMap<String, String>) -> &'a str {
    origin_of
        .get(&passage.source)
        .map(String::as_str)
        .unwrap_or(&passage.source)
}

/// Puts the lexicographically smaller source first so output is stable.
fn canonical(i: usize, j: usize, a: &BundlePassage, b: &BundlePassage) -> (usize, usize) {
    if a.source <= b.source { (i, j) } else { (j, i) }
}

fn claim(passage: &BundlePassage) -> Claim {
    Claim {
        source: passage.source.clone(),
        text: passage.text.clone(),
    }
}

/// Classifies a sentence pair, or `None` when it is not worth flagging.
fn kind(a: &Sentence, b: &Sentence, overlap: f64) -> Option<(CompareKind, String)> {
    let both_numbers = !a.numbers.is_empty() && !b.numbers.is_empty();
    if overlap >= 0.5 && both_numbers {
        if a.numbers != b.numbers {
            return Some((
                CompareKind::Conflict,
                format!(
                    "numbers differ: {} vs {}",
                    join(&a.numbers),
                    join(&b.numbers)
                ),
            ));
        }
        return Some((CompareKind::Agree, String::new()));
    }
    if overlap >= 0.7 && a.numbers.is_empty() && b.numbers.is_empty() {
        return Some((CompareKind::Agree, String::new()));
    }
    None
}

fn join(numbers: &BTreeSet<String>) -> String {
    numbers.iter().cloned().collect::<Vec<_>>().join(", ")
}

/// Token overlap of the two sets; zero when both are empty.
fn jaccard<T: Eq + std::hash::Hash>(a: &HashSet<T>, b: &HashSet<T>) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 0.0;
    }
    let intersection = a.intersection(b).count();
    intersection as f64 / (a.len() + b.len() - intersection) as f64
}

fn prepare(text: &str) -> Prepared {
    Prepared {
        sentences: split_sentences(text)
            .into_iter()
            .map(|text| Sentence {
                content: content(&text),
                numbers: numbers(&text),
                text,
            })
            .collect(),
        shingles: tokenize(text).windows(5).map(<[String]>::to_vec).collect(),
    }
}

/// Splits after '.', '!' or '?' followed by whitespace; keeps 6–80 words, up
/// to 300 characters.
fn split_sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut chars = text.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        if matches!(c, '.' | '!' | '?')
            && chars.peek().is_some_and(|(_, next)| next.is_whitespace())
        {
            push_sentence(&mut out, &text[start..=i]);
            start = i + c.len_utf8();
        }
    }
    push_sentence(&mut out, &text[start..]);
    out
}

fn push_sentence(out: &mut Vec<String>, raw: &str) {
    let sentence = raw.trim();
    if (6..=80).contains(&tokenize(sentence).len()) {
        out.push(sentence.chars().take(300).collect());
    }
}

/// Tokens minus stopwords and numbers, keeping words of at least three chars.
fn content(text: &str) -> HashSet<String> {
    tokenize(text)
        .into_iter()
        .filter(|token| {
            token.chars().count() >= 3
                && !STOPWORDS.contains(&token.as_str())
                && !token.chars().all(|c| c.is_ascii_digit())
        })
        .collect()
}

/// Numbers matching `\d[\d,]*(?:\.\d+)?%?` with commas removed.
fn numbers(text: &str) -> BTreeSet<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"\d[\d,]*(?:\.\d+)?%?").expect("valid number regex"));
    re.find_iter(text)
        .map(|m| m.as_str().replace(',', ""))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::est_tokens;

    fn p(source: &str, text: &str) -> BundlePassage {
        BundlePassage {
            source: source.to_string(),
            text: text.to_string(),
            score: 0.0,
            est_tokens: est_tokens(text),
        }
    }

    fn origins(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(source, origin)| (source.to_string(), origin.to_string()))
            .collect()
    }

    #[test]
    fn numeric_conflict_flagged() {
        let passages = [
            p(
                "bridge-a",
                "The bridge is 1,280 metres long and opened to traffic in 1937.",
            ),
            p(
                "bridge-b",
                "The bridge is 1,300 metres long and opened to traffic in 1937.",
            ),
        ];
        let out = compare(
            &passages,
            &origins(&[("bridge-a", "wire-a"), ("bridge-b", "wire-b")]),
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, CompareKind::Conflict);
        assert!(out[0].detail.contains("1280") && out[0].detail.contains("1300"));
    }

    #[test]
    fn same_numbers_agree() {
        let passages = [
            p(
                "bridge-a",
                "The bridge is 1,280 metres long and opened to traffic in 1937.",
            ),
            p(
                "bridge-b",
                "The bridge is 1,280 metres long and was opened to traffic in 1937.",
            ),
        ];
        let out = compare(
            &passages,
            &origins(&[("bridge-a", "wire-a"), ("bridge-b", "wire-b")]),
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, CompareKind::Agree);
    }

    #[test]
    fn paraphrase_without_numbers_agrees_at_0_7() {
        let passages = [
            p(
                "a1",
                "Officials confirmed the new railway station will open to passengers next spring.",
            ),
            p(
                "a2",
                "Officials confirmed the railway station will open to passengers next spring.",
            ),
            p(
                "b1",
                "The council approved the budget for repairs to the town library roof.",
            ),
            p(
                "b2",
                "The council approved funding for repairs of the library roof.",
            ),
        ];
        let out = compare(
            &passages,
            &origins(&[
                ("a1", "wire-a"),
                ("a2", "wire-b"),
                ("b1", "wire-c"),
                ("b2", "wire-d"),
            ]),
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, CompareKind::Agree);
        assert_eq!(
            (out[0].a.source.as_str(), out[0].b.source.as_str()),
            ("a1", "a2")
        );
    }

    #[test]
    fn same_origin_never_compared() {
        let passages = [
            p(
                "bridge-a",
                "The bridge is 1,280 metres long and opened to traffic in 1937.",
            ),
            p(
                "bridge-b",
                "The bridge is 1,300 metres long and opened to traffic in 1937.",
            ),
        ];
        let out = compare(
            &passages,
            &origins(&[("bridge-a", "wire"), ("bridge-b", "wire")]),
        );
        assert!(out.is_empty());
    }

    #[test]
    fn low_overlap_not_compared() {
        let passages = [
            p(
                "a",
                "Volcanic ash disrupted flights across the northern airports last week.",
            ),
            p(
                "b",
                "The local football club signed a new goalkeeper on Tuesday.",
            ),
        ];
        let out = compare(&passages, &origins(&[("a", "wire-a"), ("b", "wire-b")]));
        assert!(out.is_empty());
    }

    #[test]
    fn syndicated_passages_duplicate_and_suppress_sentence_flags() {
        let text = "The port authority said the new terminal handles twelve thousand containers every week during peak season.";
        let passages = [p("paper-a", text), p("paper-b", text)];
        let out = compare(
            &passages,
            &origins(&[("paper-a", "wire-a"), ("paper-b", "wire-b")]),
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].kind, CompareKind::Duplicate);
        assert_eq!(out[0].detail, DUPLICATE_DETAIL);
    }

    #[test]
    fn capped_at_12_conflicts_first() {
        let passages: Vec<BundlePassage> = (0..8)
            .map(|i| {
                p(
                    &format!("source-{i}"),
                    &format!(
                        "The tower is {} metres tall and was finished in {}. \
                         The bridge is {} metres long and opened in {}.",
                        100 + i,
                        1900 + i,
                        200 + i,
                        1950 + i
                    ),
                )
            })
            .collect();
        let map: HashMap<String, String> = (0..8)
            .map(|i| (format!("source-{i}"), format!("origin-{i}")))
            .collect();
        let out = compare(&passages, &map);
        assert_eq!(out.len(), 12);
        assert!(out.iter().all(|c| c.kind == CompareKind::Conflict));
        let mut per_pair: HashMap<(&str, &str), usize> = HashMap::new();
        for c in &out {
            *per_pair
                .entry((c.a.source.as_str(), c.b.source.as_str()))
                .or_default() += 1;
        }
        assert!(per_pair.values().all(|count| *count <= 2));
    }

    #[test]
    fn deterministic_order() {
        let passages: Vec<BundlePassage> = (0..4)
            .map(|i| {
                p(
                    &format!("source-{i}"),
                    &format!(
                        "The tower is {} metres tall and was finished in {}.",
                        100 + i,
                        1900 + i
                    ),
                )
            })
            .collect();
        let map: HashMap<String, String> = (0..4)
            .map(|i| (format!("source-{i}"), format!("origin-{i}")))
            .collect();
        assert_eq!(compare(&passages, &map), compare(&passages, &map));
    }
}
