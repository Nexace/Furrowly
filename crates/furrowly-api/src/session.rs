//! One client connection: handshake, pipelined dispatch and response writing.

use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::codec::{
    FrameError, MAX_REQUEST_FRAME, MAX_RESPONSE_FRAME, read_frame_within, timed_out, write_frame,
};
use crate::proto::{API_VERSIONS, HelloParams, HelloResult, Response, RpcError, code, method};
use crate::transport::Activity;

/// Requests a connection may have running at once.
pub const MAX_INFLIGHT: usize = 8;
/// How long one handler call may run before it is answered with an internal error.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

const SERVER: &str = concat!("furrowly/", env!("CARGO_PKG_VERSION"));

/// Answers every method except `hello`, which the session handles itself.
pub trait Handler: Send + Sync + 'static {
    fn handle(
        &self,
        method: &str,
        params: Value,
    ) -> impl Future<Output = Result<Value, RpcError>> + Send;
    fn capabilities(&self) -> Vec<String>;
}

#[derive(Debug)]
pub enum SessionError {
    Frame(FrameError),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            SessionError::Frame(e) => write!(f, "session ended: {e}"),
        }
    }
}

impl std::error::Error for SessionError {}

/// Limits the transports add around a session. The default has none, which is what
/// [`serve_connection`] uses.
#[derive(Default)]
pub(crate) struct ServeOptions {
    /// Drop the connection if `hello` has not succeeded this long after it opened.
    pub handshake_timeout: Option<Duration>,
    /// Once a frame has started, the rest must arrive within this long.
    pub frame_timeout: Option<Duration>,
    /// Touched on every request frame.
    pub activity: Option<Arc<Activity>>,
}

