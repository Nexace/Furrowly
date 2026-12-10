//! Audit log for the team listener: who called what, never request bodies or query text.

use std::net::IpAddr;

use rusqlite::params;
use serde::Serialize;

use crate::store::{Store, StoreError};

/// Most rows one `audit_since` call returns.
pub const AUDIT_LIMIT: usize = 1000;
/// Text fields are cut to this many bytes, so a hostile tool name or host cannot bloat rows.
const MAX_FIELD_BYTES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AuditEntry {
    pub at: i64,
    pub key_id: Option<String>,
    pub peer: IpAddr,
    pub method: String,
    /// The matched route template, never the raw path or query string.
    pub route: String,
    pub tool: Option<String>,
    pub target_host: Option<String>,
    pub status: u16,
}

fn cap(text: &str) -> &str {
    if text.len() <= MAX_FIELD_BYTES {
        return text;
    }
    let mut end = MAX_FIELD_BYTES;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

fn row_to_entry(row: &rusqlite::Row<'_>) -> rusqlite::Result<AuditEntry> {
    let peer: String = row.get(2)?;
    let peer = peer.parse::<IpAddr>().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(2, rusqlite::types::Type::Text, e.into())
    })?;
    Ok(AuditEntry {
        at: row.get(0)?,
        key_id: row.get(1)?,
        peer,
        method: row.get(3)?,
        route: row.get(4)?,
        tool: row.get(5)?,
        target_host: row.get(6)?,
        status: row.get(7)?,
    })
}

impl Store {
    pub fn audit(&mut self, e: &AuditEntry) -> Result<(), StoreError> {
        self.conn().execute(
            "INSERT INTO audit_log (at, key_id, peer, method, route, tool, target_host, status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                e.at,
                e.key_id.as_deref().map(cap),
                e.peer.to_string(),
                cap(&e.method),
                cap(&e.route),
                e.tool.as_deref().map(cap),
                e.target_host.as_deref().map(cap),
                e.status,
            ],
        )?;
        Ok(())
    }

    /// Entries at or after `since`, oldest first, at most `limit` (capped at [`AUDIT_LIMIT`]).
    pub fn audit_since(&self, since: i64, limit: usize) -> Result<Vec<AuditEntry>, StoreError> {
        let limit = i64::try_from(limit.min(AUDIT_LIMIT)).unwrap_or(0);
        let mut stmt = self.conn().prepare(
            "SELECT at, key_id, peer, method, route, tool, target_host, status FROM audit_log
             WHERE at >= ?1 ORDER BY at, id LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![since, limit], row_to_entry)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// The newest entries (at most `limit`, capped at [`AUDIT_LIMIT`]) at or after `since`,
    /// oldest first.
    pub fn audit_latest(&self, since: i64, limit: usize) -> Result<Vec<AuditEntry>, StoreError> {
        let limit = i64::try_from(limit.min(AUDIT_LIMIT)).unwrap_or(0);
        let mut stmt = self.conn().prepare(
            "SELECT at, key_id, peer, method, route, tool, target_host, status FROM
               (SELECT * FROM audit_log WHERE at >= ?1 ORDER BY at DESC, id DESC LIMIT ?2)
             ORDER BY at, id",
        )?;
        let rows = stmt.query_map(params![since, limit], row_to_entry)?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// When the log holds more than `over` entries, deletes all but the newest `keep`.
    /// Returns how many were deleted.
    pub fn cap_audit(&mut self, over: u64, keep: u64) -> Result<u64, StoreError> {
        let count: i64 = self
            .conn()
            .query_row("SELECT count(*) FROM audit_log", [], |r| r.get(0))?;
        if u64::try_from(count).unwrap_or(0) <= over || keep == 0 {
            return Ok(0);
        }
        let deleted = self.conn().execute(
            "DELETE FROM audit_log WHERE id <
               (SELECT id FROM audit_log ORDER BY id DESC LIMIT 1 OFFSET ?1)",
            [i64::try_from(keep - 1).unwrap_or(i64::MAX)],
        )?;
        Ok(deleted as u64)
    }

    /// Deletes entries older than `before`; returns how many.
    pub fn prune_audit(&mut self, before: i64) -> Result<u64, StoreError> {
        let deleted = self
            .conn()
            .execute("DELETE FROM audit_log WHERE at < ?1", [before])?;
        Ok(deleted as u64)
    }
}
