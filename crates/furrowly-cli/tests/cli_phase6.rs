//! Phase 6 CLI tests: API and token, jobs, browser profiles, site map, extraction and the
//! search/fetch flags. Every test uses isolated data, config and home directories; only the
//! map and extract tests reach a wiremock site on loopback.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStderr, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use assert_cmd::Command as Cli;
use furrowly_core::browser::discover::NOT_FOUND_MESSAGE;
use serde_json::Value;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

/// A command isolated from the user's config, data, browsers and secrets.
fn cmd_with(dir: &TempDir, config: &Path) -> Cli {
    let mut command = Cli::cargo_bin("furrowly").unwrap();
    command
        .env("FURROWLY_DATA_DIR", dir.path())
        .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
        .env("HOME", dir.path().join("home"))
        .env("USERPROFILE", dir.path().join("home"))
        // Debug builds only: lets the map and extract tests use a wiremock site on loopback.
        .env("FURROWLY_TEST_ALLOW_PRIVATE", "1")
        .env_remove("FURROWLY_API_TOKEN")
        .env_remove("FURROWLY_LLM_API_KEY")
        .env_remove("FURROWLY_RAINDROP_TOKEN")
        .env_remove("FURROWLY_GITHUB_TOKEN")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("APPDATA")
        .env_remove("LOCALAPPDATA")
        .arg("--config")
        .arg(config);
    command
}

fn default_cfg(dir: &TempDir) -> std::path::PathBuf {
    let cfg = dir.path().join("absent.toml");
    if !cfg.exists() {
        let _ = std::fs::write(&cfg, "");
    }
    cfg
}

fn cmd(dir: &TempDir) -> Cli {
    cmd_with(dir, &default_cfg(dir))
}

fn stdout(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stdout).into_owned()
}

fn stderr(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stderr).into_owned()
}

