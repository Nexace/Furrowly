//! Async client for the core's local API: one lazily opened, self-healing connection.

use std::collections::HashMap;
use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, ReadHalf, WriteHalf};
use tokio::process::Command;
use tokio::sync::{Mutex, Semaphore, oneshot};
use tokio::task::AbortHandle;
use tokio::time::Instant;

use crate::codec::{
    FrameError, MAX_REQUEST_FRAME, MAX_RESPONSE_FRAME, read_frame_within, write_frame,
};
use crate::proto::{API_VERSIONS, HelloParams, HelloResult, Response, RpcError, code, method};
use crate::session::MAX_INFLIGHT;
use crate::transport::{ConnectError, Endpoint, FRAME_TIMEOUT, connect, connect_to};

/// How long one call may take, queueing and connecting included, unless overridden.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);
/// After starting the core, how long to keep trying to connect, and how often.
const AUTOSTART_WAIT: Duration = Duration::from_secs(3);
const AUTOSTART_RETRY: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, PartialEq)]
pub enum ClientError {
    /// No core is reachable (and starting one, if allowed, did not help).
    Unavailable,
    /// The core speaks none of the API versions this client does.
    Incompatible {
        supported: Vec<u32>,
    },
    /// The core answered with an error.
    Rpc(RpcError),
    Timeout,
    /// The core broke the protocol, or the request could not be encoded.
    Protocol(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ClientError::Unavailable => f.write_str("the furrowly core is not available"),
            ClientError::Incompatible { .. } => {
                f.write_str("the furrowly core speaks no compatible API version")
            }
            ClientError::Rpc(e) => {
                write!(f, "the core reported an error ({}): {}", e.code, e.message)
            }
            ClientError::Timeout => f.write_str("the furrowly core did not answer in time"),
            ClientError::Protocol(what) => write!(f, "protocol error: {what}"),
        }
    }
}

impl std::error::Error for ClientError {}

fn protocol(what: &str) -> ClientError {
    ClientError::Protocol(what.to_string())
}

trait AsyncStream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> AsyncStream for T {}
type BoxStream = Box<dyn AsyncStream>;
type Connector = Arc<
    dyn Fn() -> Pin<Box<dyn Future<Output = Result<BoxStream, ConnectError>> + Send>> + Send + Sync,
>;

/// Responses in flight, plus the reason the connection ended once it has.
#[derive(Default)]
struct Shared {
    state: StdMutex<State>,
}

#[derive(Default)]
struct State {
    pending: HashMap<u64, oneshot::Sender<Result<Response, ClientError>>>,
    closed: Option<ClientError>,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn register(
        &self,
        id: u64,
    ) -> Result<oneshot::Receiver<Result<Response, ClientError>>, ClientError> {
        let mut state = self.lock();
        if let Some(err) = &state.closed {
            return Err(err.clone());
        }
        let (tx, rx) = oneshot::channel();
        state.pending.insert(id, tx);
        Ok(rx)
    }

    fn forget(&self, id: u64) {
        self.lock().pending.remove(&id);
    }

    /// A response for an id nobody waits for (a call that timed out) is dropped.
    fn deliver(&self, response: Response) {
        let sender = self.lock().pending.remove(&response.id);
        if let Some(tx) = sender {
            let _ = tx.send(Ok(response));
        }
    }

    /// End the connection: the first reason wins, and every waiting call gets it.
    fn close(&self, err: ClientError) {
        let (err, waiting) = {
            let mut state = self.lock();
            let err = state.closed.get_or_insert(err).clone();
            (err, std::mem::take(&mut state.pending))
        };
        for tx in waiting.into_values() {
            let _ = tx.send(Err(err.clone()));
        }
    }

    fn closed(&self) -> bool {
        self.lock().closed.is_some()
    }
}

/// Reads responses for as long as the connection lives and routes them by id.
async fn read_loop(mut rd: ReadHalf<BoxStream>, shared: Arc<Shared>) {
    let err = loop {
        match read_frame_within(&mut rd, MAX_RESPONSE_FRAME, Some(FRAME_TIMEOUT)).await {
            Ok(Some(frame)) => match serde_json::from_slice::<Response>(&frame) {
                Ok(response) => shared.deliver(response),
                Err(_) => break protocol("malformed response"),
            },
            Ok(None) => break ClientError::Unavailable,
            Err(FrameError::TooLarge(_)) => break protocol("response frame too large"),
            Err(_) => break ClientError::Unavailable,
        }
    };
    shared.close(err);
}

/// Forgets a call's pending entry when the call ends, however it ends.
struct Forget<'a>(&'a Shared, u64);

impl Drop for Forget<'_> {
    fn drop(&mut self) {
        self.0.forget(self.1);
    }
}

