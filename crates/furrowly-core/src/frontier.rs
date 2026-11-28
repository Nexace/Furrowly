//! Crawl frontier, per-host politeness state and approved crawl domains. Everything lives in the
//! shared SQLite database, so leases are race-safe across processes via `BEGIN IMMEDIATE`.
//!
//! Units: `not_before`, `leased_until`, `backoff_until` and `next_refresh_at` are Unix seconds;
//! `next_allowed_ms` and the `*_ms` arguments are Unix milliseconds.

use rusqlite::{OptionalExtension, Row, TransactionBehavior, params};
use serde::Serialize;

use crate::prefs::Prefs;
use crate::schedule::{LEASE_SECS, priority};
use crate::store::{DocSource, Store, StoreError};
use crate::urlnorm::{Url, canonicalize, host_key};
use crate::urlpolicy::{has_credentials, host_in_domain, is_crawlable};

/// A URL offered to the frontier.
#[derive(Debug, Clone, Serialize)]
pub struct Candidate {
    pub url: Url,
    pub priority: i32,
    pub source: DocSource,
    pub depth: u8,
    pub not_before: i64,
    pub title_hint: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipReason {
    Credentials,
    NotCrawlable,
    Blocked,
    QueueFull,
    HostQueueFull,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "result", content = "reason", rename_all = "snake_case")]
pub enum EnqueueResult {
    Added,
    Updated,
    Known,
    Skipped(SkipReason),
}

/// Frontier size limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct FrontierCaps {
    pub max_total: u64,
    pub max_per_host: u64,
}

impl Default for FrontierCaps {
    fn default() -> Self {
        Self {
            max_total: 100_000,
            max_per_host: 5_000,
        }
    }
}

/// A frontier row handed to a worker, with the validators of any stored copy.
#[derive(Debug, Clone, Serialize)]
pub struct Lease {
    pub url: Url,
    pub host: String,
    pub priority: i32,
    pub source: DocSource,
    pub depth: u8,
    pub doc_id: Option<i64>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub pinned: bool,
    pub refresh_interval_secs: Option<i64>,
    pub fail_count: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ApprovedDomain {
    pub domain: String,
    pub max_pages: u32,
    pub max_depth: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct FrontierStats {
    pub queued: u64,
    pub due: u64,
    pub leased: u64,
    pub hosts: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct QueuedUrl {
    pub url: Url,
    pub source: DocSource,
    pub priority: i32,
    pub added_at: i64,
    pub leased: bool,
    pub attempts: u32,
}

fn count(n: i64) -> u64 {
    u64::try_from(n).unwrap_or(0)
}

fn url_col(row: &Row<'_>, idx: usize) -> rusqlite::Result<Url> {
    let text: String = row.get(idx)?;
    Url::parse(&text).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, Box::new(error))
    })
}

fn lease_row(row: &Row<'_>) -> rusqlite::Result<Lease> {
    Ok(Lease {
        url: url_col(row, 0)?,
        host: row.get(1)?,
        priority: row.get(2)?,
        source: row.get(3)?,
        depth: row.get(4)?,
        doc_id: row.get(5)?,
        etag: row.get(6)?,
        last_modified: row.get(7)?,
        pinned: row.get(8)?,
        refresh_interval_secs: row.get(9)?,
        fail_count: row.get(10)?,
    })
}

fn normalize_domain(domain: &str) -> String {
    domain.trim().trim_end_matches('.').to_ascii_lowercase()
}

