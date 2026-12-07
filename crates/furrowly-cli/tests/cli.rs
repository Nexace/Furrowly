//! End-to-end CLI tests. Every test uses an isolated data dir and local mode,
//! so nothing here touches the network or the real user data.

use assert_cmd::Command;
use tempfile::TempDir;

/// A command isolated from the user's config and data.
fn cmd(dir: &TempDir) -> Command {
    let mut command = Command::cargo_bin("furrowly").unwrap();
    command
        .env("FURROWLY_DATA_DIR", dir.path())
        .arg("--config")
        .arg(dir.path().join("absent.toml"));
    command
}

fn stdout(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stdout).into_owned()
}

fn stderr(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stderr).into_owned()
}

#[test]
fn status_on_empty_dir() {
    let dir = tempfile::tempdir().unwrap();
    let assert = cmd(&dir).arg("status").assert().success();
    let out = stdout(&assert);
    assert!(out.contains("0 documents"), "{out}");
    assert!(out.contains("500 MB budget"), "{out}");
}

#[test]
fn search_local_empty_index_prints_no_results() {
    let dir = tempfile::tempdir().unwrap();
    let assert = cmd(&dir)
        .args(["search", "anything", "--mode", "local"])
        .assert()
        .success();
    assert!(
        stdout(&assert).contains("No results"),
        "{}",
        stdout(&assert)
    );
}

#[test]
fn search_json_is_valid_json() {
    let dir = tempfile::tempdir().unwrap();
    let assert = cmd(&dir)
        .args(["search", "anything", "--mode", "local", "--json"])
        .assert()
        .success();
    let value: serde_json::Value = serde_json::from_str(&stdout(&assert)).unwrap();
    assert!(value["results"].is_array(), "{value}");
}

#[test]
fn bad_url_exits_nonzero_with_message() {
    let dir = tempfile::tempdir().unwrap();
    let assert = cmd(&dir).args(["fetch", "javascript:x"]).assert().code(2);
    assert!(
        stderr(&assert).contains("unsupported URL"),
        "{}",
        stderr(&assert)
    );
}

#[test]
fn models_list_shows_size_and_license() {
    let dir = tempfile::tempdir().unwrap();
    let assert = cmd(&dir).args(["models", "list"]).assert().success();
    let out = stdout(&assert);
    for want in ["minilm-l6-int8", "MB", "Apache-2.0", "not installed"] {
        assert!(out.contains(want), "{want} missing: {out}");
    }
}

#[test]
fn install_without_yes_on_non_tty_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let assert = cmd(&dir)
        .args(["models", "install", "minilm-l6-int8"])
        .assert()
        .code(2);
    assert!(stderr(&assert).contains("--yes"), "{}", stderr(&assert));
    assert!(!dir.path().join("models").exists());
}
