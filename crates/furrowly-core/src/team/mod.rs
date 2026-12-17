//! Team mode: API keys, scopes, which tools a remote caller may use, and the audit log.

mod audit;
pub(crate) mod keys;

// Imported for `str_enum!`, which expands to `FromStr`, `ToSql` and `FromSql` impls.
use std::str::FromStr;

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use serde::{Deserialize, Serialize};

use crate::config::TeamConfig;
use crate::engine::{Engine, EngineError};
use crate::monitor::store::Owner;
use crate::scrape::{RenderMode, ScrapeOptions};
use crate::store::{ParseEnumError, str_enum};

pub use audit::{AUDIT_LIMIT, AuditEntry};
pub use keys::{ApiKeyInfo, CarriedKeys, NewKey, PriorKey, carry_needed};

/// Queued or running jobs one key may hold at once.
pub const KEY_MAX_ACTIVE_JOBS: u32 = 5;
/// Queued or running jobs all keys may hold together, so remote callers cannot take every
/// slot of the data dir's `MAX_ACTIVE_JOBS` (20) from the local user.
pub const REMOTE_MAX_ACTIVE_JOBS: u32 = 15;
/// Monitors one key may hold at once.
pub const KEY_MAX_MONITORS: u32 = 50;
/// Monitors of all team keys together (the rest of `monitors.max_monitors` stays local).
pub const REMOTE_MAX_MONITORS: u32 = 150;

str_enum! {
    /// What a team key may do. Ordered: `Admin` implies `Index` implies `Search`.
    #[derive(PartialOrd, Ord, Deserialize)]
    Scope {
        Search => "search",
        Index => "index",
        Admin => "admin",
    }
}

/// Who is calling a tool: the local user (no key) or a team key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Caller {
    pub key_id: Option<String>,
    pub scope: Scope,
    /// Arrived on the team listener.
    pub remote: bool,
}

impl Caller {
    /// The local user: no key, every scope, not remote.
    pub fn local() -> Caller {
        Caller {
            key_id: None,
            scope: Scope::Admin,
            remote: false,
        }
    }

    /// The owner recorded on jobs, datasets and monitors this caller creates.
    pub fn owner(&self) -> Option<&str> {
        self.key_id.as_deref()
    }

    /// Sees and changes every owner's jobs, datasets and monitors.
    pub fn sees_all(&self) -> bool {
        self.key_id.is_none() || self.scope == Scope::Admin
    }

    /// The key whose jobs, datasets and monitors are all this caller may touch; `None` when it
    /// may touch every owner's. The one place that decides ownership: every job, dataset and
    /// monitor entry point goes through this or `monitor_owner`.
    pub fn only_owner(&self) -> Option<&str> {
        self.owner().filter(|_| !self.sees_all())
    }

    /// The monitor scope of this caller.
    pub fn monitor_owner(&self) -> Owner<'_> {
        self.only_owner().map_or(Owner::All, Owner::Key)
    }

    /// May add pages to the shared index.
    pub fn may_index(&self) -> bool {
        self.scope >= Scope::Index
    }
}

/// The key and audit store through the engine (blocking work off the async threads).
impl Engine {
    pub fn team_config(&self) -> &TeamConfig {
        &self.config.team
    }

    pub async fn create_api_key(
        &self,
        name: String,
        scope: Scope,
        rate_per_min: Option<u32>,
        expires_at: Option<i64>,
    ) -> Result<NewKey, EngineError> {
        let now = self.clock.now();
        self.with_store(move |s| s.create_api_key(&name, scope, rate_per_min, expires_at, now))
            .await
    }

    pub async fn verify_api_key(
        &self,
        presented: String,
    ) -> Result<Option<ApiKeyInfo>, EngineError> {
        let now = self.clock.now();
        self.with_store(move |s| s.verify_api_key(&presented, now))
            .await
    }

    pub async fn list_api_keys(&self) -> Result<Vec<ApiKeyInfo>, EngineError> {
        self.with_store(|s| s.list_api_keys()).await
    }

    /// Keys that can authenticate now: neither revoked nor expired.
    pub async fn live_api_key_count(&self) -> Result<u64, EngineError> {
        let now = self.clock.now();
        let keys = self.list_api_keys().await?;
        Ok(keys.iter().filter(|k| k.is_live(now)).count() as u64)
    }

    pub async fn revoke_api_key(&self, id: String) -> Result<bool, EngineError> {
        let (now, keep) = (self.clock.now(), self.retention_secs());
        self.with_store(move |s| s.revoke_api_key(&id, now, keep))
            .await
    }

    /// Tears down the monitors and jobs of keys that have expired (as a revoke does). The
    /// runners call it on every pass; it is cheap when there is nothing to do.
    pub async fn expire_api_keys(&self) -> Result<u32, EngineError> {
        let (now, keep) = (self.clock.now(), self.retention_secs());
        self.with_store(move |s| s.expire_api_keys(now, keep)).await
    }

