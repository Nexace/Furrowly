use std::sync::Arc;
use std::time::Duration;

use furrowly_api::proto::{RpcError, code};
use furrowly_api::{
    FrameError, Handler, MAX_INFLIGHT, MAX_REQUEST_FRAME, MAX_RESPONSE_FRAME, read_frame,
    serve_connection, write_frame,
};
use serde_json::{Value, json};
use tokio::io::{AsyncWriteExt, DuplexStream};

struct Fake;

impl Handler for Fake {
    async fn handle(&self, method: &str, params: Value) -> Result<Value, RpcError> {
        match method {
            "echo" => Ok(params),
            "sleep_ms" => {
                let ms = params.get("ms").and_then(Value::as_u64).unwrap_or(0);
                tokio::time::sleep(Duration::from_millis(ms)).await;
                Ok(json!({"slept": ms}))
            }
            "big" => Ok(Value::String("x".repeat(MAX_RESPONSE_FRAME + 1))),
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

fn start() -> DuplexStream {
    let (client, server) = tokio::io::duplex(64 * 1024);
    tokio::spawn(serve_connection(server, Arc::new(Fake)));
    client
}

async fn send(c: &mut DuplexStream, v: Value) {
    write_frame(c, &serde_json::to_vec(&v).unwrap())
        .await
        .unwrap();
}

async fn call(c: &mut DuplexStream, id: u64, method: &str, params: Value) {
    send(
        c,
        json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}),
    )
    .await;
}

async fn recv(c: &mut DuplexStream) -> Option<Value> {
    read_frame(c, MAX_RESPONSE_FRAME + 1024)
        .await
        .unwrap()
        .map(|b| serde_json::from_slice(&b).unwrap())
}

async fn greeted() -> DuplexStream {
    let mut c = start();
    call(
        &mut c,
        0,
        "hello",
        json!({"client": "test/0", "versions": [1]}),
    )
    .await;
    let r = recv(&mut c).await.unwrap();
    assert_eq!(r["result"]["version"], 1);
    c
}

fn err_code(r: &Value) -> i64 {
    r["error"]["code"].as_i64().unwrap()
}

#[tokio::test]
async fn frame_roundtrip_and_clean_eof() {
    let mut buf = Vec::new();
    write_frame(&mut buf, b"hello").await.unwrap();
    write_frame(&mut buf, b"").await.unwrap();
    assert_eq!(&buf[..4], &5u32.to_be_bytes());
    let mut r = &buf[..];
    assert_eq!(read_frame(&mut r, 16).await.unwrap().unwrap(), b"hello");
    assert_eq!(read_frame(&mut r, 16).await.unwrap().unwrap(), b"");
    assert!(read_frame(&mut r, 16).await.unwrap().is_none());
}

#[tokio::test]
async fn oversize_length_rejected_before_allocation() {
    let mut r: &[u8] = &[0xFF, 0xFF, 0xFF, 0xFF];
    match read_frame(&mut r, MAX_REQUEST_FRAME).await {
        Err(FrameError::TooLarge(n)) => assert_eq!(n, 0xFFFF_FFFF),
        other => panic!("expected TooLarge, got {other:?}"),
    }
}

#[tokio::test]
async fn truncated_frame_is_error() {
    let mut header: &[u8] = &[0, 0];
    assert!(matches!(
        read_frame(&mut header, 16).await,
        Err(FrameError::Truncated)
    ));
    let mut body: &[u8] = &[0, 0, 0, 5, b'a', b'b'];
    assert!(matches!(
        read_frame(&mut body, 16).await,
        Err(FrameError::Truncated)
    ));
}

#[tokio::test]
async fn first_call_must_be_hello() {
    let mut c = start();
    call(&mut c, 1, "echo", json!({})).await;
    let r = recv(&mut c).await.unwrap();
    assert_eq!(r["id"], 1);
    assert_eq!(err_code(&r), code::HANDSHAKE_REQUIRED as i64);
    // Connection stays open so the client can complete the handshake.
    call(
        &mut c,
        2,
        "hello",
        json!({"client": "test/0", "versions": [1]}),
    )
    .await;
    let r = recv(&mut c).await.unwrap();
    assert_eq!(r["id"], 2);
    assert_eq!(r["result"]["version"], 1);
}

#[tokio::test]
async fn hello_picks_highest_common_version() {
    let mut c = start();
    call(
        &mut c,
        3,
        "hello",
        json!({"client": "test/0", "versions": [1, 7]}),
    )
    .await;
    let r = recv(&mut c).await.unwrap();
    assert_eq!(r["id"], 3);
    assert_eq!(r["result"]["version"], 1);
    assert_eq!(
        r["result"]["server"],
        format!("furrowly/{}", env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(r["result"]["capabilities"], json!(["echo", "sleep_ms"]));
}

#[tokio::test]
async fn no_common_version_closes() {
    let mut c = start();
    call(
        &mut c,
        1,
        "hello",
        json!({"client": "test/0", "versions": [99]}),
    )
    .await;
    let r = recv(&mut c).await.unwrap();
    assert_eq!(err_code(&r), code::UNSUPPORTED_VERSION as i64);
    assert_eq!(r["error"]["data"]["supported"], json!([1]));
    assert!(recv(&mut c).await.is_none());
}

#[tokio::test]
async fn second_hello_is_invalid_request() {
    let mut c = greeted().await;
    call(
        &mut c,
        1,
        "hello",
        json!({"client": "test/0", "versions": [1]}),
    )
    .await;
    let r = recv(&mut c).await.unwrap();
    assert_eq!(r["id"], 1);
    assert_eq!(err_code(&r), code::INVALID_REQUEST as i64);
    // Missing params are treated as {}.
    send(&mut c, json!({"jsonrpc": "2.0", "id": 2, "method": "echo"})).await;
    let r = recv(&mut c).await.unwrap();
    assert_eq!(r["id"], 2);
    assert_eq!(r["result"], json!({}));
}

#[tokio::test]
async fn malformed_json_is_parse_error_and_session_survives() {
    let mut c = greeted().await;
    write_frame(&mut c, b"{not json").await.unwrap();
    let r = recv(&mut c).await.unwrap();
    assert_eq!(r["id"], 0);
    assert_eq!(err_code(&r), code::PARSE as i64);
    call(&mut c, 5, "echo", json!({"a": 1})).await;
    let r = recv(&mut c).await.unwrap();
    assert_eq!(r["id"], 5);
    assert_eq!(r["result"], json!({"a": 1}));
}

#[tokio::test]
async fn request_frame_over_64k_errors_and_closes() {
    let mut c = greeted().await;
    let len = (MAX_REQUEST_FRAME + 1) as u32;
    c.write_all(&len.to_be_bytes()).await.unwrap();
    c.write_all(b"{").await.unwrap();
    let r = recv(&mut c).await.unwrap();
    assert_eq!(err_code(&r), code::FRAME_TOO_LARGE as i64);
    assert!(recv(&mut c).await.is_none());
}

#[tokio::test]
async fn pipelined_requests_matched_by_id() {
    let mut c = greeted().await;
    call(&mut c, 1, "sleep_ms", json!({"ms": 200})).await;
    call(&mut c, 2, "echo", json!({"b": 2})).await;
    let first = recv(&mut c).await.unwrap();
    assert_eq!(first["id"], 2);
    assert_eq!(first["result"], json!({"b": 2}));
    let second = recv(&mut c).await.unwrap();
    assert_eq!(second["id"], 1);
    assert_eq!(second["result"], json!({"slept": 200}));
}

#[tokio::test]
async fn ninth_inflight_is_busy() {
    let mut c = greeted().await;
    for id in 1..=MAX_INFLIGHT as u64 {
        call(&mut c, id, "sleep_ms", json!({"ms": 500})).await;
    }
    call(&mut c, 99, "echo", json!({})).await;
    let r = recv(&mut c).await.unwrap();
    assert_eq!(r["id"], 99);
    assert_eq!(err_code(&r), code::BUSY as i64);
    for _ in 0..MAX_INFLIGHT {
        assert!(recv(&mut c).await.unwrap()["result"].is_object());
    }
}

#[tokio::test(start_paused = true)]
async fn handler_timeout_is_internal_error() {
    let mut c = greeted().await;
    call(&mut c, 7, "sleep_ms", json!({"ms": 31_000})).await;
    let r = recv(&mut c).await.unwrap();
    assert_eq!(r["id"], 7);
    assert_eq!(err_code(&r), code::INTERNAL as i64);
    assert!(
        r["error"]["message"]
            .as_str()
            .unwrap()
            .contains("timed out")
    );
}

#[tokio::test]
async fn response_over_8mib_becomes_internal_error() {
    let mut c = greeted().await;
    call(&mut c, 4, "big", json!({})).await;
    let frame = read_frame(&mut c, MAX_RESPONSE_FRAME + 1024)
        .await
        .unwrap()
        .unwrap();
    assert!(frame.len() < 1024);
    let r: Value = serde_json::from_slice(&frame).unwrap();
    assert_eq!(r["id"], 4);
    assert_eq!(err_code(&r), code::INTERNAL as i64);
}
