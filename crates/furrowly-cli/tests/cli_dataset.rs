//! `furrowly dataset ...` and the dataset tools. Every test uses isolated data, config and home
//! directories; the page tests reach a wiremock site on loopback. A dataset job runs in the
//! core, so the end-to-end test starts `furrowly serve` first.

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
#[cfg(unix)]
use std::time::Duration;

use assert_cmd::Command as Cli;
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};
use serde_json::{Value, json};
use tempfile::TempDir;

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// A config with no inter-request delay and a free API port.
fn config_in(dir: &TempDir) -> PathBuf {
    let path = dir.path().join("furrowly.toml");
    if !path.exists() {
        let port = free_port();
        std::fs::write(
            &path,
            format!("[api]\nport = {port}\n[crawl]\nper_host_delay_ms = 0\n"),
        )
        .unwrap();
    }
    path
}

fn isolate(command: &mut Command, dir: &TempDir) {
    command
        .env("FURROWLY_DATA_DIR", dir.path())
        .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
        .env("FURROWLY_SOCKET", dir.path().join("run").join("core.sock"))
        .env("HOME", dir.path().join("home"))
        .env("USERPROFILE", dir.path().join("home"))
        .env("FURROWLY_TEST_ALLOW_PRIVATE", "1")
        .env("FURROWLY_TEST_NO_SERVICE_MANAGER", "1")
        .env("FURROWLY_TEST_NO_DETACH", "1")
        .env_remove("FURROWLY_API_TOKEN")
        .env_remove("FURROWLY_SERVE_IDLE_SECS")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("APPDATA")
        .env_remove("LOCALAPPDATA")
        .arg("--config")
        .arg(config_in(dir));
}

fn cmd(dir: &TempDir) -> Cli {
    let mut command = Command::new(env!("CARGO_BIN_EXE_furrowly"));
    isolate(&mut command, dir);
    Cli::from_std(command)
}

fn stdout(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stdout).into_owned()
}

fn stderr(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stderr).into_owned()
}

const START: [&str; 6] = [
    "dataset",
    "start",
    "companies and cities",
    "--key",
    "name",
    "--seed",
];

/// Queues a dataset (no core runs it) and returns its id.
fn queue(dir: &TempDir, extra: &[&str]) -> String {
    let out = stdout(
        &cmd(dir)
            .args(START)
            .arg("https://example.com/list")
            .args(["--field", "name:string", "--field", "city:string"])
            .args(extra)
            .assert()
            .success(),
    );
    out.lines()
        .next()
        .and_then(|line| line.strip_prefix("Started dataset "))
        .unwrap_or_else(|| panic!("no id in {out:?}"))
        .trim()
        .to_owned()
}

#[test]
fn field_flags_build_schema() {
    let dir = tempfile::tempdir().unwrap();
    let id = stdout(
        &cmd(&dir)
            .args(START)
            .arg("https://example.com/list")
            .args([
                "--query",
                "companies",
                "--max-rows",
                "7",
                "--max-time",
                "5m",
            ])
            .args(["--field", "name:string", "--field", "site:url"])
            .args(["--field", "staff:integer", "--field", "rating:number"])
            .args(["--field", "public:boolean", "--llm"])
            .assert()
            .success(),
    );
    let id = id
        .lines()
        .next()
        .unwrap()
        .trim_start_matches("Started dataset ");
    let status = stdout(
        &cmd(&dir)
            .args(["jobs", "status", id, "--json"])
            .assert()
            .success(),
    );
    let job: Value = serde_json::from_str(&status).unwrap();
    let request = &job["request"];
    assert_eq!(request["key"], "name");
    assert_eq!(request["queries"], json!(["companies"]));
    assert_eq!(request["seed_urls"], json!(["https://example.com/list"]));
    assert_eq!(request["max_rows"], 7);
    assert_eq!(request["max_seconds"], 300);
    assert_eq!(request["use_llm"], true);
    let props = &request["schema"]["properties"];
    assert_eq!(props["name"], json!({"type": "string"}));
    assert_eq!(props["site"], json!({"type": "string", "format": "uri"}));
    assert_eq!(props["staff"], json!({"type": "integer"}));
    assert_eq!(props["rating"], json!({"type": "number"}));
    assert_eq!(props["public"], json!({"type": "boolean"}));
}

