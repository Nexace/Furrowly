//! Monitor persistence: the specs users add, the compressed state of each check and the
//! bounded event log.

use std::str::FromStr;

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Deserializer, Serialize};

use super::MonitorError;
use super::normalize::{MonitorState, compile_ignores};
use crate::extract::MAX_SELECTOR_BYTES;
use crate::filters::SearchFilters;
use crate::jobs::webhook::WebhookTarget;
use crate::scrape::RenderMode;
use crate::store::{
    LEDGER_TTL_SECS, Ledgers, ParseEnumError, Store, StoreError, now as wall_now, str_enum,
};
use crate::team::keys::inactive_key_ids_sql;
use crate::team::{KEY_MAX_MONITORS, REMOTE_MAX_MONITORS};
use crate::urlnorm::{Url, canonicalize};
use std::sync::atomic::Ordering;

pub const DEFAULT_INTERVAL_SECS: u64 = 3_600;
pub const MIN_INTERVAL_SECS: u64 = 900;
pub const MAX_INTERVAL_SECS: u64 = 2_592_000;
pub const DEFAULT_MIN_CHANGE_CHARS: usize = 20;
const MAX_MIN_CHANGE_CHARS: usize = 100_000;
const MAX_QUERY_CHARS: usize = 300;
/// Most events kept per monitor, and longest they are kept.
const EVENTS_PER_MONITOR: i64 = 500;
const EVENT_RETENTION_SECS: i64 = 180 * 86_400;
/// Stored event text (summaries and diffs) per data dir; the oldest events go first.
const EVENT_TEXT_CAP: i64 = 20_000_000;
/// A mute lasts a day; a clock that ran fast can leave times further out than this.
const CLOCK_SLACK_SECS: i64 = 86_400;
/// Longest state a stored blob may decompress to.
const MAX_STATE_BYTES: usize = 64 * 1024 * 1024;

str_enum! {
    /// What a monitor watches.
    MonitorKind { Page => "page", Search => "search" }
}

str_enum! {
    /// What happened at a check.
    EventKind {
        Baseline => "baseline",
        Change => "change",
        Error => "error",
        Recovered => "recovered",
        Flapping => "flapping",
    }
}

macro_rules! deserialize_from_str {
    ($($name:ident),+) => {$(
        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let text = String::deserialize(d)?;
                Self::from_str(&text).map_err(serde::de::Error::custom)
            }
        }
    )+};
}
deserialize_from_str!(MonitorKind, EventKind);

/// Whose monitors a call may see: `Local` is `owner IS NULL`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Owner<'a> {
    All,
    Key(&'a str),
    Local,
}

impl Owner<'_> {
    /// Bind values for [`OWNER_SQL`]: a mode and a key.
    fn bind(self) -> (i64, Option<String>) {
        match self {
            Owner::All => (0, None),
            Owner::Key(k) => (1, Some(k.to_owned())),
            Owner::Local => (2, None),
        }
    }
}

/// `?1` is the mode from [`Owner::bind`], `?2` the key.
const OWNER_SQL: &str = "(?1 = 0 OR (?1 = 1 AND m.owner = ?2) OR (?1 = 2 AND m.owner IS NULL))";

fn default_render() -> RenderMode {
    RenderMode::Never
}