impl Store {
    /// Adds a URL to the frontier. An existing row keeps the higher priority and earlier
    /// `not_before`; caps apply only to new rows.
    pub fn enqueue(
        &mut self,
        c: &Candidate,
        prefs: &Prefs,
        caps: &FrontierCaps,
        now: i64,
    ) -> Result<EnqueueResult, StoreError> {
        use EnqueueResult::Skipped;
        // Checked before canonicalizing, which would drop an OAuth fragment.
        if has_credentials(&c.url) {
            return Ok(Skipped(SkipReason::Credentials));
        }
        let Ok(url) = canonicalize(c.url.as_str()) else {
            return Ok(Skipped(SkipReason::NotCrawlable));
        };
        if !is_crawlable(&url) {
            return Ok(Skipped(SkipReason::NotCrawlable));
        }
        if url.host_str().is_some_and(|host| prefs.is_blocked(host)) {
            return Ok(Skipped(SkipReason::Blocked));
        }
        let (url, host) = (url.as_str(), host_key(&url));

        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let refresh_at: Option<i64> = tx
            .query_row(
                "SELECT next_refresh_at FROM documents WHERE url = ?1",
                [url],
                |row| row.get(0),
            )
            .optional()?;
        if refresh_at.is_some_and(|at| at > now) && c.priority < priority::EXPLICIT {
            return Ok(EnqueueResult::Known);
        }
        let updated = tx.execute(
            "UPDATE frontier SET
               source = CASE WHEN ?2 > priority THEN ?3 ELSE source END,
               priority = max(priority, ?2), not_before = min(not_before, ?4),
               depth = min(depth, ?5), title_hint = COALESCE(title_hint, ?6)
             WHERE url = ?1",
            params![
                url,
                c.priority,
                c.source,
                c.not_before,
                c.depth,
                c.title_hint
            ],
        )?;
        if updated > 0 {
            tx.commit()?;
            return Ok(EnqueueResult::Updated);
        }
        let total: i64 = tx.query_row("SELECT count(*) FROM frontier", [], |row| row.get(0))?;
        if count(total) >= caps.max_total {
            return Ok(Skipped(SkipReason::QueueFull));
        }
        let on_host: i64 = tx.query_row(
            "SELECT count(*) FROM frontier WHERE host = ?1",
            [&host],
            |row| row.get(0),
        )?;
        if count(on_host) >= caps.max_per_host {
            return Ok(Skipped(SkipReason::HostQueueFull));
        }
        tx.execute(
            "INSERT INTO frontier (url, host, priority, source, depth, not_before, added_at, title_hint)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![url, host, c.priority, c.source, c.depth, c.not_before, now, c.title_hint],
        )?;
        tx.commit()?;
        Ok(EnqueueResult::Added)
    }

