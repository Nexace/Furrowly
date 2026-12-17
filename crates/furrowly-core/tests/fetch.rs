use std::time::Duration;

use furrowly_core::fetch::{
    Accept, Body, FEED_MAX_BYTES, FetchError, FetchLimits, FetchOptions, FetchOutcome, Fetcher,
    PDF_MAX_BYTES, RawPage, Validators,
};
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
    assert!(matches!(err, FetchError::TooLarge { .. }), "{err:?}");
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
    assert!(matches!(err, FetchError::TooLarge { .. }), "{err:?}");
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
    assert!(matches!(err, FetchError::TooManyRedirects), "{err:?}");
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

// ---- Fetcher v2 ----

fn feed_opts() -> FetchOptions {
    FetchOptions {
        accept: Accept::Feed,
        ..FetchOptions::default()
    }
}

async fn fetched(f: &Fetcher, u: &Url, opts: &FetchOptions) -> RawPage {
    match f.fetch_with(u, opts).await.expect("fetch_with") {
        FetchOutcome::Fetched(p) => p,
        other => panic!("expected Fetched, got {other:?}"),
    }
}

fn gzip(data: &[u8]) -> Vec<u8> {
    use std::io::Write;
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(data).expect("gzip");
    enc.finish().expect("finish")
}

#[tokio::test]
async fn conditional_request_maps_304() {
    let server = serve(ResponseTemplate::new(304)).await;
    let opts = FetchOptions {
        validators: Validators {
            etag: Some("\"abc\"".into()),
            last_modified: Some("Wed, 01 Jan 2025 00:00:00 GMT".into()),
        },
        ..FetchOptions::default()
    };
    let out = test_fetcher()
        .fetch_with(&url(&server, "/p"), &opts)
        .await
        .expect("fetch_with");
    let FetchOutcome::NotModified {
        final_url,
        validators,
        fetched_at,
    } = out
    else {
        panic!("expected NotModified");
    };
    assert_eq!(final_url, url(&server, "/p"));
    assert_eq!(validators, opts.validators);
    assert!(fetched_at > 1_700_000_000);
    let req = &server.received_requests().await.expect("recorded")[0];
    assert_eq!(req.headers.get("if-none-match").expect("inm"), "\"abc\"");
    assert_eq!(
        req.headers.get("if-modified-since").expect("ims"),
        "Wed, 01 Jan 2025 00:00:00 GMT"
    );
}

#[tokio::test]
async fn unsolicited_304_is_an_http_error() {
    let server = serve(ResponseTemplate::new(304)).await;
    let err = test_fetcher()
        .fetch_with(&url(&server, "/"), &FetchOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(err, FetchError::Http(304)), "{err:?}");
}

#[tokio::test]
async fn returns_response_validators() {
    let server = serve(
        ResponseTemplate::new(200)
            .insert_header("etag", "\"v1\"")
            .insert_header("last-modified", "Wed, 01 Jan 2025 00:00:00 GMT")
            .set_body_raw("<html>x</html>", "text/html"),
    )
    .await;
    let page = fetched(
        &test_fetcher(),
        &url(&server, "/"),
        &FetchOptions::default(),
    )
    .await;
    assert_eq!(page.validators.etag.as_deref(), Some("\"v1\""));
    assert_eq!(
        page.validators.last_modified.as_deref(),
        Some("Wed, 01 Jan 2025 00:00:00 GMT")
    );
    assert!(matches!(page.body, Body::Html(ref h) if h == "<html>x</html>"));
    assert_eq!(page.bytes_read, 14);
}

#[tokio::test]
async fn pdf_body_is_bytes() {
    let pdf = b"%PDF-1.4 hello".to_vec();
    let server =
        serve(ResponseTemplate::new(200).set_body_raw(pdf.clone(), "application/pdf")).await;
    let page = fetched(
        &test_fetcher(),
        &url(&server, "/a.pdf"),
        &FetchOptions::default(),
    )
    .await;
    assert!(matches!(page.body, Body::Pdf(ref b) if *b == pdf));
    assert_eq!(page.bytes_read, pdf.len() as u64);
    assert_eq!(page.content_type, "application/pdf");
}

