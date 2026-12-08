//! A minimal Chrome DevTools Protocol client over the browser's loopback websocket:
//! JSON-RPC ids, flattened `sessionId`s, and one reader task that hands responses to
//! their callers and fans events out on a bounded broadcast channel.
//!
//! A page can make the browser send a message over [`MAX_MESSAGE`] (a huge POST body in a
//! paused request, a huge dialog text). [`Capped`] skips such a frame without buffering it
//! and hands the reader a small note in its place: a response fails its call, a message of a
//! target session becomes an [`OVERSIZED`] event (the interceptor closes that page, since the
//! lost message may have been one its guards needed), and anything else ends the connection,
//! which kills the browser. Either way no request the guards did not see goes out.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use url::Url;

use super::BrowserError;

const CALL_TIMEOUT: Duration = Duration::from_secs(15);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Screenshots (<= 5 MiB, base64) and HTML (<= 5 MiB, up to 6x when JSON-escaped)
/// arrive as single messages. Larger ones are skipped (see the module docs).
const MAX_MESSAGE: usize = 32 * 1024 * 1024;
const EVENT_CAPACITY: usize = 4096;
/// The event a target session gets in place of a message that was too large to read.
pub(crate) const OVERSIZED: &str = "Furrowly.oversized";
/// Top-level key of the note [`Capped`] puts in place of a skipped frame. The browser never
/// sends it: CDP messages only have `id`, `method`, `params`, `result`, `error`, `sessionId`.
const NOTE: &str = "furrowlyOversized";

type Sink = SplitSink<WebSocketStream<Capped<TcpStream>>, Message>;
type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;
/// `None` once the reader has stopped, so every receiver sees `Closed`.
type Events = Arc<Mutex<Option<broadcast::Sender<CdpEvent>>>>;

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
    events: Events,
    closed: watch::Receiver<bool>,
    reader: JoinHandle<()>,
}

