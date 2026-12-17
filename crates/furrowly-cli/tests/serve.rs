//! `furrowly serve` as a real process on a private socket. Unix only: a Windows named pipe is
//! one per user, so parallel tests there would share one endpoint.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use tempfile::TempDir;

struct Core {
    child: Child,
    dir: TempDir,
}

impl Core {
    fn sock(&self) -> PathBuf {
        sock_in(&self.dir)
    }

    fn config(&self) -> PathBuf {
        self.dir.path().join("furrowly.toml")
    }

    fn cmd(&self) -> Command {
        command(&self.dir)
    }

    fn wait_exit(&mut self, within: Duration) -> Option<std::process::ExitStatus> {
        let end = Instant::now() + within;
        while Instant::now() < end {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status);
            }
            sleep(Duration::from_millis(50));
        }
        None
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

/// The socket lives in its own directory: a temp dir is not 0700, and the listener only
/// creates (never chmods) a directory named through `FURROWLY_SOCKET`.
fn sock_in(dir: &TempDir) -> PathBuf {
    dir.path().join("run").join("core.sock")
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// The HTTP port in the test's config file (written with a free port on first use).
fn http_port(dir: &TempDir) -> u16 {
    let path = dir.path().join("furrowly.toml");
    if !path.exists() {
        std::fs::write(&path, format!("[api]\nport = {}\n", free_port())).unwrap();
    }
    let text = std::fs::read_to_string(&path).unwrap();
    let line = text.lines().find(|l| l.starts_with("port = ")).unwrap();
    line["port = ".len()..].trim().parse().unwrap()
}

/// `furrowly` isolated from the user's config, data, home, service manager and HTTP port.
fn command(dir: &TempDir) -> Command {
    http_port(dir);
    let mut command = Command::new(env!("CARGO_BIN_EXE_furrowly"));
    command
        .env("FURROWLY_DATA_DIR", dir.path())
        .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
        .env("FURROWLY_SOCKET", sock_in(dir))
        .env("HOME", dir.path().join("home"))
        .env("FURROWLY_TEST_NO_SERVICE_MANAGER", "1")
        .env_remove("FURROWLY_API_TOKEN")
        .env_remove("FURROWLY_SERVE_IDLE_SECS")
        .arg("--config")
        .arg(dir.path().join("furrowly.toml"));
    command
}

fn start(idle_secs: &str) -> Core {
    let dir = tempfile::tempdir().unwrap();
    let child = command(&dir)
        .env("FURROWLY_SERVE_IDLE_SECS", idle_secs)
        .arg("serve")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn furrowly serve");
    Core { child, dir }
}

fn frame(stream: &mut UnixStream, body: &Value) {
    let bytes = serde_json::to_vec(body).unwrap();
    stream
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .unwrap();
    stream.write_all(&bytes).unwrap();
}

fn read_frame(stream: &mut UnixStream) -> std::io::Result<Value> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let mut body = vec![0u8; u32::from_be_bytes(len) as usize];
    stream.read_exact(&mut body)?;
    Ok(serde_json::from_slice(&body).unwrap())
}

/// Connects and completes `hello`; the open stream is the caller's to hold or drop.
fn hello(sock: &Path) -> Option<UnixStream> {
    let mut stream = UnixStream::connect(sock).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let request = json!({"jsonrpc": "2.0", "id": 1, "method": "hello",
        "params": {"client": "test/0", "versions": [1]}});
    frame(&mut stream, &request);
    let reply = read_frame(&mut stream).ok()?;
    (reply["result"]["version"] == 1).then_some(stream)
}

fn rpc(stream: &mut UnixStream, id: u64, method: &str, params: Value) -> Value {
    frame(
        stream,
        &json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    );
    read_frame(stream).unwrap()
}

/// Waits until the core answers `hello`, then closes that probe connection.
fn wait_ready(core: &mut Core) {
    let end = Instant::now() + Duration::from_secs(15);
    while Instant::now() < end {
        if let Some(status) = core.child.try_wait().unwrap() {
            let mut err = String::new();
            core.child
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut err)
                .ok();
            panic!("serve exited early ({status}): {err}");
        }
        if hello(&core.sock()).is_some() {
            return;
        }
        sleep(Duration::from_millis(50));
    }
    panic!("serve never answered hello");
}

/// Status code of `GET <path>` on the core's HTTP port, with an optional bearer token.
fn http_get(port: u16, path: &str, token: Option<&str>) -> Option<u16> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    let auth = token.map_or(String::new(), |t| format!("Authorization: Bearer {t}\r\n"));
    let request =
        format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{auth}Connection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).ok()?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).ok()?;
    reply.get(9..12)?.parse().ok()
}

