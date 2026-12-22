//! Phase 2 CLI tests: imports, crawl, index management, preferences and secrets.
//! Every test uses isolated data, config and home directories and never touches the network.

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use furrowly_core::store::{DocSource, NewDocument, Store};
use furrowly_core::urlnorm::canonicalize;
use tempfile::TempDir;

/// A command isolated from the user's config, data and browsers.
fn cmd(dir: &TempDir) -> Command {
    let cfg = dir.path().join("absent.toml");
    if !cfg.exists() {
        let _ = std::fs::write(&cfg, "");
    }
    cmd_with(dir, &cfg)
}

fn cmd_with(dir: &TempDir, config: &Path) -> Command {
    let mut command = Command::cargo_bin("furrowly").unwrap();
    command
        .env("FURROWLY_DATA_DIR", dir.path())
        .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
        .env("HOME", dir.path().join("home"))
        .env("USERPROFILE", dir.path().join("home"))
        .env_remove("FURROWLY_RAINDROP_TOKEN")
        .env_remove("FURROWLY_GITHUB_TOKEN")
        // Browser profile discovery reads these before falling back to HOME.
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("APPDATA")
        .env_remove("LOCALAPPDATA")
        .arg("--config")
        .arg(config);
    command
}

fn stdout(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stdout).into_owned()
}

fn stderr(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stderr).into_owned()
}

/// Adds a document straight to the store, so no network is needed.
fn seed(dir: &TempDir, url: &str, title: &str, markdown: &str, source: DocSource) {
    let mut store = Store::open(&dir.path().join("furrowly.db")).unwrap();
    store
        .upsert(&NewDocument {
            url: canonicalize(url).unwrap(),
            title: title.to_owned(),
            markdown: markdown.to_owned(),
            text: markdown.to_owned(),
            passages: vec![markdown.to_owned()],
            fetched_at: 1_700_000_000,
            source,
        })
        .unwrap();
}

#[test]
fn rule_add_ls_rm() {
    let dir = tempfile::tempdir().unwrap();
    cmd(&dir)
        .args(["rule", "add", "spam.example", "block"])
        .assert()
        .success();
    cmd(&dir)
        .args(["rule", "add", "docs.rs", "boost"])
        .assert()
        .success();
    let listed = cmd(&dir).args(["rule", "ls"]).assert().success();
    let out = stdout(&listed);
    assert!(
        out.contains("spam.example") && out.contains("block"),
        "{out}"
    );
    assert!(out.contains("docs.rs") && out.contains("boost"), "{out}");
    cmd(&dir)
        .args(["rule", "rm", "spam.example"])
        .assert()
        .success();
    let out = stdout(&cmd(&dir).args(["rule", "ls"]).assert().success());
    assert!(!out.contains("spam.example"), "{out}");
    assert!(out.contains("docs.rs"), "{out}");
    // Removing a rule that is not there is "not found".
    cmd(&dir)
        .args(["rule", "rm", "spam.example"])
        .assert()
        .code(1);
}

#[test]
fn rule_action_must_be_known() {
    let dir = tempfile::tempdir().unwrap();
    cmd(&dir)
        .args(["rule", "add", "a.example", "promote"])
        .assert()
        .code(2);
}

#[test]
fn topic_add_ls() {
    let dir = tempfile::tempdir().unwrap();
    cmd(&dir)
        .args([
            "topic",
            "add",
            "rust",
            "--terms",
            "tokio, cargo ,crate",
            "--weight",
            "1.8",
        ])
        .assert()
        .success();
    let out = stdout(&cmd(&dir).args(["topic", "ls"]).assert().success());
    assert!(out.contains("rust"), "{out}");
    assert!(
        out.contains("tokio") && out.contains("cargo") && out.contains("crate"),
        "{out}"
    );
    assert!(out.contains("1.8"), "{out}");
    let shown = stdout(&cmd(&dir).arg("prefs").assert().success());
    assert!(shown.contains("rust"), "{shown}");
    cmd(&dir).args(["topic", "rm", "rust"]).assert().success();
    cmd(&dir).args(["topic", "rm", "rust"]).assert().code(1);
    let out = stdout(&cmd(&dir).args(["topic", "ls"]).assert().success());
    assert!(!out.contains("tokio"), "{out}");
}

