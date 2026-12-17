//! SSRF-guarded HTTP/1.1 egress proxy for the browser.
//!
//! Every browser request goes through here. Targets are parsed with the `url` crate (so
//! decimal/octal/hex IPv4 spellings fold to one address), names are resolved here, and
//! only resolved `SocketAddr`s that are in `allow` or pass `is_blocked_ip` are ever
//! dialled; nothing re-resolves after the check. `CONNECT` tunnels (HTTPS, WSS) and
//! absolute-form requests (plain HTTP) are served, one request per client connection.
//!
//! Heads are parsed with `httparse` (hyper's own parser) rather than a hyper server
//! connection: hyper silently drops `Content-Length` when `Transfer-Encoding` is
//! present, and this proxy must reject that combination outright.
//!
//! Plain HTTP is strictly one exchange: the request body is forwarded by
//! `Content-Length`, the response is re-framed with `Connection: close`, and the client
//! connection closes when the response body ends. No client byte after the first
//! request is ever forwarded, so a hostile upstream answering `keep-alive` cannot
//! capture the browser's next request for another site.

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{Instant, Sleep, sleep, timeout, timeout_at};
use url::{Host, Position, Url};

use crate::fetch::is_blocked_ip;

const MAX_CONNS: usize = 256;
const MAX_HEAD: usize = 16 * 1024;
const MAX_RESPONSE_HEAD: usize = 64 * 1024;
const MAX_HEADERS: usize = 100;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE: Duration = Duration::from_secs(60);
const MAX_LIFETIME: Duration = Duration::from_secs(600);
const MAX_BLOCKED: usize = 50;
const MAX_BLOCKED_LEN: usize = 2048;

/// Test hooks: `allow` exempts exact addresses (test servers on loopback), and
/// `resolve_override` answers DNS for listed hostnames. `Default` is the production policy.
#[derive(Debug, Clone, Default)]
pub struct EgressPolicy {
    pub allow: Vec<SocketAddr>,
    pub resolve_override: HashMap<String, Vec<IpAddr>>,
}

type Blocked = Arc<Mutex<VecDeque<String>>>;

/// A running proxy on `127.0.0.1:<random>`. Dropping it stops the listener and every
/// connection it is serving.
pub struct EgressProxy {
    addr: SocketAddr,
    blocked: Blocked,
    task: JoinHandle<()>,
}

struct Shared {
    policy: EgressPolicy,
    blocked: Blocked,
}

impl EgressProxy {
    pub async fn start(policy: EgressPolicy) -> io::Result<EgressProxy> {
        Self::start_with(policy, MAX_CONNS).await
    }

    async fn start_with(policy: EgressPolicy, max_conns: usize) -> io::Result<EgressProxy> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        let blocked = Blocked::default();
        let shared = Arc::new(Shared {
            policy,
            blocked: blocked.clone(),
        });
        let task = tokio::spawn(accept_loop(listener, shared, max_conns));
        Ok(EgressProxy {
            addr,
            blocked,
            task,
        })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// URLs or `host:port` targets refused since the last call (newest 50 kept).
    pub fn take_blocked(&self) -> Vec<String> {
        let mut q = self.blocked.lock().unwrap_or_else(PoisonError::into_inner);
        q.drain(..).collect()
    }
}

impl Drop for EgressProxy {
    fn drop(&mut self) {
        // The connection JoinSet lives in the accept task, so this also ends tunnels.
        self.task.abort();
    }
}

async fn accept_loop(listener: TcpListener, shared: Arc<Shared>, max_conns: usize) {
    let mut conns = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else {
                    // e.g. out of file descriptors: back off instead of spinning
                    sleep(Duration::from_millis(50)).await;
                    continue;
                };
                if conns.len() >= max_conns {
                    let _ = stream.try_write(status_line(503).as_bytes());
                    continue;
                }
                let shared = shared.clone();
                conns.spawn(async move { handle(stream, &shared).await });
            }
        }
    }
}

async fn handle(mut client: TcpStream, shared: &Shared) {
    let mut buf = Vec::with_capacity(4096);
    let result = match timeout(
        HEAD_TIMEOUT,
        read_head(&mut client, &mut buf, MAX_HEAD, parse_request),
    )
    .await
    {
        Err(_) => Err(408),
        Ok(Err(code)) => Err(code),
        Ok(Ok(head_len)) => serve(&mut client, &buf, head_len, shared).await,
    };
    if let Err(code) = result {
        let _ = timeout(HEAD_TIMEOUT, client.write_all(status_line(code).as_bytes())).await;
        linger(&mut client).await;
    }
}

