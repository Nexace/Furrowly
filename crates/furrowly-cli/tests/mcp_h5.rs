//! H5 MCP over real stdio: stdout carries JSON protocol only, concurrent calls,
//! budgeted passage refs survive a process restart. Raw JSON-RPC lines, no rmcp client,
//! so stdout purity is actually observed. Local seeded index: no network, no provider.

use std::process::Stdio;
use std::time::Duration;

use furrowly_core::store::{DocSource, NewDocument, Store};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use url::Url;

fn seed(dir: &TempDir) {
    std::fs::write(dir.path().join("furrowly.toml"), "providers = []\n").unwrap();
    let mut store = Store::open(&dir.path().join("furrowly.db")).unwrap();
    let text = "quokka lanterns guide the harbour ferry at dawn through the mist ".repeat(6);
    store
        .upsert_batch(&[NewDocument {
            url: Url::parse("https://a.example/quokka").unwrap(),
            title: "Quokka".to_owned(),
            markdown: text.clone(),
            text: text.clone(),
            passages: vec![text],
            fetched_at: 1_700_000_000,
            source: DocSource::Explicit,
        }])
        .unwrap();
}

struct Proc {
    child: Child,
    stdin: tokio::process::ChildStdin,
    stdout: BufReader<tokio::process::ChildStdout>,
    stderr: tokio::process::ChildStderr,
}

async fn spawn(dir: &TempDir) -> Proc {
    let bin = assert_cmd::cargo::cargo_bin("furrowly");
    let mut child = Command::new(bin)
        .env("FURROWLY_DATA_DIR", dir.path())
        .arg("--config")
        .arg(dir.path().join("furrowly.toml"))
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn furrowly mcp");
    let stdin = child.stdin.take().unwrap();
    let stdout = BufReader::new(child.stdout.take().unwrap());
    let stderr = child.stderr.take().unwrap();
    Proc {
        child,
        stdin,
        stdout,
        stderr,
    }
}

async fn send(p: &mut Proc, line: Value) {
    let mut s = line.to_string();
    s.push('\n');
    p.stdin.write_all(s.as_bytes()).await.unwrap();
    p.stdin.flush().await.unwrap();
}

async fn recv(p: &mut Proc) -> Value {
    let mut line = String::new();
    let n = tokio::time::timeout(Duration::from_secs(15), p.stdout.read_line(&mut line))
        .await
        .expect("read timeout")
        .unwrap();
    assert!(n > 0, "mcp stdout closed early");
    // Stdout purity: every line must be a JSON-RPC object, nothing else.
    let v: Value = serde_json::from_str(line.trim())
        .unwrap_or_else(|e| panic!("non-JSON on mcp stdout: {line:?}: {e}"));
    assert!(v.get("jsonrpc").is_some(), "not a JSON-RPC frame: {v}");
    v
}

fn meta_of(frame: &Value) -> Value {
    let content = frame["result"]["content"].as_array().unwrap();
    let last = content.last().unwrap()["text"].as_str().unwrap();
    serde_json::from_str(last).unwrap()
}

async fn handshake(p: &mut Proc) {
    send(
        p,
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-03-26","capabilities":{},
            "clientInfo":{"name":"h5-test","version":"1"}}}),
    )
    .await;
    let hello = recv(p).await;
    assert_eq!(hello["id"], 1, "{hello}");
    assert!(
        hello["result"]["serverInfo"]["name"] == "furrowly",
        "{hello}"
    );
    send(
        p,
        json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
    )
    .await;
}

#[tokio::test]
async fn stdio_purity_concurrency_and_restart() {
    let dir = TempDir::new().unwrap();
    seed(&dir);

    let mut p = spawn(&dir).await;
    handshake(&mut p).await;
    send(
        &mut p,
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
    )
    .await;
    let listed = recv(&mut p).await;
    let names: Vec<&str> = listed["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"get_passage"), "{names:?}");
    assert!(names.contains(&"search_passages"), "{names:?}");

    // Two calls in flight before any response is read (concurrency over one stdio pipe).
    send(
        &mut p,
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{
            "name":"search_passages","arguments":{"query":"quokka lanterns","byte_budget":60}}}),
    )
    .await;
    send(
        &mut p,
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{
            "name":"index_status","arguments":{}}}),
    )
    .await;
    let mut by_id = std::collections::HashMap::new();
    for _ in 0..2 {
        let f = recv(&mut p).await;
        by_id.insert(f["id"].as_u64().unwrap(), f);
    }
    let m = meta_of(&by_id[&3]);
    let r = m["passages"][0]["ref"].as_str().unwrap().to_string();
    assert!(r.starts_with("doc:"), "{m}");
    assert_eq!(m["passages"][0]["origin"], "local");
    assert_ne!(by_id[&4]["result"]["isError"], true, "{}", by_id[&4]);

    p.child.kill().await.unwrap();
    let _ = p.child.wait().await;

    // Restart on the same data dir: the stable ref still resolves.
    let mut p = spawn(&dir).await;
    handshake(&mut p).await;
    send(
        &mut p,
        json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{
            "name":"get_passage","arguments":{"ref":r,"byte_budget":30}}}),
    )
    .await;
    let f = recv(&mut p).await;
    let gp = meta_of(&f);
    assert_eq!(gp["ref"], r, "{gp}");
    assert!(gp["text"].as_str().unwrap().len() <= 30, "{gp}");

    // A missing passage: the frozen isError text block, plus a machine-readable kind.
    send(
        &mut p,
        json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{
            "name":"get_passage","arguments":{"ref":"doc:99999#p0"}}}),
    )
    .await;
    let f = recv(&mut p).await;
    assert_eq!(f["result"]["isError"], true, "{f}");
    let result = &f["result"];
    assert_eq!(
        result["content"][0]["text"],
        "no passage for ref doc:99999#p0"
    );
    assert_eq!(
        result["structuredContent"],
        json!({"kind": "not_found"}),
        "{f}"
    );
    p.child.kill().await.unwrap();
    let _ = p.child.wait().await;
    // stderr was a separate pipe the whole time; stdout stayed pure (asserted per line).
    drop(p.stderr);
}
