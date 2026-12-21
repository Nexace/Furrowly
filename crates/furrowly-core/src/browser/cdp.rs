//! A minimal Chrome DevTools Protocol client: JSON-RPC ids, flattened `sessionId`s, one
//! writer task, and one reader task that hands responses to their callers and fans events
//! out on a bounded broadcast channel. On Unix it speaks over the `--remote-debugging-pipe`
//! pipes only the browser holds (NUL-terminated JSON); elsewhere over the browser's loopback
//! websocket, which any local process can reach.
//!
//! A page can make the browser send a message over [`MAX_MESSAGE`] (a huge POST body in a
//! paused request, a huge dialog text). [`Capped`] (websocket) and `NulFrames` (pipe) skip
//! such a message without buffering it
//! and hand the reader a small note in its place: a response fails its call, a message of a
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

use futures_util::{SinkExt, Stream, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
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
    /// To the writer task, so a call dropped mid-write never leaves half a message behind.
    out: mpsc::UnboundedSender<String>,
    pending: Pending,
    next_id: AtomicU64,
    events: Events,
    closed: watch::Receiver<bool>,
    reader: JoinHandle<()>,
    writer: JoinHandle<()>,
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
        let (mut sink, stream) = ws.split();
        let incoming = stream
            .take_while(|m| std::future::ready(m.is_ok()))
            .filter_map(|m| {
                std::future::ready(match m {
                    Ok(Message::Text(text)) => Some(text.as_bytes().to_vec()),
                    _ => None,
                })
            });
        let (out, mut msgs) = mpsc::unbounded_channel::<String>();
        Ok(Self::start(Box::pin(incoming), out, async move {
            while let Some(m) = msgs.recv().await {
                if sink.send(Message::Text(m.into())).await.is_err() {
                    break;
                }
            }
        }))
    }

    /// Speaks CDP over the `--remote-debugging-pipe` pipes: `from_browser` is the read end of
    /// the browser's fd 4, `to_browser` the write end of its fd 3.
    #[cfg(unix)]
    pub(crate) fn over_pipe(
        from_browser: std::io::PipeReader,
        to_browser: std::io::PipeWriter,
    ) -> io::Result<CdpConn> {
        use tokio::io::AsyncWriteExt;
        use tokio::net::unix::pipe;
        let rx = pipe::Receiver::from_owned_fd(from_browser.into())?;
        let mut tx = pipe::Sender::from_owned_fd(to_browser.into())?;
        let (out, mut msgs) = mpsc::unbounded_channel::<String>();
        Ok(Self::start(pipe_messages(rx), out, async move {
            while let Some(m) = msgs.recv().await {
                let mut m = m.into_bytes();
                m.push(0);
                if tx.write_all(&m).await.is_err() {
                    break;
                }
            }
        }))
    }

    /// Runs the reader over `incoming` (whole messages) and `writer`, which drains the
    /// receiver of `out` and returns when the browser stops taking messages.
    fn start(
        mut incoming: impl Stream<Item = Vec<u8>> + Send + Unpin + 'static,
        out: mpsc::UnboundedSender<String>,
        writer: impl Future<Output = ()> + Send + 'static,
    ) -> CdpConn {
        let pending = Pending::default();
        let (tx, _) = broadcast::channel(EVENT_CAPACITY);
        let events: Events = Arc::new(Mutex::new(Some(tx.clone())));
        let (closed_tx, closed) = watch::channel(false);
        let closed_tx = Arc::new(closed_tx);
        let writer = {
            let (pending, closed_tx) = (pending.clone(), closed_tx.clone());
            tokio::spawn(async move {
                writer.await;
                // A browser that stops reading would leave every call waiting for its timeout.
                closed_tx.send_replace(true);
                pending
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clear();
            })
        };
        let reader = {
            let (pending, shared, events) = (pending.clone(), events.clone(), tx);
            tokio::spawn(async move {
                while let Some(raw) = incoming.next().await {
                    let Ok(mut v) = serde_json::from_slice::<Value>(&raw) else {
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
        CdpConn {
            out,
            pending,
            next_id: AtomicU64::new(1),
            events,
            closed,
            reader,
            writer,
        }
    }

    /// One CDP command, on the browser (`None`) or a flattened target session.
    pub async fn call(
        &self,
        session: Option<&str>,
        method: &str,
        params: Value,
    ) -> Result<Value, BrowserError> {
        self.call_within(CALL_TIMEOUT, session, method, params)
            .await
    }

    /// [`call`](Self::call) with its own deadline: the first call waits for the browser to start.
    pub(crate) async fn call_within(
        &self,
        timeout: Duration,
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
        {
            let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
            if self.is_closed() {
                return Err(BrowserError::Cdp("browser connection closed".into()));
            }
            pending.insert(id, tx);
        }
        let _guard = PendingGuard {
            pending: &self.pending,
            id,
        };
        let res = tokio::time::timeout(timeout, async {
            self.out
                .send(msg.to_string())
                .map_err(|_| BrowserError::Cdp("browser connection closed".into()))?;
            rx.await
                .map_err(|_| BrowserError::Cdp("browser connection closed".into()))?
                .map_err(|e| BrowserError::Cdp(format!("{method}: {e}")))
        })
        .await;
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

/// Removes one in-flight call from `pending` on return or cancellation.
struct PendingGuard<'a> {
    pending: &'a Pending,
    id: u64,
}

impl Drop for PendingGuard<'_> {
    fn drop(&mut self) {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.id);
    }
}

impl Drop for CdpConn {
    fn drop(&mut self) {
        self.reader.abort();
        self.writer.abort();
    }
}

/// Bytes kept from each end of a skipped frame: enough for `{"id":N` and `"sessionId":"…"}`.
const KEEP: usize = 128;

/// Appends the last [`KEEP`] bytes of `bytes` to `tail`, which keeps at most [`KEEP`].
fn keep_tail(tail: &mut VecDeque<u8>, bytes: &[u8]) {
    for &b in &bytes[bytes.len().saturating_sub(KEEP)..] {
        if tail.len() == KEEP {
            tail.pop_front();
        }
        tail.push_back(b);
    }
}

/// Splits the browser's NUL-terminated pipe messages. One over [`MAX_MESSAGE`] is dropped as
/// it arrives and replaced by its [`note`], as [`Capped`] does for a websocket frame.
#[cfg(unix)]
#[derive(Default)]
struct NulFrames {
    buf: Vec<u8>,
    /// Head and tail of the message being skipped.
    skip: Option<(Vec<u8>, VecDeque<u8>)>,
}

#[cfg(unix)]
impl NulFrames {
    fn feed(&mut self, mut data: &[u8], out: &mut VecDeque<Vec<u8>>) {
        while !data.is_empty() {
            let end = data.iter().position(|&b| b == 0);
            let part = &data[..end.unwrap_or(data.len())];
            match &mut self.skip {
                Some((_, tail)) => keep_tail(tail, part),
                None => {
                    self.buf.extend_from_slice(part);
                    if self.buf.len() > MAX_MESSAGE {
                        let mut tail = VecDeque::with_capacity(KEEP);
                        keep_tail(&mut tail, &self.buf);
                        let head = self.buf[..KEEP].to_vec();
                        self.buf = Vec::new();
                        self.skip = Some((head, tail));
                    }
                }
            }
            let Some(end) = end else { break };
            out.push_back(match self.skip.take() {
                Some((head, mut tail)) => note(&head, tail.make_contiguous()),
                None => std::mem::take(&mut self.buf),
            });
            data = &data[end + 1..];
        }
    }
}

/// Whole messages from the browser's pipe; ends at EOF or a read error, dropping a partial one.
#[cfg(unix)]
fn pipe_messages(
    rx: tokio::net::unix::pipe::Receiver,
) -> impl Stream<Item = Vec<u8>> + Send + Unpin + 'static {
    use tokio::io::AsyncReadExt;
    let state = (
        rx,
        NulFrames::default(),
        VecDeque::new(),
        vec![0u8; 64 * 1024],
    );
    Box::pin(futures_util::stream::unfold(
        state,
        |(mut rx, mut frames, mut ready, mut chunk)| async move {
            loop {
                if let Some(m) = ready.pop_front() {
                    return Some((m, (rx, frames, ready, chunk)));
                }
                match rx.read(&mut chunk).await {
                    Ok(0) | Err(_) => return None,
                    Ok(n) => frames.feed(&chunk[..n], &mut ready),
                }
            }
        },
    ))
}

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
                    keep_tail(tail, chunk);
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::unix::pipe;

    fn frames(chunks: &[&[u8]]) -> Vec<Vec<u8>> {
        let (mut f, mut out) = (NulFrames::default(), VecDeque::new());
        for c in chunks {
            f.feed(c, &mut out);
        }
        out.into()
    }

    #[test]
    fn nul_frames_split_reads_and_several_per_read() {
        let all: &[u8] = b"{\"id\":1}\0{\"id\":2}\0";
        let one_by_one: Vec<&[u8]> = all.chunks(1).collect();
        let want = vec![b"{\"id\":1}".to_vec(), b"{\"id\":2}".to_vec()];
        assert_eq!(frames(&one_by_one), want);
        assert_eq!(frames(&[all]), want);
        // A partial frame waits for its NUL.
        let (done, part): (&[u8], &[u8]) = (b"{\"id\":1}\0{\"id\"", b":2}\0");
        assert_eq!(frames(&[done]), want[..1]);
        assert_eq!(frames(&[done, part]), want);
    }

    #[test]
    fn nul_frames_skip_an_oversized_message_without_buffering_it() {
        let (mut f, mut out) = (NulFrames::default(), VecDeque::new());
        let chunk = vec![b'x'; 64 * 1024];
        f.feed(br#"{"id":7,"result":{"data":""#, &mut out);
        let mut sent = 0;
        while sent <= MAX_MESSAGE {
            f.feed(&chunk, &mut out);
            sent += chunk.len();
            assert!(
                f.buf.len() <= MAX_MESSAGE + chunk.len(),
                "buffered {}",
                f.buf.len()
            );
        }
        assert!(f.buf.capacity() <= MAX_MESSAGE + 2 * chunk.len());
        f.feed(b"\"}}\0{\"id\":8}\0", &mut out);
        let got: Vec<Value> = out
            .iter()
            .map(|m| serde_json::from_slice(m).unwrap())
            .collect();
        assert_eq!(got[0][NOTE], true);
        assert_eq!(got[0]["id"], 7);
        assert_eq!(got[1], json!({"id": 8}));
        assert_eq!(got.len(), 2);
        // A target's oversized event keeps its session id.
        let (mut f, mut out) = (NulFrames::default(), VecDeque::new());
        f.feed(
            br#"{"method":"Fetch.requestPaused","params":{"requestId":"r","x":""#,
            &mut out,
        );
        f.feed(&vec![b'y'; MAX_MESSAGE + 1], &mut out);
        f.feed(br#""},"sessionId":"ABC123"}"#, &mut out);
        f.feed(b"\0", &mut out);
        let v: Value = serde_json::from_slice(&out[0]).unwrap();
        assert_eq!(
            (v["sessionId"].as_str(), v["requestId"].as_str()),
            (Some("ABC123"), Some("r"))
        );
    }

    /// `CdpConn` over two pipes, and the fake browser's ends.
    fn pair() -> (CdpConn, BufReader<pipe::Receiver>, pipe::Sender) {
        let (from_browser, browser_out) = std::io::pipe().unwrap();
        let (browser_in, to_browser) = std::io::pipe().unwrap();
        let conn = CdpConn::over_pipe(from_browser, to_browser).unwrap();
        let rx = pipe::Receiver::from_owned_fd(browser_in.into()).unwrap();
        (
            conn,
            BufReader::new(rx),
            pipe::Sender::from_owned_fd(browser_out.into()).unwrap(),
        )
    }

    async fn request(rx: &mut BufReader<pipe::Receiver>) -> Value {
        let mut buf = Vec::new();
        rx.read_until(0, &mut buf).await.unwrap();
        assert_eq!(buf.pop(), Some(0));
        serde_json::from_slice(&buf).unwrap()
    }

    #[tokio::test]
    async fn pipe_calls_events_and_sessions() {
        let (conn, mut rx, mut tx) = pair();
        let mut events = conn.events();
        let peer = tokio::spawn(async move {
            let req = request(&mut rx).await;
            assert_eq!(req["method"], "A.a");
            assert_eq!(req["sessionId"], "S1");
            // An event and the response in one write, then a reply split over two.
            let both = format!(
                "{{\"method\":\"Page.x\",\"params\":{{\"a\":1}},\"sessionId\":\"S1\"}}\0{{\"id\":{},\"result\":{{\"ok\":true}}}}\0",
                req["id"]
            );
            tx.write_all(both.as_bytes()).await.unwrap();
            let req = request(&mut rx).await;
            let reply = format!(
                "{{\"id\":{},\"error\":{{\"message\":\"nope\"}}}}\0",
                req["id"]
            );
            let (a, b) = reply.as_bytes().split_at(5);
            tx.write_all(a).await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            tx.write_all(b).await.unwrap();
            (rx, tx)
        });
        let got = conn.call(Some("S1"), "A.a", json!({})).await.unwrap();
        assert_eq!(got, json!({"ok": true}));
        let ev = events.recv().await.unwrap();
        assert_eq!(
            (ev.method.as_str(), ev.session.as_deref()),
            ("Page.x", Some("S1"))
        );
        assert_eq!(ev.params["a"], 1);
        let err = conn.call(None, "B.b", json!({})).await.unwrap_err();
        assert_eq!(err, BrowserError::Cdp("B.b: nope".into()));
        let _ends = peer.await.unwrap();
        assert!(!conn.is_closed());
    }

    #[tokio::test]
    async fn pipe_oversized_response_fails_only_its_call() {
        let (conn, mut rx, mut tx) = pair();
        tokio::spawn(async move {
            let req = request(&mut rx).await;
            let huge = "x".repeat(MAX_MESSAGE + 10);
            let reply = format!(
                "{{\"id\":{},\"result\":{{\"data\":\"{huge}\"}}}}\0",
                req["id"]
            );
            tx.write_all(reply.as_bytes()).await.unwrap();
            let req = request(&mut rx).await;
            let reply = format!("{{\"id\":{},\"result\":{{\"ok\":true}}}}\0", req["id"]);
            tx.write_all(reply.as_bytes()).await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let first = conn.call(None, "A.a", json!({})).await;
        assert!(matches!(first, Err(BrowserError::Cdp(_))), "{first:?}");
        assert_eq!(conn.call(None, "B.b", json!({})).await.unwrap()["ok"], true);
        assert!(!conn.is_closed());
    }

    /// The browser exiting mid-message: in-flight calls fail at once, events close, and the
    /// partial message is never delivered.
    #[tokio::test]
    async fn pipe_eof_fails_calls_and_closes_events() {
        let (conn, mut rx, mut tx) = pair();
        let mut events = conn.events();
        tokio::spawn(async move {
            let _ = request(&mut rx).await;
            tx.write_all(b"{\"method\":\"Page.half\",\"par")
                .await
                .unwrap();
        });
        let got = tokio::time::timeout(Duration::from_secs(5), conn.call(None, "A.a", json!({})))
            .await
            .expect("EOF must fail the call at once");
        assert_eq!(
            got,
            Err(BrowserError::Cdp("browser connection closed".into()))
        );
        assert!(matches!(
            events.recv().await,
            Err(broadcast::error::RecvError::Closed)
        ));
        assert!(conn.is_closed());
        assert!(conn.call(None, "B.b", json!({})).await.is_err());
    }

    /// A peer that stops reading (closes its read end) fails calls at once instead of after
    /// the call timeout; another connection is unaffected.
    #[tokio::test]
    async fn pipe_peer_closing_its_read_end_fails_calls() {
        let (conn, rx, _tx) = pair();
        drop(rx);
        let got = tokio::time::timeout(Duration::from_secs(5), conn.call(None, "A.a", json!({})))
            .await
            .expect("a closed pipe must fail the call at once");
        assert!(matches!(got, Err(BrowserError::Cdp(_))), "{got:?}");
        assert!(conn.is_closed());
        let (other, mut rx, mut tx) = pair();
        tokio::spawn(async move {
            let req = request(&mut rx).await;
            let reply = format!("{{\"id\":{},\"result\":{{}}}}\0", req["id"]);
            tx.write_all(reply.as_bytes()).await.unwrap();
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        assert_eq!(other.call(None, "A.a", json!({})).await.unwrap(), json!({}));
    }
}