#[test]
fn prefs_reset_clears_topics_and_keeps_rules() {
    let dir = tempfile::tempdir().unwrap();
    cmd(&dir)
        .args(["topic", "add", "rust", "--terms", "tokio"])
        .assert()
        .success();
    cmd(&dir)
        .args(["rule", "add", "docs.rs", "boost"])
        .assert()
        .success();
    cmd(&dir).args(["prefs", "reset"]).assert().success();
    let topics = stdout(&cmd(&dir).args(["topic", "ls"]).assert().success());
    assert!(!topics.contains("tokio"), "{topics}");
    let rules = stdout(&cmd(&dir).args(["rule", "ls"]).assert().success());
    assert!(rules.contains("docs.rs"), "{rules}");
}

#[test]
fn import_file_no_crawl_reports_counts() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("bookmarks.html");
    std::fs::write(
        &file,
        r#"<!DOCTYPE NETSCAPE-Bookmark-file-1>
<DL><p>
<DT><A HREF="https://a.example.com/one">One</A>
<DT><A HREF="https://b.example.com/two">Two</A>
<DT><A HREF="https://user:hunter2@c.example.com/private">Secret</A>
</DL><p>
"#,
    )
    .unwrap();
    let assert = cmd(&dir)
        .args(["import", "file"])
        .arg(&file)
        .arg("--no-crawl")
        .assert()
        .success();
    let out = stdout(&assert);
    assert!(out.contains("seen 3"), "{out}");
    assert!(out.contains("queued 2"), "{out}");
    assert!(out.contains("skipped 1 (credentials)"), "{out}");
    assert!(!out.contains("hunter2") && !stderr(&assert).contains("hunter2"));
    // The crawl was not run: the queue holds the two URLs and no document exists.
    let status = stdout(&cmd(&dir).arg("status").assert().success());
    assert!(status.contains("0 documents"), "{status}");
    assert!(status.contains("2 queued"), "{status}");
}

#[test]
fn import_file_opml_adds_feeds() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("subs.opml");
    std::fs::write(
        &file,
        r#"<?xml version="1.0"?><opml version="2.0"><body>
<outline text="Tech"><outline type="rss" text="A" xmlUrl="https://a.example.com/feed.xml"/></outline>
</body></opml>"#,
    )
    .unwrap();
    let out = stdout(
        &cmd(&dir)
            .args(["import", "file"])
            .arg(&file)
            .arg("--no-crawl")
            .assert()
            .success(),
    );
    assert!(out.contains("feeds added 1"), "{out}");
}

#[test]
fn import_file_unknown_format_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("notes.txt");
    std::fs::write(&file, "hello").unwrap();
    cmd(&dir)
        .args(["import", "file"])
        .arg(&file)
        .arg("--no-crawl")
        .assert()
        .code(2);
}

#[test]
fn import_feed_registers_feed() {
    let dir = tempfile::tempdir().unwrap();
    let out = stdout(
        &cmd(&dir)
            .args(["import", "feed", "https://blog.example.com/rss.xml"])
            .assert()
            .success(),
    );
    assert!(out.contains("feeds added 1"), "{out}");
}

/// Writes a Chromium profile with one bookmark under a fake home; `None` off Unix.
fn fake_chrome_profile(dir: &TempDir) -> Option<PathBuf> {
    let home = dir.path().join("home");
    let root = if cfg!(target_os = "macos") {
        home.join("Library/Application Support/Google/Chrome/Default")
    } else if cfg!(target_os = "linux") {
        home.join(".config/google-chrome/Default")
    } else {
        return None;
    };
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("Bookmarks"),
        r#"{"roots":{"bookmark_bar":{"type":"folder","name":"Bar","children":[
            {"type":"url","name":"Rust","url":"https://www.rust-lang.org/"}]}}}"#,
    )
    .unwrap();
    Some(root)
}