    /// Writes `entry` with `at` set to now.
    pub async fn audit(&self, mut entry: AuditEntry) -> Result<(), EngineError> {
        entry.at = self.clock.now();
        self.with_store(move |s| s.audit(&entry)).await
    }

    pub async fn audit_since(
        &self,
        since: i64,
        limit: usize,
    ) -> Result<Vec<AuditEntry>, EngineError> {
        self.with_store(move |s| s.audit_since(since, limit)).await
    }

    /// Deletes audit entries older than `max_age_secs`.
    /// The newest audit entries at or after `since`, oldest first.
    pub async fn audit_latest(
        &self,
        since: i64,
        limit: usize,
    ) -> Result<Vec<AuditEntry>, EngineError> {
        self.with_store(move |s| s.audit_latest(since, limit)).await
    }

    /// Keeps the newest `keep` audit entries once there are more than `over`.
    pub async fn cap_audit(&self, over: u64, keep: u64) -> Result<u64, EngineError> {
        self.with_store(move |s| s.cap_audit(over, keep)).await
    }

    pub async fn prune_audit(&self, max_age_secs: i64) -> Result<u64, EngineError> {
        let before = self.clock.now().saturating_sub(max_age_secs);
        self.with_store(move |s| s.prune_audit(before)).await
    }
}

/// The answer to a remote caller that asks for the browser: the same text whatever profile
/// it names, so it learns nothing about which profiles exist.
pub const REMOTE_BROWSER_REFUSED: &str =
    "profile, actions and screenshots are not available on the team listener";

/// Scrape options for `caller`. Below `index` scope nothing is stored. A remote caller never
/// reaches the shared browser: render is `never`, a wait is dropped, and a profile, actions
/// or a screenshot are refused with [`REMOTE_BROWSER_REFUSED`].
pub fn restrict_scrape(caller: &Caller, opts: &mut ScrapeOptions) -> Result<(), &'static str> {
    opts.index &= caller.may_index();
    if caller.remote {
        if opts.profile.is_some() || !opts.actions.is_empty() || opts.formats.screenshot.is_some() {
            return Err(REMOTE_BROWSER_REFUSED);
        }
        opts.render = RenderMode::Never;
        opts.wait_for = None;
    }
    Ok(())
}

/// `render` for `caller`: `never` for a remote caller, whatever it asked.
pub fn restrict_render(caller: &Caller, render: RenderMode) -> RenderMode {
    if caller.remote {
        RenderMode::Never
    } else {
        render
    }
}

/// The scope a remote caller needs for `tool`; `None` means never callable remotely
/// (including names this table does not know).
pub fn tool_scope(tool: &str) -> Option<Scope> {
    tool_decision(tool).flatten()
}

/// `Some(decision)` for every tool name this table decides, `None` for an unknown name,
/// so a test can tell "never remote" from "forgot to decide". Every tool is listed by
/// name; the last arm only catches names that are not tools.
pub fn tool_decision(tool: &str) -> Option<Option<Scope>> {
    Some(match tool {
        "web_search" | "search_local_index" | "search_passages" | "get_passage" | "search_docs"
        | "map_site" | "find_similar" | "page_changes" | "related_pages" | "research"
        | "index_status" | "index_inspect" | "monitor_list" | "monitor_log" | "dataset_get" => {
            Some(Scope::Search)
        }
        // Search scope runs these with `index: false` forced (`call_tool_as`).
        "fetch_page" | "extract" => Some(Scope::Search),
        "index_url" | "index_docs" | "monitor_add" | "monitor_remove" | "monitor_check"
        | "dataset_start" | "dataset_cancel" => Some(Scope::Index),
        "browser_open" | "browser_snapshot" | "browser_click" | "browser_type"
        | "browser_select" | "browser_scroll" | "browser_press" | "browser_wait"
        | "browser_navigate" | "browser_screenshot" | "browser_read" | "browser_close" => None,
        // The operator's private browsing configuration; no remote workflow needs it.
        "excluded_domains" => None,
        _not_a_tool => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(id: &str, scope: Scope) -> Caller {
        Caller {
            key_id: Some(id.to_owned()),
            scope,
            remote: true,
        }
    }

    #[test]
    fn who_sees_which_owner() {
        let (a, admin) = (key("a", Scope::Index), key("b", Scope::Admin));
        assert_eq!(a.only_owner(), Some("a"));
        assert_eq!(
            (admin.only_owner(), Caller::local().only_owner()),
            (None, None)
        );
        assert_eq!(a.monitor_owner(), Owner::Key("a"));
        assert_eq!(admin.monitor_owner(), Owner::All);
        assert_eq!(Caller::local().monitor_owner(), Owner::All);
    }
}
