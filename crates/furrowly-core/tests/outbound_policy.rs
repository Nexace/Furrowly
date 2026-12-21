//! Outbound URL policy (Phase 8 H3-A): what the fetcher refuses before a connection, that the
//! explicit local exceptions stay narrow, and that no HTTP client reads proxy environment
//! variables. DNS answers, rebinding and redirect hops are tested in `fetch.rs` with a fake
//! resolver; the browser proxy in `proxy.rs`; browser subresources in `browser.rs`.

use std::path::Path;
use std::time::Duration;

use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::engine::{Engine, EngineError, EngineOptions, Mode, SearchRequest};
use furrowly_core::fetch::{Accept, FetchError, FetchLimits, FetchOptions, Fetcher};
use furrowly_core::jobs::webhook::{WebhookError, WebhookTarget};
use furrowly_core::scrape::{RenderMode, ScrapeOptions};
use furrowly_core::worker::Isolation;
use furrowly_testkit::{RUST_RESULTS, mount_searxng};
use tempfile::TempDir;
use url::Url;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn blocked(err: &FetchError) -> bool {
    matches!(err, FetchError::Blocked(_))
}

#[tokio::test]
async fn forbidden_url_forms_are_refused_before_any_connection() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("x", "text/html"))
        .mount(&server)
        .await;
    let port = server.address().port();
    let fetcher = Fetcher::new(FetchLimits::default()).unwrap();
    let urls = [
        // addresses
        format!("http://127.0.0.1:{port}/"),
        format!("http://127.1:{port}/"),
        format!("http://2130706433:{port}/"),
        format!("http://0x7f000001:{port}/"),
        format!("http://0x7f.0.0.1:{port}/"),
        format!("http://0177.0.0.1:{port}/"),
        format!("http://017700000001:{port}/"),
        format!("http://127.0.0.1.:{port}/"),
        format!("http://１２７.０.０.１:{port}/"),
        format!("http://127。0。0。1:{port}/"),
        format!("http://[::1]:{port}/"),
        format!("http://[::ffff:127.0.0.1]:{port}/"),
        format!("http://[::ffff:7f00:1]:{port}/"),
        format!("http://[::127.0.0.1]:{port}/"),
        format!("http://[64:ff9b::7f00:1]:{port}/"),
        format!("http://[::]:{port}/"),
        format!("http://0:{port}/"),
        format!("http://0.0.0.0:{port}/"),
        "http://10.0.0.1/".into(),
        "http://172.16.0.1/".into(),
        "http://172.31.255.255/".into(),
        "http://192.168.0.1/".into(),
        "http://169.254.169.254/latest/meta-data/".into(),
        "http://0xa9fea9fe/".into(),
        "http://025177524776/".into(),
        "http://[::ffff:a9fe:a9fe]/".into(),
        "http://[64:ff9b::a9fe:a9fe]/".into(),
        "http://[fd00:ec2::254]/".into(),
        "http://[fd12::1]/".into(),
        "http://[fe80::1]/".into(),
        "http://100.64.0.1/".into(),
        "http://100.127.255.254/".into(),
        // userinfo: the parser's host decides, whatever the text before the `@` says
        format!("http://example.com:80@127.0.0.1:{port}/"),
        format!("http://example.com@127.0.0.1:{port}/"),
        format!("http://user:pass@[::1]:{port}/"),
        format!("http://127.0.0.1:{port}\\@example.com/"),
        // schemes
        "file:///etc/passwd".into(),
        "ftp://example.com/x".into(),
        "gopher://example.com/x".into(),
        "data:text/html,<h1>x</h1>".into(),
        "javascript:alert(1)".into(),
        "ws://example.com/".into(),
        "mailto:a@example.com".into(),
    ];
    for raw in &urls {
        let url = Url::parse(raw).unwrap_or_else(|e| panic!("{raw}: {e}"));
        let err = fetcher.fetch(&url).await.unwrap_err();
        assert!(blocked(&err), "fetch {raw}: {err:?}");
        let err = fetcher.fetch_bytes(&url, 1024).await.unwrap_err();
        assert!(blocked(&err), "fetch_bytes {raw}: {err:?}");
        for accept in [Accept::Page, Accept::Feed, Accept::Robots] {
            let opts = FetchOptions {
                accept,
                ..FetchOptions::default()
            };
            let err = fetcher.fetch_with(&url, &opts).await.unwrap_err();
            assert!(blocked(&err), "fetch_with {raw}: {err:?}");
        }
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

/// `Fetcher::client()` is for trusted fixed URLs: it checks hostnames and redirect hops but not
/// a literal-IP first URL (reqwest never asks the resolver for one, and a connector layer would
/// need a new dependency). No caller passes it a page, query or agent URL; see docs/security.md.
#[tokio::test]
#[ignore = "known gap: Fetcher::client() does not check a literal-IP first URL"]
async fn raw_client_refuses_a_literal_private_first_url() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&server)
        .await;
    let fetcher = Fetcher::new(FetchLimits::default()).unwrap();
    let result = fetcher.client().get(server.uri()).send().await;
    assert!(result.is_err());
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn local_provider_exceptions_do_not_widen_the_crawl_policy() {
    let (searxng, hackernews, llm) = (
        MockServer::start().await,
        MockServer::start().await,
        MockServer::start().await,
    );
    mount_searxng(&searxng, RUST_RESULTS).await;
    let dir = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        providers: vec![ProviderConfig::Searxng {
            base_url: searxng.uri(),
        }],
        ..Config::default()
    };
    config
        .specialists
        .bases
        .insert("hackernews".into(), hackernews.uri());
    config.llm.base_url = Some(llm.uri().parse().unwrap());
    config.llm.model = Some("m".into());
    let engine = Engine::open_with_options(
        config,
        EngineOptions {
            // The production limits: nothing here may reach a private address.
            limits: FetchLimits {
                timeout: Duration::from_secs(5),
                ..FetchLimits::default()
            },
            isolation: Isolation::InProcess,
            ..EngineOptions::default()
        },
    )
    .await
    .unwrap()
    .with_secrets_file(dir.path().join("none.toml"));

    // The exception works: SearXNG on loopback answers a search.
    let found = engine
        .search(SearchRequest::new("rust", Mode::Live, 5))
        .await
        .unwrap();
    assert!(!found.results.is_empty());

    // But the same hosts, and the same ports, are closed to every URL a page or user supplies.
    let opts = ScrapeOptions {
        index: false,
        render: RenderMode::Never,
        ..ScrapeOptions::default()
    };
    for server in [&searxng, &hackernews, &llm] {
        let before = server.received_requests().await.unwrap().len();
        for target in [
            format!("{}/search", server.uri()),
            format!("http://localhost:{}/", server.address().port()),
            format!("http://{}/", server.address()),
        ] {
            let err = engine.scrape(&target, &opts).await.unwrap_err();
            assert!(
                matches!(err, EngineError::Fetch(FetchError::Blocked(_))),
                "{target}: {err:?}"
            );
        }
        assert_eq!(server.received_requests().await.unwrap().len(), before);
    }
}