impl CdpConn {
    /// Connects to a `ws://127.0.0.1:<port>/devtools/browser/<id>` URL. Errors never echo
    /// the URL: it is a credential for driving the browser.
    pub async fn connect(ws_url: &str) -> Result<CdpConn, BrowserError> {
        let config = WebSocketConfig::default()
            .max_message_size(Some(MAX_MESSAGE))
            .max_frame_size(Some(MAX_MESSAGE));
        let refused = |_| BrowserError::Launch("could not connect to DevTools".into());
        let connect = async {
            let url =
                Url::parse(ws_url).map_err(|_| BrowserError::Launch("bad DevTools URL".into()))?;
            let addr = url.socket_addrs(|| None).map_err(refused)?;
            let tcp = TcpStream::connect(&*addr).await.map_err(refused)?;
            tokio_tungstenite::client_async_with_config(ws_url, Capped::new(tcp), Some(config))
                .await
                .map_err(|_| BrowserError::Launch("could not connect to DevTools".into()))
        };
        let (ws, _) = tokio::time::timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| BrowserError::Launch("DevTools connection timed out".into()))??;
        let (sink, mut stream) = ws.split();
        let pending = Pending::default();
        let (tx, _) = broadcast::channel(EVENT_CAPACITY);
        let events: Events = Arc::new(Mutex::new(Some(tx.clone())));
        let (closed_tx, closed) = watch::channel(false);
        let reader = {
            let (pending, shared, events) = (pending.clone(), events.clone(), tx);
            tokio::spawn(async move {
                while let Some(Ok(msg)) = stream.next().await {
                    let Message::Text(text) = msg else { continue };
                    let Ok(mut v) = serde_json::from_str::<Value>(text.as_str()) else {
                        continue;
                    };
                    if v.get(NOTE).is_some() {
                        if let Some(id) = v["id"].as_u64() {
                            let tx = pending
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .remove(&id);
                            if let Some(tx) = tx {
                                let _ = tx.send(Err("message too large".into()));
                            }
                        } else if let Some(sid) = v["sessionId"].as_str() {
                            let _ = events.send(CdpEvent {
                                session: Some(sid.to_owned()),
                                method: OVERSIZED.to_owned(),
                                params: json!({"requestId": v["requestId"].take()}),
                            });
                        } else {
                            // Not tied to a call or a page: a lost browser-level event (an
                            // attach, say) could leave a target unguarded.
                            break;
                        }
                    } else if let Some(id) = v.get("id").and_then(Value::as_u64) {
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
                // Any end (close, error, an unattributable oversized message): fail every in-flight
                // call, close the event stream and tell the owner to kill the browser.
                closed_tx.send_replace(true);
                shared.lock().unwrap_or_else(PoisonError::into_inner).take();
                drop(events);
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
        match &*self.events.lock().unwrap_or_else(PoisonError::into_inner) {
            Some(tx) => tx.subscribe(),
            None => broadcast::channel(1).1,
        }
    }

    pub fn is_closed(&self) -> bool {
        *self.closed.borrow()
    }

    /// Becomes `true` when the connection is gone.
    pub(crate) fn closed_watch(&self) -> watch::Receiver<bool> {
        self.closed.clone()
    }
}

impl Drop for CdpConn {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// Bytes kept from each end of a skipped frame: enough for `{"id":N` and `"sessionId":"…"}`.
const KEEP: usize = 128;

/// Passes a websocket client stream through, except that a frame whose payload is over
/// [`MAX_MESSAGE`] is read and discarded as it arrives and replaced by a small text frame
/// carrying only the call `id` or `sessionId` it belonged to (see [`note`]). An oversized
/// frame that is not a whole text message is an I/O error, which ends the connection.
pub(crate) struct Capped<S> {
    inner: S,
    state: Frame,
    out: VecDeque<u8>,
}

enum Frame {
    /// The HTTP upgrade response, up to its blank line.
    Handshake(u32),
    Header(Vec<u8>),
    Pass(u64),
    Skip {
        left: u64,
        head: Vec<u8>,
        tail: VecDeque<u8>,
    },
}

impl<S> Capped<S> {
    pub(crate) fn new(inner: S) -> Self {
        Capped {
            inner,
            state: Frame::Handshake(0),
            out: VecDeque::new(),
        }
    }

    fn feed(&mut self, mut data: &[u8]) -> io::Result<()> {
        while let Some((&byte, rest)) = data.split_first() {
            match &mut self.state {
                Frame::Handshake(last4) => {
                    *last4 = (*last4 << 8) | u32::from(byte);
                    self.out.push_back(byte);
                    data = rest;
                    if *last4 == u32::from_be_bytes(*b"\r\n\r\n") {
                        self.state = Frame::Header(Vec::new());
                    }
                }
                Frame::Header(h) => {
                    h.push(byte);
                    data = rest;
                    let Some(len) = payload_len(h) else { continue };
                    let header = std::mem::take(h);
                    if len <= MAX_MESSAGE as u64 {
                        self.out.extend(&header);
                        self.state = if len == 0 {
                            Frame::Header(Vec::new())
                        } else {
                            Frame::Pass(len)
                        };
                    } else if header[0] == 0x81 && header[1] & 0x80 == 0 {
                        self.state = Frame::Skip {
                            left: len,
                            head: Vec::with_capacity(KEEP),
                            tail: VecDeque::with_capacity(KEEP),
                        };
                    } else {
                        return Err(io::Error::other("oversized websocket frame"));
                    }
                }
                Frame::Pass(left) => {
                    let n = data.len().min(usize::try_from(*left).unwrap_or(usize::MAX));
                    self.out.extend(&data[..n]);
                    data = &data[n..];
                    *left -= n as u64;
                    if *left == 0 {
                        self.state = Frame::Header(Vec::new());
                    }
                }
                Frame::Skip { left, head, tail } => {
                    let n = data.len().min(usize::try_from(*left).unwrap_or(usize::MAX));
                    let chunk = &data[..n];
                    let room = KEEP - head.len();
                    head.extend(&chunk[..room.min(n)]);
                    for &b in &chunk[n.saturating_sub(KEEP)..] {
                        if tail.len() == KEEP {
                            tail.pop_front();
                        }
                        tail.push_back(b);
                    }
                    data = &data[n..];
                    *left -= n as u64;
                    if *left == 0 {
                        let payload = note(head, tail.make_contiguous());
                        self.out.push_back(0x81);
                        // A note is a few hundred bytes at most.
                        match u8::try_from(payload.len()) {
                            Ok(n) if n < 126 => self.out.push_back(n),
                            _ => {
                                self.out.push_back(126);
                                let n = u16::try_from(payload.len()).unwrap_or(u16::MAX);
                                self.out.extend(n.to_be_bytes());
                            }
                        }
                        self.out.extend(payload);
                        self.state = Frame::Header(Vec::new());
                    }
                }
            }
        }
        Ok(())
    }
}

/// The payload length once `h` holds the whole frame header, else `None`.
fn payload_len(h: &[u8]) -> Option<u64> {
    let [_, b1, ..] = *h else { return None };
    let (ext, mask) = (
        match b1 & 0x7f {
            126 => 2,
            127 => 8,
            _ => 0,
        },
        if b1 & 0x80 != 0 { 4 } else { 0 },
    );
    if h.len() < 2 + ext + mask {
        return None;
    }
    Some(match ext {
        0 => u64::from(b1 & 0x7f),
        2 => u64::from(u16::from_be_bytes([h[2], h[3]])),
        _ => u64::from_be_bytes(h[2..10].try_into().ok()?),
    })
}

/// The note for a skipped message: its call id when it starts `{"id":N` (a response), else
/// the `sessionId` when it ends with one (a target's message), plus the `requestId` of a
/// paused request. Page text inside the JSON is escaped, so it cannot forge any of them; the
/// browser writes both ends.
fn note(head: &[u8], tail: &[u8]) -> Vec<u8> {
    let id = head
        .strip_prefix(b"{\"id\":")
        .map(|rest| {
            rest.iter()
                .take_while(|b| b.is_ascii_digit())
                .copied()
                .collect::<Vec<_>>()
        })
        .and_then(|digits| std::str::from_utf8(&digits).ok()?.parse::<u64>().ok());
    let sid = tail.strip_suffix(b"\"}").and_then(|t| {
        let at = t.windows(13).rposition(|w| w == b"\"sessionId\":\"")?;
        let sid = &t[at + 13..];
        (!sid.is_empty() && sid.iter().all(u8::is_ascii_alphanumeric))
            .then(|| String::from_utf8_lossy(sid).into_owned())
    });
    // A paused request's id is its first param, ahead of any page text.
    let request = head
        .strip_prefix(br#"{"method":"Fetch.requestPaused","params":{"requestId":""#)
        .and_then(|rest| {
            let r = &rest[..rest.iter().position(|&b| b == b'"')?];
            (!r.is_empty()
                && r.iter()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(b)))
            .then(|| String::from_utf8_lossy(r).into_owned())
        });
    json!({ NOTE: true, "id": id, "sessionId": sid, "requestId": request })
        .to_string()
        .into_bytes()
}

impl<S: AsyncRead + Unpin> AsyncRead for Capped<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        loop {
            if !me.out.is_empty() {
                let front = me.out.as_slices().0;
                let n = buf.remaining().min(front.len());
                buf.put_slice(&front[..n]);
                me.out.drain(..n);
                return Poll::Ready(Ok(()));
            }
            let mut raw = [0u8; 16 * 1024];
            let mut rb = ReadBuf::new(&mut raw);
            match Pin::new(&mut me.inner).poll_read(cx, &mut rb) {
                Poll::Ready(Ok(())) if rb.filled().is_empty() => return Poll::Ready(Ok(())),
                Poll::Ready(Ok(())) => me.feed(rb.filled())?,
                other => return other,
            }
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Capped<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}