    /// Queues documents whose refresh is due (not dead) at `REFRESH` priority; returns new rows.
    pub fn enqueue_due_refreshes(&mut self, now: i64, limit: usize) -> Result<usize, StoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        Ok(self.conn().execute(
            "INSERT OR IGNORE INTO frontier (url, host, priority, source, depth, not_before, added_at)
             SELECT url, host, ?3, source, 0, ?1, ?1 FROM documents
             WHERE next_refresh_at <= ?1 AND crawl_status != 'dead' AND host IS NOT NULL
             ORDER BY next_refresh_at LIMIT ?2",
            params![now, limit, priority::REFRESH],
        )?)
    }

    /// Leases up to `max` rows, at most one per host, that are due and whose host is allowed.
    pub fn lease_due(&mut self, now_ms: i64, max: usize) -> Result<Vec<Lease>, StoreError> {
        let now = now_ms.div_euclid(1000);
        let max = i64::try_from(max).unwrap_or(i64::MAX);
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let leases = {
            let mut stmt = tx.prepare(
                "SELECT f.url, f.host, f.priority, f.source, f.depth, d.id, d.etag, d.last_modified,
                        COALESCE(d.pinned, 0), d.refresh_interval_secs, COALESCE(d.fail_count, 0)
                 FROM (SELECT url, host, priority, source, depth, added_at,
                              ROW_NUMBER() OVER (PARTITION BY host
                                                 ORDER BY priority DESC, added_at, url) AS rn
                       FROM frontier WHERE not_before <= ?1 AND leased_until <= ?1) f
                 LEFT JOIN hosts h ON h.host = f.host
                 LEFT JOIN documents d ON d.url = f.url
                 WHERE f.rn = 1 AND COALESCE(h.next_allowed_ms, 0) <= ?2
                   AND COALESCE(h.backoff_until, 0) <= ?1
                 ORDER BY f.priority DESC, f.added_at, f.url LIMIT ?3",
            )?;
            stmt.query_map(params![now, now_ms, max], lease_row)?
                .collect::<Result<Vec<_>, _>>()?
        };
        for lease in &leases {
            tx.execute(
                "UPDATE frontier SET leased_until = ?2 WHERE url = ?1",
                params![lease.url.as_str(), now + LEASE_SECS],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO hosts (host) VALUES (?1)",
                [&lease.host],
            )?;
            tx.execute(
                "UPDATE hosts SET next_allowed_ms = ?2 + delay_ms WHERE host = ?1",
                params![lease.host, now_ms],
            )?;
        }
        tx.commit()?;
        Ok(leases)
    }

    /// Removes a finished row.
    pub fn complete(&mut self, url: &Url) -> Result<(), StoreError> {
        self.conn()
            .execute("DELETE FROM frontier WHERE url = ?1", [url.as_str()])?;
        Ok(())
    }

    /// Releases the lease and retries no sooner than `not_before`.
    pub fn defer(&mut self, url: &Url, not_before: i64) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE frontier SET leased_until = 0, not_before = ?2, attempts = attempts + 1
             WHERE url = ?1",
            params![url.as_str(), not_before],
        )?;
        Ok(())
    }

    /// Records a finished request to `host`: the next one waits `delay_ms`. Failures count up
    /// `consecutive_failures`, success resets it and clears any back-off. `backoff_until`
    /// (seconds) sets a back-off. Returns the new failure count.
    pub fn host_done(
        &mut self,
        host: &str,
        finished_ms: i64,
        ok: bool,
        backoff_until: Option<i64>,
    ) -> Result<u32, StoreError> {
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute("INSERT OR IGNORE INTO hosts (host) VALUES (?1)", [host])?;
        tx.execute(
            "UPDATE hosts SET next_allowed_ms = ?2 + delay_ms,
               consecutive_failures = CASE WHEN ?3 THEN 0 ELSE consecutive_failures + 1 END,
               backoff_until = COALESCE(?4, CASE WHEN ?3 THEN 0 ELSE backoff_until END)
             WHERE host = ?1",
            params![host, finished_ms, ok, backoff_until],
        )?;
        let failures = tx.query_row(
            "SELECT consecutive_failures FROM hosts WHERE host = ?1",
            [host],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(failures)
    }

    pub fn set_host_delay(&mut self, host: &str, delay_ms: u64) -> Result<(), StoreError> {
        let delay = i64::try_from(delay_ms).unwrap_or(i64::MAX);
        self.conn().execute(
            "INSERT INTO hosts (host, delay_ms) VALUES (?1, ?2)
             ON CONFLICT(host) DO UPDATE SET delay_ms = ?2",
            params![host, delay],
        )?;
        Ok(())
    }

    /// Adds or updates an approved crawl domain (the original `added_at` is kept).
    pub fn approve_domain(&mut self, d: &ApprovedDomain, now: i64) -> Result<(), StoreError> {
        self.conn().execute(
            "INSERT INTO domains (domain, max_pages, max_depth, added_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(domain) DO UPDATE SET max_pages = ?2, max_depth = ?3",
            params![normalize_domain(&d.domain), d.max_pages, d.max_depth, now],
        )?;
        Ok(())
    }

    pub fn remove_domain(&mut self, domain: &str) -> Result<bool, StoreError> {
        let removed = self.conn().execute(
            "DELETE FROM domains WHERE domain = ?1",
            [normalize_domain(domain)],
        )?;
        Ok(removed > 0)
    }

    /// The most specific approved domain containing `host`.
    pub fn approved_domain_for(&self, host: &str) -> Result<Option<ApprovedDomain>, StoreError> {
        Ok(self
            .approved_domains()?
            .into_iter()
            .filter(|d| host_in_domain(host, &d.domain))
            .max_by_key(|d| d.domain.len()))
    }

    pub fn approved_domains(&self) -> Result<Vec<ApprovedDomain>, StoreError> {
        let mut stmt = self
            .conn()
            .prepare("SELECT domain, max_pages, max_depth FROM domains ORDER BY domain")?;
        Ok(stmt
            .query_map([], |row| {
                Ok(ApprovedDomain {
                    domain: row.get(0)?,
                    max_pages: row.get(1)?,
                    max_depth: row.get(2)?,
                })
            })?
            .collect::<Result<_, _>>()?)
    }

    /// Documents plus frontier-only rows under `domain` (a frontier row for a stored document is
    /// counted once). Groups by the indexed `host` columns, never by URL prefix.
    pub fn domain_page_count(&self, domain: &str) -> Result<u64, StoreError> {
        let mut total = 0;
        for sql in [
            "SELECT host, count(*) FROM documents WHERE host IS NOT NULL GROUP BY host",
            "SELECT host, count(*) FROM frontier f
             WHERE NOT EXISTS (SELECT 1 FROM documents d WHERE d.url = f.url) GROUP BY host",
        ] {
            let mut stmt = self.conn().prepare(sql)?;
            let rows = stmt.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
            })?;
            for row in rows {
                let (host, n) = row?;
                if host_in_domain(&host, domain) {
                    total += count(n);
                }
            }
        }
        Ok(total)
    }

    pub fn frontier_stats(&self, now: i64) -> Result<FrontierStats, StoreError> {
        let (queued, due, leased, hosts): (i64, i64, i64, i64) = self.conn().query_row(
            "SELECT count(*), COALESCE(sum(not_before <= ?1 AND leased_until <= ?1), 0),
                    COALESCE(sum(leased_until > ?1), 0), count(DISTINCT host) FROM frontier",
            [now],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
        Ok(FrontierStats {
            queued: count(queued),
            due: count(due),
            leased: count(leased),
            hosts: count(hosts),
        })
    }

    /// Earliest moment (ms) any row could be leased: the latest of its `not_before`, its host's
    /// `next_allowed_ms` and `backoff_until`, and its lease expiry. A value in the past means
    /// leasable now; `None` when the frontier is empty.
    pub fn next_due_ms(&self) -> Result<Option<i64>, StoreError> {
        Ok(self.conn().query_row(
            "SELECT min(max(f.not_before * 1000, f.leased_until * 1000,
                            COALESCE(h.next_allowed_ms, 0), COALESCE(h.backoff_until, 0) * 1000))
             FROM frontier f LEFT JOIN hosts h ON h.host = f.host",
            [],
            |row| row.get(0),
        )?)
    }

    /// Whether any row exists (frontier rows are deleted rather than marked dead), so a crawler
    /// can tell "idle" from "only blocked by politeness". `_now_ms` is reserved.
    pub fn has_pending(&self, _now_ms: i64) -> Result<bool, StoreError> {
        Ok(self
            .conn()
            .query_row("SELECT EXISTS (SELECT 1 FROM frontier)", [], |row| {
                row.get(0)
            })?)
    }

    /// Queue contents: leased rows first, then priority desc, `added_at` asc.
    pub fn frontier_list(&self, now: i64, limit: usize) -> Result<Vec<QueuedUrl>, StoreError> {
        let limit = i64::try_from(limit).unwrap_or(i64::MAX);
        let mut stmt = self.conn().prepare(
            "SELECT url, source, priority, added_at, leased_until > ?1, attempts FROM frontier
             ORDER BY leased_until > ?1 DESC, priority DESC, added_at, url LIMIT ?2",
        )?;
        Ok(stmt
            .query_map(params![now, limit], |row| {
                Ok(QueuedUrl {
                    url: url_col(row, 0)?,
                    source: row.get(1)?,
                    priority: row.get(2)?,
                    added_at: row.get(3)?,
                    leased: row.get(4)?,
                    attempts: row.get(5)?,
                })
            })?
            .collect::<Result<_, _>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunk::chunk;
    use crate::prefs::{DomainRule, RuleAction};
    use crate::store::NewDocument;

    fn open_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("store.db")).unwrap();
        (dir, store)
    }

    fn cand(url: &str, priority: i32) -> Candidate {
        Candidate {
            url: Url::parse(url).unwrap(),
            priority,
            source: DocSource::Link,
            depth: 1,
            not_before: 0,
            title_hint: None,
        }
    }

    fn no_prefs() -> Prefs {
        Prefs {
            rules: vec![],
            topics: vec![],
            personalize: false,
        }
    }

    fn add(store: &mut Store, url: &str, priority: i32, now: i64) -> EnqueueResult {
        store
            .enqueue(
                &cand(url, priority),
                &no_prefs(),
                &FrontierCaps::default(),
                now,
            )
            .unwrap()
    }

    fn add_doc(store: &mut Store, url: &str, next_refresh_at: i64) {
        let text = "alpha beta";
        let id = store
            .upsert(&NewDocument {
                url: Url::parse(url).unwrap(),
                title: "T".to_owned(),
                markdown: text.to_owned(),
                text: text.to_owned(),
                passages: chunk(text),
                fetched_at: 10,
                source: DocSource::AgentFetch,
            })
            .unwrap();
        store
            .conn()
            .execute(
                "UPDATE documents SET next_refresh_at = ?2, etag = 'v1' WHERE id = ?1",
                params![id, next_refresh_at],
            )
            .unwrap();
    }

    #[test]
    fn enqueue_dedupes_and_raises_priority() {
        let (_d, mut store) = open_store();
        let mut first = cand("https://a.com/x", 10);
        first.not_before = 100;
        let caps = FrontierCaps::default();
        let r = store.enqueue(&first, &no_prefs(), &caps, 1).unwrap();
        assert_eq!(r, EnqueueResult::Added);
        let mut second = cand("https://A.com:443/x?utm_source=z#frag", 50);
        second.not_before = 50;
        let r = store.enqueue(&second, &no_prefs(), &caps, 2).unwrap();
        assert_eq!(r, EnqueueResult::Updated);
        assert_eq!(store.frontier_stats(60).unwrap().queued, 1);
        let leases = store.lease_due(60_000, 5).unwrap();
        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0].priority, 50);
        assert_eq!(leases[0].url.as_str(), "https://a.com/x");
    }

    #[test]
    fn enqueue_skips_credentials_blocked_and_uncrawlable() {
        let (_d, mut store) = open_store();
        let prefs = Prefs {
            rules: vec![DomainRule {
                domain: "bad.com".to_owned(),
                action: RuleAction::Block,
            }],
            ..no_prefs()
        };
        let caps = FrontierCaps::default();
        let mut skip = |url: &str| store.enqueue(&cand(url, 20), &prefs, &caps, 0).unwrap();
        assert_eq!(
            skip("https://u:p@a.com/"),
            EnqueueResult::Skipped(SkipReason::Credentials)
        );
        assert_eq!(
            skip("https://a.com/cb#access_token=abc"),
            EnqueueResult::Skipped(SkipReason::Credentials)
        );
        assert_eq!(
            skip("https://www.bad.com/"),
            EnqueueResult::Skipped(SkipReason::Blocked)
        );
        for url in ["http://localhost/", "http://intranet/", "ftp://a.com/f"] {
            assert_eq!(skip(url), EnqueueResult::Skipped(SkipReason::NotCrawlable));
        }
        assert_eq!(store.frontier_stats(0).unwrap().queued, 0);
    }

    #[test]
    fn caps_enforced() {
        let (_d, mut store) = open_store();
        let caps = FrontierCaps {
            max_total: 3,
            max_per_host: 2,
        };
        let mut put = |url: &str| {
            store
                .enqueue(&cand(url, 20), &no_prefs(), &caps, 0)
                .unwrap()
        };
        assert_eq!(put("https://a.com/1"), EnqueueResult::Added);
        assert_eq!(put("https://a.com/2"), EnqueueResult::Added);
        assert_eq!(
            put("https://a.com/3"),
            EnqueueResult::Skipped(SkipReason::HostQueueFull)
        );
        // An existing row can still be updated at the cap.
        assert_eq!(put("https://a.com/2"), EnqueueResult::Updated);
        assert_eq!(put("https://b.com/1"), EnqueueResult::Added);
        assert_eq!(
            put("https://c.com/1"),
            EnqueueResult::Skipped(SkipReason::QueueFull)
        );
    }

    #[test]
    fn lease_one_per_host_by_priority() {
        let (_d, mut store) = open_store();
        add(&mut store, "https://a.com/low", 20, 1);
        add(&mut store, "https://a.com/high", 80, 2);
        add(&mut store, "https://a.com/mid", 50, 3);
        add(&mut store, "https://b.com/x", 60, 4);
        let leases = store.lease_due(10_000, 10).unwrap();
        let urls: Vec<_> = leases.iter().map(|l| l.url.as_str()).collect();
        assert_eq!(urls, ["https://a.com/high", "https://b.com/x"]);
        assert_eq!(leases[0].host, "a.com");
        assert_eq!(store.frontier_stats(10).unwrap().leased, 2);
        // max applies after the per-host rule.
        let (_d2, mut store) = open_store();
        add(&mut store, "https://a.com/1", 20, 1);
        add(&mut store, "https://b.com/1", 30, 1);
        assert_eq!(store.lease_due(10_000, 1).unwrap().len(), 1);
    }

    #[test]
    fn lease_respects_host_delay_and_backoff() {
        let (_d, mut store) = open_store();
        add(&mut store, "https://a.com/1", 20, 0);
        add(&mut store, "https://a.com/2", 20, 1);
        let first = store.lease_due(10_000, 5).unwrap();
        assert_eq!(first[0].url.as_str(), "https://a.com/1");
        // Host delay (2 s) not elapsed.
        assert!(store.lease_due(11_999, 5).unwrap().is_empty());
        let second = store.lease_due(12_000, 5).unwrap();
        assert_eq!(second[0].url.as_str(), "https://a.com/2");

        store.set_host_delay("a.com", 500).unwrap();
        store.complete(&second[0].url).unwrap();
        add(&mut store, "https://a.com/3", 20, 20);
        assert_eq!(
            store.host_done("a.com", 20_000, false, Some(100)).unwrap(),
            1
        );
        assert_eq!(store.host_done("a.com", 20_000, false, None).unwrap(), 2);
        // Backoff until second 100 holds back the host even though the delay has passed.
        assert!(store.lease_due(99_999, 5).unwrap().is_empty());
        assert_eq!(store.lease_due(100_000, 5).unwrap().len(), 1);
        assert_eq!(store.host_done("a.com", 101_000, true, None).unwrap(), 0);
    }

    #[test]
    fn expired_lease_is_released() {
        let (_d, mut store) = open_store();
        add(&mut store, "https://a.com/1", 20, 0);
        store.set_host_delay("a.com", 0).unwrap();
        assert_eq!(store.lease_due(1_000_000, 5).unwrap().len(), 1);
        assert!(store.lease_due(1_599_000, 5).unwrap().is_empty());
        assert_eq!(store.lease_due(1_601_000, 5).unwrap().len(), 1);
    }

    #[test]
    fn defer_clears_lease_and_counts_attempt() {
        let (_d, mut store) = open_store();
        add(&mut store, "https://a.com/1", 20, 0);
        let lease = store.lease_due(1_000_000, 5).unwrap().remove(0);
        store.defer(&lease.url, 5_000).unwrap();
        let queued = store.frontier_list(1_000, 5).unwrap();
        assert_eq!((queued[0].leased, queued[0].attempts), (false, 1));
        assert!(store.lease_due(3_000_000, 5).unwrap().is_empty());
        assert_eq!(store.lease_due(5_000_000, 5).unwrap().len(), 1);
    }

    #[test]
    fn refresh_due_docs_enqueued_with_validators() {
        let (_d, mut store) = open_store();
        add_doc(&mut store, "https://a.com/old", 100);
        add_doc(&mut store, "https://b.com/fresh", 10_000);
        add_doc(&mut store, "https://c.com/dead", 100);
        store
            .conn()
            .execute(
                "UPDATE documents SET crawl_status = 'dead' WHERE url = 'https://c.com/dead'",
                [],
            )
            .unwrap();
        assert_eq!(store.enqueue_due_refreshes(500, 10).unwrap(), 1);
        assert_eq!(store.enqueue_due_refreshes(500, 10).unwrap(), 0);
        let leases = store.lease_due(500_000, 5).unwrap();
        assert_eq!(leases.len(), 1);
        let lease = &leases[0];
        assert_eq!(lease.etag.as_deref(), Some("v1"));
        assert_eq!(lease.priority, priority::REFRESH);
        assert!(lease.doc_id.is_some());
        assert_eq!(lease.refresh_interval_secs, Some(604_800));
    }

    #[test]
    fn known_docs_not_requeued_until_due() {
        let (_d, mut store) = open_store();
        add_doc(&mut store, "https://a.com/p", 1_000);
        assert_eq!(
            add(&mut store, "https://a.com/p", 20, 500),
            EnqueueResult::Known
        );
        assert_eq!(
            add(&mut store, "https://a.com/p", priority::EXPLICIT, 500),
            EnqueueResult::Added
        );
        let (_d2, mut store) = open_store();
        add_doc(&mut store, "https://a.com/p", 1_000);
        assert_eq!(
            add(&mut store, "https://a.com/p", 20, 1_000),
            EnqueueResult::Added
        );
    }

    #[test]
    fn frontier_list_leased_first_then_priority() {
        let (_d, mut store) = open_store();
        add(&mut store, "https://a.com/low", 10, 1);
        add(&mut store, "https://b.com/high", 90, 2);
        add(&mut store, "https://c.com/mid", 50, 3);
        add(&mut store, "https://d.com/mid", 50, 2);
        // Lease only the lowest-priority row.
        store
            .conn()
            .execute(
                "UPDATE frontier SET leased_until = 1000 WHERE url = 'https://a.com/low'",
                [],
            )
            .unwrap();
        let urls: Vec<_> = store
            .frontier_list(10, 10)
            .unwrap()
            .into_iter()
            .map(|q| q.url.to_string())
            .collect();
        assert_eq!(
            urls,
            [
                "https://a.com/low",
                "https://b.com/high",
                "https://d.com/mid",
                "https://c.com/mid"
            ]
        );
    }

    #[test]
    fn next_due_covers_politeness_backoff_and_leases() {
        let (_d, mut store) = open_store();
        assert_eq!(store.next_due_ms().unwrap(), None);
        assert!(!store.has_pending(0).unwrap());
        add(&mut store, "https://a.com/1", 20, 0);
        add(&mut store, "https://a.com/2", 20, 0);
        assert!(store.has_pending(0).unwrap());
        assert!(store.next_due_ms().unwrap().unwrap() <= 0);
        let lease = store.lease_due(10_000, 5).unwrap().remove(0);
        // /1 is in flight until 610 s; /2 waits for the 2 s host delay.
        assert_eq!(store.next_due_ms().unwrap(), Some(12_000));
        store.host_done("a.com", 10_000, false, Some(300)).unwrap();
        assert_eq!(store.next_due_ms().unwrap(), Some(300_000));
        store.complete(&lease.url).unwrap();
        store
            .conn()
            .execute("DELETE FROM frontier WHERE url = 'https://a.com/2'", [])
            .unwrap();
        assert_eq!(store.next_due_ms().unwrap(), None);
    }

    #[test]
    fn domains_approve_count_and_match_most_specific() {
        let (_d, mut store) = open_store();
        let d = |domain: &str, pages| ApprovedDomain {
            domain: domain.to_owned(),
            max_pages: pages,
            max_depth: 2,
        };
        store.approve_domain(&d("Example.com.", 10), 1).unwrap();
        store.approve_domain(&d("docs.example.com", 5), 1).unwrap();
        store.approve_domain(&d("example.com", 20), 2).unwrap();
        assert_eq!(store.approved_domains().unwrap().len(), 2);
        let hit = store.approved_domain_for("api.docs.example.com").unwrap();
        assert_eq!(hit.unwrap().domain, "docs.example.com");
        assert_eq!(
            store
                .approved_domain_for("example.com")
                .unwrap()
                .unwrap()
                .max_pages,
            20
        );
        assert!(
            store
                .approved_domain_for("notexample.com")
                .unwrap()
                .is_none()
        );

        add_doc(&mut store, "https://example.com/a", 1_000_000);
        add_doc(&mut store, "https://www.example.com:8443/b", 1_000_000);
        add_doc(&mut store, "https://other.com/c", 1_000_000);
        add(&mut store, "https://example.com/queued", 20, 0);
        add(&mut store, "https://example.com/a", priority::EXPLICIT, 0);
        assert_eq!(store.domain_page_count("example.com").unwrap(), 3);
        assert_eq!(store.domain_page_count("other.com").unwrap(), 1);

        assert!(store.remove_domain("EXAMPLE.com").unwrap());
        assert!(!store.remove_domain("example.com").unwrap());
    }

    #[test]
    fn two_ports_are_two_hosts() {
        let (_d, mut store) = open_store();
        add(&mut store, "http://example.com:8081/a", 20, 0);
        add(&mut store, "http://example.com:8082/a", 20, 0);
        let leases = store.lease_due(10_000, 5).unwrap();
        assert_eq!(leases.len(), 2);
        assert_eq!(leases[0].host, "example.com:8081");
        assert_eq!(store.frontier_stats(10).unwrap().hosts, 2);
    }
}
