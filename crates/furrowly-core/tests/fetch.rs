use std::time::Duration;

use furrowly_core::fetch::{FetchError, FetchLimits, Fetcher};
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn test_fetcher() -> Fetcher {
    Fetcher::new(FetchLimits {
        allow_private: true,
        ..FetchLimits::default()
    })
    .expect("fetcher")
}

async fn serve(template: ResponseTemplate) -> MockServer {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(template)
        .mount(&server)
        .await;
    server
}

fn url(server: &MockServer, p: &str) -> Url {
    Url::parse(&format!("{}{p}", server.uri())).expect("url")
}

#[tokio::test]
async fn fetches_html() {
    let server = serve(ResponseTemplate::new(200).set_body_raw(
        "<html><body>hello</body></html>",
        "text/html; charset=utf-8",
    ))
    .await;
    let page = test_fetcher()
        .fetch(&url(&server, "/page"))
        .await
        .expect("fetch");
    assert_eq!(page.status, 200);
    assert_eq!(page.content_type, "text/html");
    assert!(page.body.contains("hello"));
    assert_eq!(page.final_url, url(&server, "/page"));
    assert!(page.fetched_at > 1_700_000_000);
}

#[tokio::test]
async fn rejects_oversize_body() {
    let body = vec![b'a'; 6 * 1024 * 1024];
    let server = serve(ResponseTemplate::new(200).set_body_raw(body, "text/html")).await;
    let err = test_fetcher().fetch(&url(&server, "/")).await.unwrap_err();
    assert!(matches!(err, FetchError::TooLarge), "{err:?}");
}

#[tokio::test]
async fn rejects_oversize_chunked_body_without_content_length() {
    // wiremock always sends Content-Length, so use a raw server that streams chunks
    // forever: the fetcher must stop at the cap instead of buffering without bound.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        let Ok((mut sock, _)) = listener.accept() else {
            return;
        };
        let mut buf = [0u8; 1024];
        let _ = sock.read(&mut buf);
        let _ = sock.write_all(
            b"HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\ntransfer-encoding: chunked\r\n\r\n",
        );
        let chunk = format!("{:x}\r\n{}\r\n", 4096, "y".repeat(4096));
        while sock.write_all(chunk.as_bytes()).is_ok() {}
    });
    let fetcher = Fetcher::new(FetchLimits {
        allow_private: true,
        max_bytes: 64 * 1024,
        ..FetchLimits::default()
    })
    .expect("fetcher");
    let target = Url::parse(&format!("http://{addr}/")).expect("url");
    let err = fetcher.fetch(&target).await.unwrap_err();
    assert!(matches!(err, FetchError::TooLarge), "{err:?}");
}

#[tokio::test]
async fn rejects_binary_type() {
    let server =
        serve(ResponseTemplate::new(200).set_body_raw(vec![0x89, b'P'], "image/png")).await;
    let err = test_fetcher().fetch(&url(&server, "/")).await.unwrap_err();
    assert!(
        matches!(&err, FetchError::UnsupportedType(t) if t == "image/png"),
        "{err:?}"
    );
}

#[tokio::test]
async fn decodes_windows_1252_from_meta() {
    let mut body = b"<html><head><meta charset=\"windows-1252\"></head><body>".to_vec();
    body.extend_from_slice(&[0x93, b'q', 0x94]);
    body.extend_from_slice(b"</body></html>");
    let server = serve(ResponseTemplate::new(200).set_body_raw(body, "text/html")).await;
    let page = test_fetcher()
        .fetch(&url(&server, "/"))
        .await
        .expect("fetch");
    assert!(page.body.contains("\u{201c}q\u{201d}"), "{}", page.body);
}

#[tokio::test]
async fn decodes_charset_from_content_type_header() {
    let server = serve(
        ResponseTemplate::new(200)
            .set_body_raw(vec![b'a', 0xE9, b'b'], "text/plain; charset=ISO-8859-1"),
    )
    .await;
    let page = test_fetcher()
        .fetch(&url(&server, "/"))
        .await
        .expect("fetch");
    assert_eq!(page.body, "a\u{e9}b");
}