/// A config with no inter-request delay, so the map tests stay fast.
fn test_config(dir: &TempDir) -> PathBuf {
    let path = dir.path().join("furrowly.toml");
    std::fs::write(&path, "[crawl]\nper_host_delay_ms = 0\n").unwrap();
    path
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

struct Api {
    child: Child,
    stdout: BufReader<ChildStdout>,
    stderr: ChildStderr,
    line: String,
}

fn start_api(dir: &TempDir, config: &Path, port: u16) -> Api {
    let mut child = Command::new(env!("CARGO_BIN_EXE_furrowly"))
        .env("FURROWLY_DATA_DIR", dir.path())
        .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
        .env("HOME", dir.path().join("home"))
        .env("FURROWLY_TEST_ALLOW_PRIVATE", "1")
        .env_remove("FURROWLY_API_TOKEN")
        .env_remove("FURROWLY_LLM_API_KEY")
        .arg("--config")
        .arg(config)
        .args(["api", "--port", &port.to_string()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn furrowly api");
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut stderr = child.stderr.take().unwrap();
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    if line.is_empty() {
        let mut err = String::new();
        stderr.read_to_string(&mut err).unwrap();
        panic!("api exited before printing its address: {err}");
    }
    Api {
        child,
        stdout,
        stderr,
        line,
    }
}

impl Api {
    /// Kills the server and returns whatever it printed after the address line, plus stderr.
    fn stop(mut self) -> (String, String) {
        self.child.kill().ok();
        self.child.wait().ok();
        let mut out = String::new();
        self.stdout.read_to_string(&mut out).ok();
        let mut err = String::new();
        self.stderr.read_to_string(&mut err).ok();
        (out, err)
    }
}

fn ping(port: u16) -> Option<String> {
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(500)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    write!(
        stream,
        "GET /api/v1/ping HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    )
    .ok()?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).ok()?;
    Some(reply)
}

fn wait_ping(port: u16) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(reply) = ping(port)
            && reply.contains("200 OK")
        {
            return reply;
        }
        assert!(Instant::now() < deadline, "no ping reply on port {port}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn api_token_prints_43_chars_and_rotates() {
    let dir = tempfile::tempdir().unwrap();
    let first = stdout(&cmd(&dir).args(["api", "token"]).assert().success());
    assert_eq!(first.lines().count(), 1, "{first:?}");
    let first = first.trim().to_owned();
    assert_eq!(first.len(), 43, "{first:?}");
    assert!(
        first
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "{first:?}"
    );
    let again = stdout(&cmd(&dir).args(["api", "token"]).assert().success());
    assert_eq!(again.trim(), first);

    let rotate = cmd(&dir)
        .args(["api", "token", "--rotate"])
        .assert()
        .success();
    // A running server keeps the old key: say so, on stderr (stdout is only the key).
    assert!(stderr(&rotate).contains("restart"), "{}", stderr(&rotate));
    let rotated = stdout(&rotate);
    assert_eq!(rotated.lines().count(), 1, "{rotated:?}");
    let rotated = rotated.trim().to_owned();
    assert_eq!(rotated.len(), 43, "{rotated:?}");
    assert_ne!(rotated, first);
    let stored = stdout(&cmd(&dir).args(["api", "token"]).assert().success());
    assert_eq!(stored.trim(), rotated);
}

#[test]
fn api_serves_ping() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let api = start_api(&dir, &default_cfg(&dir), port);
    assert_eq!(
        api.line.trim_end(),
        format!("Furrowly API on http://127.0.0.1:{port} (run \"furrowly api token\" for the key)")
    );
    let reply = wait_ping(port);
    assert!(reply.contains("\"api_version\":1"), "{reply}");
    let (out, err) = api.stop();
    assert!(out.is_empty(), "{out}");
    // A second runner notice may appear, but nothing else.
    assert!(err.is_empty() || err.contains("notice"), "{err}");
}

/// Waits up to 10 s for `child` to exit; kills it and fails when it does not.
#[cfg(unix)]
fn exit_within_10s(child: &mut Child) -> std::process::ExitStatus {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if Instant::now() >= deadline {
            child.kill().ok();
            child.wait().ok();
            panic!("the process did not exit within 10 s of the signal");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[cfg(unix)]
fn send_signal(child: &Child, signal: &str) {
    let status = Command::new("kill")
        .arg(format!("-{signal}"))
        .arg(child.id().to_string())
        .status()
        .unwrap();
    assert!(status.success());
}

/// A signal-killed process never runs the drop that stops its headless browsers, so SIGTERM and
/// SIGHUP must end `furrowly api` through its normal shutdown (exit code 0), like Ctrl-C.
#[cfg(unix)]
#[test]
fn api_shuts_down_cleanly_on_sigterm_and_sighup() {
    for signal in ["TERM", "HUP"] {
        let dir = tempfile::tempdir().unwrap();
        let port = free_port();
        let mut api = start_api(&dir, &default_cfg(&dir), port);
        wait_ping(port);
        send_signal(&api.child, signal);
        let status = exit_within_10s(&mut api.child);
        assert!(status.success(), "SIG{signal}: {status:?}");
    }
}

/// The first signal waits for in-flight requests; a second one must not be swallowed.
#[cfg(unix)]
#[test]
fn api_second_signal_forces_exit_during_drain() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let mut api = start_api(&dir, &default_cfg(&dir), port);
    wait_ping(port);
    let token = stdout(&cmd(&dir).args(["api", "token"]).assert().success());
    // A host that accepts the connection and never answers keeps the scrape in flight.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let body = format!(
        r#"{{"url":"http://127.0.0.1:{}/"}}"#,
        silent.local_addr().unwrap().port()
    );
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    write!(
        stream,
        "POST /v2/scrape HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        token.trim(),
        body.len()
    )
    .unwrap();
    std::thread::sleep(Duration::from_millis(500));
    send_signal(&api.child, "TERM");
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        api.child.try_wait().unwrap().is_none(),
        "the first signal waits for the in-flight request"
    );
    send_signal(&api.child, "TERM");
    let deadline = Instant::now() + Duration::from_secs(4);
    let status = loop {
        if let Some(status) = api.child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= deadline {
            api.child.kill().ok();
            api.child.wait().ok();
            panic!("the second signal did not force an exit");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(!status.success(), "{status:?}");
    drop((stream, silent));
}

#[cfg(unix)]
#[test]
fn mcp_shuts_down_cleanly_on_sigterm() {
    let dir = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_furrowly"))
        .env("FURROWLY_DATA_DIR", dir.path())
        .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
        .env("HOME", dir.path().join("home"))
        .arg("--config")
        .arg(default_cfg(&dir))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn furrowly mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut send = |line: &str| writeln!(stdin, "{line}").unwrap();
    send(
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#,
    );
    let mut reply = String::new();
    stdout.read_line(&mut reply).unwrap();
    assert!(reply.contains("\"result\""), "{reply}");
    send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
    reply.clear();
    stdout.read_line(&mut reply).unwrap();
    assert!(reply.contains("\"tools\""), "{reply}");
    // The server is idle with stdin still open: only the signal can stop it.
    std::thread::sleep(Duration::from_millis(300));
    send_signal(&child, "TERM");
    let status = exit_within_10s(&mut child);
    assert!(status.success(), "{status:?}");
}

#[test]
fn api_port_in_use_exits_1() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let assert = cmd(&dir)
        .args(["api", "--port", &port.to_string()])
        .assert()
        .code(1);
    let err = stderr(&assert);
    assert!(err.contains(&format!("port {port} is in use")), "{err}");
}

#[test]
fn api_does_not_print_token() {
    let dir = tempfile::tempdir().unwrap();
    let token = stdout(&cmd(&dir).args(["api", "token"]).assert().success())
        .trim()
        .to_owned();
    assert_eq!(token.len(), 43);
    let port = free_port();
    let api = start_api(&dir, &default_cfg(&dir), port);
    assert!(!api.line.contains(&token), "{}", api.line);
    let (out, err) = api.stop();
    assert!(!out.contains(&token), "{out}");
    assert!(!err.contains(&token), "{err}");
}

#[test]
fn search_filter_flags_validate() {
    let dir = tempfile::tempdir().unwrap();
    let both = cmd(&dir)
        .args([
            "search",
            "anything",
            "--mode",
            "local",
            "--days",
            "7",
            "--from",
            "2026-01-01",
        ])
        .assert()
        .code(2);
    assert!(stderr(&both).contains("recency"), "{}", stderr(&both));

    let bad_date = cmd(&dir)
        .args(["search", "anything", "--mode", "local", "--from", "soon"])
        .assert()
        .code(2);
    assert!(
        stderr(&bad_date).contains("--from"),
        "{}",
        stderr(&bad_date)
    );

    let bad_site = cmd(&dir)
        .args([
            "search",
            "anything",
            "--mode",
            "local",
            "--site",
            "not a domain",
        ])
        .assert()
        .code(2);
    assert!(
        stderr(&bad_site).contains("domain"),
        "{}",
        stderr(&bad_site)
    );

    // Valid filters are accepted.
    cmd(&dir)
        .args([
            "search",
            "anything",
            "--mode",
            "local",
            "--days",
            "7",
            "--site",
            "example.com",
        ])
        .assert()
        .success();
}

#[tokio::test(flavor = "multi_thread")]
async fn map_json_is_valid() {
    let dir = tempfile::tempdir().unwrap();
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "<html><head><title>Demo</title></head><body>\
             <a href=\"/one\">One</a> <a href=\"/two\">Two</a></body></html>",
            "text/html",
        ))
        .mount(&site)
        .await;
    for (p, title) in [("/one", "One"), ("/two", "Two")] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!("<html><head><title>{title}</title></head><body>{title}</body></html>"),
                "text/html",
            ))
            .mount(&site)
            .await;
    }
    let seed = format!("{}/", site.uri());
    let assert = cmd_with(&dir, &test_config(&dir))
        .args(["map", &seed, "--json"])
        .assert()
        .success();
    let value: Value = serde_json::from_str(stdout(&assert).trim()).unwrap();
    let links = value["links"].as_array().expect("links array");
    assert!(!links.is_empty(), "{value}");
    assert!(
        links
            .iter()
            .any(|l| l["url"].as_str().unwrap_or_default().ends_with("/one")),
        "{value}"
    );
    assert!(value["notices"].is_array(), "{value}");
}

