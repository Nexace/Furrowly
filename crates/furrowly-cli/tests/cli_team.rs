//! `furrowly team ...`: key management, the audit log and the status summary. Every test uses
//! isolated data, config and home directories. Keys and audit rows are checked through the
//! core's own store, opened after the CLI process has exited.

use std::net::{IpAddr, Ipv4Addr};
use std::path::PathBuf;
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use assert_cmd::Command as Cli;
use furrowly_core::store::Store;
use furrowly_core::team::AuditEntry;
use serde_json::Value;
use tempfile::TempDir;

const SHARED: &str = "The index is shared: every key can search everything indexed by any key.";

/// A config with a free API port; `extra` is appended (a `[team]` section, say).
fn config_in(dir: &TempDir, extra: &str) -> PathBuf {
    let path = dir.path().join("furrowly.toml");
    if !path.exists() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        std::fs::write(&path, format!("[api]\nport = {port}\n{extra}")).unwrap();
    }
    path
}

fn cmd_with(dir: &TempDir, extra: &str) -> Cli {
    let mut command = Command::new(env!("CARGO_BIN_EXE_furrowly"));
    command
        .env("FURROWLY_DATA_DIR", dir.path())
        .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
        .env("FURROWLY_SOCKET", dir.path().join("run").join("core.sock"))
        .env("HOME", dir.path().join("home"))
        .env("USERPROFILE", dir.path().join("home"))
        .env("FURROWLY_TEST_NO_SERVICE_MANAGER", "1")
        .env_remove("FURROWLY_API_TOKEN")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("APPDATA")
        .env_remove("LOCALAPPDATA")
        .arg("--config")
        .arg(config_in(dir, extra));
    Cli::from_std(command)
}

fn cmd(dir: &TempDir) -> Cli {
    cmd_with(dir, "")
}

fn out(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stdout).into_owned()
}

fn err(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stderr).into_owned()
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

fn store(dir: &TempDir) -> Store {
    Store::open(&dir.path().join("furrowly.db")).unwrap()
}

/// Adds a key through the CLI and returns `(id, full key)`.
fn add(dir: &TempDir, name: &str, scope: &str) -> (String, String) {
    let text = out(&cmd(dir)
        .args(["team", "key", "add", name, "--scope", scope])
        .assert()
        .success());
    let key = text
        .lines()
        .find(|l| l.starts_with("fwk_"))
        .unwrap_or_else(|| panic!("no key in {text:?}"))
        .trim()
        .to_owned();
    let id = key.split('_').nth(1).unwrap().to_owned();
    (id, key)
}

fn row(at: i64, tool: Option<&str>, host: Option<&str>, status: u16) -> AuditEntry {
    AuditEntry {
        at,
        key_id: Some("abcdefgh".to_owned()),
        peer: IpAddr::V4(Ipv4Addr::new(10, 0, 0, 7)),
        method: "POST".to_owned(),
        route: "/api/v1/tools/{name}".to_owned(),
        tool: tool.map(str::to_owned),
        target_host: host.map(str::to_owned),
        status,
    }
}

#[test]
fn key_add_prints_once_and_list_hides_secret() {
    let dir = tempfile::tempdir().unwrap();
    let assert = cmd(&dir)
        .args([
            "team", "key", "add", "ci bot", "--scope", "index", "--rate", "30",
        ])
        .assert()
        .success();
    let text = out(&assert);
    assert!(text.contains(SHARED), "{text}");
    assert_eq!(
        text.matches("fwk_").count(),
        1,
        "the key is printed once: {text}"
    );
    assert!(!err(&assert).contains("fwk_"), "never on stderr");
    let key = text.lines().find(|l| l.starts_with("fwk_")).unwrap().trim();
    let (id, secret) = key.strip_prefix("fwk_").unwrap().split_once('_').unwrap();

    let list = cmd(&dir).args(["team", "key", "list"]).assert().success();
    let text = out(&list);
    assert!(text.contains(id) && text.contains("\"ci bot\""), "{text}");
    let columns = |line: &str| line.find("SCOPE").or_else(|| line.find("index"));
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert_eq!(
        columns(lines[0]),
        columns(lines[1]),
        "header and row align: {text}"
    );
    assert!(text.contains("index") && text.contains("30"), "{text}");
    assert!(!text.contains(secret) && !text.contains("fwk_"), "{text}");
    assert!(!err(&list).contains(secret));
}

#[test]
fn revoke_then_verify_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (id, key) = add(&dir, "ops", "search");
    assert!(store(&dir).verify_api_key(&key, now()).unwrap().is_some());

    let revoke = cmd(&dir)
        .args(["team", "key", "revoke", &id])
        .assert()
        .success();
    assert!(out(&revoke).contains(&id));
    assert!(store(&dir).verify_api_key(&key, now()).unwrap().is_none());

    let list = out(&cmd(&dir).args(["team", "key", "list"]).assert().success());
    assert!(
        !list.lines().nth(1).unwrap().ends_with(" -"),
        "revoked column is filled: {list}"
    );
    // A second revoke and an unknown id both fail without touching anything.
    cmd(&dir)
        .args(["team", "key", "revoke", &id])
        .assert()
        .failure();
    cmd(&dir)
        .args(["team", "key", "revoke", "zzzzzzzz"])
        .assert()
        .failure();
}