#[tokio::test]
async fn sniffs_pdf_magic() {
    let server = serve(
        ResponseTemplate::new(200).set_body_raw(b"%PDF-1.7 x".to_vec(), "application/octet-stream"),
    )
    .await;
    let page = fetched(
        &test_fetcher(),
        &url(&server, "/dl"),
        &FetchOptions::default(),
    )
    .await;
    assert!(matches!(page.body, Body::Pdf(_)));

    let other = serve(
        ResponseTemplate::new(200)
            .set_body_raw(b"MZ not a pdf".to_vec(), "application/octet-stream"),
    )
    .await;
    let err = test_fetcher()
        .fetch_with(&url(&other, "/dl"), &FetchOptions::default())
        .await
        .unwrap_err();
    assert!(
        matches!(&err, FetchError::Interrupted { cause, .. }
            if matches!(&**cause, FetchError::UnsupportedType(t) if t == "application/octet-stream")),
        "{err:?}"
    );
}

#[tokio::test]
async fn pdf_over_cap_is_too_large() {
    let body = vec![b'a'; PDF_MAX_BYTES + 1];
    let server = serve(ResponseTemplate::new(200).set_body_raw(body, "application/pdf")).await;
    let err = test_fetcher()
        .fetch_with(&url(&server, "/"), &FetchOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(err, FetchError::TooLarge { .. }), "{err:?}");
}

#[tokio::test]
async fn feed_accept_returns_xml_and_page_accept_rejects_it() {
    let server = serve(
        ResponseTemplate::new(200).set_body_raw("<rss version=\"2.0\"/>", "application/rss+xml"),
    )
    .await;
    let u = url(&server, "/feed");
    let page = fetched(&test_fetcher(), &u, &feed_opts()).await;
    assert!(matches!(page.body, Body::Xml(ref b) if b == b"<rss version=\"2.0\"/>"));

    let err = test_fetcher()
        .fetch_with(&u, &FetchOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(&err, FetchError::UnsupportedType(t) if t == "application/rss+xml"));

    // and the reverse: a feed fetch refuses HTML
    let html = serve(ResponseTemplate::new(200).set_body_raw("<html/>", "text/html")).await;
    let err = test_fetcher()
        .fetch_with(&url(&html, "/"), &feed_opts())
        .await
        .unwrap_err();
    assert!(matches!(err, FetchError::UnsupportedType(_)), "{err:?}");
}

#[tokio::test]
async fn per_call_max_bytes_wins() {
    let server =
        serve(ResponseTemplate::new(200).set_body_raw(vec![b'a'; 2000], "text/html")).await;
    let opts = FetchOptions {
        max_bytes: Some(1000),
        ..FetchOptions::default()
    };
    // Cap below the type's normal one: allowance exhaustion, not a URL failure.
    let err = test_fetcher()
        .fetch_with(&url(&server, "/"), &opts)
        .await
        .unwrap_err();
    assert!(
        matches!(err, FetchError::AllowanceExhausted { .. }),
        "{err:?}"
    );
}

#[tokio::test]
async fn streamed_overrun_reports_bytes_read() {
    // Chunked with no Content-Length, so the cap trips mid-stream.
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
        let chunk = format!("{:x}\r\n{}\r\n", 600, "y".repeat(600));
        for _ in 0..4 {
            if sock.write_all(chunk.as_bytes()).is_err() {
                return;
            }
        }
        let _ = sock.write_all(b"0\r\n\r\n");
    });
    let target = Url::parse(&format!("http://{addr}/")).expect("url");
    let opts = FetchOptions {
        max_bytes: Some(1000),
        ..FetchOptions::default()
    };
    let err = test_fetcher().fetch_with(&target, &opts).await.unwrap_err();
    // The second 600-byte chunk crosses the 1,000-byte cap: 1,200 bytes were read.
    assert!(
        matches!(err, FetchError::AllowanceExhausted { bytes_read: 1200 }),
        "{err:?}"
    );
}