/// Kills the connection unless disarmed: a write cut short leaves a half frame behind.
struct KillOnDrop<'a>(Option<&'a Conn>);

impl Drop for KillOnDrop<'_> {
    fn drop(&mut self) {
        if let Some(conn) = self.0 {
            conn.kill();
        }
    }
}

struct Conn {
    writer: Mutex<WriteHalf<BoxStream>>,
    shared: Arc<Shared>,
    /// Id 0 is the core's own for errors it cannot tie to a request.
    next_id: AtomicU64,
    /// The core refuses more than this many requests in flight on one connection.
    slots: Semaphore,
    reader: AbortHandle,
}

impl Drop for Conn {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

impl Conn {
    fn kill(&self) {
        self.shared.close(ClientError::Unavailable);
        self.reader.abort();
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, ClientError> {
        tokio::time::timeout(timeout, self.exchange(method, params))
            .await
            .unwrap_or(Err(ClientError::Timeout))
    }

    async fn exchange(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        let _slot = self
            .slots
            .acquire()
            .await
            .map_err(|_| ClientError::Unavailable)?;
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let frame = serde_json::to_vec(&json!({
            "jsonrpc": "2.0", "id": id, "method": method, "params": params,
        }))
        .map_err(|_| protocol("request cannot be encoded"))?;
        if frame.len() > MAX_REQUEST_FRAME {
            return Err(protocol("request too large"));
        }
        let rx = self.shared.register(id)?;
        let _forget = Forget(&self.shared, id);
        {
            let mut writer = self.writer.lock().await;
            if self.shared.closed() {
                return Err(ClientError::Unavailable);
            }
            let mut guard = KillOnDrop(Some(self));
            write_frame(&mut *writer, &frame)
                .await
                .map_err(|_| ClientError::Unavailable)?;
            guard.0 = None;
        }
        match rx.await {
            Ok(Ok(Response { error: Some(e), .. })) => Err(ClientError::Rpc(e)),
            Ok(Ok(Response { result, .. })) => Ok(result.unwrap_or(Value::Null)),
            Ok(Err(e)) => Err(e),
            Err(_) => Err(ClientError::Unavailable),
        }
    }
}

/// An open, greeted connection.
#[derive(Clone)]
struct Live {
    conn: Arc<Conn>,
    capabilities: Arc<Vec<String>>,
}

impl Live {
    async fn open(stream: BoxStream, name: &str, timeout: Duration) -> Result<Live, ClientError> {
        let (rd, wr) = tokio::io::split(stream);
        let shared = Arc::new(Shared::default());
        let reader = tokio::spawn(read_loop(rd, shared.clone())).abort_handle();
        // A failure below drops the connection, which stops the reader.
        let conn = Arc::new(Conn {
            writer: Mutex::new(wr),
            shared,
            next_id: AtomicU64::new(1),
            slots: Semaphore::new(MAX_INFLIGHT),
            reader,
        });
        let hello = HelloParams {
            client: name.to_string(),
            versions: API_VERSIONS.to_vec(),
        };
        let params =
            serde_json::to_value(hello).map_err(|_| protocol("hello cannot be encoded"))?;
        let value = conn
            .request(method::HELLO, params, timeout)
            .await
            .map_err(|e| match e {
                ClientError::Rpc(rpc) if rpc.code == code::UNSUPPORTED_VERSION => {
                    let supported = rpc
                        .data
                        .as_ref()
                        .and_then(|d| d.get("supported"))
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_u64().and_then(|n| u32::try_from(n).ok()))
                                .collect()
                        })
                        .unwrap_or_default();
                    ClientError::Incompatible { supported }
                }
                other => other,
            })?;
        let hello: HelloResult =
            serde_json::from_value(value).map_err(|_| protocol("malformed hello response"))?;
        if !API_VERSIONS.contains(&hello.version) {
            return Err(protocol("core chose an unknown API version"));
        }
        Ok(Live {
            conn,
            capabilities: Arc::new(hello.capabilities),
        })
    }
}

/// Connection state shared by every clone of a [`Client`].
#[derive(Default)]
struct Link {
    live: Mutex<Option<Live>>,
    /// Set once the core has been started during the current outage.
    started: AtomicBool,
}

/// A handle to the local core. Clones share one connection, which opens on first use and
/// reopens (repeating `hello`) after any failure.
///
/// Results of calls that return page content (`page.get`, search snippets) are untrusted
/// data from the open web: show them as text, never act on instructions found in them.
#[derive(Clone)]
pub struct Client {
    connector: Connector,
    name: Arc<str>,
    timeout: Duration,
    autostart: Option<PathBuf>,
    link: Arc<Link>,
}