#[test]
fn import_browser_reads_bookmarks_from_discovered_profile() {
    let dir = tempfile::tempdir().unwrap();
    if fake_chrome_profile(&dir).is_none() {
        return;
    }
    let assert = cmd(&dir)
        .args(["import", "browser", "--browser", "chrome", "--no-crawl"])
        .assert()
        .success();
    let out = stdout(&assert);
    assert!(out.contains("seen 1") && out.contains("queued 1"), "{out}");
}

#[test]
fn import_browser_unknown_name_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    cmd(&dir)
        .args(["import", "browser", "--browser", "netscape", "--no-crawl"])
        .assert()
        .code(2);
}

#[test]
fn history_flag_refused_by_default() {
    let dir = tempfile::tempdir().unwrap();
    // A history database that would fail to parse: the refusal must come first.
    if let Some(profile) = fake_chrome_profile(&dir) {
        std::fs::write(profile.join("History"), b"not a database").unwrap();
    }
    let assert = cmd(&dir)
        .args(["import", "browser", "--history", "--no-crawl"])
        .assert()
        .code(2);
    let err = stderr(&assert);
    assert!(err.contains("allow_history"), "{err}");
    assert!(err.contains("absent.toml"), "names the config file: {err}");
    assert!(!err.contains("not a database"), "{err}");
    assert!(stdout(&assert).is_empty());
}

#[test]
fn history_flag_allowed_by_config_reads_history() {
    let dir = tempfile::tempdir().unwrap();
    let Some(profile) = fake_chrome_profile(&dir) else {
        return;
    };
    // Allowed now, so the (invalid) database is opened and its failure is reported as a warning.
    std::fs::write(profile.join("History"), b"not a database").unwrap();
    let config = dir.path().join("furrowly.toml");
    std::fs::write(&config, "[imports]\nallow_history = true\n").unwrap();
    let assert = cmd_with(&dir, &config)
        .args([
            "import",
            "browser",
            "--browser",
            "chrome",
            "--history",
            "--no-crawl",
        ])
        .assert()
        .success();
    let out = stdout(&assert);
    assert!(out.contains("queued 1"), "bookmarks still import: {out}");
    assert!(stderr(&assert).contains("warning"), "{}", stderr(&assert));
}

#[test]
fn secret_set_reads_stdin() {
    let dir = tempfile::tempdir().unwrap();
    let token = "rd-secret-abc123xyz";
    let mut command = cmd(&dir);
    command
        .args(["secret", "set", "raindrop"])
        .write_stdin(format!("{token}\n"));
    let argv: Vec<String> = command
        .get_args()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    assert!(argv.iter().all(|arg| !arg.contains(token)), "{argv:?}");
    let assert = command.assert().success();
    let out = stdout(&assert);
    assert_eq!(out.trim(), "saved raindrop token");
    assert!(!out.contains(token) && !stderr(&assert).contains(token));

    let file = dir.path().join("cfg").join("credentials.toml");
    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains(token), "{text}");
    assert!(!text.contains(&format!("{token}\n")));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}

#[test]
fn secret_set_tavily_reads_stdin_only() {
    let dir = tempfile::tempdir().unwrap();
    let token = "tavily-test-secret";
    let mut command = cmd(&dir);
    command
        .args(["secret", "set", "tavily"])
        .write_stdin(format!(" {token} \n"));
    assert!(
        command
            .get_args()
            .all(|arg| !arg.to_string_lossy().contains(token))
    );
    let result = command.assert().success();
    assert!(!stdout(&result).contains(token) && !stderr(&result).contains(token));
    let secrets = furrowly_core::secrets::load_secrets_with(
        &dir.path().join("cfg/credentials.toml"),
        &|_| None,
    )
    .unwrap();
    assert_eq!(secrets.tavily_api_key.as_deref(), Some(token));
}

#[test]
fn secret_set_github_keeps_other_token() {
    let dir = tempfile::tempdir().unwrap();
    cmd(&dir)
        .args(["secret", "set", "raindrop"])
        .write_stdin("one-token\n")
        .assert()
        .success();
    cmd(&dir)
        .args(["secret", "set", "github"])
        .write_stdin("two-token")
        .assert()
        .success();
    let text = std::fs::read_to_string(dir.path().join("cfg/credentials.toml")).unwrap();
    assert!(
        text.contains("one-token") && text.contains("two-token"),
        "{text}"
    );
}