#[tokio::test]
async fn invalid_utf8_is_decoded_lossily() {
    let server =
        serve(ResponseTemplate::new(200).set_body_raw(vec![b'a', 0xFF, b'b'], "text/html")).await;
    let page = test_fetcher()
        .fetch(&url(&server, "/"))
        .await
        .expect("fetch");
    assert_eq!(page.body, "a\u{fffd}b");
}

#[tokio::test]
async fn sends_user_agent_and_no_cookie() {
    let server = serve(
        ResponseTemplate::new(200)
            .insert_header("set-cookie", "session=abc; Path=/")
            .set_body_raw("ok", "text/plain"),
    )
    .await;
    let fetcher = test_fetcher();
    fetcher.fetch(&url(&server, "/a")).await.expect("first");
    fetcher.fetch(&url(&server, "/b")).await.expect("second");
    let requests: Vec<Request> = server.received_requests().await.expect("recorded");
    assert_eq!(requests.len(), 2);
    for req in &requests {
        let ua = req.headers.get("user-agent").expect("ua");
        assert_eq!(ua.to_str().expect("ascii"), "Furrowly/0.1");
        assert!(req.headers.get("cookie").is_none());
    }
}

#[tokio::test]
async fn strips_userinfo_credentials() {
    let server = serve(ResponseTemplate::new(200).set_body_raw("ok", "text/plain")).await;
    let mut target = url(&server, "/secret");
    target.set_username("alice").expect("user");
    target.set_password(Some("hunter2")).expect("pass");
    let page = test_fetcher().fetch(&target).await.expect("fetch");
    assert_eq!(page.final_url.username(), "");
    assert_eq!(page.final_url.password(), None);
    let requests = server.received_requests().await.expect("recorded");
    assert!(requests[0].headers.get("authorization").is_none());
}

#[tokio::test]
async fn http_error_status() {
    let server = serve(ResponseTemplate::new(404)).await;
    let err = test_fetcher().fetch(&url(&server, "/")).await.unwrap_err();
    assert!(matches!(err, FetchError::Http(404)), "{err:?}");
}