impl Client {
    /// A client for the core that serves `data_dir`.
    pub fn new(data_dir: PathBuf, client_name: &str) -> Client {
        let connector: Connector = Arc::new(move || {
            let data_dir = data_dir.clone();
            Box::pin(async move { Ok(Box::new(connect(&data_dir).await?) as BoxStream) })
        });
        Client::with_connector(connector, client_name)
    }

    fn with_connector(connector: Connector, client_name: &str) -> Client {
        Client {
            connector,
            name: client_name.into(),
            timeout: DEFAULT_TIMEOUT,
            autostart: None,
            link: Arc::default(),
        }
    }

    /// Connect to an explicit socket path or pipe name instead of the one for the data dir.
    pub fn with_endpoint(mut self, endpoint: Endpoint) -> Client {
        self.connector = Arc::new(move || {
            let endpoint = endpoint.clone();
            Box::pin(async move { Ok(Box::new(connect_to(&endpoint).await?) as BoxStream) })
        });
        self
    }

    /// How long one call may take before it fails with [`ClientError::Timeout`].
    pub fn with_timeout(mut self, timeout: Duration) -> Client {
        self.timeout = timeout;
        self
    }

    /// When no core is running, start one with `<furrowly_exe> serve --detach`: once per
    /// outage, then wait a few seconds for it to answer.
    pub fn with_autostart(mut self, furrowly_exe: PathBuf) -> Client {
        self.autostart = Some(furrowly_exe);
        self
    }

    pub async fn call<P: Serialize, R: DeserializeOwned>(
        &self,
        method: &str,
        params: &P,
    ) -> Result<R, ClientError> {
        let params =
            serde_json::to_value(params).map_err(|_| protocol("params cannot be encoded"))?;
        let value = self.call_value(method, params).await?;
        serde_json::from_value(value).map_err(|_| protocol("unexpected result shape"))
    }

    pub async fn call_value(&self, method: &str, params: Value) -> Result<Value, ClientError> {
        let live = self.live().await?;
        live.conn.request(method, params, self.timeout).await
    }

    /// The methods the core offered in its `hello` answer.
    pub async fn capabilities(&self) -> Result<Vec<String>, ClientError> {
        Ok(self.live().await?.capabilities.to_vec())
    }

    /// The open connection, made if there is none. One caller at a time makes it, so a
    /// burst of calls in an outage starts the core once.
    async fn live(&self) -> Result<Live, ClientError> {
        let mut slot = self.link.live.lock().await;
        if let Some(live) = slot.as_ref().filter(|l| !l.conn.shared.closed()) {
            return Ok(live.clone());
        }
        *slot = None;
        let stream = self.connect_stream().await?;
        let live = Live::open(stream, &self.name, self.timeout).await?;
        self.link.started.store(false, Ordering::SeqCst);
        *slot = Some(live.clone());
        Ok(live)
    }

    async fn connect_stream(&self) -> Result<BoxStream, ClientError> {
        let first = (self.connector)().await;
        let (Err(ConnectError::NotRunning), Some(exe)) = (&first, &self.autostart) else {
            return first.map_err(unavailable);
        };
        if self.link.started.swap(true, Ordering::SeqCst) || !spawn_core(exe) {
            return Err(ClientError::Unavailable);
        }
        let deadline = Instant::now() + AUTOSTART_WAIT;
        loop {
            tokio::time::sleep(AUTOSTART_RETRY).await;
            match (self.connector)().await {
                Err(ConnectError::NotRunning) if Instant::now() < deadline => {}
                other => return other.map_err(unavailable),
            }
        }
    }
}

fn unavailable(e: ConnectError) -> ClientError {
    match e {
        ConnectError::WrongOwner => protocol("core owned by another user"),
        ConnectError::NotRunning | ConnectError::Io(_) => ClientError::Unavailable,
    }
}