#[tokio::test(flavor = "multi_thread")]
async fn extract_with_schema_file() {
    let dir = tempfile::tempdir().unwrap();
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/product"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "<html><head><title>Widget</title></head><body>\
             <span class=\"price\">$10</span></body></html>",
            "text/html",
        ))
        .mount(&site)
        .await;
    let schema = dir.path().join("schema.json");
    std::fs::write(
        &schema,
        r#"{"type":"object","properties":{"price":{"type":"string"}},"required":["price"]}"#,
    )
    .unwrap();
    let url = format!("{}/product", site.uri());
    let assert = cmd_with(&dir, &test_config(&dir))
        .args(["extract", &url, "--schema"])
        .arg(&schema)
        .args(["--selector", "price=.price", "--render", "never", "--json"])
        .assert()
        .success();
    let value: Value = serde_json::from_str(stdout(&assert).trim()).unwrap();
    assert_eq!(value["valid"], Value::Bool(true), "{value}");
    assert_eq!(value["data"]["price"], "$10", "{value}");
}

#[tokio::test(flavor = "multi_thread")]
async fn extract_prints_no_raw_control_characters() {
    let dir = tempfile::tempdir().unwrap();
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/note"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            // &#27; is a real escape character once the page is parsed.
            "<html><head><title>Note</title></head><body>\
             <span class=\"note\">&#27;[31mWidget</span></body></html>",
            "text/html",
        ))
        .mount(&site)
        .await;
    let schema = dir.path().join("schema.json");
    std::fs::write(
        &schema,
        r#"{"type":"object","properties":{"note":{"type":"string"}},"required":["note"]}"#,
    )
    .unwrap();
    let url = format!("{}/note", site.uri());
    let assert = cmd_with(&dir, &test_config(&dir))
        .args(["extract", &url, "--schema"])
        .arg(&schema)
        .args(["--selector", "note=.note", "--render", "never"])
        .assert()
        .success();
    let out = stdout(&assert);
    assert!(out.contains("Widget"), "{out:?}");
    assert!(
        !out.bytes().any(|b| b < 0x20 && b != b'\n' && b != b'\t'),
        "raw control character in {out:?}"
    );
}

#[test]
fn jobs_ls_empty() {
    let dir = tempfile::tempdir().unwrap();
    let listed = cmd(&dir).args(["jobs", "ls"]).assert().success();
    assert!(stdout(&listed).contains("No jobs"), "{}", stdout(&listed));
    let json = cmd(&dir).args(["jobs", "ls", "--json"]).assert().success();
    let value: Value = serde_json::from_str(stdout(&json).trim()).unwrap();
    assert_eq!(value, Value::Array(Vec::new()));
}

#[test]
fn browser_status_without_browser() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("furrowly.toml");
    std::fs::write(
        &config,
        "[browser]\nexecutable = \"/nonexistent/furrowly-test-browser\"\n",
    )
    .unwrap();
    let assert = cmd_with(&dir, &config)
        .args(["browser", "status"])
        .assert()
        .success();
    let out = stdout(&assert);
    assert!(out.contains(NOT_FOUND_MESSAGE), "{out}");
}

#[test]
fn browser_rm_bad_name_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    let assert = cmd(&dir)
        .args(["browser", "rm", "Bad/Name"])
        .assert()
        .code(2);
    let err = stderr(&assert);
    assert!(err.contains("profile names"), "{err}");
}
