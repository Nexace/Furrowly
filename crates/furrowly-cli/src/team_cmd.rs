//! `furrowly team`: keys for the team listener, its audit log and a configuration summary.
//! These commands read and write the key store directly; the listener itself runs in the core
//! (`furrowly serve` or `furrowly api`). A key is printed once by `key add`, and nowhere else.

use anyhow::{Result, anyhow, bail};
use chrono::DateTime;
use clap::{Subcommand, ValueEnum};
use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineError};
use furrowly_core::types::StoreError;
use furrowly_core::types::{AUDIT_LIMIT, ApiKeyInfo, AuditEntry, Scope};

use crate::manage::{clean, parse_since};
use crate::{UsageError, unix_now};

/// Per-key search rate bounds (calls a minute).
const MAX_RATE: u32 = 10_000;
/// Longest key name the store accepts.
const MAX_NAME_BYTES: usize = 64;
/// `team audit` shows this window unless `--since` says otherwise.
const DEFAULT_SINCE: &str = "1d";

#[derive(Subcommand)]
pub enum TeamAction {
    /// Create, list and revoke team keys.
    Key {
        #[command(subcommand)]
        action: KeyAction,
    },
    /// Show what the team listener recorded (default: the last day).
    Audit {
        /// Only entries newer than this (30m, 24h, 7d).
        #[arg(long, value_name = "AGE")]
        since: Option<String>,
        /// Print as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Show the team listener's configuration and the number of keys.
    Status,
}

#[derive(Subcommand)]
pub enum KeyAction {
    /// Create a key and print it once.
    Add {
        /// A label for the key (1 to 64 printable ASCII characters).
        name: String,
        /// What the key may do: search, index or admin.
        #[arg(long, value_enum)]
        scope: ScopeArg,
        /// Search calls a minute for this key (1 to 10000; default 60).
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_RATE)))]
        rate: Option<u32>,
        /// Expiry as Unix seconds.
        #[arg(long)]
        expires_at: Option<i64>,
    },
    /// List keys (never their secrets).
    List,
    /// Revoke a key.
    Revoke { id: String },
}

#[derive(Clone, Copy, ValueEnum)]
pub enum ScopeArg {
    Search,
    Index,
    Admin,
}

impl From<ScopeArg> for Scope {
    fn from(scope: ScopeArg) -> Scope {
        match scope {
            ScopeArg::Search => Scope::Search,
            ScopeArg::Index => Scope::Index,
            ScopeArg::Admin => Scope::Admin,
        }
    }
}

/// What a busy or unreadable store looks like to the user, instead of "index storage error".
const STORE_BUSY: &str = "could not open the index store (is another process holding it?)";

/// An engine error as the user should read it: a store failure names its likely cause.
fn readable(error: EngineError) -> anyhow::Error {
    match error {
        EngineError::Store(StoreError::Upgrading) => anyhow!("{error}"),
        EngineError::Store(_) | EngineError::Poisoned => anyhow!(STORE_BUSY),
        other => other.into(),
    }
}

async fn open(config: &Config) -> Result<Engine> {
    crate::open_engine(config.clone()).await.map_err(|error| {
        match error.downcast::<EngineError>() {
            Ok(error) => readable(error),
            Err(other) => other,
        }
    })
}

pub async fn run(config: &Config, action: TeamAction) -> Result<()> {
    if let TeamAction::Status = action {
        return status(config).await;
    }
    let engine = open(config).await?;
    let engine = &engine;
    match action {
        TeamAction::Key {
            action:
                KeyAction::Add {
                    name,
                    scope,
                    rate,
                    expires_at,
                },
        } => add(engine, name, scope.into(), rate, expires_at).await,
        TeamAction::Key {
            action: KeyAction::List,
        } => list(engine).await,
        TeamAction::Key {
            action: KeyAction::Revoke { id },
        } => {
            if !engine.revoke_api_key(id.clone()).await.map_err(readable)? {
                bail!("not found: no such live key");
            }
            println!("Revoked key {}", clean(&id));
            Ok(())
        }
        TeamAction::Audit { since, json } => audit(engine, since, json).await,
        TeamAction::Status => Ok(()),
    }
}

async fn add(
    engine: &Engine,
    name: String,
    scope: Scope,
    rate: Option<u32>,
    expires_at: Option<i64>,
) -> Result<()> {
    if name.is_empty()
        || name.len() > MAX_NAME_BYTES
        || !name.bytes().all(|b| (0x20..=0x7e).contains(&b))
    {
        return Err(UsageError(format!(
            "invalid key name: use 1 to {MAX_NAME_BYTES} printable ASCII characters"
        ))
        .into());
    }
    let key = engine
        .create_api_key(name, scope, rate, expires_at)
        .await
        .map_err(readable)?;
    println!("Created key {} (scope {})", key.id, scope.as_str());
    println!("Copy it now; it is not stored and cannot be shown again:");
    println!("{}", key.key);
    println!("The index is shared: every key can search everything indexed by any key.");
    Ok(())
}