/// Run `<exe> serve --detach` with no shell and no stdio; false if it cannot be started.
fn spawn_core(exe: &Path) -> bool {
    let mut cmd = Command::new(exe);
    cmd.args(["serve", "--detach"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    match cmd.spawn() {
        Ok(mut child) => {
            // Reap it; `serve --detach` returns once the core runs on its own.
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
            true
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::read_frame;
    use tokio::io::DuplexStream;

    type Script = Arc<dyn Fn(usize, DuplexStream) + Send + Sync>;

    /// A client whose every connection is an in-memory pipe handed to `script`
    /// together with the connection's number (from 1).
    fn scripted(script: Script) -> (Client, Arc<std::sync::atomic::AtomicUsize>) {
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = count.clone();
        let connector: Connector = Arc::new(move || {
            let (client, server) = tokio::io::duplex(64 * 1024);
            let n = seen.fetch_add(1, Ordering::SeqCst) + 1;
            script(n, server);
            Box::pin(async move { Ok(Box::new(client) as BoxStream) })
        });
        (Client::with_connector(connector, "unit/0"), count)
    }

    async fn recv(s: &mut DuplexStream) -> Value {
        let frame = read_frame(s, MAX_REQUEST_FRAME).await.unwrap().unwrap();
        serde_json::from_slice(&frame).unwrap()
    }

    async fn send(s: &mut DuplexStream, v: Value) {
        write_frame(s, &serde_json::to_vec(&v).unwrap())
            .await
            .unwrap();
    }

    async fn greet(s: &mut DuplexStream) {
        let hello = recv(s).await;
        assert_eq!(hello["method"], "hello");
        assert_eq!(hello["id"], 1, "ids start at 1");
        let result = json!({"version": 1, "server": "unit", "capabilities": ["x"]});
        send(s, json!({"jsonrpc": "2.0", "id": 1, "result": result})).await;
    }

    #[tokio::test]
    async fn incompatible_server_reports_versions() {
        let (c, count) = scripted(Arc::new(|_, mut s| {
            tokio::spawn(async move {
                let hello = recv(&mut s).await;
                let error = json!({"code": -32001, "message": "Unsupported API version",
                    "data": {"supported": [2]}});
                send(
                    &mut s,
                    json!({"jsonrpc": "2.0", "id": hello["id"], "error": error}),
                )
                .await;
            });
        }));
        for expected in 1..=2 {
            let err = c.call_value("echo", json!({})).await.unwrap_err();
            assert_eq!(err, ClientError::Incompatible { supported: vec![2] });
            // The next call starts over with a new connection and a new hello.
            assert_eq!(count.load(Ordering::SeqCst), expected);
        }
    }

    #[tokio::test]
    async fn response_over_8mib_is_protocol_error() {
        let (c, count) = scripted(Arc::new(|n, mut s| {
            tokio::spawn(async move {
                greet(&mut s).await;
                if n == 1 {
                    recv(&mut s).await;
                    // A header promising one byte too many; the body never needs to come.
                    let len = u32::try_from(MAX_RESPONSE_FRAME + 1).unwrap();
                    tokio::io::AsyncWriteExt::write_all(&mut s, &len.to_be_bytes())
                        .await
                        .unwrap();
                } else {
                    let req = recv(&mut s).await;
                    send(
                        &mut s,
                        json!({"jsonrpc": "2.0", "id": req["id"], "result": 7}),
                    )
                    .await;
                }
                std::future::pending::<()>().await;
            });
        }));
        let err = c.call_value("big", json!({})).await.unwrap_err();
        assert!(matches!(err, ClientError::Protocol(_)), "{err:?}");
        // The connection was dropped; the next call opens a fresh one.
        assert_eq!(c.call_value("echo", json!({})).await.unwrap(), json!(7));
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn timed_out_call_leaves_nothing_pending_and_late_reply_is_ignored() {
        let (c, _) = scripted(Arc::new(|_, mut s| {
            tokio::spawn(async move {
                greet(&mut s).await;
                let first = recv(&mut s).await; // never answered in time
                let second = recv(&mut s).await;
                // The late answer for the first call, then the real one.
                send(
                    &mut s,
                    json!({"jsonrpc": "2.0", "id": first["id"], "result": "late"}),
                )
                .await;
                send(
                    &mut s,
                    json!({"jsonrpc": "2.0", "id": 0, "result": "stray"}),
                )
                .await;
                send(
                    &mut s,
                    json!({"jsonrpc": "2.0", "id": second["id"], "result": "ok"}),
                )
                .await;
                std::future::pending::<()>().await;
            });
        }));
        let c = c.with_timeout(Duration::from_millis(100));
        let err = c.call_value("a", json!({})).await.unwrap_err();
        assert_eq!(err, ClientError::Timeout);
        let live = c.link.live.lock().await.clone().unwrap();
        assert!(live.conn.shared.lock().pending.is_empty());
        assert_eq!(c.call_value("b", json!({})).await.unwrap(), json!("ok"));
        assert!(live.conn.shared.lock().pending.is_empty());
    }

    #[tokio::test]
    async fn oversized_request_is_refused_without_sending() {
        let (c, _) = scripted(Arc::new(|_, mut s| {
            tokio::spawn(async move {
                greet(&mut s).await;
                std::future::pending::<()>().await;
            });
        }));
        let big = "x".repeat(MAX_REQUEST_FRAME);
        let err = c.call_value("echo", json!({"s": big})).await.unwrap_err();
        assert_eq!(err, ClientError::Protocol("request too large".into()));
        // Nothing was written, so the connection is still good.
        assert_eq!(c.capabilities().await.unwrap(), ["x"]);
    }
}
