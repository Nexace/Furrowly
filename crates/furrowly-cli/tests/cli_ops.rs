//! `furrowly doctor`, `furrowly backup` and `furrowly restore` as real processes on isolated
//! data and config directories.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;

use assert_cmd::Command as Cli;
use furrowly_core::store::{DocSource, NewDocument, Store};
use furrowly_core::urlnorm::Url;
use serde_json::Value;
use tempfile::TempDir;

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn setup() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("furrowly.toml"),
        format!("[api]\nport = {}\n", free_port()),
    )
    .unwrap();
    dir
}

fn command(dir: &TempDir) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_furrowly"));
    command
        .env("FURROWLY_DATA_DIR", dir.path())
        .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
        .env("FURROWLY_SOCKET", dir.path().join("run").join("core.sock"))
        .env("HOME", dir.path().join("home"))
        .env("USERPROFILE", dir.path().join("home"))
        .env("FURROWLY_TEST_NO_SERVICE_MANAGER", "1")
        .env("FURROWLY_TEST_NO_DETACH", "1")
        .env_remove("FURROWLY_API_TOKEN")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("APPDATA")
        .env_remove("LOCALAPPDATA")
        .arg("--config")
        .arg(dir.path().join("furrowly.toml"));
    command
}

fn cmd(dir: &TempDir) -> Cli {
    Cli::from_std(command(dir))
}

fn db(dir: &TempDir) -> PathBuf {
    dir.path().join("furrowly.db")
}

fn add_docs(dir: &TempDir, first: usize, n: usize) {
    let mut store = Store::open(&db(dir)).unwrap();
    for i in first..first + n {
        let text = format!("synthetic page {i} about bread");
        store
            .upsert(&NewDocument {
                url: Url::parse(&format!("https://docs.synth.test/{i}")).unwrap(),
                title: format!("page {i}"),
                markdown: text.clone(),
                text: text.clone(),
                passages: vec![text],
                fetched_at: 1_700_000_000,
                source: DocSource::AgentFetch,
            })
            .unwrap();
    }
}

fn doc_count(path: &Path) -> i64 {
    rusqlite::Connection::open(path)
        .unwrap()
        .query_row("SELECT count(*) FROM documents", [], |r| r.get(0))
        .unwrap()
}

fn out(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stdout).into_owned()
}

fn err(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stderr).into_owned()
}

#[test]
fn doctor_on_a_healthy_index_exits_0_in_text_and_json() {
    let dir = setup();
    add_docs(&dir, 0, 3);
    let text = cmd(&dir).arg("doctor").assert().code(0);
    assert!(out(&text).contains("furrowly doctor"), "{}", out(&text));
    assert!(out(&text).contains("3 documents"));
    let json = cmd(&dir)
        .args(["doctor", "--deep", "--json"])
        .assert()
        .code(0);
    let value: Value = serde_json::from_str(&out(&json)).unwrap();
    assert_eq!(value["status"], "OK");
    assert_eq!(value["exit_code"], 0);
    assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
    let names: Vec<_> = value["checks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"integrity") && names.contains(&"fts_consistency"));
}

#[test]
fn doctor_exit_codes_degraded_failed_and_could_not_run() {
    // 3: no index; the doctor must not create one.
    let dir = setup();
    let missing = cmd(&dir).arg("doctor").assert().code(3);
    assert!(out(&missing).contains("no index"), "{}", out(&missing));
    assert!(!db(&dir).exists());
    // 1: an older schema.
    let old = setup();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../furrowly-core/tests/fixtures/db/v3.sqlite"),
        db(&old),
    )
    .unwrap();
    let degraded = cmd(&old).args(["doctor", "--json"]).assert().code(1);
    assert_eq!(
        serde_json::from_str::<Value>(&out(&degraded)).unwrap()["status"],
        "DEGRADED"
    );
    // 2: a damaged file.
    let bad = setup();
    add_docs(&bad, 0, 30);
    let mut bytes = std::fs::read(db(&bad)).unwrap();
    for byte in &mut bytes[4096..4096 * 5] {
        *byte = 0xFF;
    }
    std::fs::write(db(&bad), &bytes).unwrap();
    let failed = cmd(&bad).args(["doctor", "--json"]).assert().code(2);
    assert_eq!(
        serde_json::from_str::<Value>(&out(&failed)).unwrap()["status"],
        "FAILED"
    );
    assert_eq!(
        std::fs::read(db(&bad)).unwrap(),
        bytes,
        "never repaired or deleted"
    );
    // 3: a configuration that does not load.
    std::fs::write(bad.path().join("furrowly.toml"), "[api\nport =").unwrap();
    cmd(&bad).arg("doctor").assert().code(3);
}

