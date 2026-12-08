//! Team mode: API keys, scopes, which tools a remote caller may use, and the audit log.

mod audit;
mod keys;

// Imported for `str_enum!`, which expands to `FromStr`, `ToSql` and `FromSql` impls.
use std::str::FromStr;

use rusqlite::types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, ValueRef};
use serde::{Deserialize, Serialize};

use crate::scrape::ScrapeOptions;
use crate::store::{ParseEnumError, str_enum};

pub use audit::{AUDIT_LIMIT, AuditEntry};
pub use keys::{ApiKeyInfo, NewKey};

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

    /// May add pages to the shared index.
    pub fn may_index(&self) -> bool {
        self.scope >= Scope::Index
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