#[test]
fn secret_set_rejects_empty_and_control_input() {
    let dir = tempfile::tempdir().unwrap();
    for input in ["", "\n", "ab\ncd\n", "tok\u{1b}[31m\n"] {
        let assert = cmd(&dir)
            .args(["secret", "set", "github"])
            .write_stdin(input)
            .assert()
            .code(2);
        let err = stderr(&assert);
        assert!(!err.contains('\u{1b}') && !err.contains("[31m"), "{err}");
    }
    assert!(!dir.path().join("cfg/credentials.toml").exists());
}

#[test]
fn secret_set_takes_no_value_argument() {
    let dir = tempfile::tempdir().unwrap();
    cmd(&dir)
        .args(["secret", "set", "raindrop", "argv-token"])
        .assert()
        .code(2);
    assert!(!dir.path().join("cfg/credentials.toml").exists());
}

#[test]
fn crawl_background_exits_when_locked() {
    let dir = tempfile::tempdir().unwrap();
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.path().join("crawl.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let assert = cmd(&dir).args(["crawl", "--background"]).assert().success();
    assert!(
        stderr(&assert).contains("already running"),
        "{}",
        stderr(&assert)
    );
    // Nothing else ran: no database was created before the lock check.
    assert!(!dir.path().join("furrowly.db").exists());
    drop(lock);
}

#[test]
fn crawl_foreground_respects_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.path().join("crawl.lock"))
        .unwrap();
    lock.try_lock().unwrap();
    let assert = cmd(&dir).arg("crawl").assert().success();
    assert!(
        stderr(&assert).contains("already running"),
        "{}",
        stderr(&assert)
    );
    drop(lock);
}

#[test]
fn crawl_on_empty_index_prints_report() {
    let dir = tempfile::tempdir().unwrap();
    let assert = cmd(&dir)
        .args(["crawl", "--max-pages", "5"])
        .assert()
        .success();
    assert!(stdout(&assert).contains("fetched 0"), "{}", stdout(&assert));
    let json = cmd(&dir).args(["crawl", "--json"]).assert().success();
    let value: serde_json::Value = serde_json::from_str(&stdout(&json)).unwrap();
    assert_eq!(value["fetched"], 0);
    let background = cmd(&dir).args(["crawl", "--background"]).assert().success();
    assert!(
        stdout(&background).contains("fetched 0"),
        "{}",
        stdout(&background)
    );
}

#[test]
fn export_writes_jsonl() {
    let dir = tempfile::tempdir().unwrap();
    seed(
        &dir,
        "https://a.example.com/one",
        "One",
        "first page",
        DocSource::Bookmark,
    );
    seed(
        &dir,
        "https://b.example.com/two",
        "Two",
        "second page",
        DocSource::AgentFetch,
    );
    let out_file = dir.path().join("dump.jsonl");
    cmd(&dir)
        .args(["export", "--out"])
        .arg(&out_file)
        .assert()
        .success();
    let text = std::fs::read_to_string(&out_file).unwrap();
    let lines: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2, "{text}");
    assert!(
        lines
            .iter()
            .any(|l| l["url"] == "https://a.example.com/one" && l["title"] == "One")
    );
    // Without --out the same lines go to stdout.
    let piped = stdout(&cmd(&dir).arg("export").assert().success());
    assert_eq!(piped.lines().count(), 2, "{piped}");
}

#[test]
fn changes_on_empty_index() {
    let dir = tempfile::tempdir().unwrap();
    let out = stdout(&cmd(&dir).arg("changes").assert().success());
    assert!(out.to_lowercase().contains("no changes"), "{out}");
    let json = stdout(&cmd(&dir).args(["changes", "--json"]).assert().success());
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value, serde_json::json!([]));
    cmd(&dir)
        .args(["changes", "https://a.example.com/x", "--since", "7d"])
        .assert()
        .success();
}

#[test]
fn changes_since_parsing() {
    let dir = tempfile::tempdir().unwrap();
    for good in ["30m", "24h", "7d"] {
        cmd(&dir)
            .args(["changes", "--since", good])
            .assert()
            .success();
    }
    for bad in [
        "",
        "7",
        "d",
        "7w",
        "-1d",
        "1.5h",
        "0m",
        "99999999999999999999d",
    ] {
        cmd(&dir).args(["changes", "--since", bad]).assert().code(2);
    }
}