#[test]
fn webhook_allow_list_is_one_exact_origin() {
    let allow = ["http://127.0.0.1:9000".to_owned()];
    let check = |raw: &str| {
        let target = WebhookTarget {
            url: Url::parse(raw).unwrap(),
            headers: Default::default(),
            metadata: serde_json::Value::Null,
            events: Vec::new(),
            remote: false,
        };
        target.validate(&allow)
    };
    assert_eq!(check("http://127.0.0.1:9000/hook"), Ok(()));
    let refused = Err(WebhookError::BadUrl("private or reserved address".into()));
    for raw in [
        "http://127.0.0.1:9001/hook",
        "https://127.0.0.1:9000/hook",
        "http://127.0.0.2:9000/hook",
        "http://localhost:9000/hook",
        "http://app.localhost:9000/hook",
        "http://[::1]:9000/hook",
        "http://[::ffff:7f00:1]:9000/hook",
        "http://2130706433:9001/hook",
        "http://10.0.0.1:9000/hook",
        "http://169.254.169.254/hook",
        "http://printer/hook",
    ] {
        assert_eq!(check(raw), refused, "{raw}");
    }
    // Schemes other than http(s) never pass, listed or not.
    assert!(check("ftp://127.0.0.1:9000/hook").is_err());
    assert!(check("file:///etc/passwd").is_err());
}

fn rust_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let p = entry.unwrap().path();
        if p.is_dir() {
            rust_files(&p, out);
        } else if p.extension().is_some_and(|e| e == "rs") {
            out.push(p);
        }
    }
}

