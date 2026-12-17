//! Value-based eviction and retention. Pinned documents are never deleted.

use rusqlite::params;

use crate::config::{RetentionConfig, SnapshotConfig};
use crate::prefs::{Prefs, Topic};
use crate::snapshots::prune_snapshots;
use crate::store::{
    DocSource, EvictionReport, Store, StoreError, compact_fts, db_bytes, fixed_bytes,
    index_bytes_with, job_bytes,
};

const DAY: i64 = 86_400;
const SNAPSHOT_BATCH: i64 = 100;
const DOC_BATCH: usize = 50;

/// Inputs to eviction besides the budget.
#[derive(Debug, Clone)]
pub struct EvictPolicy {
    pub topics: Vec<Topic>,
    pub personalize: bool,
    pub snapshots: SnapshotConfig,
    pub retention: RetentionConfig,
    /// Run the snapshot retention pass; the crawler turns it off after the day's first run.
    pub prune_snapshots: bool,
}

impl Default for EvictPolicy {
    fn default() -> Self {
        Self {
            topics: Vec::new(),
            personalize: true,
            snapshots: SnapshotConfig::default(),
            retention: RetentionConfig::default(),
            prune_snapshots: true,
        }
    }
}

fn source_weight(source: DocSource) -> f64 {
    match source {
        DocSource::Explicit => 3.0,
        DocSource::Bookmark | DocSource::Starred => 2.0,
        DocSource::AgentFetch => 1.5,
        DocSource::Feed | DocSource::Sitemap | DocSource::History | DocSource::Pack => 1.0,
        DocSource::Link | DocSource::SearchResult => 0.5,
    }
}

/// How much a document is worth keeping; the lowest values are evicted first.
pub fn doc_value(
    source: DocSource,
    last_accessed: i64,
    access_count: i64,
    topic_mult: f64,
    now: i64,
) -> f64 {
    let days = now.saturating_sub(last_accessed).max(0) as f64 / DAY as f64;
    source_weight(source) * (1.0 + (1.0 + access_count.max(0) as f64).ln()) * topic_mult
        / (1.0 + days / 30.0)
}