fn text(out: &[u8]) -> String {
    String::from_utf8_lossy(out).into_owned()
}

#[test]
fn already_running_exits_zero() {
    let mut first = start("600");
    wait_ready(&mut first);
    let second = first.cmd().arg("serve").output().unwrap();
    assert!(second.status.success(), "{}", text(&second.stderr));
    assert_eq!(text(&second.stdout), "furrowly core already running\n");
    // The first core is still the one answering.
    assert!(hello(&first.sock()).is_some());
    assert!(first.child.try_wait().unwrap().is_none());
}

#[test]
fn exits_after_idle() {
    let mut core = start("1");
    wait_ready(&mut core);
    let status = core.wait_exit(Duration::from_secs(3)).expect("idle exit");
    assert!(status.success(), "{status}");
    assert!(!core.sock().exists(), "the socket is removed on exit");
}

#[test]
fn stays_up_while_a_client_is_connected() {
    let mut core = start("1");
    wait_ready(&mut core);
    let client = hello(&core.sock()).expect("hello");
    assert!(
        core.wait_exit(Duration::from_secs(3)).is_none(),
        "an open connection keeps the core alive"
    );
    drop(client);
    let status = core.wait_exit(Duration::from_secs(3)).expect("idle exit");
    assert!(status.success(), "{status}");
}

#[test]
fn serve_leaves_crawl_lock_free_between_ticks() {
    // The core takes crawl.lock only for the length of a tick (the unit tests in serve.rs
    // watch the lock during one); with a core up and idle, other crawls still run.
    let mut core = start("600");
    wait_ready(&mut core);
    for args in [&["crawl", "--background"][..], &["crawl"][..]] {
        let out = core.cmd().args(args).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        assert!(
            !text(&out.stderr).contains("already running"),
            "{args:?}: {}",
            text(&out.stderr)
        );
    }
    assert!(
        core.child.try_wait().unwrap().is_none(),
        "the core is still up"
    );
}

