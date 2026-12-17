//! `furrowly vectors status|build|clear` against `fake_rerank_worker --task embed`, reached
//! through the debug-only `FURROWLY_RERANK_BIN` override. Isolated data, config and home
//! directories; the pages are a wiremock site on loopback. A fake installed model is a
//! `manifest.sha256` plus an empty listed file.

use std::net::TcpListener;
use std::path::PathBuf;
use std::process::Command;
use std::sync::LazyLock;

use assert_cmd::Command as Cli;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const MODEL: &str = "minilm-l6-embed-int8";
const ROUTES: [&str; 3] = ["/bread", "/tax", "/rust"];

static FAKE: LazyLock<PathBuf> = LazyLock::new(|| {
    escargot::CargoBuild::new()
        .package("furrowly-testkit")
        .bin("fake_rerank_worker")
        .current_release()
        .current_target()
        .run()
        .expect("build fake_rerank_worker")
        .path()
        .to_path_buf()
});

/// A temp dir whose config has `[semantic] enabled` as given and, if `installed`, the fake model.
fn setup(enabled: bool, installed: bool) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    std::fs::write(
        dir.path().join("furrowly.toml"),
        format!(
            "[api]\nport = {port}\n[crawl]\nper_host_delay_ms = 0\n[semantic]\nenabled = {enabled}\n"
        ),
    )
    .unwrap();
    if installed {
        let model = dir.path().join("models").join(MODEL);
        std::fs::create_dir_all(&model).unwrap();
        std::fs::write(model.join("model.onnx"), b"").unwrap();
        std::fs::write(
            model.join("manifest.sha256"),
            format!("{}  model.onnx\n", "0".repeat(64)),
        )
        .unwrap();
    }
    dir
}

fn cmd(dir: &TempDir) -> Cli {
    let mut command = Command::new(env!("CARGO_BIN_EXE_furrowly"));
    command
        .env("FURROWLY_DATA_DIR", dir.path())
        .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
        .env("FURROWLY_SOCKET", dir.path().join("run").join("core.sock"))
        .env("HOME", dir.path().join("home"))
        .env("USERPROFILE", dir.path().join("home"))
        .env("FURROWLY_RERANK_BIN", &*FAKE)
        .env("FURROWLY_TEST_ALLOW_PRIVATE", "1")
        .env("FURROWLY_TEST_NO_SERVICE_MANAGER", "1")
        .env("FURROWLY_TEST_NO_DETACH", "1")
        .env_remove("FURROWLY_API_TOKEN")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("APPDATA")
        .env_remove("LOCALAPPDATA")
        .arg("--config")
        .arg(dir.path().join("furrowly.toml"));
    Cli::from_std(command)
}

fn stdout(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stdout).into_owned()
}

fn stderr(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stderr).into_owned()
}

