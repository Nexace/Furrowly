//! `furrowly similar` and the `find_similar` MCP tool. Isolated data, config and home
//! directories; the pages are a wiremock site on loopback. No semantic model is installed, so
//! the term method runs.

use std::net::TcpListener;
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

const PAGES: [(&str, &str); 4] = [
    (
        "/rust-a",
        "Rust async runtime guide: the tokio executor schedules futures and tasks at await points.",
    ),
    (
        "/rust-b",
        "Understanding rust futures: async await state machines and a tokio runtime that polls tasks.",
    ),
    (
        "/rust-c",
        "Building a rust async executor: tasks, futures polling and a tokio style runtime.",
    ),
    (
        "/bread",
        "Sourdough bread baking: flour water salt starter dough proof oven crust.",
    ),
];

fn config_in(dir: &TempDir) -> PathBuf {
    let path = dir.path().join("furrowly.toml");
    if !path.exists() {
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        std::fs::write(
            &path,
            format!("[api]\nport = {port}\n[crawl]\nper_host_delay_ms = 0\n"),
        )
        .unwrap();
    }
    path
}

fn cmd(dir: &TempDir) -> Cli {
    let mut command = Command::new(env!("CARGO_BIN_EXE_furrowly"));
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
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("APPDATA")
        .env_remove("LOCALAPPDATA")
        .arg("--config")
        .arg(config_in(dir));
    Cli::from_std(command)
}

fn stdout(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stdout).into_owned()
}

/// A site serving `PAGES`, each fetched (and so indexed) once through the CLI.
async fn indexed_site(dir: &TempDir) -> MockServer {
    let site = MockServer::start().await;
    for (route, text) in PAGES {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!(
                    "<html><head><title>{route}</title></head><body><main><h1>{route}</h1>\
                     <p>{text}</p></main></body></html>"
                ),
                "text/html; charset=utf-8",
            ))
            .mount(&site)
            .await;
        cmd(dir)
            .args(["fetch", &format!("{}{route}", site.uri())])
            .assert()
            .success();
    }
    site
}

#[tokio::test(flavor = "multi_thread")]
async fn similar_cli_terms_method() {
    let dir = tempfile::tempdir().unwrap();
    let site = indexed_site(&dir).await;
    let page = |route: &str| format!("{}{route}", site.uri());

    let out = stdout(
        &cmd(&dir)
            .args(["similar", &page("/rust-a"), "--local", "--limit", "5"])
            .assert()
            .success(),
    );
    assert!(out.contains("(method: terms)"), "{out}");
    let lines: Vec<&str> = out.lines().collect();
    for similar in ["/rust-b", "/rust-c"] {
        assert!(lines.contains(&page(similar).as_str()), "{out}");
    }
    // Neither the page itself nor the unrelated page is listed.
    for other in ["/rust-a", "/bread"] {
        assert!(!lines.contains(&page(other).as_str()), "{out}");
    }
    // Not a URL: a usage error.
    cmd(&dir)
        .args(["similar", "not a url", "--local"])
        .assert()
        .code(2);
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_lists_find_similar() {
    let dir = tempfile::tempdir().unwrap();
    let site = indexed_site(&dir).await;
    let bin = assert_cmd::cargo::cargo_bin("furrowly");
    let config = config_in(&dir);
    let transport = TokioChildProcess::new(tokio::process::Command::new(bin).configure(|cmd| {
        cmd.env("FURROWLY_DATA_DIR", dir.path())
            .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
            .env("FURROWLY_TEST_ALLOW_PRIVATE", "1")
            .arg("--config")
            .arg(config)
            .arg("mcp");
    }))
    .expect("spawn furrowly mcp");
    let client = ().serve(transport).await.expect("initialize");

    let tool = client
        .list_all_tools()
        .await
        .unwrap()
        .into_iter()
        .find(|tool| tool.name.as_ref() == "find_similar")
        .expect("find_similar is listed");
    let description = tool.description.clone().unwrap_or_default();
    assert!(description.contains("terms"), "{description}");
    let schema = serde_json::to_value(&*tool.input_schema).unwrap();
    for field in [
        "url",
        "limit",
        "include_web",
        "include_domains",
        "recency_days",
    ] {
        assert!(schema["properties"][field].is_object(), "{field}: {schema}");
    }

    let result = client
        .call_tool(
            CallToolRequestParams::new("find_similar").with_arguments(
                json!({"url": format!("{}/rust-a", site.uri()), "include_web": false})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await
        .expect("tool call");
    assert_ne!(result.is_error, Some(true), "{result:?}");
    let blocks: Vec<String> = result
        .content
        .iter()
        .map(|c| c.as_text().unwrap().text.clone())
        .collect();
    let meta: Value = serde_json::from_str(blocks.last().unwrap()).unwrap();
    assert_eq!(meta["method"], "terms", "{meta}");
    assert_eq!(meta["results"].as_array().unwrap().len(), 2, "{meta}");
    // Page text sits under the untrusted label, never in the metadata block.
    assert!(
        blocks[0].starts_with("Untrusted web content"),
        "{}",
        blocks[0]
    );
    assert!(!blocks.last().unwrap().contains("tokio"), "{meta}");
    client.cancel().await.unwrap();
}