#[tokio::test]
async fn max_bytes_above_normal_cap_is_plain_too_large() {
    let server =
        serve(ResponseTemplate::new(200).set_body_raw(vec![b'a'; 6 << 20], "text/html")).await;
    let opts = FetchOptions {
        max_bytes: Some(100 << 20),
        ..FetchOptions::default()
    };
    let err = test_fetcher()
        .fetch_with(&url(&server, "/"), &opts)
        .await
        .unwrap_err();
    assert!(matches!(err, FetchError::TooLarge { .. }), "{err:?}");
}

#[tokio::test]
async fn identity_feed_over_wire_cap_is_too_large() {
    let body = vec![b' '; FEED_MAX_BYTES + 1];
    let server = serve(ResponseTemplate::new(200).set_body_raw(body, "application/xml")).await;
    let err = test_fetcher()
        .fetch_with(&url(&server, "/sitemap.xml"), &feed_opts())
        .await
        .unwrap_err();
    assert!(matches!(err, FetchError::TooLarge { .. }), "{err:?}");
}

#[tokio::test]
async fn gzip_encoded_feed_may_decode_past_wire_cap_but_not_past_50_mib() {
    let ok = vec![b' '; 12 << 20];
    let server = serve(
        ResponseTemplate::new(200)
            .insert_header("content-encoding", "gzip")
            .set_body_raw(gzip(&ok), "application/xml"),
    )
    .await;
    let page = fetched(&test_fetcher(), &url(&server, "/s.xml"), &feed_opts()).await;
    assert_eq!(page.bytes_read, 12 << 20);

    let bomb = vec![b' '; (50 << 20) + 1];
    let server = serve(
        ResponseTemplate::new(200)
            .insert_header("content-encoding", "gzip")
            .set_body_raw(gzip(&bomb), "application/xml"),
    )
    .await;
    let err = test_fetcher()
        .fetch_with(&url(&server, "/s.xml"), &feed_opts())
        .await
        .unwrap_err();
    assert!(matches!(err, FetchError::TooLarge { .. }), "{err:?}");
}

#[tokio::test]
async fn rate_limited_with_retry_after() {
    let server = serve(ResponseTemplate::new(429).insert_header("retry-after", "120")).await;
    let err = test_fetcher()
        .fetch_with(&url(&server, "/"), &FetchOptions::default())
        .await
        .unwrap_err();
    assert!(
        matches!(err, FetchError::RateLimited { retry_after: Some(d) } if d == Duration::from_secs(120)),
        "{err:?}"
    );

    let when = httpdate::fmt_http_date(std::time::SystemTime::now() + Duration::from_secs(120));
    let server =
        serve(ResponseTemplate::new(503).insert_header("retry-after", when.as_str())).await;
    let err = test_fetcher()
        .fetch_with(&url(&server, "/"), &FetchOptions::default())
        .await
        .unwrap_err();
    match err {
        FetchError::RateLimited {
            retry_after: Some(d),
        } => assert!((100..=120).contains(&d.as_secs()), "{d:?}"),
        other => panic!("{other:?}"),
    }

    // Phase 1 `fetch` yields the same variant.
    let server = serve(ResponseTemplate::new(503)).await;
    let err = test_fetcher().fetch(&url(&server, "/")).await.unwrap_err();
    assert!(
        matches!(err, FetchError::RateLimited { retry_after: None }),
        "{err:?}"
    );
}

#[tokio::test]
async fn gzip_response_decoded() {
    let html = "<html><body>zipped</body></html>";
    let server = serve(
        ResponseTemplate::new(200)
            .insert_header("content-encoding", "gzip")
            .set_body_raw(gzip(html.as_bytes()), "text/html"),
    )
    .await;
    let page = fetched(
        &test_fetcher(),
        &url(&server, "/"),
        &FetchOptions::default(),
    )
    .await;
    assert!(matches!(page.body, Body::Html(ref h) if h == html));
    assert_eq!(page.bytes_read, html.len() as u64);
    let req = &server.received_requests().await.expect("recorded")[0];
    let ae = req
        .headers
        .get("accept-encoding")
        .expect("ae")
        .to_str()
        .expect("ascii");
    assert!(ae.contains("gzip") && ae.contains("br"), "{ae}");
}

