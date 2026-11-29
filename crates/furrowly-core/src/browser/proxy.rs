//! SSRF-guarded HTTP/1.1 egress proxy for the browser.
//!
//! Every browser request goes through here. Targets are parsed with the `url` crate (so
//! decimal/octal/hex IPv4 spellings fold to one address), names are resolved here, and
//! only resolved `SocketAddr`s that are in `allow` or pass `is_blocked_ip` are ever
//! dialled; nothing re-resolves after the check. `CONNECT` tunnels (HTTPS, WSS) and
//! absolute-form requests (plain HTTP) are served, one request per client connection.
//!
//! The request head is parsed with `httparse` (hyper's own parser) rather than a hyper
//! server connection: hyper silently drops `Content-Length` when `Transfer-Encoding` is
//! present, and this proxy must reject that combination outright.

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
use tokio::time::{Instant, Sleep, sleep, timeout};
use url::{Host, Position, Url};

use crate::fetch::is_blocked_ip;

const MAX_CONNS: usize = 256;
const MAX_HEAD: usize = 16 * 1024;
const MAX_HEADERS: usize = 100;
const HEAD_TIMEOUT: Duration = Duration::from_secs(10);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const IDLE: Duration = Duration::from_secs(60);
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
    let result = match timeout(HEAD_TIMEOUT, read_head(&mut client)).await {
        Err(_) => Err(408),
        Ok(Err(code)) => Err(code),
        Ok(Ok((buf, head_len))) => serve(&mut client, &buf, head_len, shared).await,
    };
    if let Err(code) = result {
        reply(&mut client, code).await;
    }
}

/// Reads until a complete request head (at most `MAX_HEAD` bytes, which may include
/// the start of a body). Returns the buffer and the head length.
async fn read_head(s: &mut TcpStream) -> Result<(Vec<u8>, usize), u16> {
    let mut buf = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    loop {
        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        match httparse::Request::new(&mut headers).parse(&buf) {
            Ok(httparse::Status::Complete(n)) => return Ok((buf, n)),
            Ok(httparse::Status::Partial) => {}
            Err(_) => return Err(400),
        }
        let room = MAX_HEAD - buf.len();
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
        pipe(client, upstream).await;
        return Ok(());
    }

    let url = Url::parse(target)
        .ok()
        .filter(|u| u.scheme() == "http")
        .ok_or(400u16)?;
    let host = url.host().ok_or(400u16)?.to_owned();
    let port = url.port_or_known_default().ok_or(400u16)?;
    let head = upstream_head(method, &url, req.headers)?;
    let mut upstream = dial(shared, &host, port, url.as_str()).await?;
    upstream.write_all(&head).await.map_err(|_| 502u16)?;
    upstream.write_all(body_start).await.map_err(|_| 502u16)?;
    pipe(client, upstream).await;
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

/// Origin-form request head for upstream: `Host` from the URL (never userinfo), hop-by-hop
/// and `Proxy-*` headers dropped, `Connection: close`. Body framing headers are kept so
/// the body passes through unchanged; ambiguous framing is refused.
fn upstream_head(
    method: &str,
    url: &Url,
    headers: &[httparse::Header<'_>],
) -> Result<Vec<u8>, u16> {
    let named_by_connection: Vec<String> = headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("connection"))
        .flat_map(|h| {
            String::from_utf8_lossy(h.value)
                .to_ascii_lowercase()
                .split(',')
                .map(|t| t.trim().to_owned())
                .collect::<Vec<_>>()
        })
        .collect();
    let target = &url[Position::BeforePath..Position::AfterQuery];
    let authority = &url[Position::BeforeHost..Position::AfterPort];
    let mut out = format!("{method} {target} HTTP/1.1\r\nHost: {authority}\r\n").into_bytes();
    let mut framing = 0;
    for h in headers {
        let name = h.name.to_ascii_lowercase();
        let is_framing = name == "content-length" || name == "transfer-encoding";
        if is_framing {
            framing += 1;
            if name == "content-length"
                && (h.value.is_empty() || !h.value.iter().all(u8::is_ascii_digit))
            {
                return Err(400);
            }
        }
        let hop = matches!(
            name.as_str(),
            "host" | "connection" | "keep-alive" | "te" | "trailer" | "upgrade"
        ) || name.starts_with("proxy-")
            || named_by_connection.contains(&name);
        if hop && !is_framing {
            continue;
        }
        out.extend_from_slice(h.name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(h.value);
        out.extend_from_slice(b"\r\n");
    }
    // CL + TE, or repeated CL/TE: the classic request-smuggling ambiguity
    if framing > 1 {
        return Err(400);
    }
    out.extend_from_slice(b"Connection: close\r\n\r\n");
    Ok(out)
}

/// Resolves, keeps only allowed addresses, and connects to the first that answers.
/// The checked `SocketAddr` is the only thing passed to `connect`.
async fn dial(
    shared: &Shared,
    host: &Host<String>,
    port: u16,
    shown: &str,
) -> Result<TcpStream, u16> {
    let resolved: Vec<SocketAddr> = match host {
        Host::Ipv4(ip) => vec![SocketAddr::new(IpAddr::V4(*ip), port)],
        Host::Ipv6(ip) => vec![SocketAddr::new(IpAddr::V6(*ip), port)],
        Host::Domain(name) => match shared.policy.resolve_override.get(name) {
            Some(ips) => ips.iter().map(|ip| SocketAddr::new(*ip, port)).collect(),
            None => match timeout(
                CONNECT_TIMEOUT,
                tokio::net::lookup_host((name.as_str(), port)),
            )
            .await
            {
                Ok(Ok(addrs)) => addrs.collect(),
                _ => return Err(502),
            },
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
        if let Ok(Ok(s)) = timeout(CONNECT_TIMEOUT, TcpStream::connect(addr)).await {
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

/// Relays both directions until both close or nothing moves for `IDLE`. No size cap.
async fn pipe(client: &mut TcpStream, upstream: TcpStream) {
    let _ = tokio::io::copy_bidirectional(&mut Idle::new(client), &mut Idle::new(upstream)).await;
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

async fn reply(s: &mut TcpStream, code: u16) {
    let _ = timeout(HEAD_TIMEOUT, s.write_all(status_line(code).as_bytes())).await;
    let _ = s.shutdown().await;
    // Drain briefly so unread request bytes don't turn the close into an RST that
    // destroys the response before the client reads it.
    let _ = timeout(Duration::from_secs(1), async {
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
        record(&Mutex::new(VecDeque::new()), &"x".repeat(10_000));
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
