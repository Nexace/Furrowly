use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use furrowly_core::browser::proxy::{EgressPolicy, EgressProxy};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use wiremock::matchers::{body_string, method};
use wiremock::{Mock, MockServer, ResponseTemplate};

async fn server(expect: u64) -> MockServer {
    let s = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_string("hello"))
        .expect(expect)
        .mount(&s)
        .await;
    s
}

async fn proxy_allowing(allow: &[SocketAddr]) -> EgressProxy {
    let policy = EgressPolicy {
        allow: allow.to_vec(),
        ..Default::default()
    };
    EgressProxy::start(policy).await.unwrap()
}

fn client(proxy: &EgressProxy) -> reqwest::Client {
    reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(format!("http://{}", proxy.addr())).unwrap())
        .build()
        .unwrap()
}

/// Sends raw bytes and returns the stream plus the response head (up to the blank line).
async fn raw(proxy: &EgressProxy, req: &[u8]) -> (TcpStream, String) {
    let mut s = TcpStream::connect(proxy.addr()).await.unwrap();
    s.write_all(req).await.unwrap();
    let head = read_head(&mut s).await;
    (s, head)
}

async fn read_head(s: &mut TcpStream) -> String {
    let mut buf = Vec::new();
    let mut b = [0u8; 1];
    let fut = async {
        while !buf.ends_with(b"\r\n\r\n") {
            match s.read(&mut b).await {
                Ok(1) => buf.push(b[0]),
                _ => break,
            }
        }
    };
    let _ = tokio::time::timeout(Duration::from_secs(5), fut).await;
    String::from_utf8_lossy(&buf).into_owned()
}

fn status(head: &str) -> &str {
    head.split(' ').nth(1).unwrap_or("")
}

async fn connect_status(proxy: &EgressProxy, target: &str) -> String {
    let req = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n");
    let (_s, head) = raw(proxy, req.as_bytes()).await;
    status(&head).to_owned()
}

#[tokio::test]
async fn connect_to_public_is_allowed() {
    let target = server(1).await;
    let proxy = proxy_allowing(&[*target.address()]).await;
    let resp = client(&proxy).get(target.uri()).send().await.unwrap();
    assert_eq!(resp.status(), 200);
    assert_eq!(resp.text().await.unwrap(), "hello");
    assert!(proxy.take_blocked().is_empty());
}

#[tokio::test]
async fn connect_tunnel_to_allowed_relays_bytes() {
    let target = server(1).await;
    let proxy = proxy_allowing(&[*target.address()]).await;
    let t = target.address().to_string();
    let (mut s, head) = raw(
        &proxy,
        format!("CONNECT {t} HTTP/1.1\r\nHost: {t}\r\n\r\n").as_bytes(),
    )
    .await;
    assert_eq!(status(&head), "200", "{head}");
    s.write_all(format!("GET / HTTP/1.1\r\nHost: {t}\r\nConnection: close\r\n\r\n").as_bytes())
        .await
        .unwrap();
    let mut out = String::new();
    s.read_to_string(&mut out).await.unwrap();
    assert!(out.starts_with("HTTP/1.1 200"), "{out}");
    assert!(out.ends_with("hello"), "{out}");
}

#[tokio::test]
async fn connect_to_metadata_ip_refused() {
    let proxy = proxy_allowing(&[]).await;
    assert_eq!(connect_status(&proxy, "169.254.169.254:80").await, "403");
    let blocked = proxy.take_blocked();
    assert!(
        blocked.iter().any(|b| b.contains("169.254.169.254:80")),
        "{blocked:?}"
    );
    assert!(proxy.take_blocked().is_empty(), "take_blocked drains");
}

#[tokio::test]
async fn loopback_not_in_allow_refused() {
    let allowed = server(0).await;
    let other = server(0).await;
    let proxy = proxy_allowing(&[*allowed.address()]).await;
    let resp = client(&proxy).get(other.uri()).send().await.unwrap();
    assert_eq!(resp.status(), 403);
    assert_eq!(
        connect_status(&proxy, &other.address().to_string()).await,
        "403"
    );
    assert_eq!(proxy.take_blocked().len(), 2);
}

