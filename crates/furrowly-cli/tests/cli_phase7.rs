//! Phase 7 CLI tests: monitors (`furrowly monitor ...`, the monitor tools and the core's idle
//! rule). Every test uses isolated data, config and home directories; the page tests reach a
//! wiremock site on loopback. A `monitor add` would start a detached core, which these tests
//! switch off (debug builds only) so none outlives the test.

#[cfg(unix)]
use std::io::{Read, Write};
use std::net::TcpListener;
#[cfg(unix)]
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Command;

use assert_cmd::Command as Cli;
use rmcp::ServiceExt;
use rmcp::model::CallToolRequestParams;
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const NOTICE: &str = "Monitors run while the Furrowly core is running (furrowly serve).";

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

/// Adds a monitor and returns its id (the first word of the `Added monitor <id> ...` line).
fn add(dir: &TempDir, args: &[&str]) -> String {
    let assert = cmd(dir)
        .args(["monitor", "add"])
        .args(args)
        .assert()
        .success();
    let out = stdout(&assert);
    assert!(out.contains(NOTICE), "{out}");
    out.lines()
        .next()
        .and_then(|line| line.strip_prefix("Added monitor "))
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("no id in {out:?}"))
        .to_owned()
}

async fn site() -> MockServer {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "<html><head><title>Watched</title></head><body><main><h1>Watched page</h1>\
             <p>This paragraph is long enough to be kept as the main content of the page \
             and to give the monitor something to compare later on.</p></main></body></html>",
            "text/html; charset=utf-8",
        ))
        .mount(&site)
        .await;
    site
}

#[tokio::test(flavor = "multi_thread")]
async fn monitor_add_list_rm_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let site = site().await;
    let url = format!("{}/page", site.uri());
    let id = add(&dir, &[&url, "--every", "1h", "--min-change", "20"]);

    let listed = stdout(&cmd(&dir).args(["monitor", "list"]).assert().success());
    assert!(listed.contains(&id) && listed.contains(&url), "{listed}");

    cmd(&dir).args(["monitor", "rm", &id]).assert().success();
    let listed = stdout(&cmd(&dir).args(["monitor", "list"]).assert().success());
    assert!(!listed.contains(&id), "{listed}");
    // A second removal is "not found", not a silent success.
    let again = cmd(&dir).args(["monitor", "rm", &id]).assert().failure();
    assert!(stderr(&again).contains("not found"), "{}", stderr(&again));
}

#[tokio::test(flavor = "multi_thread")]
async fn monitor_check_due_runs_once_and_exits() {
    let dir = tempfile::tempdir().unwrap();
    let site = site().await;
    let url = format!("{}/page", site.uri());
    let id = add(&dir, &[&url]);

    let checked = stdout(
        &cmd(&dir)
            .args(["monitor", "check", "--due"])
            .assert()
            .success(),
    );
    assert!(checked.contains("baseline"), "{checked}");
    let log = stdout(
        &cmd(&dir)
            .args(["monitor", "log", &id, "--json"])
            .assert()
            .success(),
    );
    let events: Value = serde_json::from_str(log.trim()).unwrap();
    assert_eq!(events[0]["kind"], "baseline", "{events}");
    assert_eq!(events.as_array().unwrap().len(), 1);
    // Nothing is due straight after.
    let again = stdout(
        &cmd(&dir)
            .args(["monitor", "check", "--due"])
            .assert()
            .success(),
    );
    assert!(!again.contains("baseline"), "{again}");
}

#[tokio::test(flavor = "multi_thread")]
async fn monitor_check_by_id_runs_now() {
    let dir = tempfile::tempdir().unwrap();
    let site = site().await;
    let id = add(&dir, &[&format!("{}/page", site.uri())]);
    let checked = stdout(&cmd(&dir).args(["monitor", "check", &id]).assert().success());
    assert!(checked.contains("baseline"), "{checked}");
}

