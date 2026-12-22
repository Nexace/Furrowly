//! Reciprocal rank fusion of local and live search results.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};

use serde::Serialize;

use crate::feedback::Vote;
use crate::local::{Candidate, LocalHit};
use crate::provider::WebResult;
use crate::urlnorm::{Url, canonicalize};

/// Rank-fusion smoothing constant from the original RRF paper.
pub const RRF_K: f64 = 60.0;

/// Where a merged result came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Origin {
    Live { provider: &'static str },
    Local,
    Both { provider: &'static str },
}

/// One result of a hybrid search.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SearchResult {
    pub url: Url,
    pub title: String,
    pub snippet: String,
    pub origin: Origin,
    pub fetched_at: Option<i64>,
    /// Publication time (Unix seconds) when the page or provider says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub published_at: Option<i64>,
    /// The user's vote for this result under this query, set by `apply_feedback`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vote: Option<Vote>,
}

/// Fuses the two ranked lists by reciprocal rank, one result per canonical URL,
/// best first. Ties keep local results ahead, and an item in both lists keeps
/// the local title, snippet and fetch time.
pub fn rrf_merge(
    local: &[LocalHit],
    live: &[WebResult],
    live_provider: Option<&'static str>,
    limit: usize,
) -> Vec<SearchResult> {
    let provider = live_provider.unwrap_or("unknown");
    let mut scored: Vec<(f64, SearchResult)> = Vec::new();
    let mut slots: HashMap<Url, usize> = HashMap::new();

    // A list that repeats a canonical URL (utm variants) scores it once.
    let mut counted: HashSet<usize> = HashSet::new();

    // Local first, so equal scores sort local first and shared fields stay local.
    for (index, hit) in local.iter().enumerate() {
        let url = canonical_key(&hit.url);
        let result = SearchResult {
            url: url.clone(),
            title: hit.title.clone(),
            snippet: hit.snippet.clone(),
            origin: Origin::Local,
            fetched_at: Some(hit.fetched_at),
            published_at: hit.published_at,
            vote: None,
        };
        match slots.entry(url) {
            Entry::Occupied(_) => {}
            Entry::Vacant(entry) => {
                counted.insert(scored.len());
                entry.insert(scored.len());
                scored.push((reciprocal_rank(index), result));
            }
        }
    }

    counted.clear();
    for (index, hit) in live.iter().enumerate() {
        let hit_provider = hit.provider.unwrap_or(provider);
        let url = canonical_key(&hit.url);
        let result = SearchResult {
            url: url.clone(),
            title: hit.title.clone(),
            snippet: hit.snippet.clone(),
            origin: Origin::Live {
                provider: hit_provider,
            },
            fetched_at: None,
            published_at: hit.published,
            vote: None,
        };
        match slots.entry(url) {
            Entry::Occupied(entry) => {
                if counted.insert(*entry.get())
                    && let Some((score, existing)) = scored.get_mut(*entry.get())
                {
                    *score += reciprocal_rank(index);
                    if existing.origin == Origin::Local {
                        existing.origin = Origin::Both {
                            provider: hit_provider,
                        };
                    }
                }
            }
            Entry::Vacant(entry) => {
                counted.insert(scored.len());
                entry.insert(scored.len());
                scored.push((reciprocal_rank(index), result));
            }
        }
    }

    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    scored.truncate(limit);
    scored.into_iter().map(|(_, result)| result).collect()
}

/// Fuses the BM25 and vector candidate lists by reciprocal rank ([`RRF_K`]), one candidate per
/// document (by `doc_id` and by canonical URL), best first, cut to `limit`. A document counts once
/// per list, at its best rank there. Equal scores keep BM25 order first (stable sort), and a
/// document in both lists keeps the BM25 candidate, so its passage is the BM25 one.
pub fn rrf_fuse_local(bm25: Vec<Candidate>, vec: Vec<Candidate>, limit: usize) -> Vec<Candidate> {
    let mut scored: Vec<(f64, Candidate)> = Vec::new();
    let mut by_id: HashMap<i64, usize> = HashMap::new();
    let mut by_url: HashMap<Url, usize> = HashMap::new();
    for list in [bm25, vec] {
        let mut counted = HashSet::new();
        for (index, candidate) in list.into_iter().enumerate() {
            let url = canonical_key(&candidate.hit.url);
            let known = by_id
                .get(&candidate.doc_id)
                .or_else(|| by_url.get(&url))
                .copied();
            let slot = known.unwrap_or_else(|| {
                let slot = scored.len();
                by_id.insert(candidate.doc_id, slot);
                by_url.insert(url, slot);
                scored.push((0.0, candidate));
                slot
            });
            if counted.insert(slot)
                && let Some((score, _)) = scored.get_mut(slot)
            {
                *score += reciprocal_rank(index);
            }
        }
    }
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    scored.truncate(limit);
    scored.into_iter().map(|(_, c)| c).collect()
}

fn reciprocal_rank(index: usize) -> f64 {
    1.0 / (RRF_K + index as f64 + 1.0)
}