fn parse_request(b: &[u8]) -> httparse::Result<usize> {
    let mut h = [httparse::EMPTY_HEADER; MAX_HEADERS];
    httparse::Request::new(&mut h).parse(b)
}

fn parse_response(b: &[u8]) -> httparse::Result<usize> {
    let mut h = [httparse::EMPTY_HEADER; MAX_HEADERS];
    httparse::Response::new(&mut h).parse(b)
}

/// Reads into `buf` until `parse` finds a complete head within `cap` bytes (the buffer
/// may also hold bytes past the head). Returns the head length; 400 on bad or truncated
/// input, 431 when the head does not fit.
async fn read_head<S: AsyncRead + Unpin>(
    s: &mut S,
    buf: &mut Vec<u8>,
    cap: usize,
    parse: fn(&[u8]) -> httparse::Result<usize>,
) -> Result<usize, u16> {
    let mut chunk = [0u8; 4096];
    loop {
        match parse(buf) {
            Ok(httparse::Status::Complete(n)) => return Ok(n),
            Ok(httparse::Status::Partial) => {}
            Err(_) => return Err(400),
        }
        let room = cap.saturating_sub(buf.len());
        if room == 0 {
            return Err(431);
        }
        let n = s
            .read(&mut chunk[..room.min(4096)])
            .await
            .map_err(|_| 400u16)?;
        if n == 0 {
            return Err(400);
        }
        buf.extend_from_slice(&chunk[..n]);
    }
}

async fn serve(
    client: &mut TcpStream,
    buf: &[u8],
    head_len: usize,
    shared: &Shared,
) -> Result<(), u16> {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut req = httparse::Request::new(&mut headers);
    req.parse(buf).map_err(|_| 400u16)?;
    let (Some(method), Some(target)) = (req.method, req.path) else {
        return Err(400);
    };
    let body_start = &buf[head_len..];

    if method == "CONNECT" {
        let (host, port) = parse_authority(target).ok_or(400u16)?;
        let mut upstream = dial(shared, &host, port, target).await?;
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .map_err(|_| 502u16)?;
        upstream.write_all(body_start).await.map_err(|_| 502u16)?;
        pipe(&mut *client, upstream).await;
        return Ok(());
    }

    let url = Url::parse(target)
        .ok()
        .filter(|u| u.scheme() == "http")
        .ok_or(400u16)?;
    let host = url.host().ok_or(400u16)?.to_owned();
    let port = url.port_or_known_default().ok_or(400u16)?;
    let (head, body_len) = upstream_head(method, &url, req.headers)?;
    let upstream = dial(shared, &host, port, &without_userinfo(&url)).await?;
    // Bytes past the declared body (a pipelined next request) are dropped.
    let early = &body_start[..body_start
        .len()
        .min(usize::try_from(body_len).unwrap_or(usize::MAX))];
    let exchange = relay_one(client, upstream, &head, early, body_len, method == "HEAD");
    match timeout(MAX_LIFETIME, exchange).await {
        Ok(Err(code)) => return Err(code),
        Ok(Ok(())) | Err(_) => linger(client).await,
    }
    Ok(())
}

/// `host:port` only (RFC 9110 authority-form): no userinfo, path, query or fragment,
/// and an explicit port. The host goes through the same `url` parser as absolute-form.
fn parse_authority(target: &str) -> Option<(Host<String>, u16)> {
    if target.contains(['/', '?', '#', '@', '\\']) {
        return None;
    }
    let (_, port) = target.rsplit_once(':')?;
    if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let url = Url::parse(&format!("http://{target}/")).ok()?;
    Some((url.host()?.to_owned(), url.port_or_known_default()?))
}

fn without_userinfo(url: &Url) -> String {
    let mut u = url.clone();
    let _ = u.set_password(None);
    let _ = u.set_username("");
    u.into()
}