/// What a caller supplies to watch a page (`url`) or a search (`query`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MonitorSpec {
    pub url: Option<String>,
    pub selector: Option<String>,
    pub query: Option<String>,
    #[serde(default)]
    pub filters: SearchFilters,
    #[serde(default = "default_render")]
    pub render: RenderMode,
    pub interval_secs: Option<u64>,
    pub min_change_chars: Option<usize>,
    #[serde(default)]
    pub ignore: Vec<String>,
    pub notify_desktop: Option<bool>,
    pub webhook: Option<WebhookTarget>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Monitor {
    pub id: String,
    pub kind: MonitorKind,
    pub owner: Option<String>,
    pub url: Option<Url>,
    pub selector: Option<String>,
    pub query: Option<String>,
    pub interval_secs: u64,
    pub min_change_chars: usize,
    pub enabled: bool,
    pub next_check_at: i64,
    pub last_check_at: Option<i64>,
    pub fail_count: u32,
    pub last_error: Option<String>,
    pub muted_until: Option<i64>,
    pub checks: u32,
    /// The stored state could not be decoded and a fresh one stands in (see
    /// [`Store::monitor`]); never shown to callers.
    #[serde(skip)]
    pub state_lost: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct MonitorEvent {
    pub id: i64,
    pub monitor_id: String,
    pub at: i64,
    pub kind: EventKind,
    pub summary: String,
    pub added: u32,
    pub removed: u32,
    pub diff: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewEvent {
    pub monitor_id: String,
    pub at: i64,
    pub kind: EventKind,
    pub summary: String,
    pub added: u32,
    pub removed: u32,
    pub diff: Option<String>,
}

fn bad(msg: &str) -> MonitorError {
    MonitorError::BadSpec(msg.to_owned())
}

/// Checks a spec without touching the store. Returns the page URL, when there is one.
fn validate(spec: &MonitorSpec) -> Result<Option<Url>, MonitorError> {
    let url = match (&spec.url, &spec.query) {
        (Some(_), Some(_)) => return Err(bad("give either url or query, not both")),
        (None, None) => return Err(bad("give a url or a query")),
        (Some(u), None) => {
            let url = canonicalize(u).map_err(|_| bad("invalid url"))?;
            if !matches!(url.scheme(), "http" | "https") {
                return Err(bad("url must be http or https"));
            }
            if crate::urlpolicy::has_credentials(&url) {
                return Err(bad("url must not contain credentials"));
            }
            Some(url)
        }
        (None, Some(q)) => {
            if q.trim().is_empty() || q.chars().count() > MAX_QUERY_CHARS {
                return Err(bad("query must be 1 to 300 characters"));
            }
            None
        }
    };
    if let Some(sel) = &spec.selector {
        if url.is_none() {
            return Err(bad("selector needs a url"));
        }
        if sel.is_empty() || sel.len() > MAX_SELECTOR_BYTES || dom_query::Matcher::new(sel).is_err()
        {
            return Err(bad("selector must be a CSS selector of at most 256 bytes"));
        }
    }
    if let Some(secs) = spec.interval_secs
        && !(MIN_INTERVAL_SECS..=MAX_INTERVAL_SECS).contains(&secs)
    {
        return Err(bad("interval must be between 15 minutes and 30 days"));
    }
    if let Some(n) = spec.min_change_chars
        && !(1..=MAX_MIN_CHANGE_CHARS).contains(&n)
    {
        return Err(bad("min_change_chars must be between 1 and 100000"));
    }
    compile_ignores(&spec.ignore)?;
    Ok(url)
}

const COLS: &str = "m.id, m.kind, m.owner, m.url, m.selector, m.query, m.interval_secs, \
    m.min_change_chars, m.enabled, m.next_check_at, m.last_check_at, m.fail_count, \
    m.last_error, m.muted_until, m.checks";

fn monitor_row(row: &Row<'_>) -> rusqlite::Result<(Monitor, Option<String>)> {
    let url: Option<String> = row.get(3)?;
    let monitor = Monitor {
        id: row.get(0)?,
        kind: row.get(1)?,
        owner: row.get(2)?,
        url: None,
        selector: row.get(4)?,
        query: row.get(5)?,
        interval_secs: u64::try_from(row.get::<_, i64>(6)?).unwrap_or(DEFAULT_INTERVAL_SECS),
        min_change_chars: usize::try_from(row.get::<_, i64>(7)?)
            .unwrap_or(DEFAULT_MIN_CHANGE_CHARS),
        enabled: row.get::<_, i64>(8)? != 0,
        next_check_at: row.get(9)?,
        last_check_at: row.get(10)?,
        fail_count: u32::try_from(row.get::<_, i64>(11)?).unwrap_or(0),
        last_error: row.get(12)?,
        muted_until: row.get(13)?,
        checks: u32::try_from(row.get::<_, i64>(14)?).unwrap_or(0),
        state_lost: false,
    };
    Ok((monitor, url))
}

fn event_row(r: &Row<'_>) -> rusqlite::Result<MonitorEvent> {
    Ok(MonitorEvent {
        id: r.get(0)?,
        monitor_id: r.get(1)?,
        at: r.get(2)?,
        kind: r.get(3)?,
        summary: r.get(4)?,
        added: u32::try_from(r.get::<_, i64>(5)?).unwrap_or(0),
        removed: u32::try_from(r.get::<_, i64>(6)?).unwrap_or(0),
        diff: r.get(7)?,
    })
}

fn finish(parts: (Monitor, Option<String>)) -> Result<Monitor, StoreError> {
    let (mut m, url) = parts;
    m.url = url.as_deref().map(Url::parse).transpose()?;
    Ok(m)
}

fn encode_state(state: &MonitorState) -> Result<Vec<u8>, StoreError> {
    Ok(zstd::bulk::compress(&serde_json::to_vec(state)?, 3)?)
}

fn decode_state(blob: &[u8]) -> Result<MonitorState, StoreError> {
    let json = zstd::bulk::decompress(blob, MAX_STATE_BYTES)?;
    Ok(serde_json::from_slice(&json)?)
}

/// Bytes of stored event text, summed from the table.
fn event_text_bytes(conn: &Connection) -> Result<i64, StoreError> {
    Ok(conn.query_row(
        "SELECT coalesce(sum(length(CAST(summary AS BLOB)) + coalesce(length(CAST(diff AS BLOB)), 0)), 0)
         FROM monitor_events",
        [],
        |r| r.get(0),
    )?)
}

const EVENT_BYTES_SQL: &str =
    "length(CAST(summary AS BLOB)) + coalesce(length(CAST(diff AS BLOB)), 0)";

fn event_bytes(e: &NewEvent) -> i64 {
    i64::try_from(e.summary.len() + e.diff.as_ref().map_or(0, String::len)).unwrap_or(i64::MAX)
}

impl Ledgers {
    /// The running event-text total, if it was read or confirmed within the TTL.
    fn event_text_fresh(&self) -> Option<i64> {
        let at = self.event_text_at.load(Ordering::Relaxed);
        (at > 0 && (0..LEDGER_TTL_SECS).contains(&(wall_now() - at)))
            .then(|| self.event_text.load(Ordering::Relaxed))
    }

    fn set_event_text(&self, total: i64) {
        self.event_text.store(total, Ordering::Relaxed);
        self.event_text_at
            .store(wall_now().max(1), Ordering::Relaxed);
    }

    /// The running total whatever its age; `None` before the first event of this process.
    #[cfg(test)]
    pub(crate) fn peek_event_text(&self) -> Option<i64> {
        (self.event_text_at.load(Ordering::Relaxed) > 0)
            .then(|| self.event_text.load(Ordering::Relaxed))
    }
}

/// Runs `sql` (a DELETE) and returns the event bytes and rows it removed.
fn delete_events(
    conn: &Connection,
    sql: &str,
    args: impl rusqlite::Params,
) -> Result<(i64, usize), StoreError> {
    let mut stmt = conn.prepare(&format!("{sql} RETURNING {EVENT_BYTES_SQL}"))?;
    let sizes = stmt
        .query_map(args, |r| r.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok((sizes.iter().sum(), sizes.len()))
}

/// Deletes the oldest events until the stored text, `total` bytes now, fits the cap. Returns
/// the new total and how many events went.
fn enforce_text_cap(conn: &Connection, mut total: i64) -> Result<(i64, usize), StoreError> {
    let mut removed = 0;
    while total > EVENT_TEXT_CAP {
        let mut stmt = conn.prepare(&format!(
            "SELECT id, {EVENT_BYTES_SQL} FROM monitor_events ORDER BY at, id LIMIT 16"
        ))?;
        let oldest = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        if oldest.is_empty() {
            return Ok((0, removed));
        }
        for (id, size) in oldest {
            conn.execute("DELETE FROM monitor_events WHERE id = ?1", [id])?;
            total -= size;
            removed += 1;
            if total <= EVENT_TEXT_CAP {
                break;
            }
        }
    }
    Ok((total, removed))
}

/// The counters of the monitor row as a check read them. A check only commits while the row
/// still has them: another process that checked in between changed one of the two (`checks`
/// moves on every completed check, `fail_count` on every failed one).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    pub checks: u32,
    pub fail_count: u32,
}

impl From<&Monitor> for Snapshot {
    fn from(m: &Monitor) -> Self {
        Snapshot {
            checks: m.checks,
            fail_count: m.fail_count,
        }
    }
}

/// What a finished check leaves in the monitor row.
pub enum CheckUpdate<'a> {
    /// The check ran: new state, counted, failures cleared.
    Done {
        state: &'a MonitorState,
        next_check_at: i64,
        muted_until: Option<i64>,
        /// Normally `None`; says why the state was started over.
        last_error: Option<&'a str>,
    },
    /// The check failed: the state is kept and the check is not counted.
    Failed {
        next_check_at: i64,
        fail_count: u32,
        last_error: &'a str,
    },
}

/// What [`insert_event`] left behind.
struct Inserted {
    id: i64,
    /// Event text bytes in the table now.
    total: i64,
    pruned: bool,
}

/// Inserts an event and prunes (500 newest per monitor, 180 days, 20 MB of text in all).
/// `running` is the event-text total before this event when known: it is then kept by
/// arithmetic instead of summing the table (up to 20 MB) for every event.
fn insert_event(
    conn: &Connection,
    running: Option<i64>,
    e: &NewEvent,
) -> Result<Inserted, StoreError> {
    conn.execute(
        "INSERT INTO monitor_events (monitor_id, at, kind, summary, added, removed, diff)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            e.monitor_id,
            e.at,
            e.kind,
            e.summary,
            e.added,
            e.removed,
            e.diff
        ],
    )?;
    let id = conn.last_insert_rowid();
    let (over, n_over) = delete_events(
        conn,
        "DELETE FROM monitor_events WHERE monitor_id = ?1 AND id NOT IN
           (SELECT id FROM monitor_events WHERE monitor_id = ?1 ORDER BY id DESC LIMIT ?2)",
        params![e.monitor_id, EVENTS_PER_MONITOR],
    )?;
    let (old, n_old) = delete_events(
        conn,
        "DELETE FROM monitor_events WHERE at < ?1",
        [e.at.saturating_sub(EVENT_RETENTION_SECS)],
    )?;
    let total = match running {
        Some(before) => before + event_bytes(e) - over - old,
        None => event_text_bytes(conn)?,
    };
    let (total, n_capped) = enforce_text_cap(conn, total)?;
    Ok(Inserted {
        id,
        total,
        pruned: n_over + n_old + n_capped > 0,
    })
}