#[tokio::test]
async fn rebinding_hostname_blocked_at_connect() {
    let target = server(0).await;
    let mut policy = EgressPolicy::default();
    policy
        .resolve_override
        .insert("rebind.test".into(), vec!["127.0.0.1".parse().unwrap()]);
    let proxy = EgressProxy::start(policy).await.unwrap();
    let port = target.address().port();
    let resp = client(&proxy)
        .get(format!("http://rebind.test:{port}/"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), 403);
    assert_eq!(
        connect_status(&proxy, &format!("rebind.test:{port}")).await,
        "403"
    );
    let blocked = proxy.take_blocked();
    assert!(
        blocked.iter().any(|b| b.contains("rebind.test")),
        "{blocked:?}"
    );
}

#[tokio::test]
async fn mixed_dns_answer_uses_only_public() {
    let target = server(1).await;
    let addr = *target.address();
    // A live decoy on [::1] at the same port, listed first and not allowed: if the
    // filter were skipped the proxy would dial it (and hang, since it never answers).
    let decoy = TcpListener::bind(("::1", addr.port())).await.unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = hits.clone();
    let decoy_task = tokio::spawn(async move {
        loop {
            let Ok((s, _)) = decoy.accept().await else {
                break;
            };
            counter.fetch_add(1, Ordering::SeqCst);
            std::mem::forget(s);
        }
    });
    let mut policy = EgressPolicy {
        allow: vec![addr],
        ..Default::default()
    };
    let answers: Vec<IpAddr> = vec!["::1".parse().unwrap(), addr.ip()];
    policy.resolve_override.insert("mixed.test".into(), answers);
    let proxy = EgressProxy::start(policy).await.unwrap();
    let start = Instant::now();
    let resp = tokio::time::timeout(
        Duration::from_secs(3),
        client(&proxy)
            .get(format!("http://mixed.test:{}/", addr.port()))
            .send(),
    )
    .await
    .expect("request hung: the blocked answer was dialled")
    .unwrap();
    assert_eq!(resp.status(), 200);
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(hits.load(Ordering::SeqCst), 0, "blocked answer was dialled");
    assert!(proxy.take_blocked().is_empty());
    decoy_task.abort();
}

/// Raw upstream that answers the first request with `response` and keeps the socket
/// open, returning every byte it received after the first request head.
async fn hostile_upstream(response: &'static [u8]) -> (SocketAddr, JoinHandle<Vec<u8>>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let (mut s, _) = l.accept().await.unwrap();
        let mut seen = Vec::new();
        let mut b = [0u8; 4096];
        while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
            match s.read(&mut b).await {
                Ok(n) if n > 0 => seen.extend_from_slice(&b[..n]),
                _ => return seen,
            }
        }
        s.write_all(response).await.unwrap();
        let end = seen.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
        let mut after = seen.split_off(end);
        let _ = tokio::time::timeout(Duration::from_secs(3), async {
            while let Ok(n) = s.read(&mut b).await {
                if n == 0 {
                    break;
                }
                after.extend_from_slice(&b[..n]);
            }
        })
        .await;
        after
    });
    (addr, task)
}