#[derive(Deserialize)]
struct Incoming {
    id: u64,
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

/// Serve one connection until the peer closes it or breaks the protocol.
/// Dropping the returned future aborts every in-flight handler.
pub async fn serve_connection<S, H>(stream: S, handler: Arc<H>) -> Result<(), SessionError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    H: Handler,
{
    serve_with(stream, handler, ServeOptions::default()).await
}

pub(crate) async fn serve_with<S, H>(
    stream: S,
    handler: Arc<H>,
    opts: ServeOptions,
) -> Result<(), SessionError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    H: Handler,
{
    let (mut rd, mut wr) = tokio::io::split(stream);
    let (tx, mut rx) = mpsc::channel::<Vec<u8>>(MAX_INFLIGHT + 1);
    let writer = async move {
        while let Some(frame) = rx.recv().await {
            write_frame(&mut wr, &frame).await?;
        }
        wr.shutdown().await?;
        Ok(())
    };
    let (_, ()) = tokio::try_join!(read_loop(&mut rd, handler, tx, opts), writer)
        .map_err(SessionError::Frame)?;
    Ok(())
}

async fn read_loop<R, H>(
    rd: &mut R,
    handler: Arc<H>,
    tx: mpsc::Sender<Vec<u8>>,
    opts: ServeOptions,
) -> Result<(), FrameError>
where
    R: AsyncRead + Unpin,
    H: Handler,
{
    // Dropped on return, which aborts in-flight handlers.
    let mut tasks = JoinSet::new();
    let mut greeted = false;
    let handshake_deadline = opts
        .handshake_timeout
        .map(|d| tokio::time::Instant::now() + d);
    // Send errors mean the writer is gone, so the loop ends.
    let reply = |frame: Vec<u8>| {
        let tx = tx.clone();
        async move { tx.send(frame).await.is_ok() }
    };
    loop {
        let next = read_frame_within(rd, MAX_REQUEST_FRAME, opts.frame_timeout);
        let next = match handshake_deadline.filter(|_| !greeted) {
            Some(at) => tokio::time::timeout_at(at, next)
                .await
                .unwrap_or_else(|_| Err(timed_out())),
            None => next.await,
        };
        let frame = match next {
            Ok(Some(frame)) => {
                if let Some(activity) = &opts.activity {
                    activity.touch();
                }
                frame
            }
            Ok(None) => return Ok(()),
            Err(FrameError::TooLarge(_)) => {
                let _ = reply(error(0, code::FRAME_TOO_LARGE, "Frame too large", None)).await;
                return Ok(());
            }
            Err(e) => return Err(e),
        };
        let value: Value = match serde_json::from_slice(&frame) {
            Ok(v) => v,
            Err(_) => {
                if !reply(error(0, code::PARSE, "Parse error", None)).await {
                    return Ok(());
                }
                continue;
            }
        };
        let raw_id = value.get("id").and_then(Value::as_u64).unwrap_or(0);
        let Ok(req) = serde_json::from_value::<Incoming>(value) else {
            if !reply(error(
                raw_id,
                code::INVALID_REQUEST,
                "Invalid request",
                None,
            ))
            .await
            {
                return Ok(());
            }
            continue;
        };
        let id = req.id;
        let params = req.params.unwrap_or_else(|| json!({}));

        if !greeted {
            if req.method != method::HELLO {
                if !reply(error(
                    id,
                    code::HANDSHAKE_REQUIRED,
                    "Handshake required",
                    None,
                ))
                .await
                {
                    return Ok(());
                }
                continue;
            }
            let Ok(hello) = serde_json::from_value::<HelloParams>(params) else {
                if !reply(error(id, code::INVALID_PARAMS, "Invalid params", None)).await {
                    return Ok(());
                }
                continue;
            };
            let common = hello
                .versions
                .iter()
                .copied()
                .filter(|v| API_VERSIONS.contains(v))
                .max();
            let Some(version) = common else {
                let data = json!({ "supported": API_VERSIONS });
                let _ = reply(error(
                    id,
                    code::UNSUPPORTED_VERSION,
                    "Unsupported API version",
                    Some(data),
                ))
                .await;
                return Ok(());
            };
            let result = HelloResult {
                version,
                server: SERVER.to_string(),
                capabilities: handler.capabilities(),
            };
            if !reply(encode(
                id,
                serde_json::to_value(result).map_err(|_| internal("Internal error")),
            ))
            .await
            {
                return Ok(());
            }
            greeted = true;
            continue;
        }

        if req.method == method::HELLO {
            if !reply(error(id, code::INVALID_REQUEST, "Already greeted", None)).await {
                return Ok(());
            }
            continue;
        }
        while tasks.try_join_next().is_some() {}
        if tasks.len() >= MAX_INFLIGHT {
            if !reply(error(id, code::BUSY, "Too many requests in flight", None)).await {
                return Ok(());
            }
            continue;
        }
        let handler = handler.clone();
        let tx = tx.clone();
        tasks.spawn(async move {
            let out = tokio::time::timeout(REQUEST_TIMEOUT, handler.handle(&req.method, params))
                .await
                .unwrap_or_else(|_| Err(internal("Request timed out")));
            let _ = tx.send(encode(id, out)).await;
        });
    }
}

fn internal(message: &str) -> RpcError {
    RpcError {
        code: code::INTERNAL,
        message: message.to_string(),
        data: None,
    }
}

fn error(id: u64, code: i32, message: &str, data: Option<Value>) -> Vec<u8> {
    encode(
        id,
        Err(RpcError {
            code,
            message: message.to_string(),
            data,
        }),
    )
}

/// Serialize a response; anything over the response frame limit becomes an internal error.
fn encode(id: u64, out: Result<Value, RpcError>) -> Vec<u8> {
    let (result, error) = match out {
        Ok(v) => (Some(v), None),
        Err(e) => (None, Some(e)),
    };
    let response = Response {
        jsonrpc: "2.0".to_string(),
        id,
        result,
        error,
    };
    match serde_json::to_vec(&response) {
        Ok(bytes) if bytes.len() <= MAX_RESPONSE_FRAME => bytes,
        // The fallbacks are small fixed errors, so this recursion ends after one step.
        Ok(_) => encode(id, Err(internal("Response too large"))),
        Err(_) => encode(id, Err(internal("Internal error"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::read_frame;
    use crate::transport::{FRAME_TIMEOUT, HANDSHAKE_TIMEOUT};
    use tokio::io::DuplexStream;
    use tokio::task::JoinHandle;
    use tokio::time::Instant;

    struct Echo;

    impl Handler for Echo {
        async fn handle(&self, _method: &str, params: Value) -> Result<Value, RpcError> {
            Ok(params)
        }

        fn capabilities(&self) -> Vec<String> {
            Vec::new()
        }
    }

    fn start() -> (DuplexStream, JoinHandle<Result<(), SessionError>>) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let opts = ServeOptions {
            handshake_timeout: Some(HANDSHAKE_TIMEOUT),
            frame_timeout: Some(FRAME_TIMEOUT),
            activity: None,
        };
        (
            client,
            tokio::spawn(serve_with(server, Arc::new(Echo), opts)),
        )
    }

    async fn request(c: &mut DuplexStream, id: u64, method: &str, params: Value) -> Value {
        let req = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        write_frame(c, &serde_json::to_vec(&req).unwrap())
            .await
            .unwrap();
        let frame = read_frame(c, MAX_RESPONSE_FRAME).await.unwrap().unwrap();
        serde_json::from_slice(&frame).unwrap()
    }

    #[tokio::test(start_paused = true)]
    async fn silent_peer_dropped_after_handshake_timeout() {
        let (mut c, task) = start();
        let opened = Instant::now();
        let closed = read_frame(&mut c, MAX_RESPONSE_FRAME).await.unwrap();
        assert!(closed.is_none(), "dropped without a response");
        assert!(opened.elapsed() >= HANDSHAKE_TIMEOUT);
        assert!(task.await.unwrap().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn slow_frame_dropped() {
        let (mut c, task) = start();
        let hello = json!({"client": "test/0", "versions": [1]});
        assert_eq!(
            request(&mut c, 0, "hello", hello).await["result"]["version"],
            1
        );
        // An idle connection after hello is never timed out.
        tokio::time::sleep(Duration::from_secs(3600)).await;
        let echoed = request(&mut c, 1, "echo", json!({"a": 1})).await;
        assert_eq!(echoed["result"], json!({"a": 1}));

        // Start a 100-byte frame, send 10 bytes of it, then stall.
        c.write_all(&100u32.to_be_bytes()).await.unwrap();
        c.write_all(&[b' '; 10]).await.unwrap();
        let stalled = Instant::now();
        let closed = read_frame(&mut c, MAX_RESPONSE_FRAME).await.unwrap();
        assert!(closed.is_none(), "dropped without a response");
        assert!(stalled.elapsed() >= FRAME_TIMEOUT);
        assert!(task.await.unwrap().is_err());
    }
}
