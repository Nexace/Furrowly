//! In-memory BM25 ranking of research passages.

use std::collections::HashMap;

use serde::Serialize;

use crate::cjk::is_cjk;
use crate::local::est_tokens;

/// BM25 term-frequency saturation.
const K1: f32 = 1.2;
/// BM25 length normalisation.
const B: f32 = 0.75;

/// One passage of a research bundle, with its relevance score.
#[derive(Debug, Clone, Serialize)]
pub struct BundlePassage {
    pub source: String,
    pub text: String,
    pub score: f32,
    pub est_tokens: usize,
}

/// Lowercase Unicode alphanumeric runs; each CJK character is its own token.
pub fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut run = String::new();
    for c in text.chars() {
        if is_cjk(c) {
            if !run.is_empty() {
                tokens.push(std::mem::take(&mut run));
            }
            tokens.push(c.to_lowercase().collect());
        } else if c.is_alphanumeric() {
            run.extend(c.to_lowercase());
        } else if !run.is_empty() {
            tokens.push(std::mem::take(&mut run));
        }
    }
    if !run.is_empty() {
        tokens.push(run);
    }
    tokens
}

/// Scores passages against `query` with BM25, best first. Ties keep input order.
pub fn bm25_rank(query: &str, mut passages: Vec<BundlePassage>) -> Vec<BundlePassage> {
    let terms = tokenize(query);
    if terms.is_empty() || passages.is_empty() {
        passages.iter_mut().for_each(|p| p.score = 0.0);
        return passages;
    }

    let docs: Vec<Vec<String>> = passages.iter().map(|p| tokenize(&p.text)).collect();
    let n = docs.len() as f32;
    let avgdl = docs.iter().map(Vec::len).sum::<usize>() as f32 / n;
    if avgdl == 0.0 {
        passages.iter_mut().for_each(|p| p.score = 0.0);
        return passages;
    }

    // Unique query terms in query order, so the f32 sum is deterministic.
    let mut seen = std::collections::HashSet::new();
    let idf: Vec<(&str, f32)> = terms
        .iter()
        .filter(|t| seen.insert(t.as_str()))
        .map(|term| {
            let df = docs.iter().filter(|doc| doc.contains(term)).count() as f32;
            (term.as_str(), (1.0 + (n - df + 0.5) / (df + 0.5)).ln())
        })
        .collect();

    for (passage, doc) in passages.iter_mut().zip(&docs) {
        let norm = K1 * (1.0 - B + B * doc.len() as f32 / avgdl);
        passage.score = idf
            .iter()
            .map(|(term, idf)| {
                let tf = doc.iter().filter(|t| t.as_str() == *term).count() as f32;
                idf * tf * (K1 + 1.0) / (tf + norm)
            })
            .sum();
    }

    passages.sort_by(|a, b| b.score.total_cmp(&a.score));
    passages
}

/// Walks `ranked` in order, keeping passages that fit `max_tokens` and keep each
/// source at or below `per_source_cap`.
pub fn select_passages(
    ranked: Vec<BundlePassage>,
    max_tokens: usize,
    per_source_cap: usize,
) -> Vec<BundlePassage> {
    let mut selected = Vec::new();
    let mut per_source: HashMap<String, usize> = HashMap::new();
    let mut used = 0;
    for passage in ranked {
        let count = per_source.entry(passage.source.clone()).or_default();
        let cost = est_tokens(&passage.text);
        if *count >= per_source_cap || used + cost > max_tokens {
            continue;
        }
        *count += 1;
        used += cost;
        selected.push(passage);
    }
    selected
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(source: &str, text: &str) -> BundlePassage {
        BundlePassage {
            source: source.to_string(),
            text: text.to_string(),
            score: 0.0,
            est_tokens: est_tokens(text),
        }
    }

    fn sources(passages: &[BundlePassage]) -> Vec<&str> {
        passages.iter().map(|p| p.source.as_str()).collect()
    }

    #[test]
    fn exact_match_ranks_first() {
        let ranked = bm25_rank(
            "ownership",
            vec![
                p("weather", "sunny with light wind"),
                p("rust", "ownership and borrowing rules"),
            ],
        );
        assert_eq!(sources(&ranked), ["rust", "weather"]);
        assert!(ranked[0].score > 0.0);
        assert_eq!(ranked[1].score, 0.0);
    }

    #[test]
    fn idf_downweights_common_terms() {
        let ranked = bm25_rank(
            "beta gamma",
            vec![
                p("common", "beta delta epsilon zeta"),
                p("rare", "gamma delta epsilon zeta"),
                p("common2", "beta eta theta iota"),
                p("empty", "kappa lambda mu nu"),
            ],
        );
        // "beta" is in 2 of 4 passages, "gamma" in 1, so the single rare match
        // outscores the single common match.
        assert_eq!(sources(&ranked)[0], "rare");
        assert!(ranked[0].score > ranked[1].score);
        assert!(ranked[2].score > 0.0);
        assert_eq!(ranked[3].score, 0.0);
    }

    #[test]
    fn zero_overlap_scores_zero_keeps_order() {
        let ranked = bm25_rank(
            "volcano",
            vec![p("b", "second"), p("a", "first"), p("c", "third")],
        );
        assert_eq!(sources(&ranked), ["b", "a", "c"]);
        assert!(ranked.iter().all(|p| p.score == 0.0));
    }

    #[test]
    fn empty_query_returns_input_order() {
        let ranked = bm25_rank("   ", vec![p("b", "second"), p("a", "first")]);
        assert_eq!(sources(&ranked), ["b", "a"]);
    }

    #[test]
    fn cjk_query_matches() {
        let ranked = bm25_rank(
            "東京タワー",
            vec![
                p("other", "大阪城の天守閣"),
                p("tower", "東京タワーの高さは333メートル"),
            ],
        );
        assert_eq!(sources(&ranked)[0], "tower");
        assert!(ranked[0].score > 0.0);
        assert_eq!(tokenize("東京タワー"), ["東", "京", "タ", "ワ", "ー"]);
    }

    #[test]
    fn select_respects_tokens_and_cap() {
        let text = "x".repeat(80); // est_tokens = 20
        let ranked: Vec<BundlePassage> = ["a", "a", "a", "a", "b", "b", "b", "b"]
            .iter()
            .enumerate()
            .map(|(i, source)| {
                let mut p = p(source, &text);
                p.score = (8 - i) as f32;
                p
            })
            .collect();
        let selected = select_passages(ranked, 100, 3);
        assert_eq!(selected.len(), 5);
        for source in ["a", "b"] {
            assert!(selected.iter().filter(|p| p.source == source).count() <= 3);
        }
        assert!(selected.iter().map(|p| p.est_tokens).sum::<usize>() <= 100);
    }
}
