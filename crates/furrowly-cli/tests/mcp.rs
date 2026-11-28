//! MCP server tests: spawn `furrowly mcp` and speak to it over stdio. Every
//! test uses an isolated data dir and local-only paths, so nothing here
//! touches the network or the real user data.

use rmcp::model::{CallToolRequestParams, CallToolResult};
use rmcp::service::RunningService;
use rmcp::transport::{ConfigureCommandExt, TokioChildProcess};
use rmcp::{RoleClient, ServiceExt};
use serde_json::{Value, json};
use tempfile::TempDir;

type Client = RunningService<RoleClient, ()>;

async fn start(dir: &TempDir) -> Client {
    let bin = assert_cmd::cargo::cargo_bin("furrowly");
    let transport = TokioChildProcess::new(tokio::process::Command::new(bin).configure(|cmd| {
        cmd.env("FURROWLY_DATA_DIR", dir.path())
            .arg("--config")
            .arg(dir.path().join("absent.toml"))
            .arg("mcp");
    }))
    .expect("spawn furrowly mcp");
    ().serve(transport).await.expect("initialize")
}

async fn call(client: &Client, tool: &'static str, args: Value) -> CallToolResult {
    let mut params = CallToolRequestParams::new(tool);
    if let Value::Object(map) = args {
        params = params.with_arguments(map);
    }
    client.call_tool(params).await.expect("tool call")
}

/// The JSON metadata block every tool result ends with.
fn meta(result: &CallToolResult) -> Value {
    let text = &result
        .content
        .last()
        .and_then(|c| c.as_text())
        .unwrap()
        .text;
    serde_json::from_str(text).unwrap()
}

#[tokio::test]
async fn lists_all_tools() {
    let dir = tempfile::tempdir().unwrap();
    let client = start(&dir).await;
    let mut names: Vec<String> = client
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .map(|tool| tool.name.to_string())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "fetch_page",
            "index_inspect",
            "index_status",
            "index_url",
            "page_changes",
            "search_local_index",
            "search_passages",
            "web_search"
        ]
    );
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn index_status_returns_counts() {
    let dir = tempfile::tempdir().unwrap();
    let client = start(&dir).await;
    let result = call(&client, "index_status", json!({})).await;
    assert_ne!(result.is_error, Some(true));
    let status = meta(&result);
    assert_eq!(status["documents"], 0);
    assert_eq!(status["passages"], 0);
    assert!(status["db_bytes"].is_u64());
    assert!(status["budget_bytes"].as_u64().unwrap() > 0);
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn limits_are_clamped() {
    let dir = tempfile::tempdir().unwrap();
    let client = start(&dir).await;
    for (tool, args) in [
        (
            "web_search",
            json!({"query": "rust", "mode": "local", "limit": 999}),
        ),
        ("search_local_index", json!({"query": "rust", "limit": 999})),
        (
            "search_passages",
            json!({"query": "rust", "token_budget": 999999, "max_passages": 999}),
        ),
    ] {
        let result = call(&client, tool, args).await;
        assert_ne!(result.is_error, Some(true), "{tool}: {result:?}");
    }
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn errors_are_tool_errors_not_crashes() {
    let dir = tempfile::tempdir().unwrap();
    let client = start(&dir).await;
    let result = call(&client, "fetch_page", json!({"url": "file:///etc/passwd"})).await;
    assert_eq!(result.is_error, Some(true));
    let result = call(&client, "index_url", json!({"url": "not a url"})).await;
    assert_eq!(result.is_error, Some(true));
    let result = call(&client, "index_status", json!({})).await;
    assert_ne!(result.is_error, Some(true));
    client.cancel().await.unwrap();
}

#[tokio::test]
async fn invalid_arguments_are_errors_and_server_survives() {
    let dir = tempfile::tempdir().unwrap();
    let client = start(&dir).await;
    for args in [
        json!({"query": "rust", "mode": "bogus"}),
        json!({"query": "rust", "limit": -1}),
    ] {
        let mut params = CallToolRequestParams::new("web_search");
        if let Value::Object(map) = args {
            params = params.with_arguments(map);
        }
        match client.call_tool(params).await {
            Ok(result) => assert_eq!(result.is_error, Some(true), "{result:?}"),
            Err(error) => println!("protocol error: {error}"),
        }
    }
    let result = call(&client, "index_status", json!({})).await;
    assert_ne!(result.is_error, Some(true));
    client.cancel().await.unwrap();
}