#[test]
fn backup_verify_and_restore_round_trip() {
    let dir = setup();
    add_docs(&dir, 0, 4);
    let file = dir.path().join("my.backup");
    let created = cmd(&dir)
        .args(["backup", "create"])
        .arg(&file)
        .assert()
        .success();
    assert!(out(&created).contains("4 documents"), "{}", out(&created));
    cmd(&dir)
        .args(["backup", "create"])
        .arg(&file)
        .assert()
        .code(2);
    cmd(&dir)
        .args(["backup", "verify"])
        .arg(&file)
        .assert()
        .success();

    add_docs(&dir, 100, 3);
    assert_eq!(doc_count(&db(&dir)), 7);
    let before = std::fs::read(db(&dir)).unwrap();
    let dry = cmd(&dir)
        .args(["restore", "--dry-run"])
        .arg(&file)
        .assert()
        .success();
    assert!(out(&dry).contains("nothing was changed"), "{}", out(&dry));
    assert_eq!(std::fs::read(db(&dir)).unwrap(), before);

    let done = cmd(&dir).arg("restore").arg(&file).assert().success();
    assert!(out(&done).contains("pre-restore"), "{}", out(&done));
    assert_eq!(doc_count(&db(&dir)), 4);
    let kept: Vec<_> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            name.contains(".pre-restore-") && !name.ends_with("-wal") && !name.ends_with("-shm")
        })
        .collect();
    assert_eq!(kept.len(), 1);
    assert_eq!(doc_count(&kept[0]), 7, "the previous index is kept");
    cmd(&dir).arg("doctor").assert().code(0);
}

#[test]
fn restore_and_verify_refuse_a_damaged_backup_with_exit_2() {
    let dir = setup();
    add_docs(&dir, 0, 4);
    let file = dir.path().join("my.backup");
    cmd(&dir)
        .args(["backup", "create"])
        .arg(&file)
        .assert()
        .success();
    let mut bytes = std::fs::read(&file).unwrap();
    let last = bytes.len() - 1;
    bytes[last] ^= 0xFF;
    std::fs::write(&file, &bytes).unwrap();
    let before = std::fs::read(db(&dir)).unwrap();
    let verify = cmd(&dir)
        .args(["backup", "verify"])
        .arg(&file)
        .assert()
        .code(2);
    assert!(err(&verify).contains("checksum"), "{}", err(&verify));
    cmd(&dir).arg("restore").arg(&file).assert().code(2);
    assert_eq!(std::fs::read(db(&dir)).unwrap(), before);
}

#[test]
fn restore_refuses_while_another_process_has_the_index_open() {
    let dir = setup();
    add_docs(&dir, 0, 2);
    let file = dir.path().join("my.backup");
    cmd(&dir)
        .args(["backup", "create"])
        .arg(&file)
        .assert()
        .success();
    // An `mcp` or `api` process would hold the index like this.
    let held = Store::open(&db(&dir)).unwrap();
    let refused = cmd(&dir).arg("restore").arg(&file).assert().code(2);
    assert!(err(&refused).contains("open"), "{}", err(&refused));
    assert_eq!(doc_count(&db(&dir)), 2);
    drop(held);
    cmd(&dir).arg("restore").arg(&file).assert().success();
}

#[cfg(unix)]
#[test]
fn restore_refuses_while_a_core_runs() {
    use std::process::Stdio;
    use std::time::{Duration, Instant};
    let dir = setup();
    add_docs(&dir, 0, 2);
    let file = dir.path().join("my.backup");
    cmd(&dir)
        .args(["backup", "create"])
        .arg(&file)
        .assert()
        .success();
    let mut core = command(&dir)
        .env("FURROWLY_SERVE_IDLE_SECS", "60")
        .arg("serve")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let sock = dir.path().join("run").join("core.sock");
    let end = Instant::now() + Duration::from_secs(20);
    while !sock.exists() && Instant::now() < end {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(sock.exists(), "the core did not start");
    let refused = cmd(&dir).arg("restore").arg(&file).assert().code(2);
    core.kill().unwrap();
    core.wait().unwrap();
    assert!(
        err(&refused).contains("core is running"),
        "{}",
        err(&refused)
    );
    assert_eq!(doc_count(&db(&dir)), 2);
}

fn configured(extra: &str) -> TempDir {
    let dir = setup();
    std::fs::write(
        dir.path().join("furrowly.toml"),
        format!("[api]\nport = {}\n{extra}\n", free_port()),
    )
    .unwrap();
    dir
}

const PROVIDERS: &str = r#"
[[providers]]
type = "brave"
api_key = "FAKEBRAVEKEY-not-a-real-key-12345"
[[providers]]
type = "searxng"
base_url = "http://127.0.0.1:9/search?api_key=FAKESEARXKEY-not-real"
"#;

fn check_status<'a>(value: &'a Value, name: &str) -> &'a Value {
    &value["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap()["status"]
}

#[test]
fn doctor_offline_untested_and_redacted() {
    let dir = configured(PROVIDERS);
    add_docs(&dir, 0, 1);
    let result = cmd(&dir).args(["doctor", "--json"]).assert().code(0);
    let output = out(&result);
    let value: Value = serde_json::from_str(&output).unwrap();
    for name in ["core_socket", "provider_probe", "provider_breaker"] {
        assert_eq!(check_status(&value, name), "UNTESTED");
    }
    assert_eq!(check_status(&value, "providers"), "OK");
    assert!(value["counters"].is_object());
    for secret in ["FAKEBRAVEKEY-not-a-real-key-12345", "FAKESEARXKEY-not-real"] {
        assert!(!format!("{}{}", output, err(&result)).contains(secret));
    }
}

