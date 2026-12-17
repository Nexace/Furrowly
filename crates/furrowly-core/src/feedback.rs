//! Local result feedback (thumbs up/down per query) and search history.

use std::collections::{HashMap, HashSet};

use rusqlite::{TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::merge::{RRF_K, SearchResult};
use crate::store::{Store, StoreError};
use crate::urlnorm::{Url, canonicalize};

/// Score added for a vote under the same (normalized) query.
pub const EXACT_VOTE_WEIGHT: f64 = 0.008;
/// Score added per net vote under other queries, capped by [`OTHER_VOTE_CAP`].
pub const OTHER_VOTE_WEIGHT: f64 = 0.0004;
pub const OTHER_VOTE_CAP: i32 = 2;
/// History rows kept.
const HISTORY_KEEP: i64 = 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Vote {
    Up,
    Down,
}

impl Vote {
    fn value(self) -> i32 {
        match self {
            Vote::Up => 1,
            Vote::Down => -1,
        }
    }
}

/// Trim, lowercase and collapse whitespace runs.
pub fn normalize_query(q: &str) -> String {
    q.split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Votes by canonical URL string: `exact` under this query, `other` the net under all others.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FeedbackVotes {
    pub exact: HashMap<String, i32>,
    pub other: HashMap<String, i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HistoryEntry {
    pub query: String,
    pub mode: String,
    pub at: i64,
}

fn key(url: &Url) -> String {
    canonicalize(url.as_str())
        .unwrap_or_else(|_| url.clone())
        .to_string()
}

/// Re-ranks by position score plus vote adjustments (stable) and records each exact vote.
pub fn apply_feedback(results: Vec<SearchResult>, votes: &FeedbackVotes) -> Vec<SearchResult> {
    let mut scored: Vec<(f64, SearchResult)> = results
        .into_iter()
        .enumerate()
        .map(|(index, mut result)| {
            let url = key(&result.url);
            let exact = votes.exact.get(&url).copied().unwrap_or(0);
            let other = votes
                .other
                .get(&url)
                .copied()
                .unwrap_or(0)
                .clamp(-OTHER_VOTE_CAP, OTHER_VOTE_CAP);
            result.vote = match exact {
                1.. => Some(Vote::Up),
                ..=-1 => Some(Vote::Down),
                0 => None,
            };
            let score = 1.0 / (RRF_K + index as f64 + 1.0)
                + EXACT_VOTE_WEIGHT * f64::from(exact)
                + OTHER_VOTE_WEIGHT * f64::from(other);
            (score, result)
        })
        .collect();
    scored.sort_by(|a, b| b.0.total_cmp(&a.0));
    scored.into_iter().map(|(_, result)| result).collect()
}

impl Store {
    /// `None` clears the vote.
    pub fn set_vote(
        &mut self,
        query: &str,
        url: &Url,
        vote: Option<Vote>,
    ) -> Result<(), StoreError> {
        let (query, url) = (normalize_query(query), key(url));
        match vote {
            Some(vote) => self.conn().execute(
                "INSERT INTO feedback (url, query_norm, vote, at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (url, query_norm) DO UPDATE SET vote = ?3, at = ?4",
                params![url, query, vote.value(), crate::store::now()],
            )?,
            None => self.conn().execute(
                "DELETE FROM feedback WHERE url = ?1 AND query_norm = ?2",
                params![url, query],
            )?,
        };
        Ok(())
    }

    pub fn votes_for(&self, query: &str, urls: &[Url]) -> Result<FeedbackVotes, StoreError> {
        let query = normalize_query(query);
        let mut votes = FeedbackVotes::default();
        let mut stmt = self
            .conn()
            .prepare("SELECT query_norm = ?2, SUM(vote) FROM feedback WHERE url = ?1 GROUP BY 1")?;
        for url in urls {
            let url = key(url);
            let rows = stmt.query_map(params![url, query], |row| {
                Ok((row.get::<_, bool>(0)?, row.get::<_, i32>(1)?))
            })?;
            for row in rows {
                let (exact, sum) = row?;
                let map = if exact {
                    &mut votes.exact
                } else {
                    &mut votes.other
                };
                let _ = map.insert(url.clone(), sum);
            }
        }
        Ok(votes)
    }

    pub fn reset_feedback(&mut self) -> Result<(), StoreError> {
        self.conn().execute("DELETE FROM feedback", [])?;
        Ok(())
    }

    /// Appends one row and trims the table to the newest 1,000 in the same transaction.
    pub fn record_history(&mut self, query: &str, mode: &str, at: i64) -> Result<(), StoreError> {
        let query = query.split_whitespace().collect::<Vec<_>>().join(" ");
        if query.is_empty() {
            return Ok(());
        }
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO history (query, mode, at) VALUES (?1, ?2, ?3)",
            params![query, mode, at],
        )?;
        tx.execute(
            "DELETE FROM history WHERE id <= COALESCE(
               (SELECT id FROM history ORDER BY id DESC LIMIT 1 OFFSET ?1), 0)",
            [HISTORY_KEEP],
        )?;
        Ok(tx.commit()?)
    }

    /// Distinct queries (case-insensitive), newest first, whose text starts with `prefix`.
    pub fn history(&self, prefix: &str, limit: usize) -> Result<Vec<HistoryEntry>, StoreError> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let prefix = normalize_query(prefix);
        let mut stmt = self
            .conn()
            .prepare("SELECT query, mode, at FROM history ORDER BY id DESC")?;
        let rows = stmt.query_map([], |row| {
            Ok(HistoryEntry {
                query: row.get(0)?,
                mode: row.get(1)?,
                at: row.get(2)?,
            })
        })?;
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for row in rows {
            let entry = row?;
            let norm = normalize_query(&entry.query);
            if norm.starts_with(&prefix) && seen.insert(norm) {
                out.push(entry);
                if out.len() >= limit {
                    break;
                }
            }
        }
        Ok(out)
    }

    pub fn clear_history(&mut self) -> Result<(), StoreError> {
        self.conn().execute("DELETE FROM history", [])?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::merge::Origin;
    use rusqlite::OptionalExtension;

    fn open() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("s.db")).unwrap();
        (dir, store)
    }

    fn results(n: usize) -> Vec<SearchResult> {
        (0..n)
            .map(|i| SearchResult {
                url: Url::parse(&format!("https://a.test/{i}")).unwrap(),
                title: format!("t{i}"),
                snippet: String::new(),
                origin: Origin::Local,
                fetched_at: None,
                published_at: None,
                vote: None,
            })
            .collect()
    }

    fn votes(exact: &[(usize, i32)], other: &[(usize, i32)]) -> FeedbackVotes {
        let k = |i: usize| format!("https://a.test/{i}");
        FeedbackVotes {
            exact: exact.iter().map(|&(i, v)| (k(i), v)).collect(),
            other: other.iter().map(|&(i, v)| (k(i), v)).collect(),
        }
    }

    fn order(r: &[SearchResult]) -> Vec<usize> {
        r.iter()
            .map(|r| r.url.path()[1..].parse().unwrap())
            .collect()
    }

    #[test]
    fn exact_upvote_moves_to_top() {
        let out = apply_feedback(results(20), &votes(&[(19, 1)], &[]));
        assert_eq!(order(&out)[0], 19);
        assert_eq!(out[0].vote, Some(Vote::Up));
    }

    #[test]
    fn exact_downvote_moves_below_unvoted() {
        let out = apply_feedback(results(20), &votes(&[(0, -1)], &[]));
        assert_eq!(*order(&out).last().unwrap(), 0);
        assert_eq!(out[19].vote, Some(Vote::Down));
    }

    #[test]
    fn other_query_votes_nudge_three_places() {
        let out = apply_feedback(results(20), &votes(&[], &[(7, 5)]));
        assert_eq!(order(&out).iter().position(|&i| i == 7), Some(4));
    }

    #[test]
    fn vote_none_clears_row() {
        let (_d, mut store) = open();
        let url = Url::parse("https://a.test/0").unwrap();
        store.set_vote("q", &url, Some(Vote::Up)).unwrap();
        store.set_vote("q", &url, None).unwrap();
        let v = store.votes_for("q", &[url]).unwrap();
        assert!(v.exact.is_empty() && v.other.is_empty());
    }

    #[test]
    fn votes_keyed_by_normalized_query() {
        let (_d, mut store) = open();
        let url = Url::parse("https://a.test/0").unwrap();
        store
            .set_vote("  Rust  Async", &url, Some(Vote::Up))
            .unwrap();
        let exact = store
            .votes_for("rust async", std::slice::from_ref(&url))
            .unwrap();
        assert_eq!(exact.exact.get(url.as_str()), Some(&1));
        let other = store.votes_for("rust", std::slice::from_ref(&url)).unwrap();
        assert_eq!(other.other.get(url.as_str()), Some(&1));
        assert!(other.exact.is_empty());
    }

    #[test]
    fn history_distinct_newest_first_by_prefix() {
        let (_d, mut store) = open();
        for (i, q) in ["rust", "ruby", "go", "rust"].iter().enumerate() {
            store.record_history(q, "hybrid", i as i64).unwrap();
        }
        let got: Vec<_> = store
            .history("ru", 10)
            .unwrap()
            .into_iter()
            .map(|e| e.query)
            .collect();
        assert_eq!(got, ["rust", "ruby"]);
        // A prefix is literal text, never a pattern.
        assert!(store.history("%", 10).unwrap().is_empty());
        assert!(store.history("r_st", 10).unwrap().is_empty());
        assert!(store.history("ru", 0).unwrap().is_empty());
    }

    #[test]
    fn history_keeps_newest_1000() {
        let (_d, mut store) = open();
        for i in 0..1_005 {
            store.record_history(&format!("q{i}"), "local", i).unwrap();
        }
        let n: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM history", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1_000);
        let oldest: Option<String> = store
            .conn()
            .query_row("SELECT query FROM history ORDER BY id LIMIT 1", [], |r| {
                r.get(0)
            })
            .optional()
            .unwrap();
        assert_eq!(oldest.as_deref(), Some("q5"));
    }
}