#[test]
fn audit_json_output() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut s = store(&dir);
        s.audit(&row(
            now() - 60,
            Some("index_url"),
            Some("example.com"),
            200,
        ))
        .unwrap();
        s.audit(&row(now() - 3 * 86_400, None, None, 403)).unwrap();
    }
    let assert = cmd(&dir)
        .args(["team", "audit", "--json"])
        .assert()
        .success();
    let rows: Vec<Value> = serde_json::from_str(&out(&assert)).unwrap();
    assert_eq!(rows.len(), 1, "the default window is one day: {rows:?}");
    let r = &rows[0];
    for field in [
        "at",
        "key_id",
        "peer",
        "method",
        "route",
        "tool",
        "target_host",
        "status",
    ] {
        assert!(r.get(field).is_some(), "{field} missing in {r}");
    }
    assert_eq!(r["tool"], "index_url");
    assert_eq!(r["target_host"], "example.com");
    assert_eq!(r["peer"], "10.0.0.7");
    assert_eq!(r["status"], 200);

    let wide = cmd(&dir)
        .args(["team", "audit", "--json", "--since", "7d"])
        .assert()
        .success();
    let rows: Vec<Value> = serde_json::from_str(&out(&wide)).unwrap();
    assert_eq!(rows.len(), 2);
}

#[test]
fn audit_text_output_is_sanitized() {
    let dir = tempfile::tempdir().unwrap();
    store(&dir)
        .audit(&row(
            now() - 60,
            Some("fetch_page"),
            Some("evil\u{1b}[31m.test"),
            403,
        ))
        .unwrap();
    let text = out(&cmd(&dir).args(["team", "audit"]).assert().success());
    assert!(!text.contains('\u{1b}'), "{text:?}");
    assert!(
        text.contains("403") && text.contains("fetch_page"),
        "{text}"
    );
    let empty = tempfile::tempdir().unwrap();
    assert!(out(&cmd(&empty).args(["team", "audit"]).assert().success()).contains("No audit"));
}

#[test]
fn scope_rate_and_name_validation_exit_2() {
    let dir = tempfile::tempdir().unwrap();
    let long = "a".repeat(65);
    for args in [
        vec!["team", "key", "add", "x", "--scope", "root"],
        vec!["team", "key", "add", "x"],
        vec![
            "team", "key", "add", "x", "--scope", "search", "--rate", "0",
        ],
        vec![
            "team", "key", "add", "x", "--scope", "search", "--rate", "10001",
        ],
        vec![
            "team", "key", "add", "x", "--scope", "search", "--rate", "fast",
        ],
        vec!["team", "key", "add", &long, "--scope", "search"],
        vec!["team", "key", "add", "", "--scope", "search"],
        vec!["team", "audit", "--since", "5x"],
    ] {
        let assert = cmd(&dir).args(&args).assert().code(2);
        assert!(!out(&assert).contains("fwk_"), "{args:?}");
    }
    cmd(&dir)
        .args([
            "team", "key", "add", "x", "--scope", "search", "--rate", "10000",
        ])
        .assert()
        .success();
    assert!(
        store(&dir).list_api_keys().unwrap().len() == 1,
        "only the valid add made a key"
    );
}

#[test]
fn team_status_without_a_listener() {
    let dir = tempfile::tempdir().unwrap();
    let off = out(&cmd(&dir).args(["team", "status"]).assert().success());
    assert!(off.contains("not set"), "{off}");
    assert!(off.contains("keys: 0"), "{off}");

    let dir = tempfile::tempdir().unwrap();
    let cfg = "[team]\nbind = \"0.0.0.0:47616\"\ntls_cert = \"/etc/furrowly/team.pem\"\n\
               tls_key = \"/etc/furrowly/team.key\"\npublic_hosts = [\"team.example\", \"10.0.0.5:47616\"]\n";
    add_in(&dir, cfg);
    let on = out(&cmd_with(&dir, cfg)
        .args(["team", "status"])
        .assert()
        .success());
    assert!(
        on.contains("0.0.0.0:47616") && on.contains("configured"),
        "{on}"
    );
    assert!(
        on.contains("TLS: on") && on.contains("/etc/furrowly/team.pem"),
        "{on}"
    );
    assert!(
        on.contains("team.example") && on.contains("10.0.0.5:47616"),
        "{on}"
    );
    assert!(on.contains("keys: 1"), "{on}");
    assert!(!on.contains("fwk_"));

    let dir = tempfile::tempdir().unwrap();
    let plain = "[team]\nbind = \"127.0.0.1:47616\"\n";
    let text = out(&cmd_with(&dir, plain)
        .args(["team", "status"])
        .assert()
        .success());
    assert!(
        text.contains("TLS: off") && text.contains("127.0.0.1:47616"),
        "{text}"
    );
}

fn add_in(dir: &TempDir, cfg: &str) {
    cmd_with(dir, cfg)
        .args(["team", "key", "add", "a", "--scope", "admin"])
        .assert()
        .success();
}

#[test]
fn audit_shows_the_newest_1000_oldest_first() {
    let dir = tempfile::tempdir().unwrap();
    let start = now() - 2000;
    {
        let mut s = store(&dir);
        for i in 0..1003 {
            s.audit(&row(start + i, None, None, 401)).unwrap();
        }
    }
    let rows: Vec<Value> = serde_json::from_str(&out(&cmd(&dir)
        .args(["team", "audit", "--json"])
        .assert()
        .success()))
    .unwrap();
    assert_eq!(rows.len(), 1000);
    let ats: Vec<i64> = rows.iter().map(|r| r["at"].as_i64().unwrap()).collect();
    assert!(ats.windows(2).all(|w| w[0] < w[1]), "oldest first");
    assert_eq!(ats[0], start + 3, "the three oldest are left out");
    let text = out(&cmd(&dir).args(["team", "audit"]).assert().success());
    assert!(
        text.lines().next().unwrap().contains("oldest first"),
        "{text}"
    );
}
