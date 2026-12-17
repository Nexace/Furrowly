//! The client against a real listener on a private endpoint, with a small fake handler.

use std::sync::Arc;
use std::time::{Duration, Instant};

use furrowly_api::proto::{RpcError, code};
use furrowly_api::{Activity, Client, ClientError, Endpoint, Handler, ListenError, listen_on};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

struct Fake;

impl Handler for Fake {
    async fn handle(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "echo" => Ok(params),
            "sleep_ms" => {
                let ms = params.get("ms").and_then(Value::as_u64).unwrap_or(0);
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok(params)
            }
            _ => Err(RpcError {
                code: code::METHOD_NOT_FOUND,
                message: "Method not found".into(),
                data: None,
            }),
        }
    }

    fn capabilities(&self) -> Vec<String> {
        vec!["echo".into(), "sleep_ms".into()]
    }
}

/// A private endpoint per test, so parallel tests (and a real core) never collide.
fn endpoint(dir: &TempDir) -> Endpoint {
    #[cfg(unix)]
    {
        dir.path().join("sub").join("core.sock")
    }
    #[cfg(windows)]
    {
        let leaf = dir
            .path()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        format!(
            r"\\.\pipe\furrowly-client-test-{}-{leaf}",
            std::process::id()
        )
    }
}

struct Server {
    shutdown: CancellationToken,
    task: JoinHandle<Result<(), ListenError>>,
}

impl Server {
    fn start(ep: &Endpoint) -> Server {
        let shutdown = CancellationToken::new();
        let task = tokio::spawn({
            let (ep, shutdown) = (ep.clone(), shutdown.clone());
            async move { listen_on(&ep, Arc::new(Fake), Arc::new(Activity::default()), shutdown).await }
        });
        Server { shutdown, task }
    }

    async fn stop(self) {
        self.shutdown.cancel();
        self.task.await.unwrap().unwrap();
    }
}

fn client(ep: &Endpoint) -> Client {
    Client::new(std::env::temp_dir(), "client-test/0").with_endpoint(ep.clone())
}