#[tokio::test]
async fn ssrf_guard_applies_to_fetch_with() {
    let fetcher = Fetcher::new(FetchLimits::default()).expect("fetcher");
    for u in [
        "http://127.0.0.1:1/",
        "http://169.254.169.254/",
        "http://localhost:1/",
    ] {
        for accept in [Accept::Page, Accept::Feed] {
            let opts = FetchOptions {
                accept,
                ..FetchOptions::default()
            };
            let err = fetcher
                .fetch_with(&Url::parse(u).expect("url"), &opts)
                .await
                .unwrap_err();
            assert!(matches!(err, FetchError::Blocked(_)), "{u}: {err:?}");
        }
    }
}

#[tokio::test]
async fn phase1_fetch_unchanged_for_pdf() {
    let server =
        serve(ResponseTemplate::new(200).set_body_raw(b"%PDF-1.4".to_vec(), "application/pdf"))
            .await;
    let err = test_fetcher().fetch(&url(&server, "/")).await.unwrap_err();
    assert!(
        matches!(&err, FetchError::UnsupportedType(t) if t == "application/pdf"),
        "{err:?}"
    );
}

// ---- Fetcher v2 fix round 1 ----

/// Raw server: sends a 1,000-byte declared body, delivers `sent` bytes, then closes (or stalls).
fn partial_body_server(sent: usize, stall: bool) -> Url {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    let addr = listener.local_addr().expect("addr");
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        let Ok((mut sock, _)) = listener.accept() else {
            return;
        };
        let mut buf = [0u8; 1024];
        let _ = sock.read(&mut buf);
        let head = "HTTP/1.1 200 OK\r\ncontent-type: text/html\r\ncontent-length: 1000\r\n\r\n";
        let _ = sock.write_all(head.as_bytes());
        let _ = sock.write_all(&vec![b'x'; sent]);
        let _ = sock.flush();
        if stall {
            std::thread::sleep(Duration::from_secs(3));
        }
    });
    Url::parse(&format!("http://{addr}/")).expect("url")
}

#[tokio::test]
async fn mid_body_failures_report_bytes_read() {
    let target = partial_body_server(300, false);
    let err = test_fetcher()
        .fetch_with(&target, &FetchOptions::default())
        .await
        .unwrap_err();
    assert_eq!(err.bytes_read(), 300, "{err:?}");
    assert!(
        matches!(&err, FetchError::Interrupted { cause, .. } if matches!(**cause, FetchError::Network(_))),
        "{err:?}"
    );

    let target = partial_body_server(300, true);
    let fetcher = Fetcher::new(FetchLimits {
        allow_private: true,
        timeout: Duration::from_millis(500),
        ..FetchLimits::default()
    })
    .expect("fetcher");
    let err = fetcher
        .fetch_with(&target, &FetchOptions::default())
        .await
        .unwrap_err();
    assert_eq!(err.bytes_read(), 300, "{err:?}");
    assert!(
        matches!(&err, FetchError::Interrupted { cause, .. } if matches!(**cause, FetchError::Timeout)),
        "{err:?}"
    );

    // Phase 1 `fetch` keeps the plain error shape.
    let target = partial_body_server(300, true);
    let err = fetcher.fetch(&target).await.unwrap_err();
    assert!(matches!(err, FetchError::Timeout), "{err:?}");
}

#[tokio::test]
async fn sniff_rejection_reports_bytes_read() {
    let server = serve(
        ResponseTemplate::new(200)
            .set_body_raw(b"MZ not a pdf".to_vec(), "application/octet-stream"),
    )
    .await;
    let err = test_fetcher()
        .fetch_with(&url(&server, "/"), &FetchOptions::default())
        .await
        .unwrap_err();
    assert_eq!(err.bytes_read(), 12, "{err:?}");
    assert!(
        matches!(&err, FetchError::Interrupted { cause, .. } if matches!(**cause, FetchError::UnsupportedType(_))),
        "{err:?}"
    );
}