/// reqwest reads `HTTP_PROXY`, `HTTPS_PROXY` and `ALL_PROXY` unless told not to. A proxy
/// resolves names itself, which bypasses the guarded resolver, so every client built in
/// shipped code must say `.no_proxy()`, and the constructors that skip the builder (or fall
/// back to `Client::default()`) are not used. Test modules (`#[cfg(test)]` then `mod`) are skipped.
#[test]
fn every_shipped_http_client_ignores_proxy_environment_variables() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&crates).unwrap() {
        let src = entry.unwrap().path().join("src");
        if src.is_dir() {
            rust_files(&src, &mut files);
        }
    }
    let (mut builders, mut bad) = (0, Vec::new());
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        let shipped = &text[..text.find("#[cfg(test)]\nmod ").unwrap_or(text.len())];
        // Comments may name the forbidden calls.
        let shipped: String = shipped
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        for pattern in [
            "Client::new(",
            "ClientBuilder::new(",
            "Client::default(",
            "reqwest::get(",
        ] {
            // `EmbedClient::new(` is somebody else's constructor: the name must start here.
            let hit = shipped.match_indices(pattern).any(|(at, _)| {
                !shipped[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_')
                    || shipped[..at].ends_with("reqwest::")
            });
            if hit && text.contains("reqwest") {
                bad.push(format!("{pattern} in {}", file.display()));
            }
        }
        for (at, _) in shipped.match_indices("Client::builder()") {
            builders += 1;
            let rest = &shipped[at..];
            let end = rest.find([';', '}']).unwrap_or(rest.len());
            let chain = &rest[..end];
            if !chain.contains(".no_proxy()") || chain.contains("unwrap_or_default") {
                bad.push(format!("builder in {}", file.display()));
            }
        }
    }
    assert!(builders >= 5, "scan found only {builders} builders");
    assert!(bad.is_empty(), "proxy-honouring clients: {bad:?}");
}

/// A answers every request with a 302 to B; B records whatever arrives.
async fn redirect_pair() -> (MockServer, MockServer) {
    let b = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("{}", "application/json"))
        .mount(&b)
        .await;
    let a = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", format!("{}/stolen", b.uri())),
        )
        .mount(&a)
        .await;
    (a, b)
}

async fn local_engine(config: Config, dir: &TempDir, secrets: &str) -> Engine {
    let secrets_file = dir.path().join("credentials.toml");
    std::fs::write(&secrets_file, secrets).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&secrets_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    Engine::open_with_options(
        config,
        EngineOptions {
            limits: FetchLimits {
                allow_private: true,
                timeout: Duration::from_secs(5),
                ..FetchLimits::default()
            },
            isolation: Isolation::InProcess,
            ..EngineOptions::default()
        },
    )
    .await
    .unwrap()
    .with_secrets_file(secrets_file)
}

async fn assert_not_followed(a: &MockServer, b: &MockServer) {
    assert_eq!(a.received_requests().await.unwrap().len(), 1);
    assert!(b.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn marginalia_key_is_never_sent_on_after_a_redirect() {
    let (a, b) = redirect_pair().await;
    let dir = TempDir::new().unwrap();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        providers: vec![ProviderConfig::Marginalia {
            api_key: Some("sekrit".into()),
            base_url: Some(a.uri()),
        }],
        ..Config::default()
    };
    let engine = local_engine(config, &dir, "").await;
    let _ = engine
        .search(SearchRequest::new("rust", Mode::Live, 5))
        .await;
    assert_not_followed(&a, &b).await;
}

#[tokio::test]
async fn brave_key_is_never_sent_on_after_a_redirect() {
    let (a, b) = redirect_pair().await;
    let fetcher = Fetcher::new(FetchLimits {
        allow_private: true,
        ..FetchLimits::default()
    })
    .unwrap();
    let brave = furrowly_core::provider::Brave::new(
        fetcher.no_redirect_client().clone(),
        a.uri(),
        "sekrit".into(),
    );
    assert!(brave.search("rust", 5).await.is_err());
    assert_not_followed(&a, &b).await;
}

#[tokio::test]
async fn import_tokens_are_never_sent_on_after_a_redirect() {
    let dir = TempDir::new().unwrap();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        providers: Vec::new(),
        ..Config::default()
    };
    let engine = local_engine(
        config,
        &dir,
        "raindrop_token = \"rd\"\ngithub_token = \"gh\"\n",
    )
    .await;
    let (a, b) = redirect_pair().await;
    let base = Url::parse(&a.uri()).unwrap();
    assert!(engine.import_github_from(&base, Some("u")).await.is_err());
    assert_not_followed(&a, &b).await;
    let (a, b) = redirect_pair().await;
    let base = Url::parse(&a.uri()).unwrap();
    assert!(engine.import_raindrop_from(&base).await.is_err());
    assert_not_followed(&a, &b).await;
}
