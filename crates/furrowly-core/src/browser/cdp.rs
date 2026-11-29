//! A minimal Chrome DevTools Protocol client over the browser's loopback websocket:
//! JSON-RPC ids, flattened `sessionId`s, and one reader task that hands responses to
//! their callers and fans events out on a bounded broadcast channel.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use super::BrowserError;

const CALL_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Screenshots and HTML arrive as single messages; anything larger is a hostile page.
const MAX_MESSAGE: usize = 64 * 1024 * 1024;
const EVENT_CAPACITY: usize = 4096;

type Sink = SplitSink<WebSocketStream<MaybeTlsStream<TcpStream>>, Message>;
type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub session: Option<String>,
    pub method: String,
    pub params: Value,
}

pub struct CdpConn {
    sink: tokio::sync::Mutex<Sink>,
    pending: Pending,
    next_id: AtomicU64,
    events: broadcast::Sender<CdpEvent>,
    closed: Arc<AtomicBool>,
    reader: JoinHandle<()>,
}

impl CdpConn {
    /// Connects to a `ws://127.0.0.1:<port>/devtools/browser/<id>` URL. Errors never echo
    /// the URL: it is a credential for driving the browser.
    pub async fn connect(ws_url: &str) -> Result<CdpConn, BrowserError> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let connect = tokio_tungstenite::connect_async_with_config(ws_url, Some(config), true);
        let (ws, _) = tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| BrowserError::Launch("DevTools connection timed out".into()))?
            .map_err(|_| BrowserError::Launch("could not connect to DevTools".into()))?;
        let (sink, mut stream) = ws.split();
        let pending = Pending::default();
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let closed = Arc::new(AtomicBool::new(false));
        let reader = {
            let (pending, events, closed) = (pending.clone(), events.clone(), closed.clone());
            tokio::spawn(async move {
                while let Some(Ok(msg)) = stream.next().await {
                    let Message::Text(text) = msg else { continue };
                    let Ok(mut v) = serde_json::from_str::<Value>(text.as_str()) else {
                        continue;
                    };
                    if let Some(id) = v.get("id").and_then(Value::as_u64) {
                        let tx = pending
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .remove(&id);
                        if let Some(tx) = tx {
                            let res = match v.get_mut("error") {
                                Some(e) => Err(e
                                    .get("message")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown error")
                                    .to_owned()),
                                None => {
                                    Ok(v.get_mut("result").map(Value::take).unwrap_or_default())
                                }
                            };
                            let _ = tx.send(res);
                        }
                    } else if let Some(method) = v.get("method").and_then(Value::as_str) {
                        let _ = events.send(CdpEvent {
                            session: v
                                .get("sessionId")
                                .and_then(Value::as_str)
                                .map(str::to_owned),
                            method: method.to_owned(),
                            params: v.get_mut("params").map(Value::take).unwrap_or_default(),
                        });
                    }
                }
                closed.store(true, Ordering::SeqCst);
                // Dropping the senders fails every in-flight call.
                pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clear();
            })
        };
        Ok(CdpConn {
            sink: tokio::sync::Mutex::new(sink),
            pending,
            next_id: AtomicU64::new(1),
            events,
            closed,
            reader,
        })
    }

    /// One CDP command, on the browser (`None`) or a flattened target session.
    pub async fn call(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, BrowserError> {
        if self.is_closed() {
            return Err(BrowserError::Cdp("browser connection closed".into()));
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut msg = json!({"id": id, "method": method, "params": params});
        if let Some(s) = session {
            msg["sessionId"] = json!(s);
        }
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id, tx);
        let res = tokio::time::timeout(CALL_TIMEOUT, async {
            self.sink
                .lock()
                .await
                .send(Message::Text(msg.to_string().into()))
                .await
                .map_err(|_| BrowserError::Cdp("browser connection closed".into()))?;
            rx.await
                .map_err(|_| BrowserError::Cdp("browser connection closed".into()))?
                .map_err(|e| BrowserError::Cdp(format!("{method}: {e}")))
        })
        .await;
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&id);
        res.unwrap_or(Err(BrowserError::Timeout))
    }

    pub fn events(&self) -> broadcast::Receiver<CdpEvent> {
        self.events.subscribe()
    }

    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }
}

impl Drop for CdpConn {
    fn drop(&mut self) {
        self.reader.abort();
    }
}
