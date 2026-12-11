//! Fixture secrets in the config and the index never reach what `furrowly` prints: doctor
//! output (text and JSON), config parse errors, and the error of a command run on a bad config.

use std::net::TcpListener;
use std::process::Command;

use assert_cmd::Command as Cli;
use furrowly_core::store::{DocSource, NewDocument, Store};
use furrowly_core::urlnorm::Url;
use tempfile::TempDir;

const KEY: &str = "FIXTURE-PROVIDER-KEY-7f3a91";
const QUERY_SECRET: &str = "FIXTURE-QUERY-TOKEN-55c0de";
const BODY: &str = "FIXTURE-DOCUMENT-BODY-quiet-badger";

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn setup(extra: &str) -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("furrowly.toml"),
        format!(
            "[api]\nport = {}\n\n[[providers]]\ntype = \"brave\"\napi_key = \"{KEY}\"\n\n\
             [[providers]]\ntype = \"searxng\"\nbase_url = \"http://127.0.0.1:9/?api_key={QUERY_SECRET}\"\n{extra}",
            free_port()
        ),
    )
    .unwrap();
    dir
}

fn cmd(dir: &TempDir) -> Cli {
    let mut c = Command::new(env!("CARGO_BIN_EXE_furrowly"));
    c.env("FURROWLY_DATA_DIR", dir.path())
        .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
        .env("FURROWLY_SOCKET", dir.path().join("run").join("core.sock"))
        .env("HOME", dir.path().join("home"))
        .env("USERPROFILE", dir.path().join("home"))
        .env("FURROWLY_TEST_NO_SERVICE_MANAGER", "1")
        .env("FURROWLY_TEST_NO_DETACH", "1")
        .env_remove("FURROWLY_API_TOKEN")
        .arg("--config")
        .arg(dir.path().join("furrowly.toml"));
    Cli::from_std(c)
}

fn add_doc(dir: &TempDir) {
    let mut store = Store::open(&dir.path().join("furrowly.db")).unwrap();
    store
        .upsert(&NewDocument {
            url: Url::parse("https://docs.synth.test/1").unwrap(),
            title: "page".into(),
            markdown: BODY.into(),
            text: BODY.into(),
            passages: vec![BODY.into()],
            fetched_at: 1_700_000_000,
            source: DocSource::AgentFetch,
        })
        .unwrap();
}

fn assert_clean(what: &str, o: &assert_cmd::assert::Assert) {
    let all = format!(
        "{}\n{}",
        String::from_utf8_lossy(&o.get_output().stdout),
        String::from_utf8_lossy(&o.get_output().stderr)
    );
    for secret in [KEY, QUERY_SECRET, BODY] {
        assert!(!all.contains(secret), "{what} leaked {secret}:\n{all}");
    }
}

#[test]
fn doctor_output_holds_no_key_query_secret_or_document_body() {
    let dir = setup("");
    add_doc(&dir);
    for args in [
        &["doctor"][..],
        &["doctor", "--deep"],
        &["doctor", "--json"],
    ] {
        let o = cmd(&dir).args(args).assert().code(0);
        assert_clean(&args.join(" "), &o);
    }
}

#[test]
fn config_parse_errors_do_not_quote_a_secret_value() {
    // A wrong type on a line that also sits next to the keys: toml would quote the line.
    let dir = setup("");
    std::fs::write(
        dir.path().join("furrowly.toml"),
        format!(
            "[[providers]]\ntype = \"brave\"\napi_key = \"{KEY}\"\n\n[api]\nport = \"{KEY}\"\n"
        ),
    )
    .unwrap();
    add_doc(&dir);
    let o = cmd(&dir).args(["doctor"]).assert().failure();
    assert!(String::from_utf8_lossy(&o.get_output().stderr).contains("line"));
    assert_clean("doctor on a bad config", &o);
    let o = cmd(&dir).args(["status"]).assert().failure();
    assert_clean("status on a bad config", &o);
}
