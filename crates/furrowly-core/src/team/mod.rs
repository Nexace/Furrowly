//! Team mode: API keys, scopes, which tools a remote caller may use, and the audit log.

mod audit;
mod keys;

// Imported for `str_enum!`, which expands to `FromStr`, `ToSql` and `FromSql` impls.
use std::str::FromStr;

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use serde::{Deserialize, Serialize};

use crate::config::TeamConfig;
use crate::engine::{Engine, EngineError};
use crate::monitor::store::Owner;
use crate::scrape::ScrapeOptions;
use crate::store::{ParseEnumError, str_enum};

pub use audit::{AUDIT_LIMIT, AuditEntry};
pub use keys::{ApiKeyInfo, NewKey};

/// Queued or running jobs one key may hold at once.
pub const KEY_MAX_ACTIVE_JOBS: u32 = 5;
/// Monitors one key may hold at once.
pub const KEY_MAX_MONITORS: u32 = 50;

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
    /// monitor entry point goes through this, `may_see` or `monitor_owner`.
    pub fn only_owner(&self) -> Option<&str> {
        self.owner().filter(|_| !self.sees_all())
    }

    /// Whether a row of `owner` (`None` = local) is this caller's to see or change.
    pub fn may_see(&self, owner: Option<&str>) -> bool {
        self.only_owner().is_none_or(|key| owner == Some(key))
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
    ) -> Result<NewKey, EngineError> {
        let now = self.clock.now();
        self.with_store(move |s| s.create_api_key(&name, scope, rate_per_min, now))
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

    pub async fn revoke_api_key(&self, id: String) -> Result<bool, EngineError> {
        let now = self.clock.now();
        self.with_store(move |s| s.revoke_api_key(&id, now)).await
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
    pub async fn prune_audit(&self, max_age_secs: i64) -> Result<u64, EngineError> {
        let before = self.clock.now().saturating_sub(max_age_secs);
        self.with_store(move |s| s.prune_audit(before)).await
    }
}

/// Clears `index` on scrape options when the caller may not write to the shared index
/// (the Firecrawl scrape routes on the team listener).
pub fn restrict_scrape(caller: &Caller, opts: &mut ScrapeOptions) {
    opts.index &= caller.may_index();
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
        "web_search" | "search_local_index" | "search_passages" | "search_docs" | "map_site"
        | "find_similar" | "page_changes" | "related_pages" | "research" | "index_status"
        | "index_inspect" | "monitor_list" | "monitor_log" | "dataset_get" => Some(Scope::Search),
        // Search scope runs these with `index: false` forced (`call_tool_as`).
        "fetch_page" | "extract" => Some(Scope::Search),
        "index_url" | "index_docs" | "monitor_add" | "monitor_remove" | "monitor_check"
        | "dataset_start" | "dataset_cancel" => Some(Scope::Index),
        "browser_open" | "browser_snapshot" | "browser_click" | "browser_type"
        | "browser_select" | "browser_scroll" | "browser_press" | "browser_wait"
        | "browser_navigate" | "browser_screenshot" | "browser_read" | "browser_close" => None,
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
        for owner in [None, Some("a"), Some("b")] {
            assert!(Caller::local().may_see(owner) && admin.may_see(owner));
        }
        assert!(a.may_see(Some("a")));
        assert!(
            !a.may_see(Some("b")) && !a.may_see(None),
            "not another key's, not local's"
        );
        assert_eq!(a.monitor_owner(), Owner::Key("a"));
        assert_eq!(admin.monitor_owner(), Owner::All);
        assert_eq!(Caller::local().monitor_owner(), Owner::All);
    }
}