/// Canonical URL, or the original when it cannot be canonicalized.
fn canonical_key(url: &Url) -> Url {
    canonicalize(url.as_str()).unwrap_or_else(|_| url.clone())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn local(url: &str, title: &str) -> LocalHit {
        LocalHit {
            url: Url::parse(url).unwrap(),
            title: title.to_owned(),
            snippet: format!("{title} local snippet"),
            fetched_at: 1_000,
            score: 1.0,
            published_at: None,
            lang: None,
        }
    }

    fn live(url: &str, title: &str) -> WebResult {
        WebResult {
            url: Url::parse(url).unwrap(),
            title: title.to_owned(),
            snippet: format!("{title} live snippet"),
            published: None,
            provider: None,
        }
    }

    fn urls(results: &[SearchResult]) -> Vec<&str> {
        results.iter().map(|result| result.url.as_str()).collect()
    }

    #[test]
    fn interleaves_by_rrf() {
        let local = [
            local("https://a.example/", "A"),
            local("https://b.example/", "B"),
        ];
        let live = [
            self::live("https://c.example/", "C"),
            self::live("https://d.example/", "D"),
        ];

        let merged = rrf_merge(&local, &live, Some("brave"), 10);

        assert_eq!(
            urls(&merged),
            [
                "https://a.example/",
                "https://c.example/",
                "https://b.example/",
                "https://d.example/",
            ]
        );
        assert_eq!(merged[0].origin, Origin::Local);
        assert_eq!(merged[1].origin, Origin::Live { provider: "brave" });
    }

    #[test]
    fn dedupes_by_canonical_url_and_marks_both() {
        let local = [local("https://a.example/page", "Local title")];
        let live = [self::live(
            "https://a.example/page?utm_source=x",
            "Live title",
        )];

        let merged = rrf_merge(&local, &live, Some("brave"), 10);

        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].url.as_str(), "https://a.example/page");
        assert_eq!(merged[0].origin, Origin::Both { provider: "brave" });
        assert_eq!(merged[0].title, "Local title");
        assert_eq!(merged[0].snippet, "Local title local snippet");
        assert_eq!(merged[0].fetched_at, Some(1_000));
    }

    #[test]
    fn item_in_both_lists_ranks_first() {
        let local = [
            local("https://a.example/", "A"),
            local("https://b.example/", "B"),
        ];
        let live = [
            self::live("https://c.example/", "C"),
            self::live("https://b.example/", "B"),
        ];

        let merged = rrf_merge(&local, &live, Some("brave"), 10);

        assert_eq!(merged[0].url.as_str(), "https://b.example/");
        assert_eq!(merged[0].origin, Origin::Both { provider: "brave" });
    }

    #[test]
    fn a_repeated_url_within_one_list_scores_once() {
        let local = [
            local("https://a.example/", "A"),
            local("https://b.example/", "B"),
        ];
        let live = [
            self::live("https://c.example/", "C"),
            self::live("https://c.example/?utm_source=x", "C again"),
            self::live("https://b.example/", "B"),
        ];

        let merged = rrf_merge(&local, &live, Some("brave"), 10);

        // B is in both lists; C is live-only and must not win by being listed twice.
        assert_eq!(merged[0].url.as_str(), "https://b.example/");
    }

    #[test]
    fn respects_limit() {
        let local = [
            local("https://a.example/", "A"),
            local("https://b.example/", "B"),
        ];
        let live = [
            self::live("https://c.example/", "C"),
            self::live("https://d.example/", "D"),
        ];

        let merged = rrf_merge(&local, &live, Some("brave"), 2);

        assert_eq!(urls(&merged), ["https://a.example/", "https://c.example/"]);
        assert!(rrf_merge(&local, &live, Some("brave"), 0).is_empty());
    }

    #[test]
    fn empty_inputs_give_empty() {
        assert!(rrf_merge(&[], &[], None, 10).is_empty());
    }

    fn cand(doc_id: i64, url: &str, passage: &str) -> Candidate {
        Candidate {
            doc_id,
            hit: local(url, passage),
            passage: passage.to_owned(),
        }
    }

    fn ids(fused: &[Candidate]) -> Vec<i64> {
        fused.iter().map(|c| c.doc_id).collect()
    }

    #[test]
    fn rrf_fuse_local_orders_and_dedupes() {
        let (a, b, c, d) = (1, 2, 3, 4);
        let bm25 = || {
            vec![
                cand(a, "https://a.test/", "a"),
                cand(b, "https://b.test/", "b"),
                cand(c, "https://c.test/", "c bm25"),
            ]
        };
        let vec = || {
            vec![
                cand(c, "https://c.test/", "c vec"),
                cand(d, "https://d.test/", "d"),
            ]
        };
        // c = 1/63 + 1/61, a = 1/61, then b and d tie at 1/62 and BM25 (b) stays ahead.
        let fused = rrf_fuse_local(bm25(), vec(), 10);
        assert_eq!(ids(&fused), [c, a, b, d]);
        assert_eq!(
            fused[0].passage, "c bm25",
            "a shared doc keeps the BM25 candidate"
        );
        assert_eq!(ids(&rrf_fuse_local(bm25(), vec(), 3)), [c, a, b]);
        // Same result on every call.
        assert_eq!(ids(&rrf_fuse_local(bm25(), vec(), 10)), [c, a, b, d]);

        // Another doc id at the same canonical URL is one hit, counted once per list.
        let dup = rrf_fuse_local(
            vec![
                cand(a, "https://a.test/page", "a"),
                cand(9, "https://A.test/page#frag", "a again"),
            ],
            vec![
                cand(8, "https://a.test/page", "a vec"),
                cand(d, "https://d.test/", "d"),
            ],
            10,
        );
        assert_eq!(ids(&dup), [a, d]);
        assert!(rrf_fuse_local(Vec::new(), Vec::new(), 10).is_empty());
    }
}