#[tokio::test]
async fn cross_origin_304_is_an_http_error() {
    let target = serve(ResponseTemplate::new(304)).await;
    let redirector =
        serve(ResponseTemplate::new(302).insert_header("location", url(&target, "/x").as_str()))
            .await;
    let opts = FetchOptions {
        validators: Validators {
            etag: Some("\"abc\"".into()),
            last_modified: None,
        },
        ..FetchOptions::default()
    };
    let err = test_fetcher()
        .fetch_with(&url(&redirector, "/"), &opts)
        .await
        .unwrap_err();
    assert!(matches!(err, FetchError::Http(304)), "{err:?}");
}

#[tokio::test]
async fn unsendable_validators_do_not_make_a_304_conditional() {
    let server = serve(ResponseTemplate::new(304)).await;
    let opts = FetchOptions {
        validators: Validators {
            etag: Some("bad\nvalue".into()),
            last_modified: None,
        },
        ..FetchOptions::default()
    };
    let err = test_fetcher()
        .fetch_with(&url(&server, "/"), &opts)
        .await
        .unwrap_err();
    assert!(matches!(err, FetchError::Http(304)), "{err:?}");
}

#[tokio::test]
async fn retry_after_is_clamped_to_a_day() {
    let server = serve(
        ResponseTemplate::new(429).insert_header("retry-after", u64::MAX.to_string().as_str()),
    )
    .await;
    let err = test_fetcher()
        .fetch_with(&url(&server, "/"), &FetchOptions::default())
        .await
        .unwrap_err();
    assert!(
        matches!(err, FetchError::RateLimited { retry_after: Some(d) } if d == Duration::from_secs(24 * 3600)),
        "{err:?}"
    );
}

#[tokio::test]
async fn fetch_bytes_returns_binary() {
    let body: Vec<u8> = vec![0x28, 0xB5, 0x2F, 0xFD, 0x00, 0xFF, 0x80, 0x0A];
    let server =
        serve(ResponseTemplate::new(200).set_body_raw(body.clone(), "application/zstd")).await;
    let resp = test_fetcher()
        .fetch_bytes(&url(&server, "/a.json.zst"), 1024)
        .await
        .expect("fetch_bytes");
    assert_eq!(resp.body, body);
    assert_eq!(resp.content_type, "application/zstd");
    assert_eq!(resp.final_url, url(&server, "/a.json.zst"));
}

#[tokio::test]
async fn fetch_bytes_respects_cap() {
    let server = serve(
        ResponseTemplate::new(200).set_body_raw(vec![1u8; 2 * 1024 * 1024], "application/gzip"),
    )
    .await;
    let err = test_fetcher()
        .fetch_bytes(&url(&server, "/"), 1024 * 1024)
        .await
        .unwrap_err();
    assert!(matches!(err, FetchError::TooLarge { .. }), "{err:?}");
}

#[tokio::test]
async fn fetch_bytes_respects_cap_without_content_length() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        if let Ok((mut sock, _)) = listener.accept().await {
            // Drain the request first: closing a socket with unread bytes sends RST and can
            // discard the response before the client reads its body.
            let mut req = Vec::new();
            let mut buf = [0u8; 1024];
            while !req.windows(4).any(|w| w == b"\r\n\r\n") {
                match sock.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => req.extend_from_slice(&buf[..n]),
                }
            }
            let _ = sock
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\n\
                      Transfer-Encoding: chunked\r\n\r\n",
                )
                .await;
            let chunk = vec![b'a'; 64 * 1024];
            for _ in 0..40 {
                if sock
                    .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
                if sock.write_all(&chunk).await.is_err()
                    || sock.write_all(b"\r\n").await.is_err()
                {
                    return;
                }
            }
            let _ = sock.write_all(b"0\r\n\r\n").await;
        }
    });
    let target = Url::parse(&format!("http://{addr}/")).expect("url");
    let err = test_fetcher()
        .fetch_bytes(&target, 1024 * 1024)
        .await
        .unwrap_err();
    assert!(matches!(err, FetchError::TooLarge { .. }), "{err:?}");
}