#[test]
fn bad_field_flags_exit_2() {
    let dir = tempfile::tempdir().unwrap();
    for bad in ["name", "name:text", ":string"] {
        let out = cmd(&dir)
            .args(START)
            .arg("https://example.com/list")
            .args(["--field", bad])
            .assert()
            .code(2);
        assert!(stderr(&out).contains("--field"), "{bad}: {}", stderr(&out));
    }
}

#[test]
fn over_cap_is_a_clear_error() {
    let dir = tempfile::tempdir().unwrap();
    let out = cmd(&dir)
        .args(START)
        .arg("https://example.com/list")
        .args(["--field", "name:string", "--max-fetches", "5000"])
        .assert()
        .code(2);
    assert!(
        stderr(&out).contains("max_fetches must be at most 2000"),
        "{}",
        stderr(&out)
    );
    // Nothing was queued.
    let jobs = stdout(&cmd(&dir).args(["jobs", "ls"]).assert().success());
    assert!(jobs.contains("No jobs"), "{jobs}");
}

#[test]
fn export_refuses_to_overwrite_without_force() {
    let dir = tempfile::tempdir().unwrap();
    let id = queue(&dir, &[]);
    let file = dir.path().join("out.csv");
    cmd(&dir)
        .args(["dataset", "export", &id, "--out"])
        .arg(&file)
        .assert()
        .success();
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        "name,name__source,city,city__source\n"
    );
    cmd(&dir)
        .args(["dataset", "export", &id, "--out"])
        .arg(&file)
        .assert()
        .code(2);
    cmd(&dir)
        .args(["dataset", "export", &id, "--no-sources", "--force", "--out"])
        .arg(&file)
        .assert()
        .success();
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "name,city\n");
    let json = stdout(
        &cmd(&dir)
            .args(["dataset", "export", &id, "--format", "json"])
            .assert()
            .success(),
    );
    let value: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["columns"], json!(["name", "city"]));
    cmd(&dir)
        .args(["dataset", "status", "no-such-id"])
        .assert()
        .code(2);
}

#[test]
fn cancel_stops_a_queued_dataset() {
    let dir = tempfile::tempdir().unwrap();
    let id = queue(&dir, &[]);
    cmd(&dir)
        .args(["dataset", "cancel", &id])
        .assert()
        .success();
    let status = stdout(
        &cmd(&dir)
            .args(["dataset", "status", &id])
            .assert()
            .success(),
    );
    assert!(status.contains("status: cancelled"), "{status}");
    cmd(&dir)
        .args(["dataset", "cancel", &id])
        .assert()
        .failure();
}

#[cfg(unix)]
mod serve_core {
    use std::process::Stdio;
    use std::time::Instant;

    use wiremock::matchers::{method, path, path_regex};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    struct Core {
        child: std::process::Child,
    }

    impl Drop for Core {
        fn drop(&mut self) {
            self.child.kill().ok();
            self.child.wait().ok();
        }
    }

    fn start(dir: &TempDir) -> Core {
        let mut command = Command::new(env!("CARGO_BIN_EXE_furrowly"));
        isolate(&mut command, dir);
        let child = command
            .env("FURROWLY_SERVE_IDLE_SECS", "600")
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn furrowly serve");
        let mut core = Core { child };
        let text = std::fs::read_to_string(dir.path().join("furrowly.toml")).unwrap();
        let line = text.lines().find(|l| l.starts_with("port = ")).unwrap();
        let port: u16 = line["port = ".len()..].trim().parse().unwrap();
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            assert!(core.child.try_wait().unwrap().is_none(), "serve exited");
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return core;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the API never listened");
    }