/// Lowercased header names listed in `Connection` headers (they are hop-by-hop too).
fn connection_tokens(headers: &[httparse::Header<'_>]) -> Vec<String> {
    headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("connection"))
        .flat_map(|h| {
            String::from_utf8_lossy(h.value)
                .split(',')
                .map(|t| t.trim().to_ascii_lowercase())
                .collect::<Vec<_>>()
        })
        .collect()
}

fn content_length(value: &[u8]) -> Option<u64> {
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return None;
    }
    std::str::from_utf8(value).ok()?.parse().ok()
}

fn push_header(out: &mut Vec<u8>, h: &httparse::Header<'_>) {
    out.extend_from_slice(h.name.as_bytes());
    out.extend_from_slice(b": ");
    out.extend_from_slice(h.value);
    out.extend_from_slice(b"\r\n");
}

/// Origin-form request head for upstream and the body length. `Host` comes from the URL
/// (never userinfo); hop-by-hop, `Proxy-*` and `Expect` headers are dropped;
/// `Connection: close` is added. Bodies are framed by a single `Content-Length` only:
/// `Transfer-Encoding` (so also CL+TE) and repeated or invalid lengths are refused.
fn upstream_head(
    method: &str,
    url: &Url,
    headers: &[httparse::Header<'_>],
) -> Result<(Vec<u8>, u64), u16> {
    // shortcut: chunked request bodies are refused (Chromium never sends them over HTTP/1.1); add a chunk parser if a client needs them.
    let named = connection_tokens(headers);
    let target = &url[Position::BeforePath..Position::AfterQuery];
    let authority = &url[Position::BeforeHost..Position::AfterPort];
    let mut out = format!("{method} {target} HTTP/1.1\r\nHost: {authority}\r\n").into_bytes();
    let mut body_len = None;
    for h in headers {
        let name = h.name.to_ascii_lowercase();
        match name.as_str() {
            "transfer-encoding" => return Err(400),
            "content-length" => {
                if body_len.is_some() {
                    return Err(400);
                }
                body_len = Some(content_length(h.value).ok_or(400u16)?);
                push_header(&mut out, h);
            }
            "host" | "connection" | "keep-alive" | "te" | "trailer" | "upgrade" | "expect" => {}
            _ if name.starts_with("proxy-") || named.contains(&name) => {}
            _ => push_header(&mut out, h),
        }
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    Ok((out, body_len.unwrap_or(0)))
}

/// How the response body ends.
enum Framing {
    Length(u64),
    Chunked(Chunked),
    Eof,
}

impl Framing {
    /// How many of `data`'s bytes belong to the body, and whether the body is complete.
    fn advance(&mut self, data: &[u8]) -> Result<(usize, bool), ()> {
        match self {
            Framing::Length(rem) => {
                let n = data.len().min(usize::try_from(*rem).unwrap_or(usize::MAX));
                *rem -= n as u64;
                Ok((n, *rem == 0))
            }
            Framing::Chunked(c) => Ok(match c.feed(data)? {
                Some(end) => (end, true),
                None => (data.len(), false),
            }),
            Framing::Eof => Ok((data.len(), false)),
        }
    }
}

/// Finds where a chunked body (including trailers) ends, without decoding it.
#[derive(Default)]
struct Chunked {
    data_left: u64,
    in_trailers: bool,
    line: Vec<u8>,
}

impl Chunked {
    /// Returns the offset just past the body's end once it is in `data`.
    fn feed(&mut self, data: &[u8]) -> Result<Option<usize>, ()> {
        let mut i = 0;
        while i < data.len() {
            if self.data_left > 0 {
                let n = (data.len() - i).min(usize::try_from(self.data_left).unwrap_or(usize::MAX));
                i += n;
                self.data_left -= n as u64;
                continue;
            }
            let b = data[i];
            i += 1;
            if b != b'\n' {
                if self.line.len() >= 4096 {
                    return Err(());
                }
                self.line.push(b);
                continue;
            }
            let line = self.line.strip_suffix(b"\r").unwrap_or(&self.line);
            if self.in_trailers {
                if line.is_empty() {
                    return Ok(Some(i));
                }
            } else {
                let size = line.split(|&c| c == b';').next().unwrap_or_default();
                let size = std::str::from_utf8(size).map_err(|_| ())?.trim();
                let size = u64::from_str_radix(size, 16).map_err(|_| ())?;
                if size == 0 {
                    self.in_trailers = true;
                } else {
                    // data, then the CRLF that closes it
                    self.data_left = size.checked_add(2).ok_or(())?;
                }
            }
            self.line.clear();
        }
        Ok(None)
    }
}

/// Upstream response head rewritten for the client: `Connection: close`, with
/// `Connection`, `Proxy-Connection`, `Keep-Alive` and `Connection`-named headers dropped.
fn response_head(head: &[u8], head_request: bool) -> Result<(u16, Vec<u8>, Framing), u16> {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut resp = httparse::Response::new(&mut headers);
    resp.parse(head).map_err(|_| 502u16)?;
    let code = resp.code.ok_or(502u16)?;
    if code == 101 {
        return Err(502); // we never forward Upgrade
    }
    let named = connection_tokens(resp.headers);
    let mut out = format!("HTTP/1.1 {code} {}\r\n", resp.reason.unwrap_or("")).into_bytes();
    let (mut length, mut chunked, mut te) = (None, false, false);
    for h in resp.headers.iter() {
        let name = h.name.to_ascii_lowercase();
        match name.as_str() {
            "content-length" => {
                let n = content_length(h.value).ok_or(502u16)?;
                if length.is_some_and(|l| l != n) {
                    return Err(502);
                }
                length = Some(n);
            }
            "transfer-encoding" => {
                te = true;
                let v = String::from_utf8_lossy(h.value);
                chunked = v
                    .rsplit(',')
                    .next()
                    .is_some_and(|c| c.trim().eq_ignore_ascii_case("chunked"));
            }
            "connection" | "proxy-connection" | "keep-alive" => continue,
            _ if named.contains(&name) => continue,
            _ => {}
        }
        push_header(&mut out, h);
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    let framing = if head_request || code < 200 || code == 204 || code == 304 {
        Framing::Length(0)
    } else if te {
        if length.is_some() {
            return Err(502); // ambiguous framing toward the browser
        }
        if chunked {
            Framing::Chunked(Chunked::default())
        } else {
            Framing::Eof
        }
    } else {
        length.map_or(Framing::Eof, Framing::Length)
    };
    Ok((code, out, framing))
}

/// One plain-HTTP exchange. Errors (as status codes) only before anything was written
/// to the client; afterwards a failure just ends the exchange.
async fn relay_one(
    client: &mut TcpStream,
    upstream: TcpStream,
    head: &[u8],
    early: &[u8],
    body_len: u64,
    head_request: bool,
) -> Result<(), u16> {
    let mut up = Idle::new(upstream);
    let mut cl = Idle::new(client);
    up.write_all(head).await.map_err(|_| 502u16)?;
    up.write_all(early).await.map_err(|_| 502u16)?;
    let rest = body_len - early.len() as u64;
    let sent = tokio::io::copy(&mut (&mut cl).take(rest), &mut up)
        .await
        .map_err(|_| 502u16)?;
    if sent < rest {
        return Ok(()); // client went away mid-body
    }

    let mut buf = Vec::new();
    let mut framing = loop {
        let n = read_head(&mut up, &mut buf, MAX_RESPONSE_HEAD, parse_response)
            .await
            .map_err(|_| 502u16)?;
        let (code, out, framing) = response_head(&buf[..n], head_request)?;
        buf.drain(..n);
        if cl.write_all(&out).await.is_err() {
            return Ok(());
        }
        if code >= 200 {
            break framing;
        }
    };
    loop {
        let Ok((n, done)) = framing.advance(&buf) else {
            return Ok(()); // malformed chunking: stop relaying
        };
        if cl.write_all(&buf[..n]).await.is_err() || done {
            return Ok(());
        }
        buf.resize(16 * 1024, 0);
        match up.read(&mut buf).await {
            Ok(k) if k > 0 => buf.truncate(k),
            _ => return Ok(()),
        }
    }
}

/// Resolves, keeps only allowed addresses, and connects to the first that answers,
/// all within one `CONNECT_TIMEOUT`. The checked `SocketAddr` is the only thing passed
/// to `connect`.
async fn dial(
    shared: &Shared,
    host: &Host<String>,
    port: u16,
    shown: &str,
) -> Result<TcpStream, u16> {
    let deadline = Instant::now() + CONNECT_TIMEOUT;
    let resolved: Vec<SocketAddr> = match host {
        Host::Ipv4(ip) => vec![SocketAddr::new(IpAddr::V4(*ip), port)],
        Host::Ipv6(ip) => vec![SocketAddr::new(IpAddr::V6(*ip), port)],
        Host::Domain(name) => match shared.policy.resolve_override.get(name) {
            Some(ips) => ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect(),
            None => {
                match timeout_at(deadline, tokio::net::lookup_host((name.as_str(), port))).await {
                    Ok(Ok(addrs)) => addrs.collect(),
                    _ => return Err(502),
                }
            }
        },
    };
    let allowed: Vec<SocketAddr> = resolved
        .into_iter()
        .filter(|a| shared.policy.allow.contains(a) || !is_blocked_ip(a.ip()))
        .collect();
    if allowed.is_empty() {
        record(&shared.blocked, shown);
        return Err(403);
    }
    for addr in allowed {
        if let Ok(Ok(s)) = timeout_at(deadline, TcpStream::connect(addr)).await {
            return Ok(s);
        }
    }
    Err(502)
}

fn record(blocked: &Mutex<VecDeque<String>>, what: &str) {
    let clean: String = what
        .chars()
        .filter(|c| !c.is_control())
        .take(MAX_BLOCKED_LEN)
        .collect();
    let mut q = blocked.lock().unwrap_or_else(PoisonError::into_inner);
    if q.len() >= MAX_BLOCKED {
        q.pop_front();
    }
    q.push_back(clean);
}

/// Relays both directions until both close, nothing moves for `IDLE`, or `MAX_LIFETIME`
/// passes. No size cap.
async fn pipe<A, B>(a: A, b: B)
where
    A: AsyncRead + AsyncWrite + Unpin,
    B: AsyncRead + AsyncWrite + Unpin,
{
    let (mut a, mut b) = (Idle::new(a), Idle::new(b));
    let _ = timeout(MAX_LIFETIME, tokio::io::copy_bidirectional(&mut a, &mut b)).await;
}

fn status_line(code: u16) -> String {
    let reason = match code {
        400 => "Bad Request",
        403 => "Forbidden",
        408 => "Request Timeout",
        431 => "Request Header Fields Too Large",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    };
    format!("HTTP/1.1 {code} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
}

/// Closes our side, then discards client bytes briefly so unread request data doesn't
/// turn the close into an RST that destroys the response before the client reads it.
async fn linger(s: &mut TcpStream) {
    let _ = timeout(Duration::from_secs(1), async {
        let _ = s.shutdown().await;
        let mut b = [0u8; 4096];
        while matches!(s.read(&mut b).await, Ok(n) if n > 0) {}
    })
    .await;
}

/// Fails an IO with `TimedOut` once neither reads nor writes have progressed for `IDLE`.
struct Idle<T> {
    io: T,
    timer: Pin<Box<Sleep>>,
}

impl<T> Idle<T> {
    fn new(io: T) -> Self {
        Idle {
            io,
            timer: Box::pin(sleep(IDLE)),
        }
    }

    fn check<R>(&mut self, cx: &mut Context<'_>, r: Poll<io::Result<R>>) -> Poll<io::Result<R>> {
        if r.is_ready() {
            self.timer.as_mut().reset(Instant::now() + IDLE);
            return r;
        }
        match self.timer.as_mut().poll(cx) {
            Poll::Ready(()) => Poll::Ready(Err(io::ErrorKind::TimedOut.into())),
            Poll::Pending => Poll::Pending,
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Idle<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.io).poll_read(cx, buf);
        this.check(cx, r)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Idle<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.io).poll_write(cx, buf);
        this.check(cx, r)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.io).poll_flush(cx);
        this.check(cx, r)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        let r = Pin::new(&mut this.io).poll_shutdown(cx);
        this.check(cx, r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_limits() {
        assert_eq!(MAX_CONNS, 256);
        assert_eq!(MAX_HEAD, 16 * 1024);
        assert_eq!(HEAD_TIMEOUT, Duration::from_secs(10));
        assert_eq!(CONNECT_TIMEOUT, Duration::from_secs(10));
        assert_eq!(IDLE, Duration::from_secs(60));
        assert_eq!(MAX_LIFETIME, Duration::from_secs(600));
        assert_eq!(MAX_BLOCKED, 50);
    }

    #[test]
    fn record_strips_control_chars_and_caps() {
        let q = Mutex::new(VecDeque::new());
        record(&q, "a\u{1b}[31mb\u{85}c\r\n\u{0}d");
        assert_eq!(q.lock().unwrap().back().unwrap(), "a[31mbcd");
        for i in 0..60 {
            record(&q, &format!("t{i}"));
        }
        let q = q.into_inner().unwrap();
        assert_eq!(q.len(), MAX_BLOCKED);
        assert_eq!(q.back().unwrap(), "t59");
        let long = Mutex::new(VecDeque::new());
        record(&long, &"x".repeat(10_000));
        assert_eq!(long.lock().unwrap()[0].len(), MAX_BLOCKED_LEN);
    }

    #[test]
    fn chunked_end_found_across_splits() {
        let body = b"5\r\nhello\r\na;ext=1\r\n0123456789\r\n0\r\nX-T: 1\r\n\r\nNEXT";
        let end = body.len() - 4;
        let mut c = Chunked::default();
        assert_eq!(c.feed(body), Ok(Some(end)));
        let mut c = Chunked::default();
        let mut found = None;
        for (i, b) in body.iter().enumerate() {
            if let Some(k) = c.feed(std::slice::from_ref(b)).unwrap() {
                found = Some(i + k);
                break;
            }
        }
        assert_eq!(found, Some(end));
        assert!(Chunked::default().feed(b"zz\r\n").is_err());
        assert!(Chunked::default().feed(b"ffffffffffffffff\r\n").is_err());
        assert!(Chunked::default().feed(&[b'1'; 5000]).is_err());
    }

    #[test]
    fn response_head_forces_close() {
        let (code, out, framing) = response_head(
            b"HTTP/1.1 200 OK\r\nConnection: keep-alive, X-Hop\r\nKeep-Alive: 5\r\nX-Hop: 1\r\nContent-Length: 3\r\nSet-Cookie: a=1\r\n\r\n",
            false,
        )
        .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(code, 200);
        assert_eq!(
            out,
            "HTTP/1.1 200 OK\r\nContent-Length: 3\r\nSet-Cookie: a=1\r\nConnection: close\r\n\r\n"
        );
        assert!(matches!(framing, Framing::Length(3)));
        let both = b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert_eq!(response_head(both, false).err(), Some(502));
        let up = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n";
        assert_eq!(response_head(up, false).err(), Some(502));
        let head = b"HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n";
        assert!(matches!(
            response_head(head, true).unwrap().2,
            Framing::Length(0)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn pipe_ends_after_idle() {
        let (_a, a_inner) = tokio::io::duplex(64);
        let (_b, b_inner) = tokio::io::duplex(64);
        let start = Instant::now();
        pipe(a_inner, b_inner).await;
        assert_eq!(start.elapsed().as_secs(), IDLE.as_secs());
    }

    #[tokio::test(start_paused = true)]
    async fn pipe_lifetime_caps_a_trickling_peer() {
        let (mut a, a_inner) = tokio::io::duplex(64);
        let (mut b, b_inner) = tokio::io::duplex(64);
        tokio::spawn(async move {
            loop {
                sleep(Duration::from_secs(30)).await;
                if a.write_all(b"x").await.is_err() {
                    break;
                }
            }
        });
        tokio::spawn(async move {
            let mut sink = [0u8; 64];
            while matches!(b.read(&mut sink).await, Ok(n) if n > 0) {}
        });
        let start = Instant::now();
        pipe(a_inner, b_inner).await;
        assert_eq!(start.elapsed(), MAX_LIFETIME);
    }

    #[tokio::test]
    async fn connections_beyond_cap_are_refused() {
        let proxy = EgressProxy::start_with(EgressPolicy::default(), 2)
            .await
            .unwrap();
        // two connections parked in head-read hold both slots
        let _a = TcpStream::connect(proxy.addr()).await.unwrap();
        let _b = TcpStream::connect(proxy.addr()).await.unwrap();
        let mut c = TcpStream::connect(proxy.addr()).await.unwrap();
        let mut out = Vec::new();
        let r = timeout(Duration::from_secs(3), c.read_to_end(&mut out)).await;
        assert!(r.is_ok(), "third connection not refused promptly");
        assert!(
            out.is_empty() || out.starts_with(b"HTTP/1.1 503"),
            "{out:?}"
        );
    }
}