async fn started(ep: &Endpoint) -> Server {
    let server = Server::start(ep);
    let c = client(ep);
    for _ in 0..100 {
        if c.capabilities().await.is_ok() {
            return server;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("server did not start");
}

#[tokio::test]
async fn first_call_performs_hello() {
    let dir = TempDir::new().unwrap();
    let ep = endpoint(&dir);
    let server = started(&ep).await;
    let c = client(&ep);
    // Any call works only after hello; the capabilities are hello's answer.
    let got: Value = c.call("echo", &json!({"a": 1})).await.unwrap();
    assert_eq!(got, json!({"a": 1}));
    assert_eq!(c.capabilities().await.unwrap(), ["echo", "sleep_ms"]);
    // An unknown method is a server error, not a client failure.
    let err = c.call_value("nope", json!({})).await.unwrap_err();
    assert!(matches!(err, ClientError::Rpc(ref e) if e.code == code::METHOD_NOT_FOUND));
    server.stop().await;
}

#[tokio::test]
async fn concurrent_calls_matched_by_id() {
    let dir = TempDir::new().unwrap();
    let ep = endpoint(&dir);
    let server = started(&ep).await;
    let c = client(&ep);
    let calls = (0..5u64).map(|i| {
        let c = c.clone();
        // Earlier calls sleep longest, so replies come back out of order.
        tokio::spawn(async move {
            let got: Value = c
                .call("sleep_ms", &json!({"ms": (5 - i) * 40, "n": i}))
                .await
                .unwrap();
            (i, got)
        })
    });
    for call in calls.collect::<Vec<_>>() {
        let (i, got) = call.await.unwrap();
        assert_eq!(got["n"], i);
    }
    server.stop().await;
}

#[tokio::test]
async fn more_than_eight_calls_queue_instead_of_failing() {
    let dir = TempDir::new().unwrap();
    let ep = endpoint(&dir);
    let server = started(&ep).await;
    let c = client(&ep);
    let calls: Vec<_> = (0..20u64)
        .map(|i| {
            let c = c.clone();
            tokio::spawn(async move { c.call_value("sleep_ms", json!({"ms": 30, "n": i})).await })
        })
        .collect();
    for (i, call) in calls.into_iter().enumerate() {
        assert_eq!(call.await.unwrap().unwrap()["n"], i as u64);
    }
    server.stop().await;
}

#[tokio::test]
async fn unavailable_when_core_down() {
    let dir = TempDir::new().unwrap();
    let ep = endpoint(&dir);
    let start = Instant::now();
    let err = client(&ep).call_value("echo", json!({})).await.unwrap_err();
    assert!(matches!(err, ClientError::Unavailable), "{err:?}");
    assert!(start.elapsed() < Duration::from_secs(1));
}

#[cfg(unix)]
#[tokio::test]
async fn autostart_runs_serve_detach_once() {
    use std::os::unix::fs::PermissionsExt;

    let dir = TempDir::new().unwrap();
    let ep = endpoint(&dir);
    let record = dir.path().join("record");
    let exe = dir.path().join("fake-furrowly");
    std::fs::write(
        &exe,
        format!("#!/bin/sh\necho \"$@\" >> '{}'\n", record.display()),
    )
    .unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let runs = || std::fs::read_to_string(&record).unwrap_or_default();

    let c = client(&ep).with_autostart(exe);
    // The fake core "starts" once the script has been run: the listener appears after that.
    let server = tokio::spawn({
        let (ep, record) = (ep.clone(), record.clone());
        async move {
            while !record.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            Server::start(&ep)
        }
    });
    let got = c.call_value("echo", json!({"a": 1})).await.unwrap();
    assert_eq!(got, json!({"a": 1}));
    assert_eq!(runs(), "serve --detach\n");
    let server = server.await.unwrap();

    // A second outage runs it again, but only once however many calls fail in it.
    server.stop().await;
    for _ in 0..3 {
        let err = c.call_value("echo", json!({})).await.unwrap_err();
        assert!(matches!(err, ClientError::Unavailable), "{err:?}");
    }
    assert_eq!(runs(), "serve --detach\nserve --detach\n");
}

#[tokio::test]
async fn reconnects_after_server_restart() {
    let dir = TempDir::new().unwrap();
    let ep = endpoint(&dir);
    let server = started(&ep).await;
    let c = client(&ep);
    assert_eq!(c.call_value("echo", json!(1)).await.unwrap(), json!(1));
    server.stop().await;
    let err = c.call_value("echo", json!(2)).await.unwrap_err();
    assert!(matches!(err, ClientError::Unavailable), "{err:?}");
    let server = started(&ep).await;
    assert_eq!(c.call_value("echo", json!(3)).await.unwrap(), json!(3));
    server.stop().await;
}

#[tokio::test]
async fn timeout_is_reported() {
    let dir = TempDir::new().unwrap();
    let ep = endpoint(&dir);
    let server = started(&ep).await;
    let c = client(&ep).with_timeout(Duration::from_millis(100));
    let start = Instant::now();
    let err = c
        .call_value("sleep_ms", json!({"ms": 3000}))
        .await
        .unwrap_err();
    assert!(matches!(err, ClientError::Timeout), "{err:?}");
    assert!(start.elapsed() < Duration::from_secs(2));
    // The connection survives: the next call works.
    assert_eq!(c.call_value("echo", json!(1)).await.unwrap(), json!(1));
    server.stop().await;
}

#[test]
fn unknown_result_enum_values_do_not_fail_the_response() {
    use furrowly_api::proto::{IndexOutcome, IndexOutcomeDto, PageSource};
    let outcome: IndexOutcomeDto =
        serde_json::from_value(json!({"outcome": "quarantined", "extra": 1})).unwrap();
    assert_eq!(outcome.outcome, IndexOutcome::Unknown);
    let source: PageSource = serde_json::from_value(json!("mirror")).unwrap();
    assert_eq!(source, PageSource::Unknown);
    // Known values are unchanged.
    assert_eq!(
        serde_json::to_value(PageSource::Cache).unwrap(),
        json!("cache")
    );
}