    fn html(body: String) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_raw(body.into_bytes(), "text/html; charset=utf-8")
    }

    /// A header table of three companies, each name linking to its page.
    async fn site() -> MockServer {
        let site = MockServer::start().await;
        let rows: String = (0..3)
            .map(|i| {
                format!("<tr><td><a href=\"/co/{i}\">Company {i}</a></td><td>City {i}</td></tr>")
            })
            .collect();
        Mock::given(method("GET"))
            .and(path("/list"))
            .respond_with(html(format!(
                "<html><head><title>Companies</title></head><body><h1>Companies</h1>\
                 <table><tr><th>Name</th><th>City</th></tr>{rows}</table></body></html>"
            )))
            .mount(&site)
            .await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/co/\d+$"))
            .respond_with(html(
                "<html><head><title>Company</title></head><body><article><h1>Company</h1>\
                 <p>A company page with enough words to be a real document for the extractor.</p>\
                 </article></body></html>"
                    .to_owned(),
            ))
            .mount(&site)
            .await;
        site
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn dataset_start_wait_export_csv() {
        let dir = tempfile::tempdir().unwrap();
        let site = site().await;
        let _core = start(&dir);
        let list = format!("{}/list", site.uri());
        let started = cmd(&dir)
            .args(["dataset", "start", "companies and cities", "--key", "name"])
            .args(["--field", "name:string", "--field", "city:string"])
            .args(["--seed", &list, "--max-fetches", "20", "--max-time", "1m"])
            .arg("--wait")
            .timeout(Duration::from_secs(90))
            .assert()
            .success();
        let out = stdout(&started);
        assert!(out.contains("completed: 3 rows"), "{out}");
        assert!(stderr(&started).contains("3 rows"), "{}", stderr(&started));
        let id = out
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("Started dataset "))
            .unwrap()
            .trim()
            .to_owned();

        let csv = stdout(
            &cmd(&dir)
                .args(["dataset", "export", &id, "--format", "csv"])
                .assert()
                .success(),
        );
        let mut lines = csv.lines();
        assert_eq!(lines.next(), Some("name,name__source,city,city__source"));
        let rows: Vec<&str> = lines.collect();
        assert_eq!(rows.len(), 3, "{csv}");
        for (i, row) in rows.iter().enumerate() {
            assert!(row.starts_with(&format!("Company {i},")), "{row}");
            assert!(row.contains(&format!("City {i}")), "{row}");
            assert!(row.contains(&list), "{row}");
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_dataset_get_has_untrusted_header() {
    let dir = tempfile::tempdir().unwrap();
    let bin = assert_cmd::cargo::cargo_bin("furrowly");
    let config = config_in(&dir);
    let transport = TokioChildProcess::new(tokio::process::Command::new(bin).configure(|cmd| {
        cmd.env("FURROWLY_DATA_DIR", dir.path())
            .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
            .env("FURROWLY_SOCKET", dir.path().join("run").join("core.sock"))
            .env("HOME", dir.path().join("home"))
            .env("USERPROFILE", dir.path().join("home"))
            .env("FURROWLY_TEST_ALLOW_PRIVATE", "1")
            .env("FURROWLY_TEST_NO_SERVICE_MANAGER", "1")
            .env("FURROWLY_TEST_NO_DETACH", "1")
            .arg("--config")
            .arg(config)
            .arg("mcp");
    }))
    .expect("spawn furrowly mcp");
    let client = ().serve(transport).await.expect("initialize");
    let call = |name: &'static str, args: Value| {
        let client = &client;
        async move {
            let mut params = CallToolRequestParams::new(name);
            if let Value::Object(map) = args {
                params = params.with_arguments(map);
            }
            client.call_tool(params).await.expect("tool call")
        }
    };
    let text = |result: &rmcp::model::CallToolResult| -> Vec<String> {
        result
            .content
            .iter()
            .map(|c| c.as_text().unwrap().text.clone())
            .collect()
    };
    let tools = client.list_all_tools().await.unwrap();
    let start = tools.iter().find(|t| t.name == "dataset_start").unwrap();
    assert_eq!(
        start.description.as_deref(),
        Some(
            "Builds a table of entities from search results and pages, as a background job. No AI unless use_llm is true and an LLM is configured."
        )
    );

    let started = call(
        "dataset_start",
        json!({
            "description": "companies",
            "seed_urls": ["https://example.com/list"],
            "schema": {"type": "object", "properties": {
                "name": {"type": "string"}, "city": {"type": "string"}}},
            "key": "name",
        }),
    )
    .await;
    assert_ne!(started.is_error, Some(true), "{:?}", text(&started));
    let meta: Value = serde_json::from_str(text(&started).last().unwrap()).unwrap();
    let id = meta["id"].as_str().unwrap().to_owned();

    let got = call("dataset_get", json!({"id": id})).await;
    let blocks = text(&got);
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(
        blocks[0].starts_with("Untrusted web content from 0 sources gathered by Furrowly, "),
        "{}",
        blocks[0]
    );
    let body = blocks[0].split_once("\n\n").unwrap().1;
    let parsed: Value = serde_json::from_str(body).unwrap();
    assert_eq!(parsed["dataset"]["columns"], json!(["name", "city"]));
    assert_eq!(parsed["status"], "queued");

    let csv = call("dataset_get", json!({"id": id, "format": "csv"})).await;
    let blocks = text(&csv);
    assert!(blocks[0].starts_with("Untrusted web content from 0 sources"));
    assert!(
        blocks[0].ends_with("\n\nname,name__source,city,city__source\n"),
        "{}",
        blocks[0]
    );

    let over = call("dataset_get", json!({"id": id, "max_rows_returned": 1001})).await;
    assert_eq!(over.is_error, Some(true));
    let missing = call("dataset_get", json!({"id": "nope"})).await;
    assert_eq!(missing.is_error, Some(true));

    let cancelled = call("dataset_cancel", json!({"id": id})).await;
    let meta: Value = serde_json::from_str(text(&cancelled).last().unwrap()).unwrap();
    assert_eq!(meta["cancelled"], true);
    client.cancel().await.unwrap();
}

#[cfg(unix)]
#[test]
fn export_force_refuses_a_symlink_and_files_are_private() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let dir = tempfile::tempdir().unwrap();
    let id = queue(&dir, &[]);
    let target = dir.path().join("target.txt");
    std::fs::write(&target, "keep").unwrap();
    let link = dir.path().join("link.csv");
    symlink(&target, &link).unwrap();
    for force in [false, true] {
        let mut c = cmd(&dir);
        c.args(["dataset", "export", &id, "--out"]).arg(&link);
        if force {
            c.arg("--force");
        }
        c.assert().code(2);
    }
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
    let file = dir.path().join("out.csv");
    cmd(&dir)
        .args(["dataset", "export", &id, "--out"])
        .arg(&file)
        .assert()
        .success();
    let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    // A path that cannot be created is a usage error too.
    cmd(&dir)
        .args(["dataset", "export", &id, "--out"])
        .arg(dir.path().join("no-such-dir").join("x.csv"))
        .assert()
        .code(2);
}