#[tokio::test]
async fn fetch_bytes_404_is_http_error() {
    let server = serve(ResponseTemplate::new(404)).await;
    let err = test_fetcher()
        .fetch_bytes(&url(&server, "/missing"), 1024)
        .await
        .unwrap_err();
    assert!(matches!(err, FetchError::Http(404)), "{err:?}");
}

#[tokio::test]
async fn fetch_bytes_keeps_ssrf_guard() {
    let server = serve(ResponseTemplate::new(200).set_body_raw("ok", "application/zstd")).await;
    let port = server.address().port();
    let fetcher = Fetcher::new(FetchLimits::default()).expect("fetcher");
    for target in [
        format!("http://127.0.0.1:{port}/"),
        format!("http://localhost:{port}/"),
    ] {
        let target = Url::parse(&target).expect("url");
        let err = fetcher.fetch_bytes(&target, 1024).await.unwrap_err();
        assert!(matches!(err, FetchError::Blocked(_)), "{target}: {err:?}");
    }
    assert!(
        server
            .received_requests()
            .await
            .expect("recorded")
            .is_empty()
    );
}

#[tokio::test]
async fn fetch_bytes_refuses_redirect_to_non_http_scheme() {
    let server =
        serve(ResponseTemplate::new(302).insert_header("Location", "file:///etc/passwd")).await;
    let err = test_fetcher()
        .fetch_bytes(&url(&server, "/"), 1024)
        .await
        .unwrap_err();
    // Same outcome as `fetch`: the file: Location is never followed.
    assert!(
        matches!(err, FetchError::Blocked(_) | FetchError::Http(302)),
        "{err:?}"
    );
    assert_eq!(server.received_requests().await.expect("recorded").len(), 1);
}

#[tokio::test]
async fn fetch_bytes_returns_content_encoded_body_verbatim() {
    // An integrity hash covers the stored file, so transport decoding must not touch it.
    use std::io::Write;
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    enc.write_all(b"payload").expect("gzip");
    let gz = enc.finish().expect("gzip");
    let server = serve(
        ResponseTemplate::new(200)
            .insert_header("Content-Encoding", "gzip")
            .set_body_raw(gz.clone(), "application/gzip"),
    )
    .await;
    let resp = test_fetcher()
        .fetch_bytes(&url(&server, "/a.tgz"), 1024)
        .await
        .expect("fetch_bytes");
    assert_eq!(resp.body, gz);
}

/// Serves `Content-Length: 10`, then `chunks` single bytes `gap` apart.
async fn drip_server(chunks: usize, gap: Duration) -> Url {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        if let Ok((mut sock, _)) = listener.accept().await {
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/gzip\r\nContent-Length: 10\r\n\r\n")
                .await;
            for _ in 0..chunks {
                let _ = sock.write_all(b"x").await;
                tokio::time::sleep(gap).await;
            }
        }
    });
    Url::parse(&format!("http://{addr}/")).expect("url")
}

fn short_timeout_fetcher() -> Fetcher {
    Fetcher::new(FetchLimits {
        allow_private: true,
        timeout: Duration::from_millis(300),
        ..FetchLimits::default()
    })
    .expect("fetcher")
}

#[tokio::test]
async fn fetch_bytes_allows_slow_but_steady_downloads() {
    // 1 s in total against a 300 ms limit: the limit applies per read, not to the whole body.
    let target = drip_server(10, Duration::from_millis(100)).await;
    let resp = short_timeout_fetcher()
        .fetch_bytes(&target, 1024)
        .await
        .expect("fetch_bytes");
    assert_eq!(resp.body, b"xxxxxxxxxx");
}

#[tokio::test]
async fn fetch_bytes_times_out_on_a_stalled_body() {
    let target = drip_server(1, Duration::from_secs(5)).await;
    let err = short_timeout_fetcher()
        .fetch_bytes(&target, 1024)
        .await
        .unwrap_err();
    assert!(matches!(err, FetchError::Timeout), "{err:?}");
}