#[test]
fn detach_starts_core_and_returns() {
    let dir = tempfile::tempdir().unwrap();
    // The detached core outlives this test, so it must stop by itself soon after.
    let out = command(&dir)
        .env("FURROWLY_SERVE_IDLE_SECS", "2")
        .args(["serve", "--detach"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
    let sock = sock_in(&dir);
    drop(hello(&sock).expect("the detached core answers hello"));

    let end = Instant::now() + Duration::from_secs(8);
    while sock.exists() && Instant::now() < end {
        sleep(Duration::from_millis(100));
    }
    assert!(!sock.exists(), "the detached core exits when idle");
}

#[test]
fn sigterm_stops_the_core_cleanly() {
    let mut core = start("600");
    wait_ready(&mut core);
    let killed = Command::new("kill")
        .args(["-TERM", &core.child.id().to_string()])
        .status()
        .unwrap();
    assert!(killed.success());
    let status = core.wait_exit(Duration::from_secs(5)).expect("stops");
    assert!(status.success(), "{status}");
    assert!(!core.sock().exists());
}

#[test]
fn answers_requests_with_the_cli_token_and_saves_settings() {
    let mut core = start("600");
    wait_ready(&mut core);
    let mut client = hello(&core.sock()).expect("hello");

    let status = rpc(&mut client, 2, "index.status", json!({}));
    assert_eq!(status["result"]["documents"], 0, "{status}");

    // `http.token` is the API token `furrowly api token` prints.
    let token = rpc(&mut client, 3, "http.token", json!({}))["result"]["token"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(token.len(), 43);
    let printed = core.cmd().args(["api", "token"]).output().unwrap();
    assert_eq!(text(&printed.stdout).trim(), token);

    let rotated = rpc(&mut client, 4, "http.rotate_token", json!({}))["result"]["token"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(rotated, token);
    let printed = core.cmd().args(["api", "token"]).output().unwrap();
    assert_eq!(text(&printed.stdout).trim(), rotated);
    let again = rpc(&mut client, 5, "http.token", json!({}));
    assert_eq!(again["result"]["token"], rotated.as_str());

    // settings.update saves to the config file the core was started with.
    let updated = rpc(
        &mut client,
        6,
        "settings.update",
        json!({"record_history": false}),
    );
    assert_eq!(updated["result"]["record_history"], false, "{updated}");
    let saved = std::fs::read_to_string(core.config()).unwrap();
    assert!(saved.contains("record_history = false"), "{saved}");
}

#[test]
fn serves_http_with_the_shared_token() {
    let mut core = start("600");
    wait_ready(&mut core);
    let port = http_port(&core.dir);
    let mut client = hello(&core.sock()).expect("hello");
    let token = rpc(&mut client, 2, "http.token", json!({}))["result"]["token"]
        .as_str()
        .unwrap()
        .to_owned();

    assert_eq!(http_get(port, "/api/v1/ping", None), Some(200));
    assert_eq!(http_get(port, "/api/v1/tools", None), Some(401));
    assert_eq!(http_get(port, "/api/v1/tools", Some(&token)), Some(200));
    let resources = rpc(&mut client, 3, "resources.get", json!({}));
    assert_eq!(
        resources["result"]["http"]["listening"], true,
        "{resources}"
    );
    assert_eq!(resources["result"]["http"]["port"], port);

    // Rotating over IPC swaps the token HTTP checks, with no restart.
    let rotated = rpc(&mut client, 4, "http.rotate_token", json!({}))["result"]["token"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(http_get(port, "/api/v1/tools", Some(&token)), Some(401));
    assert_eq!(http_get(port, "/api/v1/tools", Some(&rotated)), Some(200));
}

#[test]
fn port_in_use_is_reported_and_ipc_keeps_running() {
    let dir = tempfile::tempdir().unwrap();
    let held = TcpListener::bind(("127.0.0.1", http_port(&dir))).unwrap();
    let child = command(&dir)
        .env("FURROWLY_SERVE_IDLE_SECS", "600")
        .arg("serve")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn furrowly serve");
    let mut core = Core { child, dir };
    wait_ready(&mut core);
    let mut client = hello(&core.sock()).expect("hello");
    let resources = rpc(&mut client, 2, "resources.get", json!({}));
    let http = &resources["result"]["http"];
    assert_eq!(http["listening"], false, "{resources}");
    assert!(
        http["error"].as_str().is_some_and(|e| e.contains("in use")),
        "{resources}"
    );
    assert!(
        core.child.try_wait().unwrap().is_none(),
        "the core is still up"
    );
    drop(held);
}

#[test]
fn http_disabled_binds_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let port = free_port();
    std::fs::write(
        dir.path().join("furrowly.toml"),
        format!("http_enabled = false\n[api]\nport = {port}\n"),
    )
    .unwrap();
    let child = command(&dir)
        .env("FURROWLY_SERVE_IDLE_SECS", "600")
        .arg("serve")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn furrowly serve");
    let mut core = Core { child, dir };
    wait_ready(&mut core);
    assert_eq!(http_get(port, "/api/v1/ping", None), None);
}

/// A site on loopback whose pages answer after `delay` (robots.txt at once, 404).
fn slow_site(delay: Duration) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            std::thread::spawn(move || {
                let mut head = [0u8; 2048];
                let n = stream.read(&mut head).unwrap_or(0);
                let head = String::from_utf8_lossy(&head[..n]);
                let reply = if head.starts_with("GET /robots.txt") {
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                        .to_owned()
                } else {
                    sleep(delay);
                    let body = "<html><head><title>Slow</title></head><body><p>A slow page.</p></body></html>";
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                stream.write_all(reply.as_bytes()).ok();
            });
        }
    });
    port
}

fn http_post(port: u16, path: &str, token: &str, body: &Value) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let body = body.to_string();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).unwrap();
    let mut reply = String::new();
    stream.read_to_string(&mut reply).unwrap();
    reply
}

#[test]
fn a_running_job_keeps_the_core_up() {
    let site = slow_site(Duration::from_secs(3));
    let dir = tempfile::tempdir().unwrap();
    let child = command(&dir)
        .env("FURROWLY_SERVE_IDLE_SECS", "1")
        .env("FURROWLY_TEST_ALLOW_PRIVATE", "1")
        .arg("serve")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn furrowly serve");
    let mut core = Core { child, dir };
    wait_ready(&mut core);
    let port = http_port(&core.dir);
    let token = {
        let mut client = hello(&core.sock()).expect("hello");
        rpc(&mut client, 2, "http.token", json!({}))["result"]["token"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let reply = http_post(
        port,
        "/v2/batch/scrape",
        &token,
        &json!({"urls": [format!("http://127.0.0.1:{site}/slow")]}),
    );
    assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
    sleep(Duration::from_millis(2500));
    assert!(
        core.child.try_wait().unwrap().is_none(),
        "a running job keeps the core up past the idle timeout"
    );
    let status = core
        .wait_exit(Duration::from_secs(20))
        .expect("idle exit once the job is done");
    assert!(status.success(), "{status}");
}