/// The status surface says an interrupted job will resume, and a job that ran out of recoveries
/// failed and why.
#[test]
fn jobs_status_shows_recovery_states() {
    use furrowly_core::jobs::JobStatus;
    let dir = tempfile::tempdir().unwrap();
    let id = stdout(
        &cmd(&dir)
            .args(START)
            .arg("https://example.com/list")
            .args(["--query", "companies", "--field", "name:string"])
            .assert()
            .success(),
    );
    let id = id
        .lines()
        .next()
        .unwrap()
        .trim_start_matches("Started dataset ")
        .to_owned();
    let mut store = furrowly_core::store::Store::open(&dir.path().join("furrowly.db")).unwrap();
    let mut crash = || {
        store
            .set_job_status(&id, JobStatus::Running, None, 1, 60)
            .unwrap();
        store.recover_jobs().unwrap();
    };
    crash();
    let text = stdout(&cmd(&dir).args(["jobs", "status", &id]).assert().success());
    assert!(text.contains("status: interrupted"), "{text}");
    assert!(text.contains("recoveries: 1 of 3"), "{text}");
    assert!(text.contains("resumes the remaining items"), "{text}");

    crash();
    crash();
    crash();
    let text = stdout(&cmd(&dir).args(["jobs", "status", &id]).assert().success());
    assert!(text.contains("status: failed"), "{text}");
    assert!(text.contains("recoveries: 3 of 3"), "{text}");
    assert!(
        text.contains("error: interrupted: exceeded 3 recoveries"),
        "{text}"
    );
    let json = stdout(
        &cmd(&dir)
            .args(["jobs", "status", &id, "--json"])
            .assert()
            .success(),
    );
    let job: Value = serde_json::from_str(&json).unwrap();
    assert_eq!(
        (job["recoveries"].as_u64(), job["max_recoveries"].as_u64()),
        (Some(3), Some(3))
    );
}
