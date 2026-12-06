//! Reciprocal rank fusion of local and live search results.

use std::collections::HashMap;
use std::collections::hash_map::Entry;

use serde::Serialize;

use crate::feedback::Vote;
use crate::local::LocalHit;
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
            Entry::Occupied(entry) => {
                if let Some((score, _)) = scored.get_mut(*entry.get()) {
                    *score += reciprocal_rank(index);
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(scored.len());
                scored.push((reciprocal_rank(index), result));
            }
        }
    }

    for (index, hit) in live.iter().enumerate() {
        let url = canonical_key(&hit.url);
        let result = SearchResult {
            url: url.clone(),
            title: hit.title.clone(),
            snippet: hit.snippet.clone(),
            origin: Origin::Live { provider },
            fetched_at: None,
            published_at: hit.published,
            vote: None,
        };
        match slots.entry(url) {
            Entry::Occupied(entry) => {
                if let Some((score, existing)) = scored.get_mut(*entry.get()) {
                    *score += reciprocal_rank(index);
                    if existing.origin == Origin::Local {
                        existing.origin = Origin::Both { provider };
                    }
                }
            }
            Entry::Vacant(entry) => {
                entry.insert(scored.len());
                scored.push((reciprocal_rank(index), result));
            }
        }
    }

    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    scored.truncate(limit);
    scored.into_iter().map(|(_, result)| result).collect()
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
}