impl Store {
    /// Validates and stores a monitor whose first check is due `now`. `max` caps the
    /// monitors of the whole data dir. Webhook targets are validated by the caller.
    pub fn add_monitor(
        &mut self,
        spec: &MonitorSpec,
        owner: Option<&str>,
        notify_default: bool,
        max: u32,
        now: i64,
    ) -> Result<Monitor, MonitorError> {
        let url = validate(spec)?;
        let id = uuid::Uuid::new_v4().to_string();
        let kind = if url.is_some() {
            MonitorKind::Page
        } else {
            MonitorKind::Search
        };
        let interval = spec.interval_secs.unwrap_or(DEFAULT_INTERVAL_SECS);
        let min_change = spec.min_change_chars.unwrap_or(DEFAULT_MIN_CHANGE_CHARS);
        // A desktop belongs to its local user: a key's monitors never raise notifications.
        let notify = owner.is_none() && spec.notify_desktop.unwrap_or(notify_default);
        let filters = match kind {
            MonitorKind::Page => None,
            MonitorKind::Search => {
                Some(serde_json::to_string(&spec.filters).map_err(StoreError::from)?)
            }
        };
        let webhook = spec
            .webhook
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(StoreError::from)?;
        let ignore = serde_json::to_string(&spec.ignore).map_err(StoreError::from)?;
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        let count: i64 = tx
            .query_row("SELECT count(*) FROM monitors", [], |r| r.get(0))
            .map_err(StoreError::from)?;
        if count >= i64::from(max) {
            return Err(MonitorError::TooMany(max));
        }
        if let Some(key) = owner {
            let own: i64 = tx
                .query_row(
                    "SELECT count(*) FROM monitors WHERE owner = ?1",
                    [key],
                    |r| r.get(0),
                )
                .map_err(StoreError::from)?;
            if own >= i64::from(KEY_MAX_MONITORS) {
                return Err(MonitorError::KeyLimit);
            }
            let remote: i64 = tx
                .query_row(
                    &format!(
                        "SELECT count(*) FROM monitors WHERE owner IS NOT NULL
                           AND owner NOT IN ({})",
                        inactive_key_ids_sql("?1")
                    ),
                    [now],
                    |r| r.get(0),
                )
                .map_err(StoreError::from)?;
            if remote >= i64::from(REMOTE_MAX_MONITORS) {
                return Err(MonitorError::RemoteLimit);
            }
        }
        tx.execute(
            "INSERT INTO monitors (id, owner, kind, url, selector, query, filters, render,
               interval_secs, min_change_chars, ignore, notify_desktop, webhook, next_check_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?14)",
            params![
                id,
                owner,
                kind,
                url.as_ref().map(Url::as_str),
                spec.selector,
                spec.query,
                filters,
                serde_json::to_value(spec.render)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_owned))
                    .unwrap_or_else(|| "never".into()),
                i64::try_from(interval).unwrap_or(i64::MAX),
                i64::try_from(min_change).unwrap_or(i64::MAX),
                ignore,
                i64::from(notify),
                webhook,
                now,
            ],
        )
        .map_err(StoreError::from)?;
        tx.commit().map_err(StoreError::from)?;
        Ok(Monitor {
            id,
            kind,
            owner: owner.map(str::to_owned),
            url,
            selector: spec.selector.clone(),
            query: spec.query.clone(),
            interval_secs: interval,
            min_change_chars: min_change,
            enabled: true,
            next_check_at: now,
            last_check_at: None,
            fail_count: 0,
            last_error: None,
            muted_until: None,
            checks: 0,
            state_lost: false,
        })
    }

    /// Monitors visible to `owner`, oldest first.
    pub fn monitors(&self, owner: Owner<'_>) -> Result<Vec<Monitor>, StoreError> {
        let (mode, key) = owner.bind();
        let mut stmt = self.conn().prepare(&format!(
            "SELECT {COLS} FROM monitors m WHERE {OWNER_SQL} ORDER BY m.created_at, m.id"
        ))?;
        let rows = stmt
            .query_map(params![mode, key], monitor_row)?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter().map(finish).collect()
    }

    /// One monitor with the spec it was added with and its stored state.
    pub fn monitor(
        &self,
        id: &str,
    ) -> Result<Option<(Monitor, MonitorSpec, MonitorState)>, StoreError> {
        type Extra = (
            Option<String>,
            String,
            String,
            Option<i64>,
            Option<String>,
            Option<Vec<u8>>,
        );
        let found = self
            .conn()
            .query_row(
                &format!(
                    "SELECT {COLS}, m.filters, m.render, m.ignore, m.notify_desktop, m.webhook, m.state
                     FROM monitors m WHERE m.id = ?1"
                ),
                [id],
                |row| {
                    let base = monitor_row(row)?;
                    let extra: Extra = (
                        row.get(15)?,
                        row.get(16)?,
                        row.get(17)?,
                        row.get(18)?,
                        row.get(19)?,
                        row.get(20)?,
                    );
                    Ok((base, extra))
                },
            )
            .optional()?;
        let Some((base, (filters, render, ignore, notify, webhook, state))) = found else {
            return Ok(None);
        };
        let monitor = finish(base)?;
        let spec = MonitorSpec {
            url: monitor.url.as_ref().map(|u| u.as_str().to_owned()),
            selector: monitor.selector.clone(),
            query: monitor.query.clone(),
            filters: filters
                .as_deref()
                .map(serde_json::from_str)
                .transpose()?
                .unwrap_or_default(),
            render: serde_json::from_value(serde_json::Value::String(render))
                .unwrap_or(RenderMode::Never),
            interval_secs: Some(monitor.interval_secs),
            min_change_chars: Some(monitor.min_change_chars),
            ignore: serde_json::from_str(&ignore)?,
            notify_desktop: notify.map(|n| n != 0),
            webhook: webhook.as_deref().map(serde_json::from_str).transpose()?,
        };
        let mut monitor = monitor;
        // A state that does not decode (a damaged row, a format from the future) must not
        // stop the monitor for good: it restarts from a new baseline.
        let state = match state.as_deref().map(decode_state) {
            Some(Ok(state)) => state,
            Some(Err(_)) => {
                monitor.state_lost = true;
                MonitorState::default()
            }
            None => MonitorState::default(),
        };
        Ok(Some((monitor, spec, state)))
    }

    /// Whether `owner` may see the monitor `id`.
    pub fn monitor_visible(&self, id: &str, owner: Owner<'_>) -> Result<bool, StoreError> {
        let (mode, key) = owner.bind();
        Ok(self.conn().query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM monitors m WHERE m.id = ?3 AND {OWNER_SQL})"),
            params![mode, key, id],
            |r| r.get(0),
        )?)
    }

    pub fn remove_monitor(&mut self, id: &str, owner: Owner<'_>) -> Result<bool, StoreError> {
        let (mode, key) = owner.bind();
        let n = self.conn().execute(
            &format!(
                "DELETE FROM monitors WHERE id IN
                   (SELECT m.id FROM monitors m WHERE m.id = ?3 AND {OWNER_SQL})"
            ),
            params![mode, key, id],
        )?;
        Ok(n > 0)
    }

    /// Ids of enabled, unmuted monitors due at `now`, most overdue first, never one of a
    /// revoked key or of a key that has expired at `now`. A time further out than a monitor could have scheduled (its interval
    /// plus a mute) came from a clock that was wrong at the time: that monitor is due, not
    /// stalled.
    pub fn due_monitors(&self, now: i64, limit: usize) -> Result<Vec<String>, StoreError> {
        let mut stmt = self.conn().prepare(&format!(
            "SELECT id FROM monitors
             WHERE enabled = 1
               AND (next_check_at <= ?1 OR next_check_at > ?1 + interval_secs + ?3)
               AND (muted_until IS NULL OR muted_until <= ?1 OR muted_until > ?1 + ?3)
               AND (owner IS NULL OR owner NOT IN ({}))
             ORDER BY next_check_at, id LIMIT ?2",
            inactive_key_ids_sql("?1")
        ))?;
        let ids = stmt
            .query_map(
                params![
                    now,
                    i64::try_from(limit).unwrap_or(i64::MAX),
                    CLOCK_SLACK_SECS
                ],
                |r| r.get(0),
            )?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(ids)
    }

    pub fn has_enabled_monitor(&self) -> Result<bool, StoreError> {
        Ok(self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM monitors WHERE enabled = 1)",
            [],
            |r| r.get::<_, i64>(0),
        )? != 0)
    }

    /// Stores a check's events and its outcome in one transaction, so a crash leaves either
    /// all of it or none (never an event without the state that explains it). Returns the
    /// event ids in order, or `None` when the row no longer has the counters in `snap`:
    /// another process checked this monitor meanwhile, and its result stands.
    pub fn record_check(
        &mut self,
        id: &str,
        snap: Snapshot,
        update: CheckUpdate<'_>,
        events: &[NewEvent],
        now: i64,
    ) -> Result<Option<Vec<i64>>, StoreError> {
        // Compress before the write lock is taken.
        let blob = match &update {
            CheckUpdate::Done { state, .. } => Some(encode_state(state)?),
            CheckUpdate::Failed { .. } => None,
        };
        let mut running = self.ledgers.event_text_fresh();
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (checks, fails) = (snap.checks, snap.fail_count);
        let changed = match (&update, blob) {
            (
                CheckUpdate::Done {
                    next_check_at,
                    muted_until,
                    last_error,
                    ..
                },
                Some(blob),
            ) => tx.execute(
                "UPDATE monitors SET state = ?2, checks = checks + 1, next_check_at = ?3, last_check_at = ?4,
                   fail_count = 0, last_error = ?5, muted_until = ?6
                 WHERE id = ?1 AND checks = ?7 AND fail_count = ?8",
                params![id, blob, next_check_at, now, last_error, muted_until, checks, fails],
            )?,
            (
                CheckUpdate::Failed {
                    next_check_at,
                    fail_count,
                    last_error,
                },
                _,
            ) => tx.execute(
                "UPDATE monitors SET next_check_at = ?2, last_check_at = ?3, fail_count = ?4, last_error = ?5
                 WHERE id = ?1 AND checks = ?6 AND fail_count = ?7",
                params![id, next_check_at, now, fail_count, last_error, checks, fails],
            )?,
            (CheckUpdate::Done { .. }, None) => 0,
        };
        if changed == 0 {
            // Dropping the transaction rolls it back: the events of a lost race are not kept.
            return Ok(None);
        }
        let mut ids = Vec::with_capacity(events.len());
        let mut pruned = false;
        for e in events {
            let inserted = insert_event(&tx, running, e)?;
            running = Some(inserted.total);
            pruned |= inserted.pruned;
            ids.push(inserted.id);
        }
        tx.commit()?;
        if let Some(total) = running {
            self.ledgers.set_event_text(total);
        }
        if pruned {
            self.invalidate_aux();
        }
        Ok(Some(ids))
    }

    /// Moves the next check without recording one (paused, over the bandwidth allowance).
    pub fn defer_monitor(&mut self, id: &str, next_check_at: i64) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE monitors SET next_check_at = ?2 WHERE id = ?1",
            params![id, next_check_at],
        )?;
        Ok(())
    }

    /// Stores an event, then prunes: 500 newest per monitor, 180 days, 20 MB of text in all.
    pub fn add_event(&mut self, e: NewEvent) -> Result<i64, StoreError> {
        let running = self.ledgers.event_text_fresh();
        let tx = self
            .conn_mut()
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let inserted = insert_event(&tx, running, &e)?;
        tx.commit()?;
        self.ledgers.set_event_text(inserted.total);
        if inserted.pruned {
            self.invalidate_aux();
        }
        Ok(inserted.id)
    }

    /// Newest first; `limit` is at most 500. `monitor` narrows to one monitor.
    pub fn events(
        &self,
        monitor: Option<&str>,
        owner: Owner<'_>,
        since: Option<i64>,
        limit: usize,
    ) -> Result<Vec<MonitorEvent>, StoreError> {
        let (mode, key) = owner.bind();
        let mut stmt = self.conn().prepare(&format!(
            "SELECT e.id, e.monitor_id, e.at, e.kind, e.summary, e.added, e.removed, e.diff
             FROM monitor_events e JOIN monitors m ON m.id = e.monitor_id
             WHERE {OWNER_SQL} AND (?3 IS NULL OR e.monitor_id = ?3) AND e.at >= ?4
             ORDER BY e.at DESC, e.id DESC LIMIT ?5"
        ))?;
        let rows = stmt
            .query_map(
                params![
                    mode,
                    key,
                    monitor,
                    since.unwrap_or(i64::MIN),
                    i64::try_from(limit.min(EVENTS_PER_MONITOR as usize)).unwrap_or(500)
                ],
                event_row,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Change and error events since `since` of monitors with a webhook that were never
    /// delivered (both sent flags clear): what a process that died mid-delivery left. Oldest
    /// first. A monitor whose key is revoked or expired at `now` is skipped, swept or not.
    pub fn unsent_events(
        &self,
        since: i64,
        now: i64,
        limit: usize,
    ) -> Result<Vec<MonitorEvent>, StoreError> {
        let sql = format!(
            "SELECT e.id, e.monitor_id, e.at, e.kind, e.summary, e.added, e.removed, e.diff
             FROM monitor_events e JOIN monitors m ON m.id = e.monitor_id
             WHERE e.kind IN ('change', 'error') AND e.desktop_sent = 0 AND e.webhook_sent = 0
               AND e.at >= ?1 AND m.webhook IS NOT NULL AND m.enabled = 1
               AND (m.owner IS NULL OR m.owner NOT IN ({}))
             ORDER BY e.at, e.id LIMIT ?2",
            inactive_key_ids_sql("?3")
        );
        let mut stmt = self.conn().prepare(&sql)?;
        let rows = stmt
            .query_map(
                params![since, i64::try_from(limit).unwrap_or(i64::MAX), now],
                event_row,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn mark_event_sent(
        &mut self,
        id: i64,
        desktop: bool,
        webhook: bool,
    ) -> Result<(), StoreError> {
        self.conn().execute(
            "UPDATE monitor_events SET desktop_sent = desktop_sent | ?2, webhook_sent = webhook_sent | ?3
             WHERE id = ?1",
            params![id, i64::from(desktop), i64::from(webhook)],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filters::SearchFilters;
    use crate::scrape::RenderMode;
    use crate::store::Store;

    const NOW: i64 = 1_800_000_000;

    fn open() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("t.db")).unwrap();
        (dir, store)
    }

    fn page(url: &str) -> MonitorSpec {
        MonitorSpec {
            url: Some(url.into()),
            selector: None,
            query: None,
            filters: SearchFilters::default(),
            render: RenderMode::Never,
            interval_secs: None,
            min_change_chars: None,
            ignore: Vec::new(),
            notify_desktop: None,
            webhook: None,
        }
    }

    fn query(q: &str) -> MonitorSpec {
        MonitorSpec {
            url: None,
            query: Some(q.into()),
            ..page("https://x.test/")
        }
    }

    fn event(monitor_id: &str, at: i64, kind: EventKind, diff: Option<String>) -> NewEvent {
        NewEvent {
            monitor_id: monitor_id.into(),
            at,
            kind,
            summary: "s".into(),
            added: 1,
            removed: 0,
            diff,
        }
    }

    #[test]
    fn add_validates_spec() {
        let (_d, mut s) = open();
        let mut add = |spec: MonitorSpec| s.add_monitor(&spec, None, true, 200, NOW);
        let both = MonitorSpec {
            query: Some("q".into()),
            ..page("https://a.test/")
        };
        assert!(matches!(add(both), Err(MonitorError::BadSpec(_))));
        assert!(matches!(
            add(MonitorSpec {
                url: None,
                selector: Some("p".into()),
                ..query("q")
            }),
            Err(MonitorError::BadSpec(_))
        ));
        for secs in [60, 899, 2_592_001] {
            let spec = MonitorSpec {
                interval_secs: Some(secs),
                ..page("https://a.test/")
            };
            assert!(matches!(add(spec), Err(MonitorError::BadSpec(_))), "{secs}");
        }
        for sel in ["div[", &"a".repeat(257), ""] {
            let spec = MonitorSpec {
                selector: Some(sel.to_string()),
                ..page("https://a.test/")
            };
            assert!(
                matches!(add(spec), Err(MonitorError::BadSpec(_))),
                "{sel:?}"
            );
        }
        for url in ["ftp://a.test/", "not a url", "https://u:p@a.test/"] {
            assert!(
                matches!(add(page(url)), Err(MonitorError::BadSpec(_))),
                "{url}"
            );
        }
        assert!(matches!(add(query("  ")), Err(MonitorError::BadSpec(_))));
        let bad_min = MonitorSpec {
            min_change_chars: Some(0),
            ..page("https://a.test/")
        };
        assert!(matches!(add(bad_min), Err(MonitorError::BadSpec(_))));
        let bad_ignore = MonitorSpec {
            ignore: vec!["(".into()],
            ..page("https://a.test/")
        };
        assert!(matches!(add(bad_ignore), Err(MonitorError::BadIgnore(_))));

        let ok = MonitorSpec {
            selector: Some("#price".into()),
            ..page("https://a.test/p")
        };
        let m = add(ok).unwrap();
        assert_eq!(m.kind, MonitorKind::Page);
        assert_eq!(m.interval_secs, 3_600);
        assert_eq!(m.min_change_chars, 20);
        assert_eq!(m.next_check_at, NOW);
        assert!(m.enabled && m.owner.is_none());
        let q = add(query("rust news")).unwrap();
        assert_eq!(q.kind, MonitorKind::Search);
        assert_eq!(q.query.as_deref(), Some("rust news"));
    }

    #[test]
    fn cap_counts_per_data_dir() {
        let (_d, mut s) = open();
        s.add_monitor(&page("https://a.test/1"), None, true, 2, NOW)
            .unwrap();
        s.add_monitor(&page("https://a.test/2"), Some("k"), true, 2, NOW)
            .unwrap();
        let err = s.add_monitor(&page("https://a.test/3"), None, true, 2, NOW);
        assert!(matches!(err, Err(MonitorError::TooMany(2))));
    }

    #[test]
    fn state_round_trips_compressed() {
        let (_d, mut s) = open();
        let spec = MonitorSpec {
            ignore: vec!["^Price".into()],
            interval_secs: Some(900),
            min_change_chars: Some(5),
            notify_desktop: Some(false),
            ..page("https://a.test/")
        };
        let m = s.add_monitor(&spec, None, true, 10, NOW).unwrap();
        let (_, spec_back, state0) = s.monitor(&m.id).unwrap().unwrap();
        assert_eq!(spec_back.ignore, vec!["^Price".to_string()]);
        assert_eq!(spec_back.interval_secs, Some(900));
        assert_eq!(spec_back.notify_desktop, Some(false));
        assert!(state0.text.is_empty() && state0.checks == 0);

        let mut state = MonitorState::default();
        let lines: Vec<String> = (0..2_000)
            .map(|i| format!("line number {i} same"))
            .collect();
        crate::monitor::normalize::advance(&mut state, lines.clone());
        s.record_check(
            &m.id,
            Snapshot {
                checks: 0,
                fail_count: 0,
            },
            CheckUpdate::Done {
                state: &state,
                next_check_at: NOW + 900,
                muted_until: None,
                last_error: None,
            },
            &[],
            NOW,
        )
        .unwrap();
        let blob: Vec<u8> = s
            .conn()
            .query_row("SELECT state FROM monitors WHERE id = ?1", [&m.id], |r| {
                r.get(0)
            })
            .unwrap();
        let raw = serde_json::to_vec(&state).unwrap().len();
        assert!(blob.len() * 2 < raw, "stored {} of {raw} bytes", blob.len());
        let (mon, _, back) = s.monitor(&m.id).unwrap().unwrap();
        assert_eq!(back.text, lines);
        assert_eq!(back.checks, 1);
        assert_eq!(back.versions.len(), 1);
        assert_eq!(
            (mon.checks, mon.next_check_at, mon.last_check_at),
            (1, NOW + 900, Some(NOW))
        );
    }

    #[test]
    fn due_skips_muted_and_disabled() {
        let (_d, mut s) = open();
        let a = s
            .add_monitor(&page("https://a.test/a"), None, true, 10, NOW)
            .unwrap();
        let b = s
            .add_monitor(&page("https://a.test/b"), None, true, 10, NOW + 10)
            .unwrap();
        let c = s
            .add_monitor(&page("https://a.test/c"), None, true, 10, NOW)
            .unwrap();
        let d = s
            .add_monitor(&page("https://a.test/d"), None, true, 10, NOW)
            .unwrap();
        let st = MonitorState::default();
        s.record_check(
            &c.id,
            Snapshot {
                checks: 0,
                fail_count: 0,
            },
            CheckUpdate::Done {
                state: &st,
                next_check_at: NOW,
                muted_until: Some(NOW + 500),
                last_error: None,
            },
            &[],
            NOW,
        )
        .unwrap();
        s.conn()
            .execute("UPDATE monitors SET enabled = 0 WHERE id = ?1", [&d.id])
            .unwrap();
        assert_eq!(s.due_monitors(NOW, 10).unwrap(), vec![a.id.clone()]);
        assert_eq!(
            s.due_monitors(NOW + 10, 10).unwrap(),
            vec![a.id.clone(), b.id.clone()]
        );
        // The mute ends: c is due again.
        let due = s.due_monitors(NOW + 500, 10).unwrap();
        assert!(due.contains(&c.id) && !due.contains(&d.id));
        assert_eq!(s.due_monitors(NOW + 500, 1).unwrap().len(), 1);
        assert!(s.has_enabled_monitor().unwrap());
    }

    #[test]
    fn events_pruned_to_500() {
        let (_d, mut s) = open();
        let m = s
            .add_monitor(&page("https://a.test/"), None, true, 10, NOW)
            .unwrap();
        for i in 0..510 {
            s.add_event(event(&m.id, NOW + i, EventKind::Change, None))
                .unwrap();
        }
        let all = s.events(Some(&m.id), Owner::All, None, 500).unwrap();
        assert_eq!(all.len(), 500);
        assert_eq!(all[0].at, NOW + 509);
        assert_eq!(all[499].at, NOW + 10);
        let n: i64 = s
            .conn()
            .query_row("SELECT count(*) FROM monitor_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 500);
        assert_eq!(
            s.events(Some(&m.id), Owner::All, Some(NOW + 505), 500)
                .unwrap()
                .len(),
            5
        );
    }

    #[test]
    fn an_event_stamped_before_the_newest_ones_is_not_pruned_on_insert() {
        // The wall clock stepped back: the newest 500 are the last inserted, not the latest `at`.
        let (_d, mut s) = open();
        let m = s
            .add_monitor(&page("https://a.test/"), None, true, 10, NOW)
            .unwrap();
        for i in 0..500 {
            s.add_event(event(&m.id, NOW + 1_000 + i, EventKind::Change, None))
                .unwrap();
        }
        let id = s
            .add_event(event(&m.id, NOW, EventKind::Change, None))
            .unwrap();
        let kept: i64 = s
            .conn()
            .query_row(
                "SELECT count(*) FROM monitor_events WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            kept, 1,
            "the event just recorded must survive its own pruning"
        );
    }

    #[test]
    fn events_older_than_180_days_dropped() {
        let (_d, mut s) = open();
        let m = s
            .add_monitor(&page("https://a.test/"), None, true, 10, NOW)
            .unwrap();
        s.add_event(event(&m.id, NOW, EventKind::Baseline, None))
            .unwrap();
        let later = NOW + 181 * 86_400;
        s.add_event(event(&m.id, later, EventKind::Change, None))
            .unwrap();
        let left = s.events(Some(&m.id), Owner::All, None, 10).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].kind, EventKind::Change);
    }

    #[test]
    fn event_text_capped_at_20_mb_oldest_first() {
        let (_d, mut s) = open();
        let ids: Vec<String> = (0..3)
            .map(|i| {
                s.add_monitor(&page(&format!("https://a.test/{i}")), None, true, 10, NOW)
                    .unwrap()
                    .id
            })
            .collect();
        let diff = "x".repeat(16_384);
        let mut at = NOW;
        for round in 0..440 {
            for id in &ids {
                at += 1;
                s.add_event(event(id, at, EventKind::Change, Some(diff.clone())))
                    .unwrap();
            }
            let _ = round;
        }
        let bytes: i64 = s
            .conn()
            .query_row(
                "SELECT sum(length(CAST(summary AS BLOB)) + coalesce(length(CAST(diff AS BLOB)), 0))
                 FROM monitor_events",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(bytes <= 20_000_000, "{bytes}");
        assert!(bytes > 19_000_000, "{bytes}");
        let newest = s.events(None, Owner::All, None, 1).unwrap();
        assert_eq!(newest[0].at, at);
        let oldest: i64 = s
            .conn()
            .query_row("SELECT min(at) FROM monitor_events", [], |r| r.get(0))
            .unwrap();
        assert!(oldest > NOW + 100, "oldest events went first");
    }

    #[test]
    fn owner_filter() {
        let (_d, mut s) = open();
        let a = s
            .add_monitor(&page("https://a.test/1"), Some("a"), true, 10, NOW)
            .unwrap();
        let b = s
            .add_monitor(&page("https://a.test/2"), Some("b"), true, 10, NOW)
            .unwrap();
        let l = s
            .add_monitor(&page("https://a.test/3"), None, true, 10, NOW)
            .unwrap();
        let ids = |v: Vec<Monitor>| {
            let mut ids: Vec<String> = v.into_iter().map(|m| m.id).collect();
            ids.sort();
            ids
        };
        assert_eq!(
            ids(s.monitors(Owner::Key("a")).unwrap()),
            vec![a.id.clone()]
        );
        assert_eq!(ids(s.monitors(Owner::Local).unwrap()), vec![l.id.clone()]);
        let mut all = vec![a.id.clone(), b.id.clone(), l.id.clone()];
        all.sort();
        assert_eq!(ids(s.monitors(Owner::All).unwrap()), all);
        for m in [&a, &b, &l] {
            s.add_event(event(&m.id, NOW, EventKind::Baseline, None))
                .unwrap();
        }
        assert_eq!(s.events(None, Owner::Key("b"), None, 10).unwrap().len(), 1);
        assert_eq!(s.events(None, Owner::All, None, 10).unwrap().len(), 3);
        assert_eq!(
            s.events(Some(&a.id), Owner::Key("b"), None, 10)
                .unwrap()
                .len(),
            0
        );
        assert!(!s.remove_monitor(&a.id, Owner::Key("b")).unwrap());
        assert!(!s.remove_monitor(&a.id, Owner::Local).unwrap());
        assert!(s.remove_monitor(&a.id, Owner::Key("a")).unwrap());
        assert!(s.remove_monitor(&l.id, Owner::Local).unwrap());
        assert!(s.monitor(&a.id).unwrap().is_none());
        let n: i64 = s
            .conn()
            .query_row("SELECT count(*) FROM monitor_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1, "events of removed monitors cascade");
    }

    #[test]
    fn enums_deserialize() {
        let k: MonitorKind = serde_json::from_str("\"search\"").unwrap();
        assert_eq!(k, MonitorKind::Search);
        let e: EventKind = serde_json::from_str("\"flapping\"").unwrap();
        assert_eq!(e, EventKind::Flapping);
        assert!(serde_json::from_str::<EventKind>("\"nope\"").is_err());
        let spec: MonitorSpec =
            serde_json::from_str(r#"{"url":"https://a.test/","interval_secs":900}"#).unwrap();
        assert_eq!(spec.render, RenderMode::Never);
    }

    #[test]
    fn owned_monitors_never_notify_the_desktop() {
        let (_d, mut s) = open();
        let spec = MonitorSpec {
            notify_desktop: Some(true),
            ..page("https://a.test/")
        };
        let owned = s.add_monitor(&spec, Some("key1"), true, 10, NOW).unwrap();
        let local = s.add_monitor(&spec, None, true, 10, NOW).unwrap();
        let flag = |s: &Store, id: &str| s.monitor(id).unwrap().unwrap().1.notify_desktop;
        assert_eq!(flag(&s, &owned.id), Some(false));
        assert_eq!(flag(&s, &local.id), Some(true));
        let unset = MonitorSpec {
            notify_desktop: None,
            ..page("https://a.test/2")
        };
        let m = s.add_monitor(&unset, Some("key1"), true, 10, NOW).unwrap();
        assert_eq!(flag(&s, &m.id), Some(false));
    }

    #[test]
    fn a_check_and_its_events_commit_together() {
        let (_d, mut s) = open();
        let m = s
            .add_monitor(&page("https://a.test/"), None, true, 10, NOW)
            .unwrap();
        let mut state = MonitorState::default();
        crate::monitor::normalize::advance(&mut state, vec!["a line".into()]);
        let update = CheckUpdate::Done {
            state: &state,
            next_check_at: NOW + 900,
            muted_until: None,
            last_error: None,
        };
        // The second event names a monitor that does not exist: the foreign key fails, and
        // neither the first event nor the check may remain.
        let events = [
            event(&m.id, NOW, EventKind::Baseline, None),
            event("ghost", NOW, EventKind::Change, None),
        ];
        let snap = Snapshot {
            checks: 0,
            fail_count: 0,
        };
        assert!(s.record_check(&m.id, snap, update, &events, NOW).is_err());
        assert!(s.events(None, Owner::All, None, 10).unwrap().is_empty());
        let (mon, _, back) = s.monitor(&m.id).unwrap().unwrap();
        assert_eq!((mon.checks, mon.last_check_at), (0, None));
        assert!(back.text.is_empty());

        let update = CheckUpdate::Done {
            state: &state,
            next_check_at: NOW + 900,
            muted_until: None,
            last_error: None,
        };
        let ids = s
            .record_check(&m.id, snap, update, &events[..1], NOW)
            .unwrap();
        assert_eq!(ids.unwrap().len(), 1);
        let failed = CheckUpdate::Failed {
            next_check_at: NOW + 3_600,
            fail_count: 1,
            last_error: "boom",
        };
        let snap = Snapshot {
            checks: 1,
            fail_count: 0,
        };
        let stored = s.record_check(&m.id, snap, failed, &[], NOW + 1).unwrap();
        assert_eq!(stored, Some(Vec::new()));
        let (mon, _, back) = s.monitor(&m.id).unwrap().unwrap();
        assert_eq!(
            (mon.checks, mon.fail_count, mon.last_error.as_deref()),
            (1, 1, Some("boom"))
        );
        assert_eq!(
            back.text,
            vec!["a line".to_string()],
            "a failure keeps the state"
        );
    }

    #[test]
    fn a_clock_jump_cannot_stall_a_monitor() {
        let (_d, mut s) = open();
        let m = s
            .add_monitor(&page("https://a.test/"), None, true, 10, NOW)
            .unwrap();
        let state = MonitorState::default();
        let done = |next: i64, muted: Option<i64>| CheckUpdate::Done {
            state: &state,
            next_check_at: next,
            muted_until: muted,
            last_error: None,
        };
        let snap = Snapshot {
            checks: 0,
            fail_count: 0,
        };
        // Scheduled by a clock that was far ahead (a bad RTC, a VM resume): ten years out.
        let ten_years = NOW + 10 * 365 * 86_400;
        s.record_check(&m.id, snap, done(ten_years, None), &[], NOW)
            .unwrap();
        assert_eq!(s.due_monitors(NOW, 10).unwrap(), vec![m.id.clone()]);
        // A normal future time is not due, and a real mute still holds.
        let snap = Snapshot {
            checks: 1,
            fail_count: 0,
        };
        s.record_check(&m.id, snap, done(NOW + 900, None), &[], NOW)
            .unwrap();
        assert!(s.due_monitors(NOW, 10).unwrap().is_empty());
        let snap = Snapshot {
            checks: 2,
            fail_count: 0,
        };
        s.record_check(&m.id, snap, done(NOW, Some(NOW + 86_400)), &[], NOW)
            .unwrap();
        assert!(s.due_monitors(NOW + 100, 10).unwrap().is_empty());
        // A mute from the same bad clock does not hold either.
        let snap = Snapshot {
            checks: 3,
            fail_count: 0,
        };
        s.record_check(&m.id, snap, done(NOW, Some(ten_years)), &[], NOW)
            .unwrap();
        assert_eq!(s.due_monitors(NOW + 100, 10).unwrap().len(), 1);
    }

    #[test]
    fn a_stale_snapshot_commits_nothing() {
        let (_d, mut s) = open();
        let m = s
            .add_monitor(&page("https://a.test/"), None, true, 10, NOW)
            .unwrap();
        let state = MonitorState::default();
        let done = || CheckUpdate::Done {
            state: &state,
            next_check_at: NOW + 900,
            muted_until: None,
            last_error: None,
        };
        let snap = Snapshot {
            checks: 0,
            fail_count: 0,
        };
        let first = s.record_check(
            &m.id,
            snap,
            done(),
            &[event(&m.id, NOW, EventKind::Baseline, None)],
            NOW,
        );
        assert_eq!(first.unwrap().map(|ids| ids.len()), Some(1));
        // A second check that read the row before the first one committed.
        let late = s.record_check(
            &m.id,
            snap,
            done(),
            &[event(&m.id, NOW, EventKind::Change, None)],
            NOW,
        );
        assert_eq!(late.unwrap(), None);
        assert_eq!(s.events(None, Owner::All, None, 10).unwrap().len(), 1);
        let failed = CheckUpdate::Failed {
            next_check_at: NOW,
            fail_count: 1,
            last_error: "x",
        };
        assert_eq!(s.record_check(&m.id, snap, failed, &[], NOW).unwrap(), None);
    }

    #[test]
    fn corrupt_state_loads_as_a_fresh_state_and_says_so() {
        let (_d, mut s) = open();
        let m = s
            .add_monitor(&page("https://a.test/"), None, true, 10, NOW)
            .unwrap();
        s.conn()
            .execute(
                "UPDATE monitors SET state = x'deadbeef' WHERE id = ?1",
                [&m.id],
            )
            .unwrap();
        let (mon, _, state) = s.monitor(&m.id).unwrap().unwrap();
        assert!(mon.state_lost);
        assert!(state.text.is_empty() && state.checks == 0);
        let second = s
            .add_monitor(&page("https://a.test/2"), None, true, 10, NOW)
            .unwrap();
        let (fresh, _, _) = s.monitor(&second.id).unwrap().unwrap();
        assert!(!fresh.state_lost, "no state yet is not a lost state");
    }

    #[test]
    fn event_text_total_stays_in_step_with_the_table() {
        let (_d, mut s) = open();
        let m = s
            .add_monitor(&page("https://a.test/"), None, true, 10, NOW)
            .unwrap();
        for i in 0..520 {
            let diff = Some("d".repeat(100 + (i % 7) as usize));
            s.add_event(event(&m.id, NOW + i, EventKind::Change, diff))
                .unwrap();
        }
        // 500 kept per monitor, so the pruned bytes were taken off the running total.
        let exact = event_text_bytes(s.conn()).unwrap();
        assert_eq!(s.ledgers.peek_event_text(), Some(exact));
        // A newly opened store starts from the table.
        let path = s.db_path().unwrap();
        let again = Store::open(&path).unwrap();
        assert_eq!(again.ledgers.peek_event_text(), None);
        drop(again);
    }

    #[test]
    fn events_are_indexed_by_time() {
        let (_d, s) = open();
        let n: i64 = s
            .conn()
            .query_row(
                "SELECT count(*) FROM pragma_index_list('monitor_events') WHERE name = 'monitor_events_by_time'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn aux_bytes_leave_the_storage_budget() {
        let (_d, mut s) = open();
        let m = s
            .add_monitor(&page("https://a.test/"), None, true, 10, NOW)
            .unwrap();
        let before = crate::store::aux_bytes(s.conn()).unwrap();
        let diff = "y".repeat(16_384);
        for i in 0..100 {
            s.add_event(event(&m.id, NOW + i, EventKind::Change, Some(diff.clone())))
                .unwrap();
        }
        s.conn()
            .execute(
                "INSERT INTO audit_log (at, key_id, peer, method, route, status)
                 VALUES (1, 'k', '127.0.0.1', 'GET', '/api/v1/x', 200)",
                [],
            )
            .unwrap();
        s.conn()
            .execute(
                "INSERT INTO api_keys (id, name, key_hash, scopes, created_at)
                 VALUES ('k1', 'laptop', x'0102', 'search', 1)",
                [],
            )
            .unwrap();
        let aux = crate::store::aux_bytes(s.conn()).unwrap();
        assert!(aux >= before + 100 * 16_384, "{aux} vs {before}");
        let db = crate::store::db_bytes(s.conn()).unwrap();
        let jobs = crate::store::job_bytes(s.conn()).unwrap();
        assert_eq!(
            crate::store::index_bytes(s.conn()).unwrap(),
            db - jobs - aux.min(db - jobs)
        );
        let status = s.status(1_000).unwrap();
        assert_eq!(status.aux_bytes, aux);
        assert_eq!(
            status.index_bytes(),
            crate::store::index_bytes(s.conn()).unwrap()
        );
        assert!(status.index_bytes() < status.db_bytes);
    }
}
