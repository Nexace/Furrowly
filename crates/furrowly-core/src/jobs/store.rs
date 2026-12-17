//! Store operations for background jobs.

use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde_json::Value;

use super::{
    ItemCounts, ItemResult, ItemStatus, JobItem, JobPage, JobRow, JobStatus, MAX_RECOVERIES, NewJob,
};
use crate::store::{ParseEnumError, Store, StoreError};
use crate::team::keys::inactive_key_ids_sql;
use crate::urlnorm::{Url, canonicalize};

/// How long a queued job may wait before it fails as `expired`.
const STALE_QUEUED_SECS: i64 = 7 * 86_400;

/// How long a job failed as `expired` stays visible before it is deleted.
const EXPIRED_RETENTION_SECS: i64 = 86_400;

/// Job columns plus per-status item counts, selected by every job reader.
const JOB_FIELDS: &str = "\
j.id, j.kind, j.status, j.request, j.webhook, j.max_items, j.error, j.webhook_seq, \
j.result_bytes, j.created_at, j.updated_at, j.finished_at, j.expires_at, \
(SELECT COUNT(*) FROM job_items i WHERE i.job_id = j.id AND i.status = 'pending'), \
(SELECT COUNT(*) FROM job_items i WHERE i.job_id = j.id AND i.status = 'running'), \
(SELECT COUNT(*) FROM job_items i WHERE i.job_id = j.id AND i.status = 'done'), \
(SELECT COUNT(*) FROM job_items i WHERE i.job_id = j.id AND i.status = 'failed'), \
(SELECT COUNT(*) FROM job_items i WHERE i.job_id = j.id AND i.status = 'skipped'), \
j.owner, j.recoveries";