/// Three pages, each fetched (and so indexed) once through the CLI.
async fn indexed(dir: &TempDir) -> MockServer {
    let site = MockServer::start().await;
    for route in ROUTES {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                format!(
                    "<html><head><title>{route}</title></head><body><main><h1>{route}</h1>\
                     <p>Page about {route} with enough words to be a passage of its own.</p>\
                     </main></body></html>"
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

fn rows(dir: &TempDir, model: &str) -> i64 {
    let conn = rusqlite::Connection::open(dir.path().join("furrowly.db")).unwrap();
    conn.query_row(
        "SELECT count(*) FROM doc_vectors WHERE model = ?1",
        [model],
        |r| r.get(0),
    )
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn vectors_build_and_status_with_fake_worker() {
    let dir = setup(true, true);
    let _site = indexed(&dir).await;

    let out = stdout(&cmd(&dir).args(["vectors", "status"]).assert().success());
    assert!(out.contains("semantic: enabled"), "{out}");
    assert!(
        out.contains(&format!("model: {MODEL} (installed)")),
        "{out}"
    );
    assert!(out.contains("vectors: 0 docs"), "{out}");
    assert!(out.contains("backlog 3"), "{out}");

    let built = cmd(&dir)
        .args(["vectors", "build", "--max-docs", "2"])
        .assert()
        .success();
    assert!(
        stdout(&built).contains("Embedded 2 documents"),
        "{}",
        stdout(&built)
    );
    assert!(
        stderr(&built).contains("embedded 2 of 2 documents"),
        "{}",
        stderr(&built)
    );
    let out = stdout(&cmd(&dir).args(["vectors", "status"]).assert().success());
    assert!(out.contains("vectors: 2 docs"), "{out}");
    assert!(out.contains("backlog 1"), "{out}");

    let built = cmd(&dir).args(["vectors", "build"]).assert().success();
    assert!(
        stdout(&built).contains("Embedded 1 document"),
        "{}",
        stdout(&built)
    );
    let out = stdout(&cmd(&dir).args(["vectors", "status"]).assert().success());
    assert!(out.contains("vectors: 3 docs"), "{out}");
    assert!(out.contains("ready 3, backlog 0, failed 0"), "{out}");

    // Nothing left: a build stores nothing and succeeds.
    let built = cmd(&dir).args(["vectors", "build"]).assert().success();
    assert!(
        stdout(&built).contains("Embedded 0 documents"),
        "{}",
        stdout(&built)
    );
    // `status` is also in the general status output.
    let out = stdout(&cmd(&dir).arg("status").assert().success());
    assert!(out.contains("vectors: 3 docs"), "{out}");
}

#[test]
fn build_refuses_when_semantic_is_not_enabled_or_model_missing() {
    let dir = setup(false, true);
    let assert = cmd(&dir).args(["vectors", "build"]).assert().code(2);
    assert!(
        stderr(&assert).contains("[semantic] enabled = true"),
        "{}",
        stderr(&assert)
    );
    let out = stdout(&cmd(&dir).args(["vectors", "status"]).assert().success());
    assert!(out.contains("semantic: off"), "{out}");

    let dir = setup(true, false);
    let assert = cmd(&dir).args(["vectors", "build"]).assert().code(2);
    assert!(
        stderr(&assert).contains(&format!("run: furrowly models install {MODEL}")),
        "{}",
        stderr(&assert)
    );
    let out = stdout(&cmd(&dir).args(["vectors", "status"]).assert().success());
    assert!(out.contains("(not installed)"), "{out}");
}

#[tokio::test(flavor = "multi_thread")]
async fn clear_deletes_only_the_configured_models_rows() {
    let dir = setup(true, true);
    let _site = indexed(&dir).await;
    cmd(&dir).args(["vectors", "build"]).assert().success();
    assert_eq!(rows(&dir, MODEL), 3);
    // One document's vectors belong to another model (one row per document).
    rusqlite::Connection::open(dir.path().join("furrowly.db"))
        .unwrap()
        .execute(
            "UPDATE doc_vectors SET model = 'other' WHERE doc_id = (SELECT min(doc_id) FROM doc_vectors)",
            [],
        )
        .unwrap();

    let out = stdout(&cmd(&dir).args(["vectors", "clear"]).assert().success());
    assert!(out.contains("Deleted vectors for 2 documents"), "{out}");
    assert_eq!(rows(&dir, MODEL), 0);
    assert_eq!(rows(&dir, "other"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn build_and_clear_refuse_while_the_lock_is_held() {
    let dir = setup(true, true);
    let _site = indexed(&dir).await;
    let held = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.path().join("vectors.lock"))
        .unwrap();
    held.try_lock().unwrap();
    for action in ["build", "clear"] {
        let assert = cmd(&dir).args(["vectors", action]).assert().code(2);
        assert!(
            stderr(&assert).contains("vectors.lock"),
            "{}",
            stderr(&assert)
        );
    }
    assert_eq!(rows(&dir, MODEL), 0);
    drop(held);
    cmd(&dir).args(["vectors", "build"]).assert().success();
    assert_eq!(rows(&dir, MODEL), 3);
}

#[test]
fn models_list_shows_the_embedding_model() {
    let dir = setup(false, false);
    let out = stdout(&cmd(&dir).args(["models", "list"]).assert().success());
    assert!(
        out.lines()
            .any(|l| l.starts_with(MODEL) && l.ends_with("not installed")),
        "{out}"
    );
}