fn utc(at: i64) -> String {
    DateTime::from_timestamp(at, 0).map_or_else(
        || "unknown".to_owned(),
        |t| t.format("%Y-%m-%d %H:%M:%S").to_string(),
    )
}

async fn list(engine: &Engine) -> Result<()> {
    let keys = engine.list_api_keys().await.map_err(readable)?;
    if keys.is_empty() {
        println!("No keys");
        return Ok(());
    }
    let mut rows = vec![
        [
            "ID",
            "NAME",
            "SCOPE",
            "RATE/MIN",
            "CREATED (UTC)",
            "LAST USED (UTC)",
            "EXPIRES",
            "REVOKED (UTC)",
        ]
        .map(str::to_owned),
    ];
    for k in &keys {
        rows.push([
            clean(&k.id),
            // Quoted, so a name with spaces is one column.
            format!("{:?}", clean(&k.name)),
            k.scope.as_str().to_owned(),
            k.rate_per_min
                .map_or("default".to_owned(), |n| n.to_string()),
            utc(k.created_at),
            k.last_used_at.map_or("never".to_owned(), utc),
            k.expires_at.map_or("-".to_owned(), |e| e.to_string()),
            k.revoked_at.map_or("-".to_owned(), utc),
        ]);
    }
    let width: Vec<usize> = (0..8)
        .map(|c| rows.iter().map(|r| r[c].chars().count()).max().unwrap_or(0))
        .collect();
    for row in &rows {
        let line: Vec<String> = row
            .iter()
            .zip(&width)
            .map(|(cell, w)| format!("{cell:<w$}"))
            .collect();
        println!("{}", line.join("  ").trim_end());
    }
    Ok(())
}

async fn audit(engine: &Engine, since: Option<String>, json: bool) -> Result<()> {
    let secs = parse_since(since.as_deref().unwrap_or(DEFAULT_SINCE))?;
    let start = unix_now().saturating_sub(secs);
    let rows = engine
        .audit_latest(start, AUDIT_LIMIT)
        .await
        .map_err(readable)?;
    if rows.len() >= AUDIT_LIMIT {
        eprintln!(
            "showing the newest {AUDIT_LIMIT} entries; older ones in the window are not shown"
        );
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(());
    }
    if rows.is_empty() {
        println!("No audit entries");
        return Ok(());
    }
    println!(
        "Audit entries since {}: the newest {AUDIT_LIMIT} at most, oldest first",
        utc(start)
    );
    rows.iter().for_each(print_row);
    Ok(())
}

/// Only the entry's fixed fields; text that came from a caller or a page is cleaned.
fn print_row(e: &AuditEntry) {
    let dash = |text: &Option<String>| text.as_deref().map_or("-".to_owned(), clean);
    println!(
        "{}  {}  {}  {} {}  {}  {}  {}",
        utc(e.at),
        dash(&e.key_id),
        e.peer,
        clean(&e.method),
        clean(&e.route),
        dash(&e.tool),
        dash(&e.target_host),
        e.status,
    );
}

async fn status(config: &Config) -> Result<()> {
    let team = &config.team;
    match team.bind {
        // The CLI cannot see a running core, so it never claims the listener is up.
        Some(bind) => println!("bind: {bind} (configured)"),
        None => println!("bind: not set (the team listener is off)"),
    }
    match (&team.tls_cert, &team.tls_key) {
        (Some(_), Some(_)) => println!("TLS: on"),
        (None, None) => println!("TLS: off"),
        _ => println!("TLS: misconfigured (cert and key must both be set)"),
    }
    if let Some(cert) = &team.tls_cert {
        println!("cert: {}", clean(&cert.display().to_string()));
    }
    if team.public_hosts.is_empty() {
        println!("public hosts: none");
    } else {
        let hosts: Vec<String> = team.public_hosts.iter().map(|h| clean(h)).collect();
        println!("public hosts: {}", hosts.join(", "));
    }
    let keys: Result<Vec<ApiKeyInfo>> = match open(config).await {
        Ok(engine) => engine.list_api_keys().await.map_err(readable),
        Err(error) => Err(error),
    };
    match keys {
        Ok(keys) => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX));
            let live = keys.iter().filter(|k| k.is_live(now)).count();
            println!("keys: {live} ({} revoked or expired)", keys.len() - live);
        }
        Err(error) => {
            println!("keys: unavailable");
            eprintln!("furrowly: {error}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_failures_name_a_cause() {
        let error = readable(EngineError::Store(StoreError::Io(std::io::Error::other(
            "/secret/path",
        ))));
        let text = error.to_string();
        assert!(text.contains("another process"), "{text}");
        assert!(!text.contains("/secret/path"));
        let other = readable(EngineError::InvalidInput("bad".into())).to_string();
        assert!(
            other.contains("bad") && !other.contains("another process"),
            "{other}"
        );
    }
}