#[test]
fn duration_parsing() {
    let dir = tempfile::tempdir().unwrap();
    for bad in ["10s", "5m", "14m", "soon", "0d", ""] {
        let out = cmd(&dir)
            .args(["monitor", "add", "https://example.com/", "--every", bad])
            .assert()
            .code(2);
        assert!(
            stderr(&out).contains("minimum is 15m"),
            "{bad}: {}",
            stderr(&out)
        );
    }
    for good in ["15m", "1h", "6h", "1d", "7d"] {
        cmd(&dir)
            .args(["monitor", "add", "https://example.com/", "--every", good])
            .assert()
            .success();
    }
    let listed = stdout(&cmd(&dir).args(["monitor", "list"]).assert().success());
    for shown in ["15m", "1h", "6h", "1d", "7d"] {
        assert!(
            listed.contains(&format!("every {shown}")),
            "{shown}: {listed}"
        );
    }
}

#[test]
fn add_needs_exactly_one_of_url_and_query() {
    let dir = tempfile::tempdir().unwrap();
    cmd(&dir).args(["monitor", "add"]).assert().failure();
    cmd(&dir)
        .args(["monitor", "add", "https://example.com/", "--query", "x"])
        .assert()
        .failure();
    cmd(&dir)
        .args(["monitor", "add", "--query", "rust release notes"])
        .assert()
        .success();
}

#[test]
fn webhook_to_private_address_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let out = cmd(&dir)
        .args([
            "monitor",
            "add",
            "https://example.com/",
            "--webhook",
            "http://127.0.0.1:9/x",
        ])
        .assert()
        .code(2);
    assert!(stderr(&out).contains("webhook"), "{}", stderr(&out));
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_lists_monitor_tools() {
    let dir = tempfile::tempdir().unwrap();
    let client = mcp_client(&dir).await;
    let names: Vec<String> = client
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect();
    for tool in [
        "monitor_add",
        "monitor_check",
        "monitor_list",
        "monitor_log",
        "monitor_remove",
    ] {
        assert!(names.iter().any(|n| n == tool), "{tool}: {names:?}");
    }
    let tools = client.list_all_tools().await.unwrap();
    let add = tools.iter().find(|t| t.name == "monitor_add").unwrap();
    assert!(
        add.description
            .as_deref()
            .unwrap_or_default()
            .contains("Watches a page or search on a schedule while the Furrowly core runs."),
    );
    client.cancel().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_monitor_tools_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let site = site().await;
    let client = mcp_client(&dir).await;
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
    let added = call(
        "monitor_add",
        json!({"url": format!("{}/page", site.uri()), "interval_secs": 3600}),
    )
    .await;
    assert_ne!(added.is_error, Some(true), "{:?}", text(&added));
    let meta: Value = serde_json::from_str(text(&added).last().unwrap()).unwrap();
    let id = meta["monitor"]["id"].as_str().unwrap().to_owned();

    let checked = call("monitor_check", json!({"id": id})).await;
    let meta: Value = serde_json::from_str(text(&checked).last().unwrap()).unwrap();
    assert_eq!(meta["verdict"], "baseline", "{meta}");

    let log = call("monitor_log", json!({"id": id})).await;
    let blocks = text(&log);
    assert_eq!(blocks.len(), 1, "{blocks:?}");
    assert!(
        blocks[0].starts_with("Untrusted web content from 1 sources gathered by Furrowly, "),
        "{}",
        blocks[0]
    );

    let listed = call("monitor_list", json!({})).await;
    let meta: Value = serde_json::from_str(text(&listed).last().unwrap()).unwrap();
    assert_eq!(meta["monitors"].as_array().unwrap().len(), 1);

    let removed = call("monitor_remove", json!({"id": id})).await;
    let meta: Value = serde_json::from_str(text(&removed).last().unwrap()).unwrap();
    assert_eq!(meta["removed"], true);
    client.cancel().await.unwrap();
}