fn to_limit(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn is_terminal(status: JobStatus) -> bool {
    matches!(
        status,
        JobStatus::Completed | JobStatus::Failed | JobStatus::Cancelled
    )
}

struct RawJob {
    id: String,
    kind: String,
    status: String,
    request: String,
    webhook: Option<String>,
    max_items: i64,
    error: Option<String>,
    webhook_seq: i64,
    result_bytes: i64,
    created_at: i64,
    updated_at: i64,
    finished_at: Option<i64>,
    expires_at: Option<i64>,
    counts: [i64; 5],
    owner: Option<String>,
    recoveries: i64,
}

fn raw_job(row: &Row<'_>) -> rusqlite::Result<RawJob> {
    Ok(RawJob {
        id: row.get(0)?,
        kind: row.get(1)?,
        status: row.get(2)?,
        request: row.get(3)?,
        webhook: row.get(4)?,
        max_items: row.get(5)?,
        error: row.get(6)?,
        webhook_seq: row.get(7)?,
        result_bytes: row.get(8)?,
        created_at: row.get(9)?,
        updated_at: row.get(10)?,
        finished_at: row.get(11)?,
        expires_at: row.get(12)?,
        counts: [
            row.get(13)?,
            row.get(14)?,
            row.get(15)?,
            row.get(16)?,
            row.get(17)?,
        ],
        owner: row.get(18)?,
        recoveries: row.get(19)?,
    })
}

impl RawJob {
    fn decode(self) -> Result<JobRow, StoreError> {
        let count = |value: i64| u32::try_from(value).unwrap_or(0);
        Ok(JobRow {
            id: self.id,
            kind: self.kind.parse()?,
            status: self.status.parse()?,
            request: serde_json::from_str(&self.request)?,
            webhook: self
                .webhook
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?,
            max_items: u32::try_from(self.max_items).unwrap_or(0),
            error: self.error,
            webhook_seq: self.webhook_seq,
            result_bytes: u64::try_from(self.result_bytes).unwrap_or(0),
            created_at: self.created_at,
            updated_at: self.updated_at,
            finished_at: self.finished_at,
            expires_at: self.expires_at,
            counts: ItemCounts {
                pending: count(self.counts[0]),
                running: count(self.counts[1]),
                done: count(self.counts[2]),
                failed: count(self.counts[3]),
                skipped: count(self.counts[4]),
            },
            owner: self.owner,
            recoveries: count(self.recoveries),
        })
    }
}

struct RawItem {
    seq: i64,
    url: String,
    status: String,
    result: Option<String>,
    error: Option<String>,
    bytes: i64,
}

fn raw_item(row: &Row<'_>) -> rusqlite::Result<RawItem> {
    Ok(RawItem {
        seq: row.get(0)?,
        url: row.get(1)?,
        status: row.get(2)?,
        result: row.get(3)?,
        error: row.get(4)?,
        bytes: row.get(5)?,
    })
}

impl RawItem {
    fn decode(self) -> Result<ItemResult, StoreError> {
        Ok(ItemResult {
            seq: self.seq,
            url: Url::parse(&self.url)?,
            status: self.status.parse()?,
            result: self
                .result
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?,
            error: self.error,
        })
    }
}

fn query_raw(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<Vec<RawJob>, StoreError> {
    let mut stmt = conn.prepare(sql)?;
    Ok(stmt
        .query_map(params, raw_job)?
        .collect::<Result<Vec<_>, _>>()?)
}

/// Decodes every row, skipping corrupt ones; returns the ids of the skipped rows too.
fn read_jobs_lossy(
    conn: &Connection,
    sql: &str,
    params: impl rusqlite::Params,
) -> Result<(Vec<JobRow>, Vec<String>), StoreError> {
    let (mut rows, mut corrupt) = (Vec::new(), Vec::new());
    for raw in query_raw(conn, sql, params)? {
        let id = raw.id.clone();
        match raw.decode() {
            Ok(row) => rows.push(row),
            Err(_) => corrupt.push(id),
        }
    }
    Ok((rows, corrupt))
}

impl Store {
    fn insert_job(conn: &Connection, j: &NewJob, now: i64, id: &str) -> Result<(), StoreError> {
        let request = serde_json::to_string(&j.request)?;
        let webhook = j.webhook.as_ref().map(serde_json::to_string).transpose()?;
        conn.execute(
            "INSERT INTO jobs (id, kind, status, request, webhook, max_items, created_at, updated_at, owner)
             VALUES (?1, ?2, 'queued', ?3, ?4, ?5, ?6, ?6, ?7)",
            params![id, j.kind.as_str(), request, webhook, i64::from(j.max_items), now, j.owner],
        )?;
        Ok(())
    }

    fn insert_job_items(
        conn: &Connection,
        id: &str,
        items: &[(Url, u8)],
    ) -> Result<u32, StoreError> {
        let job: Option<(i64, String)> = conn
            .query_row(
                "SELECT max_items, status FROM jobs WHERE id = ?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((max_items, status)) = job else {
            return Ok(0);
        };
        if is_terminal(status.parse()?) {
            return Ok(0);
        }
        let mut count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM job_items WHERE job_id = ?1",
            [id],
            |row| row.get(0),
        )?;
        let mut seq: i64 = conn.query_row(
            "SELECT COALESCE(MAX(seq), -1) FROM job_items WHERE job_id = ?1",
            [id],
            |row| row.get(0),
        )?;
        seq += 1;
        let mut added = 0u32;
        for (url, depth) in items {
            if count >= max_items {
                break;
            }
            let Ok(url) = canonicalize(url.as_str()) else {
                continue;
            };
            let inserted = conn.execute(
                "INSERT OR IGNORE INTO job_items (job_id, seq, url, depth, status)
                 VALUES (?1, ?2, ?3, ?4, 'pending')",
                params![id, seq, url.as_str(), i64::from(*depth)],
            )?;
            if inserted > 0 {
                added += 1;
                count += 1;
                seq += 1;
            }
        }
        Ok(added)
    }

    /// Creates a queued job and returns its UUID v4 id.
    pub fn create_job(&mut self, j: &NewJob, now: i64) -> Result<String, StoreError> {
        let id = uuid::Uuid::new_v4().to_string();
        Self::insert_job(self.conn(), j, now, &id)?;
        Ok(id)
    }

    /// Checks `allow`, inserts a job and its first items in one immediate transaction, so no
    /// other process can observe the empty job or slip past the active-job caps.
    pub fn create_job_with_items<E>(
        &mut self,
        j: &NewJob,
        items: &[(Url, u8)],
        now: i64,
        allow: impl FnOnce(&Connection) -> Result<Result<(), E>, StoreError>,
    ) -> Result<Result<String, E>, StoreError> {
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Err(reason) = allow(&tx)? {
            return Ok(Err(reason));
        }
        let id = uuid::Uuid::new_v4().to_string();
        Self::insert_job(&tx, j, now, &id)?;
        if !items.is_empty() {
            Self::insert_job_items(&tx, &id, items)?;
        }
        tx.commit()?;
        Ok(Ok(id))
    }

    /// Appends canonicalized URLs, skipping invalid ones and duplicates. Stops at the job's
    /// `max_items`, counted over every row the job already has, and returns the number added.
    /// Jobs that are unknown or already terminal take nothing.
    pub fn add_job_items(&mut self, id: &str, items: &[(Url, u8)]) -> Result<u32, StoreError> {
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let added = Self::insert_job_items(&tx, id, items)?;
        tx.commit()?;
        Ok(added)
    }

    /// Leases up to `max` pending items as running, in `seq` order.
    pub fn next_job_items(&mut self, id: &str, max: usize) -> Result<Vec<JobItem>, StoreError> {
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows = {
            let mut stmt = tx.prepare(
                "SELECT seq, url, depth FROM job_items
                 WHERE job_id = ?1 AND status = 'pending' ORDER BY seq LIMIT ?2",
            )?;
            stmt.query_map(params![id, to_limit(max)], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?
        };
        let Some(last) = rows.last().map(|row| row.0) else {
            return Ok(Vec::new());
        };
        tx.execute(
            "UPDATE job_items SET status = 'running'
             WHERE job_id = ?1 AND status = 'pending' AND seq <= ?2",
            params![id, last],
        )?;
        let items = rows
            .into_iter()
            .map(|(seq, url, depth)| {
                Ok(JobItem {
                    seq,
                    url: Url::parse(&url)?,
                    depth: u8::try_from(depth).unwrap_or(0),
                })
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        tx.commit()?;
        Ok(items)
    }

    /// Finishes a pending or running item and adds its stored result size to the job total. An
    /// unknown or already final item is left untouched, so a repeated call never double counts.
    /// `status` must be terminal (`done`, `failed` or `skipped`).
    pub fn finish_item(
        &mut self,
        id: &str,
        seq: i64,
        status: ItemStatus,
        result: Option<&Value>,
        error: Option<&str>,
    ) -> Result<(), StoreError> {
        if matches!(status, ItemStatus::Pending | ItemStatus::Running) {
            return Err(
                ParseEnumError(format!("non-terminal item status {}", status.as_str())).into(),
            );
        }
        let result = result.map(serde_json::to_string).transpose()?;
        let bytes = result.as_ref().map_or(0, |text| text.len() as i64);
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE job_items SET status = ?3, result = ?4, error = ?5, bytes = ?6
             WHERE job_id = ?1 AND seq = ?2 AND status IN ('pending', 'running')",
            params![id, seq, status.as_str(), result, error, bytes],
        )?;
        if changed > 0 {
            tx.execute(
                "UPDATE jobs SET result_bytes = result_bytes + ?2 WHERE id = ?1",
                params![id, bytes],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Returns one job, or `None` when it is unknown.
    pub fn job(&self, id: &str) -> Result<Option<JobRow>, StoreError> {
        self.job_for(id, None)
    }

    /// Returns one job, or `None` when it is unknown or not `only_owner`'s (`None` = anyone's).
    /// The owner is part of the lookup, so another key's id costs what an unknown id does.
    pub fn job_for(
        &self,
        id: &str,
        only_owner: Option<&str>,
    ) -> Result<Option<JobRow>, StoreError> {
        let sql = format!(
            "SELECT {JOB_FIELDS} FROM jobs j WHERE j.id = ?1 AND (?2 IS NULL OR j.owner = ?2)"
        );
        query_raw(self.conn(), &sql, params![id, only_owner])?
            .pop()
            .map(RawJob::decode)
            .transpose()
    }

    /// Returns jobs newest first, skipping rows that no longer decode. `owner` limits them to
    /// one key's; `None` lists every job.
    pub fn jobs(&self, limit: usize, owner: Option<&str>) -> Result<Vec<JobRow>, StoreError> {
        let sql = format!(
            "SELECT {JOB_FIELDS} FROM jobs j WHERE (?2 IS NULL OR j.owner = ?2)
             ORDER BY j.created_at DESC, j.rowid DESC LIMIT ?1"
        );
        Ok(read_jobs_lossy(self.conn(), &sql, params![to_limit(limit), owner])?.0)
    }

    /// Returns done items in `seq` order, capped by count and serialized result bytes. A single
    /// result larger than `max_bytes` is still returned, so a page is never empty while results
    /// remain.
    pub fn job_results(
        &self,
        id: &str,
        skip: u64,
        max_items: usize,
        max_bytes: usize,
    ) -> Result<JobPage, StoreError> {
        // While the job runs, only the finished prefix: items run concurrently and retries finish late, so a done
        // item above an unfinished one is held back until the one below settles. Otherwise a
        // late low `seq` shifts every later OFFSET and a client paging a running job sees one
        // item twice and misses another.
        let sql = "SELECT seq, url, status, result, error, bytes FROM job_items
                   WHERE job_id = ?1 AND status = 'done'
                     AND (seq < COALESCE((SELECT MIN(seq) FROM job_items
                                          WHERE job_id = ?1 AND status IN ('pending', 'running')),
                                         9223372036854775807)
                          OR (SELECT status FROM jobs WHERE id = ?1) <> 'running')
                   ORDER BY seq LIMIT ?2 OFFSET ?3";
        let mut stmt = self.conn().prepare(sql)?;
        let rows = stmt
            .query_map(
                params![
                    id,
                    to_limit(max_items.max(1).saturating_add(1)),
                    i64::try_from(skip).unwrap_or(i64::MAX)
                ],
                raw_item,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        let budget = u64::try_from(max_bytes).unwrap_or(u64::MAX);
        let mut items = Vec::new();
        let mut used = 0u64;
        let mut more = false;
        for row in rows {
            let size = u64::try_from(row.bytes).unwrap_or(u64::MAX);
            if !items.is_empty() && (items.len() >= max_items || used.saturating_add(size) > budget)
            {
                more = true;
                break;
            }
            used = used.saturating_add(size);
            items.push(row.decode()?);
        }
        let next_skip = more.then(|| skip.saturating_add(items.len() as u64));
        Ok(JobPage { items, next_skip })
    }

    /// Like [`job_results`](Self::job_results), but without the running-job finished-prefix
    /// filter: returns every `done` item (used to resume a job and replay its events).
    pub fn job_done_items(
        &self,
        id: &str,
        skip: u64,
        max_items: usize,
        max_bytes: usize,
    ) -> Result<JobPage, StoreError> {
        let sql = "SELECT seq, url, status, result, error, bytes FROM job_items
                   WHERE job_id = ?1 AND status = 'done'
                   ORDER BY seq LIMIT ?2 OFFSET ?3";
        let mut stmt = self.conn().prepare(sql)?;
        let rows = stmt
            .query_map(
                params![
                    id,
                    to_limit(max_items.max(1).saturating_add(1)),
                    i64::try_from(skip).unwrap_or(i64::MAX)
                ],
                raw_item,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        let budget = u64::try_from(max_bytes).unwrap_or(u64::MAX);
        let mut items = Vec::new();
        let mut used = 0u64;
        let mut more = false;
        for row in rows {
            let size = u64::try_from(row.bytes).unwrap_or(u64::MAX);
            if !items.is_empty()
                && (items.len() >= max_items || used.saturating_add(size) > budget)
            {
                more = true;
                break;
            }
            used = used.saturating_add(size);
            items.push(row.decode()?);
        }
        let next_skip = more.then(|| skip.saturating_add(items.len() as u64));
        Ok(JobPage { items, next_skip })
    }

    /// Returns failed and skipped items in `seq` order.
    pub fn job_errors(&self, id: &str) -> Result<Vec<ItemResult>, StoreError> {
        let mut stmt = self.conn().prepare(
            "SELECT seq, url, status, result, error, bytes FROM job_items
             WHERE job_id = ?1 AND status IN ('failed', 'skipped') ORDER BY seq",
        )?;
        let rows = stmt
            .query_map([id], raw_item)?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().map(RawItem::decode).collect()
    }

    /// Sets a job's status. Terminal states stamp `finished_at` and the retention deadline and
    /// record `error`; other states keep the existing error. A terminal job is immutable: a late
    /// call, such as a runner losing a race with `cancel_job`, changes nothing and still returns
    /// `Ok`.
    pub fn set_job_status(
        &mut self,
        id: &str,
        s: JobStatus,
        error: Option<&str>,
        now: i64,
        retention_secs: i64,
    ) -> Result<(), StoreError> {
        let terminal = is_terminal(s);
        self.conn().execute(
            "UPDATE jobs SET status = ?2, error = CASE WHEN ?7 THEN ?3 ELSE error END,
             finished_at = ?4, expires_at = ?5, updated_at = ?6
             WHERE id = ?1 AND status NOT IN ('completed', 'failed', 'cancelled')",
            params![
                id,
                s.as_str(),
                error,
                terminal.then_some(now),
                terminal.then(|| now + retention_secs),
                now,
                terminal
            ],
        )?;
        Ok(())
    }

    /// Cancels a queued or running job, skipping its pending items. Returns false for an unknown
    /// or already finished job.
    pub fn cancel_job(
        &mut self,
        id: &str,
        now: i64,
        retention_secs: i64,
    ) -> Result<bool, StoreError> {
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let status: Option<String> = tx
            .query_row("SELECT status FROM jobs WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()?;
        let Some(status) = status else {
            return Ok(false);
        };
        if is_terminal(status.parse()?) {
            return Ok(false);
        }
        tx.execute(
            "UPDATE job_items SET status = 'skipped'
             WHERE job_id = ?1 AND status = 'pending'",
            [id],
        )?;
        tx.execute(
            "UPDATE jobs SET status = 'cancelled', finished_at = ?2, expires_at = ?3,
             updated_at = ?2 WHERE id = ?1",
            params![id, now, now + retention_secs],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Returns queued or running jobs, oldest first, never one of a revoked key or of a key
    /// that has expired at `now`. A row that no longer decodes is failed as
    /// `corrupt job` so it cannot block the runner.
    pub fn runnable_jobs(&self, limit: usize, now: i64) -> Result<Vec<JobRow>, StoreError> {
        let sql = format!(
            "SELECT {JOB_FIELDS} FROM jobs j WHERE j.status IN ('queued', 'running', 'interrupted')
             AND (j.owner IS NULL OR j.owner NOT IN ({}))
             ORDER BY j.created_at, j.rowid LIMIT ?1",
            inactive_key_ids_sql("?2")
        );
        let (rows, corrupt) = read_jobs_lossy(self.conn(), &sql, params![to_limit(limit), now])?;
        for id in corrupt {
            self.conn().execute(
                "UPDATE jobs SET status = 'failed', error = 'corrupt job',
                 finished_at = ?3, updated_at = ?3, expires_at = ?3 + ?2 WHERE id = ?1",
                params![id, EXPIRED_RETENTION_SECS, now],
            )?;
        }
        Ok(rows)
    }

    /// Recovers jobs that were running, returning their count, including exhausted jobs.
    ///
    /// A job found `running` at runner start (its runner crashed or was killed; a requested
    /// stop leaves it `interrupted` instead, see [`Store::interrupt_job`]) goes to `interrupted`,
    /// counts one recovery, and its leased items go back to `pending`; finished items stay finished, so a resumed job only
    /// does the remaining work. A job already recovered [`MAX_RECOVERIES`] times fails instead,
    /// with its unfinished items settled (`failed` for the leased ones, `skipped` for the
    /// pending ones). A job found running for a revoked or expired key is cancelled, with its
    /// pending items skipped, instead of recovered or failed. Anything the job had already
    /// recorded in `error` (a dataset's stop reason) is kept in the new message.
    pub fn recover_jobs(&mut self) -> Result<u32, StoreError> {
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            &format!(
                "UPDATE job_items SET status = 'skipped'
                 WHERE status = 'pending' AND job_id IN
                 (SELECT id FROM jobs WHERE status = 'running' AND owner IN ({}))",
                inactive_key_ids_sql("unixepoch()")
            ),
            [],
        )?;
        let dead = tx.execute(
            &format!(
                "UPDATE jobs SET status = 'cancelled', finished_at = unixepoch(),
                 expires_at = unixepoch() + ?1, updated_at = unixepoch()
                 WHERE status = 'running' AND owner IN ({})",
                inactive_key_ids_sql("unixepoch()")
            ),
            params![EXPIRED_RETENTION_SECS],
        )?;
        tx.execute(
            "UPDATE job_items SET status = CASE status WHEN 'running' THEN 'failed' ELSE 'skipped' END,
             error = CASE WHEN status = 'running' THEN 'interrupted: recovery limit' ELSE error END
             WHERE status IN ('running', 'pending') AND job_id IN
             (SELECT id FROM jobs WHERE status = 'running' AND recoveries >= ?1)",
            params![MAX_RECOVERIES],
        )?;
        let failed = tx.execute(
            &format!(
                "UPDATE jobs SET status = 'failed',
                 error = 'interrupted: exceeded {MAX_RECOVERIES} recoveries'
                         || CASE WHEN error IS NULL THEN '' ELSE ' (' || error || ')' END,
                 finished_at = unixepoch(), expires_at = unixepoch() + ?2, updated_at = unixepoch()
                 WHERE status = 'running' AND recoveries >= ?1"
            ),
            params![MAX_RECOVERIES, EXPIRED_RETENTION_SECS],
        )?;
        let jobs = tx.execute(
            "UPDATE jobs SET status = 'interrupted', recoveries = recoveries + 1,
             updated_at = unixepoch() WHERE status = 'running'",
            [],
        )?;
        tx.execute(
            "UPDATE job_items SET status = CASE
                 WHEN (SELECT status FROM jobs WHERE id = job_items.job_id)
                       IN ('queued', 'interrupted') THEN 'pending' ELSE 'skipped' END
             WHERE status = 'running'",
            [],
        )?;
        tx.commit()?;
        Ok(u32::try_from(jobs + failed + dead).unwrap_or(u32::MAX))
    }

    /// Pauses a job its own runner stopped on a requested shutdown: `running` goes to
    /// `interrupted` and its leased items back to `pending`, without counting a recovery (a
    /// requested stop is not a crash). Returns false when the job was not `running`.
    pub fn interrupt_job(&mut self, id: &str) -> Result<bool, StoreError> {
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let moved = tx.execute(
            "UPDATE jobs SET status = 'interrupted', updated_at = unixepoch()
             WHERE id = ?1 AND status = 'running'",
            [id],
        )?;
        if moved > 0 {
            tx.execute(
                "UPDATE job_items SET status = 'pending' WHERE job_id = ?1 AND status = 'running'",
                [id],
            )?;
        }
        tx.commit()?;
        Ok(moved > 0)
    }

    /// Completed and failed jobs with a webhook whose closing event (`max_items + 1`) was never
    /// recorded as delivered. A job whose key is revoked or expired at `now` is skipped: a dead
    /// key's target is never called again.
    pub fn unsent_final_events(&self, now: i64) -> Result<Vec<JobRow>, StoreError> {
        let sql = format!(
            "SELECT {JOB_FIELDS} FROM jobs j WHERE j.status IN ('completed', 'failed')
             AND j.webhook IS NOT NULL AND j.webhook_seq < j.max_items + 1
             AND (j.owner IS NULL OR j.owner NOT IN ({}))
             ORDER BY j.created_at, j.rowid",
            inactive_key_ids_sql("?1")
        );
        Ok(read_jobs_lossy(self.conn(), &sql, [now])?.0)
    }

    /// Deletes terminal jobs past their retention deadline and fails queued jobs stale for seven
    /// days; those stay for one more day, then are deleted too. Returns the number of jobs
    /// affected.
    pub fn expire_jobs(&mut self, now: i64) -> Result<u32, StoreError> {
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let deleted = tx.execute(
            "DELETE FROM jobs WHERE status IN ('completed', 'failed', 'cancelled')
             AND expires_at IS NOT NULL AND expires_at <= ?1",
            [now],
        )?;
        tx.execute(
            "UPDATE job_items SET status = 'skipped', error = 'expired'
             WHERE status = 'pending' AND job_id IN (
                 SELECT id FROM jobs WHERE status IN ('queued', 'interrupted') AND created_at <= ?1
             )",
            [now - STALE_QUEUED_SECS],
        )?;
        let failed = tx.execute(
            "UPDATE jobs SET status = 'failed', error = 'expired', finished_at = ?1,
             expires_at = ?3, updated_at = ?1 WHERE status IN ('queued', 'interrupted') AND created_at <= ?2",
            params![now, now - STALE_QUEUED_SECS, now + EXPIRED_RETENTION_SECS],
        )?;
        tx.commit()?;
        Ok(u32::try_from(deleted + failed).unwrap_or(u32::MAX))
    }

    /// Bytes of results all jobs hold (the sum of their `result_bytes`).
    pub fn job_result_bytes(&self) -> Result<u64, StoreError> {
        crate::store::job_bytes(self.conn())
    }

    /// Number of queued and running jobs; `owner` counts one key's only.
    pub fn active_job_count(&self, owner: Option<&str>) -> Result<u32, StoreError> {
        let count: i64 = self.conn().query_row(
            "SELECT COUNT(*) FROM jobs WHERE status IN ('queued', 'running', 'interrupted')
               AND (?1 IS NULL OR owner = ?1)",
            [owner],
            |row| row.get(0),
        )?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    /// Number of queued and running jobs that belong to a key that is neither revoked nor
    /// expired at `now`.
    pub fn active_remote_job_count(&self, now: i64) -> Result<u32, StoreError> {
        let count: i64 = self.conn().query_row(
            &format!(
                "SELECT COUNT(*) FROM jobs WHERE status IN ('queued', 'running', 'interrupted')
                 AND owner IS NOT NULL AND owner NOT IN ({})",
                inactive_key_ids_sql("?1")
            ),
            [now],
            |row| row.get(0),
        )?;
        Ok(u32::try_from(count).unwrap_or(u32::MAX))
    }

    /// Records the last delivered webhook sequence number; it never moves backwards. Errors for
    /// an unknown job.
    pub fn set_webhook_seq(&mut self, id: &str, seq: i64) -> Result<(), StoreError> {
        let changed = self.conn().execute(
            "UPDATE jobs SET webhook_seq = MAX(webhook_seq, ?2) WHERE id = ?1",
            params![id, seq],
        )?;
        if changed == 0 {
            return Err(ParseEnumError(format!("unknown job {id}")).into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rusqlite::params;
    use serde_json::json;

    use crate::jobs::{ItemStatus, JobKind, JobStatus, NewJob};
    use crate::store::{Store, StoreError};
    use crate::urlnorm::Url;

    const NOW: i64 = 1_700_000_000;

    fn open() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("db.sqlite")).unwrap();
        (dir, store)
    }

    fn create(store: &mut Store, max_items: u32) -> String {
        store
            .create_job(
                &NewJob {
                    kind: JobKind::Crawl,
                    request: json!({ "url": "https://a.test/" }),
                    webhook: Some(json!({ "url": "https://hook.test/" })),
                    max_items,
                    owner: None,
                },
                NOW,
            )
            .unwrap()
    }

    fn add(store: &mut Store, id: &str, urls: &[&str]) -> u32 {
        let items: Vec<(Url, u8)> = urls
            .iter()
            .map(|url| (Url::parse(url).unwrap(), 0))
            .collect();
        store.add_job_items(id, &items).unwrap()
    }

    #[test]
    fn dataset_kind_accepted_and_owner_stored() {
        let (_dir, mut store) = open();
        let id = store
            .create_job(
                &NewJob {
                    kind: JobKind::Dataset,
                    request: json!({}),
                    webhook: None,
                    max_items: 1,
                    owner: Some("key1".into()),
                },
                NOW,
            )
            .unwrap();
        let row = store.job(&id).unwrap().unwrap();
        assert_eq!(row.kind, JobKind::Dataset);
        assert_eq!(row.owner.as_deref(), Some("key1"));
    }

    #[test]
    fn add_items_dedupes_and_caps() {
        let (_dir, mut store) = open();
        let id = create(&mut store, 10);
        assert_eq!(
            add(
                &mut store,
                &id,
                &[
                    "https://a.test/p?utm_source=one",
                    "https://a.test/p?utm_medium=two",
                ],
            ),
            1
        );

        let id = create(&mut store, 3);
        assert_eq!(
            add(
                &mut store,
                &id,
                &[
                    "https://a.test/1",
                    "https://a.test/2",
                    "https://a.test/3",
                    "https://a.test/4",
                    "https://a.test/5",
                ],
            ),
            3
        );
        assert_eq!(store.job(&id).unwrap().unwrap().counts.pending, 3);
        // The cap counts every existing row, so a later call adds nothing.
        assert_eq!(add(&mut store, &id, &["https://a.test/6"]), 0);
    }

    #[test]
    fn add_items_to_unknown_job_is_safe() {
        let (_dir, mut store) = open();
        let url = Url::parse("https://a.test/").unwrap();
        assert_eq!(store.add_job_items("missing", &[(url, 0)]).unwrap(), 0);
        assert_eq!(store.active_job_count(None).unwrap(), 0);
    }

    #[test]
    fn next_items_leases_in_order() {
        let (_dir, mut store) = open();
        let id = create(&mut store, 10);
        assert_eq!(
            add(
                &mut store,
                &id,
                &["https://a.test/1", "https://a.test/2", "https://a.test/3"],
            ),
            3
        );

        let first = store.next_job_items(&id, 2).unwrap();
        assert_eq!(
            first.iter().map(|item| item.seq).collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert_eq!(first[0].url.as_str(), "https://a.test/1");
        assert_eq!(first[0].depth, 0);

        let second = store.next_job_items(&id, 5).unwrap();
        assert_eq!(
            second.iter().map(|item| item.seq).collect::<Vec<_>>(),
            vec![2]
        );
        assert!(store.next_job_items(&id, 5).unwrap().is_empty());

        let row = store.job(&id).unwrap().unwrap();
        assert_eq!((row.counts.running, row.counts.pending), (3, 0));
    }

    /// A job left running by a dead (expired or revoked) key is cancelled by recovery, not
    /// failed or resumed; a live key's job still recovers normally.
    #[test]
    fn recover_cancels_running_jobs_of_dead_keys() {
        let (_dir, mut store) = open();
        let real = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let expired = store
            .create_api_key(
                "expired",
                crate::team::Scope::Index,
                None,
                Some(real + 100),
                real,
            )
            .unwrap()
            .id;
        let revoked = store
            .create_api_key("revoked", crate::team::Scope::Index, None, None, real)
            .unwrap()
            .id;
        let live = store
            .create_api_key("live", crate::team::Scope::Index, None, None, real)
            .unwrap()
            .id;
        store
            .conn()
            .execute(
                "UPDATE api_keys SET expires_at = ?2 WHERE id = ?1",
                params![&expired, real - 1],
            )
            .unwrap();
        store
            .conn()
            .execute(
                "UPDATE api_keys SET revoked_at = ?2 WHERE id = ?1",
                params![&revoked, real],
            )
            .unwrap();
        let mut running_job = |owner: &str| {
            let id = store
                .create_job(
                    &NewJob {
                        kind: JobKind::Crawl,
                        request: json!({ "url": "https://a.test/" }),
                        webhook: Some(json!({ "url": "https://hook.test/" })),
                        max_items: 2,
                        owner: Some(owner.to_owned()),
                    },
                    real,
                )
                .unwrap();
            add(&mut store, &id, &["https://a.test/1", "https://a.test/2"]);
            store.next_job_items(&id, 1).unwrap();
            store
                .set_job_status(&id, JobStatus::Running, None, real, 60)
                .unwrap();
            id
        };
        let expired_job = running_job(&expired);
        let revoked_job = running_job(&revoked);
        let live_job = running_job(&live);
        // The expired key's job already hit the recovery limit; recovery must cancel it.
        store
            .conn()
            .execute(
                "UPDATE jobs SET recoveries = ?2 WHERE id = ?1",
                params![&expired_job, crate::jobs::MAX_RECOVERIES],
            )
            .unwrap();

        assert_eq!(store.recover_jobs().unwrap(), 3);

        for id in [&expired_job, &revoked_job] {
            let row = store.job(id).unwrap().unwrap();
            assert_eq!(row.status, JobStatus::Cancelled, "{row:?}");
            assert_eq!(row.error, None);
            assert!(row.finished_at.is_some() && row.expires_at.is_some());
            assert_eq!(
                (row.counts.running, row.counts.pending, row.counts.skipped),
                (0, 0, 2),
                "{row:?}"
            );
        }
        let row = store.job(&live_job).unwrap().unwrap();
        assert_eq!((row.status, row.recoveries), (JobStatus::Interrupted, 1));
        assert_eq!((row.counts.running, row.counts.pending), (0, 2));
    }

    #[test]
    fn recover_requeues_running_items() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("db.sqlite");
        let mut store = Store::open(&path).unwrap();
        let id = create(&mut store, 10);
        let urls = ["https://a.test/1", "https://a.test/2", "https://a.test/3"];
        add(&mut store, &id, &urls);
        let leased = store.next_job_items(&id, 3).unwrap();
        store
            .finish_item(
                &id,
                leased[2].seq,
                ItemStatus::Done,
                Some(&json!({ "ok": true })),
                None,
            )
            .unwrap();
        store
            .set_job_status(&id, JobStatus::Running, None, NOW, 60)
            .unwrap();
        store.set_webhook_seq(&id, 5).unwrap();
        drop(store);

        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.recover_jobs().unwrap(), 1);

        let row = store.job(&id).unwrap().unwrap();
        assert_eq!(row.status, JobStatus::Interrupted);
        assert_eq!(row.max_items, 10);
        assert_eq!(row.webhook, Some(json!({ "url": "https://hook.test/" })));
        assert_eq!(row.webhook_seq, 5);
        assert!(row.updated_at > NOW);
        assert_eq!((row.counts.pending, row.counts.running), (2, 0));
        assert_eq!(row.counts.done, 1);
        let page = store.job_results(&id, 0, 10, 1 << 20).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].result, Some(json!({ "ok": true })));
        let again = store.next_job_items(&id, 10).unwrap();
        assert_eq!(
            again.iter().map(|item| item.seq).collect::<Vec<_>>(),
            vec![0, 1]
        );
        assert_eq!(add(&mut store, &id, &urls), 0);
    }

    /// A dataset job keeps its first stop reason in `error`; recovery must not overwrite it,
    /// and must not invent an error for a job that has none.
    #[test]
    fn recover_keeps_a_datasets_saved_stop_reason() {
        let (_dir, mut store) = open();
        let stopped = create(&mut store, 5);
        let clean = create(&mut store, 5);
        store
            .conn()
            .execute(
                "UPDATE jobs SET status = 'running', error = 'result size cap reached' WHERE id = ?1",
                [&stopped],
            )
            .unwrap();
        store
            .conn()
            .execute("UPDATE jobs SET status = 'running' WHERE id = ?1", [&clean])
            .unwrap();
        assert_eq!(store.recover_jobs().unwrap(), 2);
        let row = store.job(&stopped).unwrap().unwrap();
        assert_eq!(row.status, JobStatus::Interrupted);
        assert_eq!(row.error.as_deref(), Some("result size cap reached"));
        assert_eq!(store.job(&clean).unwrap().unwrap().error, None);
    }

    #[test]
    fn recovery_limit_fails_job() {
        let (_dir, mut store) = open();
        let id = create(&mut store, 2);
        add(&mut store, &id, &["https://a.test/1", "https://a.test/2"]);
        store.next_job_items(&id, 1).unwrap();
        store
            .conn()
            .execute(
                "UPDATE jobs SET status='running', recoveries=3 WHERE id=?1",
                [&id],
            )
            .unwrap();
        assert_eq!(store.recover_jobs().unwrap(), 1);
        let job = store.job(&id).unwrap().unwrap();
        assert_eq!(job.status, JobStatus::Failed);
        assert_eq!(
            job.error.as_deref(),
            Some("interrupted: exceeded 3 recoveries")
        );
        assert_eq!((job.counts.failed, job.counts.skipped), (1, 1));
        assert_eq!(
            store.job_errors(&id).unwrap()[0].error.as_deref(),
            Some("interrupted: recovery limit")
        );
    }

    /// The bound is a visible number and the final message keeps what the job had recorded.
    #[test]
    fn exhausted_recovery_keeps_the_stop_reason_and_counts_recoveries() {
        let (_dir, mut store) = open();
        let id = create(&mut store, 4);
        add(
            &mut store,
            &id,
            &["https://a.test/1", "https://a.test/2", "https://a.test/3"],
        );
        for round in 1..=3u32 {
            store
                .conn()
                .execute(
                    "UPDATE jobs SET status = 'running', error = 'stopped: max_rows reached' WHERE id = ?1",
                    [&id],
                )
                .unwrap();
            assert_eq!(store.recover_jobs().unwrap(), 1);
            let row = store.job(&id).unwrap().unwrap();
            assert_eq!(row.status, JobStatus::Interrupted);
            assert_eq!(row.recoveries, round);
            assert_eq!(row.error.as_deref(), Some("stopped: max_rows reached"));
        }
        store
            .conn()
            .execute("UPDATE jobs SET status = 'running' WHERE id = ?1", [&id])
            .unwrap();
        assert_eq!(store.recover_jobs().unwrap(), 1);
        let row = store.job(&id).unwrap().unwrap();
        assert_eq!(row.status, JobStatus::Failed);
        assert_eq!(row.recoveries, 3);
        assert_eq!(
            row.error.as_deref(),
            Some("interrupted: exceeded 3 recoveries (stopped: max_rows reached)")
        );
        assert!(row.finished_at.is_some() && row.expires_at.is_some());
        assert_eq!(row.counts.pending, 0);
        // A failed job is final: a later recovery pass leaves it alone.
        assert_eq!(store.recover_jobs().unwrap(), 0);
    }

    /// A stop the runner asked for is not a crash: the job pauses without spending a recovery,
    /// its leases go back to the queue, and a finished or cancelled job is left alone.
    #[test]
    fn a_requested_stop_pauses_without_counting_a_recovery() {
        let (_dir, mut store) = open();
        let id = create(&mut store, 3);
        add(
            &mut store,
            &id,
            &["https://a.test/1", "https://a.test/2", "https://a.test/3"],
        );
        let cancelled = create(&mut store, 1);
        add(&mut store, &cancelled, &["https://b.test/1"]);
        store.cancel_job(&cancelled, NOW, 60).unwrap();
        for _ in 0..5 {
            store
                .set_job_status(&id, JobStatus::Running, None, NOW, 60)
                .unwrap();
            store.next_job_items(&id, 2).unwrap();
            assert!(store.interrupt_job(&id).unwrap());
            let row = store.job(&id).unwrap().unwrap();
            assert_eq!(row.status, JobStatus::Interrupted);
            assert_eq!(row.recoveries, 0);
            assert_eq!((row.counts.pending, row.counts.running), (3, 0));
            // The next start finds nothing running, so it counts nothing either.
            assert_eq!(store.recover_jobs().unwrap(), 0);
        }
        assert!(!store.interrupt_job(&id).unwrap(), "already interrupted");
        assert!(!store.interrupt_job(&cancelled).unwrap());
        assert_eq!(
            store.job(&cancelled).unwrap().unwrap().status,
            JobStatus::Cancelled
        );
    }

    #[test]
    fn recover_skips_running_items_of_terminal_jobs() {
        let (_dir, mut store) = open();
        let id = create(&mut store, 10);
        add(&mut store, &id, &["https://a.test/1", "https://a.test/2"]);
        store.next_job_items(&id, 1).unwrap();
        assert!(store.cancel_job(&id, NOW, 60).unwrap());

        assert_eq!(store.recover_jobs().unwrap(), 0);

        let row = store.job(&id).unwrap().unwrap();
        assert_eq!(row.status, JobStatus::Cancelled);
        assert_eq!(
            (row.counts.running, row.counts.pending, row.counts.skipped),
            (0, 0, 2)
        );
    }

    #[test]
    fn terminal_job_status_is_immutable() {
        let (_dir, mut store) = open();
        let id = create(&mut store, 10);
        assert!(store.cancel_job(&id, NOW, 60).unwrap());
        for status in [JobStatus::Running, JobStatus::Completed, JobStatus::Failed] {
            store
                .set_job_status(&id, status, Some("late"), NOW + 5, 600)
                .unwrap();
        }
        let row = store.job(&id).unwrap().unwrap();
        assert_eq!(row.status, JobStatus::Cancelled);
        assert_eq!(row.finished_at, Some(NOW));
        assert_eq!(row.expires_at, Some(NOW + 60));
        assert_eq!(row.error, None);

        // A non-terminal update keeps an existing error.
        let id = create(&mut store, 10);
        store
            .set_job_status(&id, JobStatus::Queued, Some("earlier"), NOW, 60)
            .unwrap();
        store
            .set_job_status(&id, JobStatus::Running, None, NOW + 1, 60)
            .unwrap();
        let row = store.job(&id).unwrap().unwrap();
        assert_eq!(row.status, JobStatus::Running);
        assert_eq!(row.error, None);
    }

    #[test]
    fn finish_item_is_final_and_exact() {
        let (_dir, mut store) = open();
        let id = create(&mut store, 10);
        add(
            &mut store,
            &id,
            &["https://a.test/1", "https://a.test/2", "https://a.test/3"],
        );
        let leased = store.next_job_items(&id, 2).unwrap();
        let first = json!({ "a": 1 });
        let size = serde_json::to_string(&first).unwrap().len() as u64;
        store
            .finish_item(&id, leased[0].seq, ItemStatus::Done, Some(&first), None)
            .unwrap();
        store
            .finish_item(
                &id,
                leased[0].seq,
                ItemStatus::Done,
                Some(&json!({ "text": "much longer" })),
                None,
            )
            .unwrap();
        assert_eq!(store.job(&id).unwrap().unwrap().result_bytes, size);
        let page = store.job_results(&id, 0, 10, 1 << 20).unwrap();
        assert_eq!(page.items[0].result, Some(first));

        // A skipped item cannot be flipped, an unknown seq changes nothing.
        assert!(store.cancel_job(&id, NOW, 60).unwrap());
        store
            .finish_item(&id, 2, ItemStatus::Failed, None, Some("x"))
            .unwrap();
        store
            .finish_item(&id, 99, ItemStatus::Done, Some(&json!(1)), None)
            .unwrap();
        let row = store.job(&id).unwrap().unwrap();
        assert_eq!(row.result_bytes, size);
        assert_eq!(
            (row.counts.done, row.counts.failed, row.counts.skipped),
            (1, 0, 1)
        );

        // An item cannot be moved back to a live state.
        assert!(
            store
                .finish_item(&id, 0, ItemStatus::Running, None, None)
                .is_err()
        );
        assert!(
            store
                .finish_item(&id, 0, ItemStatus::Pending, None, None)
                .is_err()
        );
    }

    #[test]
    fn webhook_seq_is_monotonic_and_checks_id() {
        let (_dir, mut store) = open();
        let id = create(&mut store, 1);
        store.set_webhook_seq(&id, 7).unwrap();
        store.set_webhook_seq(&id, 3).unwrap();
        assert_eq!(store.job(&id).unwrap().unwrap().webhook_seq, 7);
        assert!(store.set_webhook_seq("missing", 1).is_err());
    }

    #[test]
    fn add_items_to_terminal_job_adds_nothing() {
        let (_dir, mut store) = open();
        let id = create(&mut store, 10);
        assert!(store.cancel_job(&id, NOW, 60).unwrap());
        assert_eq!(add(&mut store, &id, &["https://a.test/1"]), 0);
        assert_eq!(store.job(&id).unwrap().unwrap().counts.pending, 0);
    }

    #[test]
    fn corrupt_rows_do_not_poison_listings() {
        let (_dir, mut store) = open();
        let bad_json = create(&mut store, 1);
        let bad_webhook = create(&mut store, 1);
        let good = create(&mut store, 1);
        store
            .conn()
            .execute(
                "UPDATE jobs SET request = 'not json' WHERE id = ?1",
                [&bad_json],
            )
            .unwrap();
        store
            .conn()
            .execute(
                "UPDATE jobs SET webhook = '{' WHERE id = ?1",
                [&bad_webhook],
            )
            .unwrap();

        let listed: Vec<String> = store
            .jobs(10, None)
            .unwrap()
            .into_iter()
            .map(|row| row.id)
            .collect();
        assert_eq!(listed, vec![good.clone()]);

        let runnable = store.runnable_jobs(10, NOW).unwrap();
        assert_eq!(runnable.len(), 1);
        assert_eq!(runnable[0].id, good);
        for id in [&bad_json, &bad_webhook] {
            let (status, error): (String, Option<String>) = store
                .conn()
                .query_row("SELECT status, error FROM jobs WHERE id = ?1", [id], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })
                .unwrap();
            assert_eq!(status, "failed");
            assert_eq!(error.as_deref(), Some("corrupt job"));
        }
        assert_eq!(store.active_job_count(None).unwrap(), 1);
    }

    #[test]
    fn a_late_low_item_does_not_shift_pages_of_a_running_job() {
        let (_dir, mut store) = open();
        let id = create(&mut store, 10);
        let items: Vec<(Url, u8)> = (0..4)
            .map(|i| (Url::parse(&format!("https://a.test/{i}")).unwrap(), 0))
            .collect();
        store.add_job_items(&id, &items).unwrap();
        store
            .set_job_status(&id, JobStatus::Running, None, NOW, 60)
            .unwrap();
        let claimed = store.next_job_items(&id, 4).unwrap();
        let done = |store: &mut Store, seq: i64| {
            store
                .finish_item(&id, seq, ItemStatus::Done, Some(&json!({ "n": seq })), None)
                .unwrap();
        };
        // Items 1 and 2 finish first; item 0 is still running.
        done(&mut store, claimed[1].seq);
        done(&mut store, claimed[2].seq);
        let page = store.job_results(&id, 0, 10, 1 << 20).unwrap();
        assert!(
            page.items.is_empty(),
            "nothing above an unfinished item is served yet"
        );
        // The runner's resume query still sees them.
        let done_items = store.job_done_items(&id, 0, 10, 1 << 20).unwrap();
        assert_eq!(
            done_items
                .items
                .iter()
                .map(|item| item.seq)
                .collect::<Vec<_>>(),
            vec![1, 2]
        );
        // Item 0 lands late: the served prefix grows without ever reordering.
        done(&mut store, claimed[0].seq);
        let first: Vec<i64> = store
            .job_results(&id, 0, 10, 1 << 20)
            .unwrap()
            .items
            .iter()
            .map(|i| i.seq)
            .collect();
        assert_eq!(first, [0, 1, 2]);
        done(&mut store, claimed[3].seq);
        let rest: Vec<i64> = store
            .job_results(&id, 3, 10, 1 << 20)
            .unwrap()
            .items
            .iter()
            .map(|i| i.seq)
            .collect();
        assert_eq!(rest, [3]);
    }

    #[test]
    fn results_paging_by_count_and_bytes() {
        let (_dir, mut store) = open();
        let id = create(&mut store, 250);
        let urls: Vec<String> = (0..250).map(|i| format!("https://a.test/{i}")).collect();
        let items: Vec<(Url, u8)> = urls
            .iter()
            .map(|url| (Url::parse(url).unwrap(), 0))
            .collect();
        assert_eq!(store.add_job_items(&id, &items).unwrap(), 250);
        for item in store.next_job_items(&id, 250).unwrap() {
            store
                .finish_item(
                    &id,
                    item.seq,
                    ItemStatus::Done,
                    Some(&json!({ "n": item.seq })),
                    None,
                )
                .unwrap();
        }

        let page = store.job_results(&id, 0, 100, 10 << 20).unwrap();
        assert_eq!(page.items.len(), 100);
        assert_eq!(page.items[0].seq, 0);
        assert_eq!(page.next_skip, Some(100));
        let page = store.job_results(&id, 100, 100, 10 << 20).unwrap();
        assert_eq!(page.items.len(), 100);
        assert_eq!(page.next_skip, Some(200));
        let page = store.job_results(&id, 200, 100, 10 << 20).unwrap();
        assert_eq!(page.items.len(), 50);
        assert_eq!(page.next_skip, None);

        // The first results serialize to 7 bytes each (`{"n":0}`), so a 20-byte budget fits two.
        let page = store.job_results(&id, 0, 100, 20).unwrap();
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.next_skip, Some(2));

        // An item larger than the budget is still returned alone.
        let id = create(&mut store, 10);
        let items = vec![
            (Url::parse("https://b.test/1").unwrap(), 0),
            (Url::parse("https://b.test/2").unwrap(), 0),
        ];
        store.add_job_items(&id, &items).unwrap();
        let leased = store.next_job_items(&id, 10).unwrap();
        store
            .finish_item(
                &id,
                leased[0].seq,
                ItemStatus::Done,
                Some(&json!({ "text": "x".repeat(1000) })),
                None,
            )
            .unwrap();
        store
            .finish_item(
                &id,
                leased[1].seq,
                ItemStatus::Done,
                Some(&json!({ "n": 1 })),
                None,
            )
            .unwrap();
        let page = store.job_results(&id, 0, 100, 10).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].seq, 0);
        assert_eq!(page.next_skip, Some(1));

        // A zero item budget still surfaces one item while results remain.
        let page = store.job_results(&id, 0, 0, 10 << 20).unwrap();
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.next_skip, Some(1));
    }

    #[test]
    fn results_paging_edges() {
        let (_dir, mut store) = open();
        let id = create(&mut store, 10);
        let urls: Vec<String> = (0..5).map(|i| format!("https://a.test/{i}")).collect();
        let items: Vec<(Url, u8)> = urls
            .iter()
            .map(|url| (Url::parse(url).unwrap(), 0))
            .collect();
        store.add_job_items(&id, &items).unwrap();
        for item in store.next_job_items(&id, 5).unwrap() {
            let value = json!({ "n": item.seq });
            store
                .finish_item(&id, item.seq, ItemStatus::Done, Some(&value), None)
                .unwrap();
        }

        // Skipping past the end yields an empty final page.
        let page = store.job_results(&id, 1000, 10, 1 << 20).unwrap();
        assert!(page.items.is_empty());
        assert_eq!(page.next_skip, None);

        // Exactly fitting the byte budget and the item cap leaves no next page.
        let page = store.job_results(&id, 0, 5, 35).unwrap();
        assert_eq!(page.items.len(), 5);
        assert_eq!(page.next_skip, None);

        // The byte cap applies from a mid offset: two 7-byte items fit in 15 bytes.
        let page = store.job_results(&id, 1, 10, 15).unwrap();
        assert_eq!(
            page.items.iter().map(|item| item.seq).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(page.next_skip, Some(3));
    }

    #[test]
    fn cancel_skips_pending_only() {
        let (_dir, mut store) = open();
        let id = create(&mut store, 10);
        add(
            &mut store,
            &id,
            &["https://a.test/1", "https://a.test/2", "https://a.test/3"],
        );
        store.next_job_items(&id, 2).unwrap();

        assert!(store.cancel_job(&id, NOW, 60).unwrap());
        let row = store.job(&id).unwrap().unwrap();
        assert_eq!(row.status, JobStatus::Cancelled);
        assert_eq!(row.finished_at, Some(NOW));
        assert_eq!(row.expires_at, Some(NOW + 60));
        assert_eq!((row.counts.running, row.counts.skipped), (2, 1));

        assert!(!store.cancel_job(&id, NOW, 60).unwrap());
        assert!(!store.cancel_job("missing", NOW, 60).unwrap());
    }

    #[test]
    fn expire_deletes_finished_and_fails_stale_queued() {
        let (_dir, mut store) = open();
        let finished = create(&mut store, 1);
        store
            .set_job_status(&finished, JobStatus::Completed, None, NOW, 60)
            .unwrap();
        let stale = store
            .create_job(
                &NewJob {
                    kind: JobKind::Extract,
                    request: json!({}),
                    webhook: None,
                    max_items: 1,
                    owner: None,
                },
                NOW - 8 * 86_400,
            )
            .unwrap();
        add(&mut store, &stale, &["https://a.test/stale"]);
        let fresh = create(&mut store, 1);

        let later = NOW + 60;
        assert_eq!(store.expire_jobs(later).unwrap(), 2);
        assert!(store.job(&finished).unwrap().is_none());
        let row = store.job(&stale).unwrap().unwrap();
        assert_eq!(row.status, JobStatus::Failed);
        assert_eq!(row.error.as_deref(), Some("expired"));
        assert_eq!(row.finished_at, Some(later));
        assert_eq!(row.counts.pending, 0);
        assert_eq!(row.counts.skipped, 1);
        assert_eq!(
            store.job(&fresh).unwrap().unwrap().status,
            JobStatus::Queued
        );
        assert_eq!(row.expires_at, Some(later + 86_400));
    }

    #[test]
    fn expired_jobs_are_eventually_deleted_with_items() {
        let (_dir, mut store) = open();
        let stale = create(&mut store, 5);
        store
            .conn()
            .execute(
                "UPDATE jobs SET created_at = ?2 WHERE id = ?1",
                params![&stale, NOW - 8 * 86_400],
            )
            .unwrap();
        add(
            &mut store,
            &stale,
            &["https://a.test/1", "https://a.test/2"],
        );

        assert_eq!(store.expire_jobs(NOW).unwrap(), 1);
        assert_eq!(
            store.job(&stale).unwrap().unwrap().status,
            JobStatus::Failed
        );
        assert_eq!(store.expire_jobs(NOW + 86_400).unwrap(), 1);
        assert!(store.job(&stale).unwrap().is_none());
        let items: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM job_items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(items, 0);
    }

    #[test]
    fn result_bytes_accumulate() {
        let (_dir, mut store) = open();
        let id = create(&mut store, 10);
        add(
            &mut store,
            &id,
            &["https://a.test/1", "https://a.test/2", "https://a.test/3"],
        );
        let leased = store.next_job_items(&id, 3).unwrap();
        let one = json!({ "a": 1 });
        store
            .finish_item(&id, leased[0].seq, ItemStatus::Done, Some(&one), None)
            .unwrap();
        store
            .finish_item(&id, leased[1].seq, ItemStatus::Failed, None, Some("boom"))
            .unwrap();
        let two = json!({ "text": "héllo" });
        store
            .finish_item(&id, leased[2].seq, ItemStatus::Done, Some(&two), None)
            .unwrap();

        let expected =
            serde_json::to_string(&one).unwrap().len() + serde_json::to_string(&two).unwrap().len();
        let row = store.job(&id).unwrap().unwrap();
        assert_eq!(row.result_bytes, expected as u64);
        assert_eq!(row.counts.failed, 1);
        let errors = store.job_errors(&id).unwrap();
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].status, ItemStatus::Failed);
        assert_eq!(errors[0].error.as_deref(), Some("boom"));
    }

    #[test]
    fn corrupt_request_json_returns_error_not_panic() {
        let (_dir, mut store) = open();
        let id = create(&mut store, 1);
        store
            .conn()
            .execute("UPDATE jobs SET request = 'not json' WHERE id = ?1", [&id])
            .unwrap();
        assert!(matches!(store.job(&id), Err(StoreError::Json(_))));
    }
}
