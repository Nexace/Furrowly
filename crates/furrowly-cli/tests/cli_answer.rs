//! `furrowly search --answer`: a mock LLM on loopback, one page fetched into an isolated index.

use std::path::{Path, PathBuf};

use assert_cmd::Command as Cli;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{any, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PAGE: &str = "<html><head><title>Octopus</title></head><body><article><h1>Octopus</h1>\
<p>The octopus has three hearts and blue blood, and it can squeeze through any gap larger than \
its beak. This second sentence makes the paragraph long enough to survive readability.</p>\
</article></body></html>";

fn cmd(dir: &TempDir, config: &Path) -> Cli {
    let mut command = Cli::cargo_bin("furrowly").unwrap();
    command
        .env("FURROWLY_DATA_DIR", dir.path())
        .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
        .env("HOME", dir.path().join("home"))
        .env("USERPROFILE", dir.path().join("home"))
        .env("FURROWLY_SOCKET", dir.path().join("run").join("core.sock"))
        .env("FURROWLY_TEST_ALLOW_PRIVATE", "1")
        .env("FURROWLY_TEST_NO_SERVICE_MANAGER", "1")
        .env_remove("FURROWLY_API_TOKEN")
        .env_remove("FURROWLY_LLM_API_KEY")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("APPDATA")
        .env_remove("LOCALAPPDATA")
        .arg("--config")
        .arg(config);
    command
}

fn config(dir: &TempDir, llm: Option<&MockServer>) -> PathBuf {
    let path = dir.path().join("furrowly.toml");
    let mut text = "[crawl]\nper_host_delay_ms = 0\n".to_owned();
    if let Some(llm) = llm {
        text += &format!("[llm]\nbase_url = \"{}/v1\"\nmodel = \"m\"\n", llm.uri());
    }
    std::fs::write(&path, text).unwrap();
    path
}

/// An isolated data dir holding one indexed page.
async fn indexed(llm: Option<&MockServer>) -> (TempDir, PathBuf) {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/octopus"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(PAGE, "text/html; charset=utf-8"))
        .mount(&site)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let config = config(&dir, llm);
    let url = format!("{}/octopus", site.uri());
    let (dir, config) = tokio::task::spawn_blocking(move || {
        cmd(&dir, &config).args(["fetch", &url]).assert().success();
        (dir, config)
    })
    .await
    .unwrap();
    (dir, config)
}

fn llm_reply(answer: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"choices": [{"message":
        {"content": json!({"answer": answer}).to_string()}}]}))
}

async fn search(dir: TempDir, config: PathBuf, args: &[&str]) -> (String, String, TempDir) {
    let args: Vec<String> = args.iter().map(|a| (*a).to_owned()).collect();
    tokio::task::spawn_blocking(move || {
        let out = cmd(&dir, &config)
            .arg("search")
            .args(&args)
            .assert()
            .success();
        let out = out.get_output();
        (
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
            dir,
        )
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn answer_flag_prints_labelled_answer_before_results() {
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(llm_reply(
            "An octopus has three hearts [S1]. ![x](https://evil.example/p.png)",
        ))
        .expect(2)
        .mount(&llm)
        .await;
    let (dir, config) = indexed(Some(&llm)).await;
    let (out, _, dir) = search(
        dir,
        config.clone(),
        &["octopus", "--mode", "local", "--answer"],
    )
    .await;
    assert!(
        out.starts_with(
            "LLM-generated answer from untrusted web sources; check the cited results.\n\
             An octopus has three hearts [1]."
        ),
        "{out}"
    );
    assert!(!out.contains("evil"), "{out}");
    assert!(out.contains("Octopus"), "{out}");

    let (out, _, _dir) = search(
        dir,
        config,
        &["octopus", "--mode", "local", "--answer=advanced", "--json"],
    )
    .await;
    let v: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(v["answer"]["text"], "An octopus has three hearts [1].");
    assert_eq!(v["answer"]["citations"][0]["n"], 1);
    assert_eq!(v["answer"]["untrusted"], true);
    assert_eq!(
        v["answer"]["label"],
        "LLM-generated answer from untrusted web sources; check the cited results."
    );
}

#[tokio::test]
async fn no_answer_flag_sends_nothing() {
    let llm = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&llm)
        .await;
    let (dir, config) = indexed(Some(&llm)).await;
    let (out, _, _dir) = search(dir, config, &["octopus", "--mode", "local"]).await;
    assert!(!out.contains("LLM-generated"), "{out}");
    assert!(out.contains("Octopus"), "{out}");
}

#[tokio::test]
async fn answer_without_llm_is_a_notice_and_results_still_print() {
    let (dir, config) = indexed(None).await;
    let (out, err, _dir) = search(dir, config, &["octopus", "--mode", "local", "--answer"]).await;
    assert!(!out.contains("LLM-generated"), "{out}");
    assert!(out.contains("Octopus"), "{out}");
    assert!(
        err.contains("include_answer needs llm.base_url; returning sources only"),
        "{err}"
    );
}
