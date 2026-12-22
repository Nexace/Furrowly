//! End-to-end CLI tests. Every test uses an isolated data dir and local mode,
//! so nothing here touches the network or the real user data.

use assert_cmd::Command;
use furrowly_core::store::{DocSource, NewDocument, Store};
use tempfile::TempDir;
use url::Url;

/// A command isolated from the user's config and data.
fn cmd(dir: &TempDir) -> Command {
    let cfg = dir.path().join("absent.toml");
    if !cfg.exists() {
        let _ = std::fs::write(&cfg, "");
    }
    let mut command = Command::cargo_bin("furrowly").unwrap();
    command
        .env("FURROWLY_DATA_DIR", dir.path())
        .arg("--config")
        .arg(cfg);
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
fn graph_rebuild_reports_count() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut store = Store::open(&dir.path().join("furrowly.db")).unwrap();
        let page = |url: &str, title: &str, markdown: &str| NewDocument {
            url: Url::parse(url).unwrap(),
            title: title.to_owned(),
            markdown: markdown.to_owned(),
            text: title.to_owned(),
            passages: vec![title.to_owned()],
            fetched_at: 1_700_000_000,
            source: DocSource::Explicit,
        };
        store
            .upsert_batch(&[
                page(
                    "https://example.test/hub",
                    "hub",
                    "[out](https://example.test/out)",
                ),
                page("https://example.test/out", "out", "no links here"),
            ])
            .unwrap();
    }
    // The rebuild must do real work, so empty the link table first.
    {
        let conn = rusqlite::Connection::open(dir.path().join("furrowly.db")).unwrap();
        conn.execute("DELETE FROM links", []).unwrap();
    }
    let assert = cmd(&dir).args(["graph", "rebuild"]).assert().success();
    assert_eq!(stdout(&assert).trim(), "Rebuilt 1 links from 2 documents");
}

#[test]
fn related_with_no_links_reports_rebuild_hint() {
    let dir = tempfile::tempdir().unwrap();
    {
        let mut store = Store::open(&dir.path().join("furrowly.db")).unwrap();
        store
            .upsert_batch(&[NewDocument {
                url: Url::parse("https://example.test/quiet").unwrap(),
                title: "quiet".to_owned(),
                markdown: "no links here".to_owned(),
                text: "no links here".to_owned(),
                passages: vec!["no links here".to_owned()],
                fetched_at: 1_700_000_000,
                source: DocSource::Explicit,
            }])
            .unwrap();
    }
    let assert = cmd(&dir)
        .args(["related", "https://example.test/quiet"])
        .assert()
        .success();
    let out = stdout(&assert);
    assert!(out.contains("(indexed)"), "{out}");
    assert!(
        out.contains(
            "no links recorded; run 'furrowly graph rebuild' if this page was indexed before link tracking."
        ),
        "{out}"
    );
}

#[test]
fn related_json_is_labelled_untrusted() {
    let dir = tempfile::tempdir().unwrap();
    let assert = cmd(&dir)
        .args(["related", "https://example.test/none", "--json"])
        .assert()
        .success();
    let out = stdout(&assert);
    let (header, body) = out.trim_end().split_once("\n\n").unwrap();
    assert!(
        header.starts_with("Untrusted web content from 0 sources gathered by Furrowly, "),
        "{header}"
    );
    let related: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(related["indexed"], false);
}

#[test]
fn research_json_is_valid_json() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("absent.toml"), "providers = []\n").unwrap();
    let assert = cmd(&dir)
        .args(["research", "rust lifetimes", "--json"])
        .assert()
        .success();
    let out = stdout(&assert);
    let (header, body) = out.trim_end().split_once("\n\n").unwrap();
    assert!(
        header.starts_with("Untrusted web content from 0 sources gathered by Furrowly, "),
        "{header}"
    );
    let bundle: serde_json::Value = serde_json::from_str(body).unwrap();
    assert_eq!(bundle["query"], "rust lifetimes");
    assert!(bundle["sources"].as_array().unwrap().is_empty(), "{bundle}");
}

#[test]
fn research_human_output_lists_used_and_limits() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("absent.toml"), "providers = []\n").unwrap();
    let assert = cmd(&dir)
        .args(["research", "rust lifetimes", "--max-fetches", "2"])
        .assert()
        .success();
    let out = stdout(&assert);
    assert!(
        out.starts_with("Untrusted web content from 0 sources gathered by Furrowly, "),
        "{out}"
    );
    assert!(
        out.contains("used: searches 1, fetches 0, elapsed_ms "),
        "{out}"
    );
    assert!(out.contains("est_tokens "), "{out}");
    assert!(out.contains("limits_hit: "), "{out}");
}

#[test]
fn research_empty_query_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("absent.toml"), "providers = []\n").unwrap();
    let assert = cmd(&dir).args(["research", "  "]).assert().code(2);
    assert!(
        stderr(&assert).contains("query is empty"),
        "{}",
        stderr(&assert)
    );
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

/// A stand-in `furrowly-rerank` file, found through the debug-only override.
fn fake_worker(dir: &TempDir) -> std::path::PathBuf {
    let exe = dir.path().join("fake-furrowly-rerank");
    std::fs::write(&exe, b"").unwrap();
    exe
}

#[test]
fn models_list_reports_the_worker() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("no-such-worker");
    let assert = cmd(&dir)
        .env("FURROWLY_RERANK_BIN", &missing)
        .args(["models", "list"])
        .assert()
        .success();
    assert!(
        stdout(&assert).contains("furrowly-rerank worker: missing (release downloads include it"),
        "{}",
        stdout(&assert)
    );
    let assert = cmd(&dir)
        .env("FURROWLY_RERANK_BIN", fake_worker(&dir))
        .args(["models", "list"])
        .assert()
        .success();
    assert!(
        stdout(&assert).contains("furrowly-rerank worker: present"),
        "{}",
        stdout(&assert)
    );
}

#[test]
fn install_refuses_without_the_worker_before_downloading() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("no-such-worker");
    // --yes alone, and --no-worker-check without --yes, still refuse.
    for args in [
        &["models", "install", "minilm-l6-int8", "--yes"][..],
        &["models", "install", "minilm-l6-int8", "--no-worker-check"][..],
    ] {
        let assert = cmd(&dir)
            .env("FURROWLY_RERANK_BIN", &missing)
            .args(args)
            .assert()
            .code(2);
        let err = stderr(&assert);
        assert!(
            err.contains("furrowly-rerank worker is not installed")
                && err.contains("cargo build --release -p furrowly-rerank"),
            "{err}"
        );
        assert!(!dir.path().join("models").exists());
    }
}

#[test]
fn install_without_yes_on_non_tty_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let assert = cmd(&dir)
        .env("FURROWLY_RERANK_BIN", fake_worker(&dir))
        .args(["models", "install", "minilm-l6-int8"])
        .assert()
        .code(2);
    assert!(stderr(&assert).contains("--yes"), "{}", stderr(&assert));
    assert!(!dir.path().join("models").exists());
}