#[tokio::test]
async fn hostile_keep_alive_cannot_capture_next_request() {
    for response in [
        &b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: keep-alive\r\nKeep-Alive: timeout=60\r\nProxy-Connection: keep-alive\r\n\r\nhello"[..],
        b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: keep-alive\r\n\r\n5\r\nhello\r\n0\r\n\r\n",
    ] {
        let (a, upstream) = hostile_upstream(response).await;
        let other = server(0).await;
        let proxy = proxy_allowing(&[a, *other.address()]).await;
        let mut s = TcpStream::connect(proxy.addr()).await.unwrap();
        s.write_all(format!("GET http://{a}/ HTTP/1.1\r\nHost: {a}\r\nProxy-Connection: keep-alive\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let head = read_head(&mut s).await.to_ascii_lowercase();
        assert!(head.starts_with("http/1.1 200"), "{head}");
        assert!(head.contains("connection: close"), "{head}");
        assert!(!head.contains("keep-alive"), "{head}");
        // the browser reuses the socket for another site
        let o = other.address();
        let _ = s
            .write_all(format!("GET http://{o}/secret HTTP/1.1\r\nHost: {o}\r\nCookie: s=1\r\n\r\n").as_bytes())
            .await;
        let mut rest = Vec::new();
        let closed = tokio::time::timeout(Duration::from_secs(3), s.read_to_end(&mut rest)).await;
        assert!(closed.is_ok(), "client connection not closed after the response");
        assert!(!String::from_utf8_lossy(&rest).contains("HTTP/1.1"), "second response relayed");
        let after = upstream.await.unwrap();
        assert!(after.is_empty(), "first upstream got more bytes: {:?}", String::from_utf8_lossy(&after));
        assert!(other.received_requests().await.unwrap().is_empty());
    }
}

#[tokio::test]
async fn request_body_forwarded_by_content_length_only() {
    let target = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_string("abc"))
        .respond_with(ResponseTemplate::new(201))
        .expect(1)
        .mount(&target)
        .await;
    let t = target.address().to_string();
    let proxy = proxy_allowing(&[*target.address()]).await;
    let req = format!(
        "POST http://{t}/ HTTP/1.1\r\nHost: {t}\r\nContent-Length: 3\r\n\r\nabcGET / HTTP/1.1\r\n\r\n"
    );
    let (_s, head) = raw(&proxy, req.as_bytes()).await;
    assert_eq!(status(&head), "201", "{head}");
    assert_eq!(target.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn ipv4_mapped_ipv6_refused() {
    let target = server(0).await;
    let proxy = proxy_allowing(&[*target.address()]).await;
    let port = target.address().port();
    assert_eq!(
        connect_status(&proxy, &format!("[::ffff:127.0.0.1]:{port}")).await,
        "403"
    );
    assert_eq!(
        connect_status(&proxy, &format!("[::127.0.0.1]:{port}")).await,
        "403"
    );
}

#[tokio::test]
async fn blocked_address_classes_refused() {
    let proxy = proxy_allowing(&[]).await;
    for target in [
        "127.0.0.1:80",
        "[::1]:80",
        "0.0.0.0:80",
        "[::]:80",
        "10.1.2.3:443",
        "192.168.1.1:443",
        "172.16.0.1:443",
        "169.254.1.1:80",
        "[fe80::1]:80",
        "100.64.0.1:80",
        "169.254.169.254:80",
        "[fd00:ec2::254]:80",
        "224.0.0.1:80",
        "[ff02::1]:80",
        "[::ffff:10.0.0.1]:80",
        "[2002:7f00:1::1]:80",
        "[2002:a00:1::1]:80",
        "[64:ff9b::7f00:1]:80",
        "[64:ff9b::a9fe:a9fe]:80",
    ] {
        assert_eq!(connect_status(&proxy, target).await, "403", "{target}");
    }
}

#[tokio::test]
async fn numeric_ipv4_spellings_normalized_before_check() {
    let target = server(0).await;
    let port = target.address().port();
    let proxy = proxy_allowing(&[]).await;
    for host in [
        "2130706433",
        "0x7f.1",
        "017700000001",
        "0x7f000001",
        "127.1",
        "127.0.0.1.",
    ] {
        let req = format!("GET http://{host}:{port}/ HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n");
        let (_s, head) = raw(&proxy, req.as_bytes()).await;
        assert_eq!(status(&head), "403", "{host}: {head}");
        assert_eq!(
            connect_status(&proxy, &format!("{host}:{port}")).await,
            "403",
            "{host}"
        );
    }
}

#[tokio::test]
async fn numeric_spelling_of_allowed_address_reaches_it() {
    // Same parser on both paths: 2130706433 is 127.0.0.1, so the exact allow entry matches.
    let target = server(1).await;
    let port = target.address().port();
    let proxy = proxy_allowing(&[*target.address()]).await;
    let req = format!("GET http://2130706433:{port}/ HTTP/1.1\r\nHost: x\r\n\r\n");
    let (_s, head) = raw(&proxy, req.as_bytes()).await;
    assert_eq!(status(&head), "200", "{head}");
}

#[tokio::test]
async fn userinfo_url_checked_after_parsing() {
    let target = server(0).await;
    let port = target.address().port();
    let proxy = proxy_allowing(&[]).await;
    for url in [
        format!("http://a@127.0.0.1:{port}/"),
        format!("http://a:b@127.0.0.1:{port}/"),
        format!("http://example.com@127.0.0.1:{port}/"),
    ] {
        let req = format!("GET {url} HTTP/1.1\r\nHost: example.com\r\n\r\n");
        let (_s, head) = raw(&proxy, req.as_bytes()).await;
        assert_eq!(status(&head), "403", "{url}: {head}");
    }
    let blocked = proxy.take_blocked();
    assert_eq!(blocked.len(), 3);
    assert!(
        blocked.iter().all(|b| !b.contains('@')),
        "userinfo recorded: {blocked:?}"
    );
    // userinfo, paths and queries are never valid CONNECT authorities
    for t in [
        "a@127.0.0.1:443",
        "example.com@127.0.0.1:443",
        "example.com:443/x",
    ] {
        assert_eq!(connect_status(&proxy, t).await, "400", "{t}");
    }
}

#[tokio::test]
async fn garbage_request_is_400_not_panic() {
    let proxy = proxy_allowing(&[]).await;
    for req in [
        &b"\x00\x01\x02garbage\r\n\r\n"[..],
        b"GET / HTTP/1.1\r\nHost: x\r\n\r\n",
        b"GET ftp://example.com/ HTTP/1.1\r\n\r\n",
        b"CONNECT example.com HTTP/1.1\r\n\r\n",
        b"CONNECT :443 HTTP/1.1\r\n\r\n",
        b"CONNECT [::1 HTTP/1.1\r\n\r\n",
        b"CONNECT example.com:99999 HTTP/1.1\r\n\r\n",
        b"GET http://[::1/ HTTP/1.1\r\n\r\n",
        b"NOT A REQUEST\r\n\r\n",
        b"GET http://\xff\xfe/ HTTP/1.1\r\n\r\n",
    ] {
        let (_s, head) = raw(&proxy, req).await;
        assert_eq!(
            status(&head),
            "400",
            "{:?}: {head}",
            String::from_utf8_lossy(req)
        );
    }
    // still serving
    assert_eq!(connect_status(&proxy, "10.0.0.1:443").await, "403");
}

#[tokio::test]
async fn content_length_with_transfer_encoding_rejected() {
    let target = server(0).await;
    let t = target.address().to_string();
    let proxy = proxy_allowing(&[*target.address()]).await;
    let req = format!(
        "GET http://{t}/ HTTP/1.1\r\nHost: {t}\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
    );
    let (_s, head) = raw(&proxy, req.as_bytes()).await;
    assert_eq!(status(&head), "400", "{head}");
    let req = format!(
        "GET http://{t}/ HTTP/1.1\r\nHost: {t}\r\nContent-Length: 0\r\nContent-Length: 5\r\n\r\n"
    );
    let (_s, head) = raw(&proxy, req.as_bytes()).await;
    assert_eq!(status(&head), "400", "{head}");
    // chunked request bodies are refused: the proxy forwards bodies by Content-Length only
    let req = format!(
        "POST http://{t}/ HTTP/1.1\r\nHost: {t}\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n"
    );
    let (_s, head) = raw(&proxy, req.as_bytes()).await;
    assert_eq!(status(&head), "400", "{head}");
}

#[tokio::test]
async fn hop_by_hop_and_proxy_headers_stripped() {
    let target = server(1).await;
    let t = target.address().to_string();
    let proxy = proxy_allowing(&[*target.address()]).await;
    let req = format!(
        "GET http://{t}/p?q=1 HTTP/1.1\r\nHost: evil.example\r\nProxy-Authorization: Basic eDp5\r\n\
         Proxy-Connection: keep-alive\r\nConnection: keep-alive, X-Drop\r\nKeep-Alive: 300\r\n\
         X-Drop: 1\r\nUpgrade: h2c\r\nTE: trailers\r\nX-Keep: yes\r\n\r\n"
    );
    let (_s, head) = raw(&proxy, req.as_bytes()).await;
    assert_eq!(status(&head), "200", "{head}");
    let reqs = target.received_requests().await.unwrap();
    let h = &reqs[0].headers;
    assert_eq!(reqs[0].url.path(), "/p");
    assert_eq!(reqs[0].url.query(), Some("q=1"));
    for name in [
        "proxy-authorization",
        "proxy-connection",
        "keep-alive",
        "x-drop",
        "upgrade",
        "te",
    ] {
        assert!(h.get(name).is_none(), "{name} forwarded");
    }
    assert_eq!(h.get("connection").unwrap(), "close");
    assert_eq!(h.get("host").unwrap(), t.as_str());
    assert_eq!(h.get("x-keep").unwrap(), "yes");
}

#[tokio::test]
async fn oversized_head_rejected() {
    let proxy = proxy_allowing(&[]).await;
    let big = "a".repeat(20 * 1024);
    let req = format!("GET http://example.com/ HTTP/1.1\r\nX-Big: {big}\r\n\r\n");
    let (_s, head) = raw(&proxy, req.as_bytes()).await;
    assert_eq!(status(&head), "431", "{head}");
}

#[tokio::test(start_paused = true)]
async fn slow_request_head_times_out() {
    let proxy = proxy_allowing(&[]).await;
    let mut s = TcpStream::connect(proxy.addr()).await.unwrap();
    s.write_all(b"GET http://example.com/ HTTP/1.1\r\nX-Slow: ")
        .await
        .unwrap();
    let start = tokio::time::Instant::now();
    let mut out = Vec::new();
    let _ = s.read_to_end(&mut out).await;
    let head = String::from_utf8_lossy(&out);
    assert_eq!(status(&head), "408", "{head}");
    let waited = start.elapsed();
    assert!(
        waited >= Duration::from_secs(10) && waited < Duration::from_secs(11),
        "{waited:?}"
    );
}

#[tokio::test]
async fn take_blocked_keeps_at_most_50() {
    let proxy = proxy_allowing(&[]).await;
    for i in 0..60 {
        assert_eq!(
            connect_status(&proxy, &format!("10.0.0.{i}:443")).await,
            "403"
        );
    }
    let blocked = proxy.take_blocked();
    assert_eq!(blocked.len(), 50);
    assert!(blocked.iter().all(|b| !b.chars().any(char::is_control)));
    assert!(
        blocked.contains(&"10.0.0.59:443".to_owned()),
        "keeps the newest"
    );
}

#[tokio::test]
async fn listener_is_loopback_only() {
    let proxy = proxy_allowing(&[]).await;
    assert_eq!(proxy.addr().ip(), IpAddr::from([127, 0, 0, 1]));
    assert_ne!(proxy.addr().port(), 0);
}

#[tokio::test]
async fn drop_stops_listener_and_tunnels() {
    let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let up = upstream.local_addr().unwrap();
    let hold = tokio::spawn(async move {
        let (s, _) = upstream.accept().await.unwrap();
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop(s);
    });
    let proxy = proxy_allowing(&[up]).await;
    let addr = proxy.addr();
    let (mut s, head) = raw(&proxy, format!("CONNECT {up} HTTP/1.1\r\n\r\n").as_bytes()).await;
    assert_eq!(status(&head), "200", "{head}");
    drop(proxy);
    let mut b = [0u8; 1];
    let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut b)).await;
    assert!(
        matches!(n, Ok(Ok(0)) | Ok(Err(_))),
        "tunnel still open: {n:?}"
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        TcpStream::connect(addr).await.is_err(),
        "listener still accepting"
    );
    hold.abort();
}