#[test]
fn inspect_unknown_url_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    let assert = cmd(&dir)
        .args(["inspect", "https://nowhere.example.com/"])
        .assert()
        .code(1);
    assert!(
        stderr(&assert).contains("not in the index"),
        "{}",
        stderr(&assert)
    );
}

#[test]
fn inspect_known_url_and_domains() {
    let dir = tempfile::tempdir().unwrap();
    seed(
        &dir,
        "https://a.example.com/one",
        "One",
        "first page",
        DocSource::Bookmark,
    );
    let out = stdout(
        &cmd(&dir)
            .args(["inspect", "https://a.example.com/one"])
            .assert()
            .success(),
    );
    assert!(
        out.contains("https://a.example.com/one") && out.contains("One"),
        "{out}"
    );
    assert!(out.contains("bookmark"), "{out}");
    let json = stdout(
        &cmd(&dir)
            .args(["inspect", "https://a.example.com/one", "--json"])
            .assert()
            .success(),
    );
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["doc"]["title"], "One");
    let domains = stdout(&cmd(&dir).args(["inspect", "--domains"]).assert().success());
    assert!(domains.contains("a.example.com"), "{domains}");
    let json = stdout(
        &cmd(&dir)
            .args(["inspect", "--domains", "--json"])
            .assert()
            .success(),
    );
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value[0]["host"], "a.example.com");
    // Exactly one of a URL or --domains.
    cmd(&dir).arg("inspect").assert().code(2);
    cmd(&dir)
        .args(["inspect", "https://a.example.com/one", "--domains"])
        .assert()
        .code(2);
}

#[test]
fn forget_requires_exactly_one_target() {
    let dir = tempfile::tempdir().unwrap();
    seed(
        &dir,
        "https://a.example.com/one",
        "One",
        "first page",
        DocSource::Bookmark,
    );
    cmd(&dir).arg("forget").assert().code(2);
    cmd(&dir)
        .args([
            "forget",
            "https://a.example.com/one",
            "--domain",
            "a.example.com",
        ])
        .assert()
        .code(2);
    cmd(&dir)
        .args(["forget", "--domain", "a.example.com", "--history"])
        .assert()
        .code(2);
    // Nothing was deleted by the refusals.
    let status = stdout(&cmd(&dir).arg("status").assert().success());
    assert!(status.contains("1 documents"), "{status}");
}

#[test]
fn forget_url_domain_and_history() {
    let dir = tempfile::tempdir().unwrap();
    seed(
        &dir,
        "https://a.example.com/one",
        "One",
        "first page",
        DocSource::Bookmark,
    );
    seed(
        &dir,
        "https://a.example.com/two",
        "Two",
        "second page",
        DocSource::Bookmark,
    );
    seed(
        &dir,
        "https://h.example.org/visited",
        "Visited",
        "history page",
        DocSource::History,
    );
    seed(
        &dir,
        "https://keep.example.net/",
        "Keep",
        "kept page",
        DocSource::Explicit,
    );

    let out = stdout(&cmd(&dir).args(["forget", "--history"]).assert().success());
    assert!(out.contains("1 document"), "{out}");
    let out = stdout(
        &cmd(&dir)
            .args(["forget", "https://a.example.com/one"])
            .assert()
            .success(),
    );
    assert!(out.contains("1 document"), "{out}");
    cmd(&dir)
        .args(["forget", "https://a.example.com/one"])
        .assert()
        .code(1);
    let out = stdout(
        &cmd(&dir)
            .args(["forget", "--domain", "a.example.com"])
            .assert()
            .success(),
    );
    assert!(
        out.contains("1 document") && out.contains("a.example.com"),
        "{out}"
    );
    let status = stdout(&cmd(&dir).arg("status").assert().success());
    assert!(status.contains("1 documents"), "{status}");
}