async fn mcp_client(dir: &TempDir) -> rmcp::service::RunningService<rmcp::RoleClient, ()> {
    let bin = assert_cmd::cargo::cargo_bin("furrowly");
    let config = config_in(dir);
    let transport = TokioChildProcess::new(tokio::process::Command::new(bin).configure(|cmd| {
        cmd.env("FURROWLY_DATA_DIR", dir.path())
            .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
            .env("FURROWLY_TEST_ALLOW_PRIVATE", "1")
            .arg("--config")
            .arg(config)
            .arg("mcp");
    }))
    .expect("spawn furrowly mcp");
    ().serve(transport).await.expect("initialize")
}

/// `furrowly serve` as a child on the test's private socket and API port.
#[cfg(unix)]
mod serve_core {
    use std::os::unix::net::UnixStream;
    use std::process::{Child, Stdio};
    use std::time::{Duration, Instant};

    use super::*;

    struct Core {
        child: Child,
        dir: TempDir,
    }

    impl Drop for Core {
        fn drop(&mut self) {
            self.child.kill().ok();
            self.child.wait().ok();
        }
    }

    fn start(dir: TempDir, idle_secs: &str) -> Core {
        let mut command = Command::new(env!("CARGO_BIN_EXE_furrowly"));
        isolate(&mut command, &dir);
        let child = command
            .env("FURROWLY_SERVE_IDLE_SECS", idle_secs)
            .arg("serve")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn furrowly serve");
        Core { child, dir }
    }

    fn api_port(dir: &TempDir) -> u16 {
        let text = std::fs::read_to_string(dir.path().join("furrowly.toml")).unwrap();
        let line = text.lines().find(|l| l.starts_with("port = ")).unwrap();
        line["port = ".len()..].trim().parse().unwrap()
    }

    /// The HTTP side (and with it the monitor runner) is up once `/api/v1/ping` answers.
    fn wait_ready(core: &mut Core) {
        let port = api_port(&core.dir);
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            assert!(core.child.try_wait().unwrap().is_none(), "serve exited");
            if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let req = format!(
                    "GET /api/v1/ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
                );
                if stream.write_all(req.as_bytes()).is_ok() {
                    let mut reply = String::new();
                    if stream.read_to_string(&mut reply).is_ok()
                        && reply.starts_with("HTTP/1.1 200")
                    {
                        return;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the API never answered ping");
    }

    #[test]
    fn serve_stays_up_with_enabled_monitor() {
        let dir = tempfile::tempdir().unwrap();
        add(&dir, &["http://127.0.0.1:9/never", "--every", "1d"]);
        let mut core = start(dir, "2");
        wait_ready(&mut core);
        std::thread::sleep(Duration::from_secs(5));
        assert!(
            core.child.try_wait().unwrap().is_none(),
            "the core idle-exited with an enabled monitor"
        );
        assert!(UnixStream::connect(core.dir.path().join("run").join("core.sock")).is_ok());
    }

    #[test]
    fn serve_still_idles_out_without_monitors() {
        let dir = tempfile::tempdir().unwrap();
        let mut core = start(dir, "1");
        wait_ready(&mut core);
        let end = Instant::now() + Duration::from_secs(6);
        while Instant::now() < end {
            if core.child.try_wait().unwrap().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        panic!("the core never idle-exited");
    }

    #[test]
    fn check_due_refuses_while_a_core_runs_monitors() {
        let dir = tempfile::tempdir().unwrap();
        add(&dir, &["http://127.0.0.1:9/never", "--every", "1d"]);
        let mut core = start(dir, "600");
        wait_ready(&mut core);
        let out = cmd(&core.dir)
            .args(["monitor", "check", "--due"])
            .assert()
            .code(2);
        let err = stderr(&out);
        assert!(err.contains("running"), "{err}");
    }
}