impl Store {
    /// Retention, then snapshots, `gone`/`dead` documents and low-value documents, until the
    /// database fits `budget`. `now` is explicit so callers and tests control the clock.
    pub fn enforce_budget_with(
        &mut self,
        budget: u64,
        policy: &EvictPolicy,
        now: i64,
    ) -> Result<EvictionReport, StoreError> {
        let mut evicted = 0_u64;
        let mut expired = 0_u64;
        // Eviction deletes documents and snapshots only, so job, monitor and audit bytes stay put.
        let fixed = fixed_bytes(self.conn())?;

        let cutoff = |days: u32| (days > 0).then(|| now.saturating_sub(i64::from(days) * DAY));
        let expiring = self.ids(
            "SELECT id FROM documents WHERE pinned = 0
               AND ((?1 IS NOT NULL AND last_accessed < ?1)
                 OR (source = ?3 AND ?2 IS NOT NULL AND last_accessed < ?2))",
            params![
                cutoff(policy.retention.evict_unaccessed_days),
                cutoff(policy.retention.history_unaccessed_days),
                DocSource::History,
            ],
        )?;
        for id in expiring {
            self.delete_doc(id)?;
            expired += 1;
        }
        evicted += expired;
        let mut snapshots_evicted = if policy.prune_snapshots {
            prune_snapshots(self, &policy.snapshots, now)?
        } else {
            0
        };

        while index_bytes_with(self.conn(), fixed)? > budget {
            let n = self.conn().execute(
                "DELETE FROM snapshots WHERE id IN
                   (SELECT id FROM snapshots ORDER BY fetched_at, id LIMIT ?1)",
                [SNAPSHOT_BATCH],
            )?;
            if n == 0 {
                break;
            }
            snapshots_evicted += n as u64;
        }

        if index_bytes_with(self.conn(), fixed)? > budget {
            let dead = self.ids(
                "SELECT id FROM documents WHERE pinned = 0 AND crawl_status IN ('gone', 'dead')
                 ORDER BY last_accessed, id",
                [],
            )?;
            evicted += self.evict_in_order(&dead, budget, fixed)?;
        }
        if index_bytes_with(self.conn(), fixed)? > budget {
            let prefs = Prefs {
                rules: Vec::new(),
                topics: policy.topics.clone(),
                personalize: policy.personalize,
                excluded: vec![],
            };
            let mut stmt = self.conn().prepare(
                "SELECT id, title, source, last_accessed, access_count FROM documents
                 WHERE pinned = 0",
            )?;
            let mut scored = stmt
                .query_map([], |row| {
                    let title: String = row.get(1)?;
                    let last_accessed: i64 = row.get(3)?;
                    let value = doc_value(
                        row.get(2)?,
                        last_accessed,
                        row.get(4)?,
                        prefs.topic_multiplier(&title),
                        now,
                    );
                    Ok((value, last_accessed, row.get::<_, i64>(0)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            drop(stmt);
            scored.sort_by(|a, b| a.0.total_cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2)));
            let ids: Vec<i64> = scored.into_iter().map(|(_, _, id)| id).collect();
            evicted += self.evict_in_order(&ids, budget, fixed)?;
        }

        let compacted = evicted > 0 || snapshots_evicted > 0;
        // Compaction is slow and runs under the caller's lock: only after deleting something.
        if compacted {
            compact_fts(self.conn())?;
        }
        let db_bytes = db_bytes(self.conn())?;
        let job_bytes = job_bytes(self.conn())?;
        let over_budget = index_bytes_with(self.conn(), fixed)? > budget;
        let pinned_bytes = if over_budget {
            let sum: i64 = self.conn().query_row(
                "SELECT coalesce(sum(length(CAST(markdown AS BLOB))), 0)
                 FROM documents WHERE pinned = 1",
                [],
                |row| row.get(0),
            )?;
            u64::try_from(sum).unwrap_or(0)
        } else {
            0
        };
        Ok(EvictionReport {
            evicted,
            snapshots_evicted,
            expired,
            pinned_bytes,
            db_bytes,
            job_bytes,
            over_budget,
            compacted,
        })
    }

    fn ids(&self, sql: &str, args: impl rusqlite::Params) -> Result<Vec<i64>, StoreError> {
        let mut stmt = self.conn().prepare(sql)?;
        let ids = stmt
            .query_map(args, |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(ids)
    }

    /// Deletes documents in order until under budget; contentless FTS5 only frees space
    /// after a merge, so each batch of 50 that is still over budget is compacted.
    fn evict_in_order(&mut self, ids: &[i64], budget: u64, fixed: u64) -> Result<u64, StoreError> {
        let mut deleted = 0;
        for batch in ids.chunks(DOC_BATCH) {
            for &id in batch {
                self.delete_doc(id)?;
                deleted += 1;
                if index_bytes_with(self.conn(), fixed)? <= budget {
                    return Ok(deleted);
                }
            }
            compact_fts(self.conn())?;
            if index_bytes_with(self.conn(), fixed)? <= budget {
                break;
            }
        }
        Ok(deleted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use tempfile::TempDir;

    use crate::chunk::chunk;
    use crate::snapshots::record_snapshot;
    use crate::store::NewDocument;
    use crate::urlnorm::Url;

    const NOW: i64 = 1_700_000_000;

    fn open_store() -> (TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store.db")).unwrap();
        (dir, store)
    }

    /// Incompressible-ish text so size assertions hold.
    fn noise(seed: u64, words: usize) -> String {
        let mut x = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
        (0..words)
            .map(|_| {
                x = x
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1_442_695_040_888_963_407);
                format!("w{:x}", x >> 40)
            })
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn add(store: &mut Store, name: &str, title: &str, source: DocSource) -> i64 {
        let text = noise(name.len() as u64 + name.as_bytes()[0] as u64, 1500);
        let id = store
            .upsert(&NewDocument {
                url: Url::parse(&format!("https://{name}.test/")).unwrap(),
                title: title.to_owned(),
                markdown: text.clone(),
                text: text.clone(),
                passages: chunk(&text),
                fetched_at: NOW,
                source,
            })
            .unwrap();
        store
            .conn()
            .execute(
                "UPDATE documents SET last_accessed = ?1, access_count = 0 WHERE id = ?2",
                params![NOW, id],
            )
            .unwrap();
        id
    }

    fn exists(store: &Store, id: i64) -> bool {
        store
            .conn()
            .query_row("SELECT count(*) FROM documents WHERE id = ?1", [id], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap()
            == 1
    }

    fn size(store: &Store) -> u64 {
        db_bytes(store.conn()).unwrap()
    }

    #[test]
    fn doc_value_formula() {
        assert!((doc_value(DocSource::Bookmark, NOW - 30 * DAY, 0, 1.0, NOW) - 1.0).abs() < 1e-9);
        let v = doc_value(DocSource::Explicit, NOW, 1, 2.0, NOW);
        assert!((v - 3.0 * (1.0 + 2.0_f64.ln()) * 2.0).abs() < 1e-9);
    }

    #[test]
    fn pinned_never_evicted_and_reported() {
        let (_dir, mut store) = open_store();
        let pinned: Vec<i64> = (0..3)
            .map(|i| add(&mut store, &format!("pin{i}"), "p", DocSource::Explicit))
            .collect();
        for id in &pinned {
            store
                .conn()
                .execute("UPDATE documents SET pinned = 1 WHERE id = ?1", [id])
                .unwrap();
        }
        for i in 0..5 {
            add(&mut store, &format!("free{i}"), "f", DocSource::Link);
        }

        let report = store
            .enforce_budget_with(1, &EvictPolicy::default(), NOW)
            .unwrap();

        assert_eq!(report.evicted, 5);
        assert!(report.over_budget);
        assert!(report.pinned_bytes > 0);
        assert!(pinned.iter().all(|id| exists(&store, *id)));
        assert_eq!(store.status(0).unwrap().documents, 3);
    }

    #[test]
    fn snapshots_evicted_before_documents() {
        let (_dir, mut store) = open_store();
        let ids: Vec<i64> = (0..2)
            .map(|i| add(&mut store, &format!("snap{i}"), "s", DocSource::AgentFetch))
            .collect();
        let cfg = SnapshotConfig::default();
        for (n, id) in ids.iter().enumerate() {
            for v in 0..4 {
                let old = noise((n * 10 + v) as u64 + 99, 4000);
                record_snapshot(
                    &mut store,
                    *id,
                    &old,
                    &format!("h{n}{v}"),
                    NOW - v as i64,
                    &cfg,
                    NOW,
                )
                .unwrap();
            }
        }
        let budget = size(&store) - 60_000;

        let report = store
            .enforce_budget_with(budget, &EvictPolicy::default(), NOW)
            .unwrap();

        assert!(report.snapshots_evicted > 0);
        assert_eq!(report.evicted, 0);
        assert!(!report.over_budget);
        assert!(ids.iter().all(|id| exists(&store, *id)));
    }

    #[test]
    fn gone_docs_evicted_before_live() {
        let (_dir, mut store) = open_store();
        let gone = add(&mut store, "gone", "g", DocSource::Explicit);
        let live = add(&mut store, "live", "l", DocSource::Link);
        store
            .conn()
            .execute(
                "UPDATE documents SET crawl_status = 'gone', access_count = 50 WHERE id = ?1",
                [gone],
            )
            .unwrap();
        let budget = size(&store) - 15_000;

        let report = store
            .enforce_budget_with(budget, &EvictPolicy::default(), NOW)
            .unwrap();

        assert_eq!(report.evicted, 1);
        assert!(!exists(&store, gone));
        assert!(exists(&store, live));
    }

    #[test]
    fn bookmark_outlives_link_with_same_access() {
        let (_dir, mut store) = open_store();
        let bookmark = add(&mut store, "bm", "b", DocSource::Bookmark);
        let link = add(&mut store, "lk", "l", DocSource::Link);
        let budget = size(&store) - 15_000;

        store
            .enforce_budget_with(budget, &EvictPolicy::default(), NOW)
            .unwrap();

        assert!(exists(&store, bookmark));
        assert!(!exists(&store, link));
    }

    #[test]
    fn topic_match_raises_value() {
        let (_dir, mut store) = open_store();
        let matched = add(&mut store, "m", "Rust guide", DocSource::Feed);
        let other = add(&mut store, "o", "Cooking", DocSource::Feed);
        let budget = size(&store) - 15_000;
        let topic = Topic {
            name: "rust".to_owned(),
            terms: vec!["rust".to_owned()],
            weight: 3.0,
        };

        let policy = EvictPolicy {
            topics: vec![topic],
            ..EvictPolicy::default()
        };
        store.enforce_budget_with(budget, &policy, NOW).unwrap();

        assert!(exists(&store, matched));
        assert!(!exists(&store, other));
    }

    #[test]
    fn retention_evicts_unaccessed_even_under_budget() {
        let (_dir, mut store) = open_store();
        let idle = add(&mut store, "idle", "i", DocSource::AgentFetch);
        let fresh = add(&mut store, "fresh", "f", DocSource::AgentFetch);
        let pinned = add(&mut store, "pin", "p", DocSource::AgentFetch);
        store
            .conn()
            .execute(
                "UPDATE documents SET last_accessed = ?1 WHERE id IN (?2, ?3)",
                params![NOW - 31 * DAY, idle, pinned],
            )
            .unwrap();
        store
            .conn()
            .execute("UPDATE documents SET pinned = 1 WHERE id = ?1", [pinned])
            .unwrap();
        let mut policy = EvictPolicy::default();
        policy.retention.evict_unaccessed_days = 30;

        let report = store.enforce_budget_with(u64::MAX, &policy, NOW).unwrap();

        assert_eq!(report.expired, 1);
        assert!(!exists(&store, idle));
        assert!(exists(&store, fresh) && exists(&store, pinned));
    }

    #[test]
    fn history_retention_90_days() {
        let (_dir, mut store) = open_store();
        let old_history = add(&mut store, "h1", "h", DocSource::History);
        let new_history = add(&mut store, "h2", "h", DocSource::History);
        let old_fetch = add(&mut store, "f1", "f", DocSource::AgentFetch);
        store
            .conn()
            .execute(
                "UPDATE documents SET last_accessed = ?1 WHERE id IN (?2, ?3)",
                params![NOW - 91 * DAY, old_history, old_fetch],
            )
            .unwrap();

        let report = store
            .enforce_budget_with(u64::MAX, &EvictPolicy::default(), NOW)
            .unwrap();

        assert_eq!(report.expired, 1);
        assert!(!exists(&store, old_history));
        assert!(exists(&store, new_history) && exists(&store, old_fetch));
    }

    #[test]
    fn job_results_do_not_trigger_eviction() {
        let (_dir, mut store) = open_store();
        let ids: Vec<i64> = (0..3)
            .map(|i| add(&mut store, &format!("keep{i}"), "k", DocSource::AgentFetch))
            .collect();
        // A finished job holding results far larger than the index itself.
        let blob = noise(7, 400_000);
        store
            .conn()
            .execute(
                "INSERT INTO jobs (id, kind, status, request, max_items, result_bytes, created_at,
                 updated_at) VALUES ('j', 'batch_scrape', 'completed', '{}', 1, ?1, 1, 1)",
                [blob.len() as i64],
            )
            .unwrap();
        store
            .conn()
            .execute(
                "INSERT INTO job_items (job_id, seq, url, status, result, bytes)
                 VALUES ('j', 0, 'https://a.test/', 'done', ?1, ?2)",
                params![blob, blob.len() as i64],
            )
            .unwrap();
        let index = size(&store) - blob.len() as u64;
        let budget = index + 100_000;
        assert!(
            size(&store) > budget,
            "the job rows alone exceed the budget"
        );

        let report = store
            .enforce_budget_with(budget, &EvictPolicy::default(), NOW)
            .unwrap();

        assert_eq!(report.evicted, 0);
        assert_eq!(report.snapshots_evicted, 0);
        assert!(!report.over_budget);
        assert!(report.job_bytes >= blob.len() as u64);
        assert!(ids.iter().all(|id| exists(&store, *id)));
        let status = store.status(budget).unwrap();
        assert!(status.db_bytes > budget && status.index_bytes() <= budget);
    }
}