#[tokio::test]
async fn follows_redirect_and_reports_final_url() {
    let server = MockServer::start().await;
    Mock::given(path("/old"))
        .respond_with(ResponseTemplate::new(301).insert_header("location", "/new"))
        .mount(&server)
        .await;
    Mock::given(path("/new"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("moved", "text/plain"))
        .mount(&server)
        .await;
    let page = test_fetcher()
        .fetch(&url(&server, "/old"))
        .await
        .expect("fetch");
    assert_eq!(page.final_url, url(&server, "/new"));
    assert_eq!(page.body, "moved");
    let requests = server.received_requests().await.expect("recorded");
    assert!(
        requests[1].headers.get("referer").is_none(),
        "referer leaked"
    );
}

#[tokio::test]
async fn stops_after_max_redirects() {
    let server = MockServer::start().await;
    Mock::given(path("/loop"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/loop"))
        .mount(&server)
        .await;
    let err = test_fetcher()
        .fetch(&url(&server, "/loop"))
        .await
        .unwrap_err();
    assert!(matches!(err, FetchError::Network(_)), "{err:?}");
    // initial request + 5 redirects
    assert_eq!(server.received_requests().await.expect("recorded").len(), 6);
}

#[tokio::test]
async fn refuses_redirect_to_non_http_scheme() {
    let server =
        serve(ResponseTemplate::new(302).insert_header("location", "file:///etc/passwd")).await;
    let err = test_fetcher().fetch(&url(&server, "/")).await.unwrap_err();
    // tower-http cannot turn a file: Location into a request URI, so the 302 comes back
    // unfollowed; either way nothing outside http(s) is fetched.
    assert!(
        matches!(err, FetchError::Blocked(_) | FetchError::Http(302)),
        "{err:?}"
    );
    assert_eq!(server.received_requests().await.expect("recorded").len(), 1);
}

#[tokio::test]
async fn refuses_redirect_carrying_credentials() {
    // Also proves a redirect-policy refusal surfaces as FetchError::Blocked.
    let server = MockServer::start().await;
    let target = format!("http://u:p@{}/new", server.address());
    Mock::given(path("/old"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", target.as_str()))
        .mount(&server)
        .await;
    let err = test_fetcher()
        .fetch(&url(&server, "/old"))
        .await
        .unwrap_err();
    assert!(matches!(err, FetchError::Blocked(_)), "{err:?}");
    assert_eq!(server.received_requests().await.expect("recorded").len(), 1);
}

#[tokio::test]
async fn times_out() {
    let fetcher = Fetcher::new(FetchLimits {
        allow_private: true,
        timeout: Duration::from_millis(200),
        ..FetchLimits::default()
    })
    .expect("fetcher");
    let server = serve(
        ResponseTemplate::new(200)
            .set_body_raw("slow", "text/plain")
            .set_delay(Duration::from_secs(3)),
    )
    .await;
    let err = fetcher.fetch(&url(&server, "/")).await.unwrap_err();
    assert!(matches!(err, FetchError::Timeout), "{err:?}");
}

#[tokio::test]
async fn blocks_loopback_by_default() {
    let server = serve(ResponseTemplate::new(200).set_body_raw("ok", "text/plain")).await;
    let fetcher = Fetcher::new(FetchLimits::default()).expect("fetcher");
    let err = fetcher.fetch(&url(&server, "/")).await.unwrap_err();
    assert!(matches!(err, FetchError::Blocked(_)), "{err:?}");
    assert!(
        server
            .received_requests()
            .await
            .expect("recorded")
            .is_empty()
    );
}

#[tokio::test]
async fn blocks_localhost_name_by_default() {
    // Hostname path: goes through the guarded DNS resolver, not the literal-IP check.
    let server = serve(ResponseTemplate::new(200).set_body_raw("ok", "text/plain")).await;
    let port = server.address().port();
    let fetcher = Fetcher::new(FetchLimits::default()).expect("fetcher");
    let target = Url::parse(&format!("http://localhost:{port}/")).expect("url");
    let err = fetcher.fetch(&target).await.unwrap_err();
    assert!(matches!(err, FetchError::Blocked(_)), "{err:?}");
    assert!(
        server
            .received_requests()
            .await
            .expect("recorded")
            .is_empty()
    );
}

#[tokio::test]
async fn blocks_obfuscated_ipv4_literals() {
    let fetcher = Fetcher::new(FetchLimits::default()).expect("fetcher");
    for raw in [
        "http://2130706433/",
        "http://0x7f.1/",
        "http://0177.0.0.1/",
        "http://127.1/",
        "http://127.0.0.1./",
        "http://[::ffff:127.0.0.1]/",
        "http://[::1]/",
        "http://169.254.169.254/latest/meta-data/",
    ] {
        let err = fetcher
            .fetch(&Url::parse(raw).expect(raw))
            .await
            .unwrap_err();
        assert!(matches!(err, FetchError::Blocked(_)), "{raw}: {err:?}");
    }
}

#[tokio::test]
async fn rejects_non_http_scheme() {
    let fetcher = Fetcher::new(FetchLimits::default()).expect("fetcher");
    let err = fetcher
        .fetch(&Url::parse("file:///etc/passwd").expect("url"))
        .await
        .unwrap_err();
    assert!(matches!(err, FetchError::Blocked(_)), "{err:?}");
}

#[test]
fn ipv6_zone_ids_do_not_parse() {
    assert!(Url::parse("http://[fe80::1%25eth0]/").is_err());
}

#[test]
fn default_limits() {
    let l = FetchLimits::default();
    assert_eq!(l.timeout, Duration::from_secs(15));
    assert_eq!(l.max_bytes, 5 * 1024 * 1024);
    assert_eq!(l.max_redirects, 5);
    assert!(!l.allow_private);
}