#[test]
fn doctor_export_redacted_and_no_overwrite() {
    let dir = configured(PROVIDERS);
    add_docs(&dir, 0, 1);
    let path = dir.path().join("diag.json");
    cmd(&dir)
        .args(["doctor", "--export"])
        .arg(&path)
        .assert()
        .code(0);
    let contents = std::fs::read_to_string(&path).unwrap();
    let value: Value = serde_json::from_str(&contents).unwrap();
    assert!(value.get("doctor").is_some() && value.get("logs").is_some());
    for secret in [
        "FAKEBRAVEKEY-not-a-real-key-12345",
        "FAKESEARXKEY-not-real",
        "api_key=FAKESEARX",
    ] {
        assert!(!contents.contains(secret));
    }
    cmd(&dir)
        .args(["doctor", "--export"])
        .arg(&path)
        .assert()
        .code(3);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
}

#[test]
fn doctor_network_probe_broken_provider_degraded() {
    let dir = configured("[[providers]]\ntype = \"searxng\"\nbase_url = \"http://127.0.0.1:9\"\n");
    add_docs(&dir, 0, 1);
    let result = cmd(&dir)
        .args(["doctor", "--json", "--network"])
        .assert()
        .code(1);
    let value: Value = serde_json::from_str(&out(&result)).unwrap();
    assert_eq!(check_status(&value, "provider_probe"), "DEGRADED");
}

#[test]
fn doctor_missing_models_degraded() {
    let dir = configured("[semantic]\nenabled = true\n[rerank]\nenabled = true\n");
    add_docs(&dir, 0, 1);
    let result = cmd(&dir).args(["doctor", "--json"]).assert().code(1);
    let value: Value = serde_json::from_str(&out(&result)).unwrap();
    assert_eq!(check_status(&value, "models_workers"), "DEGRADED");
}

#[test]
fn doctor_broken_db_never_panics() {
    let dir = setup();
    std::fs::write(db(&dir), "this is not a sqlite database at all........").unwrap();
    let result = cmd(&dir).args(["doctor", "--json"]).assert();
    let code = result.get_output().status.code().unwrap();
    assert!((2..=3).contains(&code));
    let all = format!("{}{}", out(&result), err(&result));
    assert!(!all.contains("panic"), "{all}");
}

#[test]
fn doctor_network_probe_hides_a_secret_in_the_provider_url() {
    let dir = configured(
        "[[providers]]\ntype = \"searxng\"\nbase_url = \"http://127.0.0.1:9/?api_key=FAKEPROBEKEY-not-real\"\n",
    );
    add_docs(&dir, 0, 1);
    let path = dir.path().join("probe.json");
    let result = cmd(&dir)
        .args(["doctor", "--json", "--network", "--export"])
        .arg(&path)
        .assert()
        .code(1);
    let all = format!(
        "{}{}{}",
        out(&result),
        err(&result),
        std::fs::read_to_string(&path).unwrap()
    );
    assert!(!all.contains("FAKEPROBEKEY"), "{all}");
}

#[test]
fn doctor_export_redacts_secrets_already_in_the_log() {
    let dir = configured(PROVIDERS);
    add_docs(&dir, 0, 1);
    let logs = dir.path().join("logs");
    std::fs::create_dir_all(&logs).unwrap();
    let lines = [
        r#"{"ts":1,"event":"scrape","host":"h","url":"HTTPS://h/p?token=FAKELOGSECRET1","brave_api_key":"FAKELOGSECRET2"}"#,
        "plain line: Authorization: Basic FAKELOGSECRET3 and (https://u:FAKELOGSECRET4@h/x?k=FAKELOGSECRET5)",
        r#"{"ts":2,"event":"x","message":"x-subscription-token: FAKELOGSECRET6"}"#,
    ];
    std::fs::write(logs.join("furrowly.jsonl"), lines.join("\n") + "\n").unwrap();
    let path = dir.path().join("diag.json");
    cmd(&dir)
        .args(["doctor", "--export"])
        .arg(&path)
        .assert()
        .code(0);
    let contents = std::fs::read_to_string(&path).unwrap();
    assert!(
        contents.contains("scrape"),
        "the log lines were not exported"
    );
    assert!(!contents.contains("FAKELOGSECRET"), "{contents}");
}

#[test]
fn status_json_includes_counters() {
    let dir = setup();
    add_docs(&dir, 0, 1);
    let result = cmd(&dir).args(["status", "--json"]).assert().code(0);
    let value: Value = serde_json::from_str(&out(&result)).unwrap();
    assert!(value["counters"].is_object());
    assert!(value["counters"].get("cache_hits").is_some());
}