#[test]
fn index_url_and_domain_are_exclusive() {
    let dir = tempfile::tempdir().unwrap();
    cmd(&dir)
        .args([
            "index",
            "https://a.example.com/",
            "--domain",
            "a.example.com",
        ])
        .assert()
        .code(2);
    cmd(&dir).arg("index").assert().code(2);
    // Domain limits make no sense for a single URL.
    cmd(&dir)
        .args(["index", "https://a.example.com/", "--max-pages", "5"])
        .assert()
        .code(2);
}

#[test]
fn index_domain_rejects_invalid_domain() {
    let dir = tempfile::tempdir().unwrap();
    let assert = cmd(&dir)
        .args(["index", "--domain", "user:pw@a.example.com"])
        .assert()
        .code(2);
    assert!(!stderr(&assert).contains("pw@"), "{}", stderr(&assert));
}

#[test]
fn index_domain_approves_and_seeds() {
    let dir = tempfile::tempdir().unwrap();
    // A loopback address: the fetcher refuses it before connecting, so robots.txt is
    // unreachable, the seed is still queued and nothing touches the network (not even DNS).
    let assert = cmd(&dir)
        .args([
            "index",
            "--domain",
            "127.0.0.1:9",
            "--max-pages",
            "10",
            "--depth",
            "2",
        ])
        .assert()
        .success();
    let out = stdout(&assert);
    assert!(
        out.contains("127.0.0.1:9") && out.contains("1 seed URL queued"),
        "{out}"
    );
    let status = stdout(&cmd(&dir).arg("status").assert().success());
    assert!(status.contains("1 queued"), "{status}");
}

#[test]
fn unpin_unknown_url_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    cmd(&dir)
        .args(["unpin", "https://nowhere.example.com/"])
        .assert()
        .code(1);
}

#[test]
fn pin_and_unpin_indexed_document() {
    let dir = tempfile::tempdir().unwrap();
    seed(
        &dir,
        "https://a.example.com/one",
        "One",
        "first page",
        DocSource::Bookmark,
    );
    cmd(&dir)
        .args(["pin", "https://a.example.com/one"])
        .assert()
        .success();
    let json = stdout(
        &cmd(&dir)
            .args(["inspect", "https://a.example.com/one", "--json"])
            .assert()
            .success(),
    );
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["doc"]["pinned"], true);
    cmd(&dir)
        .args(["unpin", "https://a.example.com/one"])
        .assert()
        .success();
}

#[test]
fn search_prints_coverage_line() {
    let dir = tempfile::tempdir().unwrap();
    let out = stdout(
        &cmd(&dir)
            .args(["search", "anything", "--mode", "local"])
            .assert()
            .success(),
    );
    assert!(
        out.contains("0 local matches · index 0 pages · newest n/a"),
        "{out}"
    );
    seed(
        &dir,
        "https://a.example.com/one",
        "Tokio guide",
        "tokio runtime guide",
        DocSource::Bookmark,
    );
    let out = stdout(
        &cmd(&dir)
            .args(["search", "tokio", "--mode", "local"])
            .assert()
            .success(),
    );
    let coverage = out
        .lines()
        .find(|line| line.contains("local matches"))
        .unwrap_or_default();
    assert!(
        coverage.starts_with("1 local matches · index 1 pages · newest ")
            && coverage.ends_with(" ago"),
        "{out}"
    );
    let json = stdout(
        &cmd(&dir)
            .args(["search", "tokio", "--mode", "local", "--json"])
            .assert()
            .success(),
    );
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["offline"], false);
    assert_eq!(value["coverage"]["local_matches"], 1);
}

#[test]
fn status_shows_crawl_status() {
    let dir = tempfile::tempdir().unwrap();
    let out = stdout(&cmd(&dir).arg("status").assert().success());
    assert!(out.contains("0 queued"), "{out}");
    assert!(out.contains("0 feeds"), "{out}");
    let json = stdout(&cmd(&dir).args(["status", "--json"]).assert().success());
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["documents"], 0);
    assert_eq!(value["crawl"]["feeds"], 0);
}

#[test]
fn service_install_refuses_a_cargo_build() {
    let dir = tempfile::tempdir().unwrap();
    let assert = cmd(&dir).args(["service", "install"]).assert().failure();
    assert!(stderr(&assert).contains("refusing"), "{}", stderr(&assert));
}
