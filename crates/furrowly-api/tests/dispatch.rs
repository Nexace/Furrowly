//! The dispatcher driven through a real session over an in-memory pipe: temp data dir, an
//! engine against wiremock, one connection per test.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use furrowly_api::proto::{Response, RpcError, code, method};
use furrowly_api::{
    Activity, Dispatcher, HttpStatus, MAX_PAGE_MARKDOWN, MAX_RESPONSE_FRAME, ServerContext,
    TokenProvider, read_frame, serve_connection, write_frame,
};
use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::engine::Engine;
use furrowly_core::fetch::FetchLimits;
use furrowly_core::governor::ProcessSampler;
use furrowly_core::store::{DocSource, NewDocument, Store};
use furrowly_core::urlnorm::{Url, canonicalize};
use furrowly_testkit::{RUST_RESULTS, mount_searxng};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::DuplexStream;
use wiremock::matchers::{method as http_method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ARTICLE: &str = "<html><head><title>Rust ownership guide</title></head><body><article>\
<h1>Rust ownership guide</h1>\
<p>Ownership is the central idea of Rust. Every value has a single owner, and the value is \
dropped when its owner goes out of scope. Borrowing lets other code read the value safely.</p>\
<p>The borrow checker verifies these rules at compile time, so programs avoid data races \
and dangling pointers without a garbage collector running in the background.</p>\
</article></body></html>";

/// A page whose code block holds literal script tags: untrusted text, not markup.
const HOSTILE: &str = "<html><head><title>Hostile page</title></head><body><article>\
<h1>Hostile page</h1>\
<p>This article explains how quolls hunt at night across the northern woodlands of the country.</p>\
<pre><code>&lt;script&gt;alert(1)&lt;/script&gt;</code></pre>\
<p>More text follows so that the extractor keeps the whole article body together here.</p>\
</article></body></html>";

fn fixture(name: &str) -> Value {
    let file = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/v1")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
}

/// A token source that never touches a file.
struct FakeToken {
    value: Mutex<String>,
    rotations: AtomicUsize,
}

impl TokenProvider for FakeToken {
    fn get(&self) -> String {
        self.value.lock().unwrap().clone()
    }

    fn rotate(&self) -> std::io::Result<String> {
        let n = self.rotations.fetch_add(1, Ordering::SeqCst) + 1;
        let fresh = format!("rotated-token-{n}");
        *self.value.lock().unwrap() = fresh.clone();
        Ok(fresh)
    }
}

struct Env {
    client: DuplexStream,
    next_id: u64,
    hello: Value,
    engine: Arc<Engine>,
    /// The SearXNG provider the engine is configured with.
    live: MockServer,
    site: MockServer,
    status: Arc<RwLock<HttpStatus>>,
    token: Arc<FakeToken>,
    http_enabled: tokio::sync::watch::Receiver<bool>,
    _dir: TempDir,
}

impl Env {
    async fn new() -> Env {
        Env::start(|_| {}, None).await
    }

    async fn start(tweak: impl FnOnce(&mut Config), caps: Option<Vec<&'static str>>) -> Env {
        let dir = TempDir::new().unwrap();
        let live = MockServer::start().await;
        let mut config = Config {
            data_dir: dir.path().to_path_buf(),
            providers: vec![ProviderConfig::Searxng {
                base_url: live.uri(),
            }],
            ..Config::default()
        };
        tweak(&mut config);
        let limits = FetchLimits {
            allow_private: true,
            timeout: Duration::from_secs(10),
            ..FetchLimits::default()
        };
        let engine = Arc::new(
            Engine::open_with(config, limits)
                .await
                .unwrap()
                .with_config_path(dir.path().join("furrowly.toml")),
        );
        let status = Arc::new(RwLock::new(HttpStatus {
            listening: true,
            port: 47615,
            error: None,
        }));
        let token = Arc::new(FakeToken {
            value: Mutex::new("initial-token".into()),
            rotations: AtomicUsize::new(0),
        });
        let http_enabled = Arc::new(tokio::sync::watch::Sender::new(true));
        let ctx = ServerContext {
            engine: engine.clone(),
            data_dir: dir.path().to_path_buf(),
            http_status: status.clone(),
            token: token.clone(),
            activity: Arc::new(Activity::default()),
            sampler: Arc::new(Mutex::new(ProcessSampler::new())),
            http_enabled: http_enabled.clone(),
        };
        let dispatcher = match caps {
            Some(caps) => Dispatcher::new(ctx).with_capabilities(caps),
            None => Dispatcher::new(ctx),
        };
        let (client, server) = tokio::io::duplex(8 * 1024 * 1024);
        tokio::spawn(serve_connection(server, Arc::new(dispatcher)));
        let mut env = Env {
            client,
            next_id: 0,
            hello: Value::Null,
            engine,
            live,
            site: MockServer::start().await,
            status,
            token,
            http_enabled: http_enabled.subscribe(),
            _dir: dir,
        };
        env.hello = env
            .ok(method::HELLO, json!({"client": "test/0", "versions": [1]}))
            .await;
        env
    }

    async fn call(&mut self, method: &str, params: Value) -> Result<Value, RpcError> {
        self.next_id += 1;
        let id = self.next_id;
        let request = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        write_frame(&mut self.client, &serde_json::to_vec(&request).unwrap())
            .await
            .unwrap();
        let frame = tokio::time::timeout(
            Duration::from_secs(20),
            read_frame(&mut self.client, MAX_RESPONSE_FRAME),
        )
        .await
        .expect("a response in time")
        .unwrap()
        .expect("connection open");
        let response: Response = serde_json::from_slice(&frame).unwrap();
        assert_eq!(response.id, id);
        match (response.result, response.error) {
            (Some(result), None) => Ok(result),
            (None, Some(error)) => Err(error),
            other => panic!("exactly one of result and error: {other:?}"),
        }
    }

    async fn ok(&mut self, method: &str, params: Value) -> Value {
        match self.call(method, params).await {
            Ok(value) => value,
            Err(e) => panic!("{method} failed: {e:?}"),
        }
    }

    async fn err(&mut self, method: &str, params: Value) -> RpcError {
        match self.call(method, params).await {
            Err(e) => e,
            Ok(value) => panic!("{method} should fail, got {value}"),
        }
    }

    async fn serve_live(&self) {
        mount_searxng(&self.live, RUST_RESULTS).await;
    }

    /// Serves `body` at `at` on the env's site and returns its URL.
    async fn serve_page(&self, at: &str, body: &str) -> String {
        serve_on(&self.site, at, body).await
    }
}

async fn serve_on(site: &MockServer, at: &str, body: &str) -> String {
    Mock::given(http_method("GET"))
        .and(path(at))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(body.as_bytes().to_vec(), "text/html; charset=utf-8"),
        )
        .mount(site)
        .await;
    format!("{}{at}", site.uri())
}

fn urls(results: &Value) -> Vec<String> {
    results["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["url"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn hello_then_index_status() {
    let mut env = Env::new().await;
    let caps = env.hello["capabilities"].as_array().unwrap().clone();
    for want in ["pins", "crawl_queue", "resources_live"] {
        assert!(caps.contains(&json!(want)), "{caps:?}");
    }
    let status = env.ok(method::INDEX_STATUS, json!({})).await;
    assert_eq!(status["documents"], 0);
    assert_eq!(status["budget_bytes"], 500_000_000);
}

#[tokio::test]
async fn unknown_method_is_32601() {
    let mut env = Env::new().await;
    let e = env.err("no.such.method", json!({})).await;
    assert_eq!(e.code, code::METHOD_NOT_FOUND);
}

#[tokio::test]
async fn invalid_params_is_32602() {
    let mut env = Env::new().await;
    let e = env.err(method::SEARCH, json!({"query": 1})).await;
    assert_eq!(e.code, code::INVALID_PARAMS);
    let e = env.err(method::PAGE_GET, json!({})).await;
    assert_eq!(e.code, code::INVALID_PARAMS);
}

#[tokio::test]
async fn limits_clamped() {
    let mut env = Env::new().await;
    env.serve_live().await;
    let found = env
        .ok(
            method::SEARCH,
            json!({"query": "rust", "mode": "live", "limit": 999}),
        )
        .await;
    let n = found["results"].as_array().unwrap().len();
    assert!((1..=50).contains(&n), "{n}");
    // The other listings take absurd limits without error too.
    env.ok(method::INDEX_DOMAINS, json!({"limit": 4_000_000_000u32}))
        .await;
    env.ok(method::HISTORY_LIST, json!({"limit": 4_000_000_000u32}))
        .await;
    env.ok(method::CRAWL_QUEUE, json!({"limit": 4_000_000_000u32}))
        .await;
}

#[tokio::test]
async fn search_records_history_only_when_asked() {
    let mut env = Env::new().await;
    env.serve_live().await;
    let quiet = json!({"query": "private words", "mode": "live", "record_history": false});
    env.ok(method::SEARCH, quiet).await;
    assert_eq!(
        env.ok(method::HISTORY_LIST, json!({})).await,
        json!([]),
        "record_history false leaves no entry"
    );

    env.ok(
        method::SEARCH,
        json!({"query": "rust ownership", "mode": "live"}),
    )
    .await;
    let history = env
        .ok(method::HISTORY_LIST, json!({"prefix": "rust"}))
        .await;
    assert_eq!(history[0]["query"], "rust ownership");
    assert_eq!(history[0]["mode"], "live");

    env.ok(method::HISTORY_CLEAR, json!({})).await;
    assert_eq!(env.ok(method::HISTORY_LIST, json!({})).await, json!([]));
}

#[tokio::test]
async fn page_get_cache_only_missing_is_not_found() {
    let mut env = Env::new().await;
    let url = env.serve_page("/missing", ARTICLE).await;
    let e = env
        .err(method::PAGE_GET, json!({"url": url, "cache_only": true}))
        .await;
    assert_eq!(e.code, code::NOT_FOUND);
    assert!(
        env.site.received_requests().await.unwrap().is_empty(),
        "cache_only never touches the network"
    );
}

#[tokio::test]
async fn page_get_html_is_sanitized() {
    let mut env = Env::new().await;
    let url = env.serve_page("/hostile", HOSTILE).await;
    let added = env.ok(method::INDEX_ADD, json!({"url": url})).await;
    assert_eq!(added["outcome"], "indexed");

    let page = env
        .ok(
            method::PAGE_GET,
            json!({"url": url, "cache_only": true, "format": "html"}),
        )
        .await;
    assert_eq!(page["source"], "cache");
    assert!(page["markdown"].as_str().unwrap().contains("<script>"));
    let html = page["html"].as_str().unwrap();
    assert!(html.contains("&lt;script&gt;"), "{html}");
    assert!(!html.contains("<script"), "{html}");

    // Markdown format leaves html out.
    let page = env
        .ok(method::PAGE_GET, json!({"url": url, "cache_only": true}))
        .await;
    assert!(page.get("html").is_none());
}

#[tokio::test]
async fn page_get_fetches_live_and_honors_index_false() {
    let mut env = Env::new().await;
    let url = env.serve_page("/live", ARTICLE).await;
    let page = env
        .ok(method::PAGE_GET, json!({"url": url, "index": false}))
        .await;
    assert_eq!(page["source"], "live");
    assert_eq!(page["indexed"]["outcome"], "disabled");
    assert_eq!(page["truncated"], false);
    assert!(
        page["markdown"]
            .as_str()
            .unwrap()
            .contains("borrow checker")
    );
    let status = env.ok(method::INDEX_STATUS, json!({})).await;
    assert_eq!(status["documents"], 0);

    let page = env.ok(method::PAGE_GET, json!({"url": url})).await;
    assert_eq!(page["indexed"]["outcome"], "indexed");
    let page = env.ok(method::PAGE_GET, json!({"url": url})).await;
    assert_eq!(page["source"], "cache", "the second read is local");
}

#[tokio::test]
async fn page_get_truncates_large_markdown() {
    let mut env = Env::new().await;
    // About 3.3 MiB of text, under the 5 MiB fetch cap; multi-byte so the cut must respect
    // character boundaries.
    let paragraph = format!("<p>{}</p>", "caf\u{e9} quoll ".repeat(60));
    let body = format!(
        "<html><head><title>Big</title></head><body><article><h1>Big</h1>{}</article></body></html>",
        paragraph.repeat(5000)
    );
    assert!(body.len() > 3 * 1024 * 1024, "{}", body.len());
    let url = env.serve_page("/big", &body).await;
    let page = env
        .ok(
            method::PAGE_GET,
            json!({"url": url, "index": false, "format": "html"}),
        )
        .await;
    let markdown = page["markdown"].as_str().unwrap();
    assert!(markdown.len() <= MAX_PAGE_MARKDOWN, "{}", markdown.len());
    assert_eq!(page["truncated"], true);
    assert!(page["html"].as_str().unwrap().len() < 3 * 1024 * 1024);
}

#[tokio::test]
async fn page_get_escape_heavy_page_still_fits_the_response_cap() {
    let mut env = Env::new().await;
    // A control character is one byte in markdown and six in JSON, so 2 MiB of them cannot
    // be sent whole. The document goes straight into the index: the parser is not what is
    // tested here.
    let url = "https://escapes.example/big";
    let mut store = Store::open(&env._dir.path().join("furrowly.db")).unwrap();
    store
        .upsert(&NewDocument {
            url: canonicalize(url).unwrap(),
            title: "Escapes".into(),
            markdown: "\u{1}".repeat(MAX_PAGE_MARKDOWN + 1000),
            text: "escapes".into(),
            passages: vec!["escapes".into()],
            fetched_at: 1_700_000_000,
            source: DocSource::Explicit,
        })
        .unwrap();
    drop(store);
    let page = env
        .ok(
            method::PAGE_GET,
            json!({"url": url, "cache_only": true, "format": "html"}),
        )
        .await;
    assert_eq!(page["truncated"], true);
    let markdown = page["markdown"].as_str().unwrap();
    assert!(markdown.len() < MAX_PAGE_MARKDOWN, "cut below the byte cap");
    assert!(page.to_string().len() < MAX_RESPONSE_FRAME);
}

#[tokio::test]
async fn bad_url_is_invalid_params() {
    let mut env = Env::new().await;
    for call in [
        (method::PAGE_GET, json!({"url": "file:///etc/passwd"})),
        (method::INDEX_ADD, json!({"url": "file:///etc/passwd"})),
        (method::PINS_ADD, json!({"url": "not a url"})),
        (
            method::FEEDBACK_SET,
            json!({"query": "q", "url": "ftp://x/y", "vote": "up"}),
        ),
    ] {
        let e = env.err(call.0, call.1).await;
        assert_eq!(e.code, code::INVALID_PARAMS, "{} {e:?}", call.0);
    }
    let e = env
        .err(method::PAGE_GET, json!({"url": "file:///etc/passwd"}))
        .await;
    assert!(e.message.contains("unsupported URL"), "{}", e.message);
}

#[tokio::test]
async fn provider_failure_is_upstream_or_notice() {
    let mut env = Env::new().await;
    Mock::given(http_method("GET"))
        .and(path("/search"))
        .respond_with(ResponseTemplate::new(403))
        .mount(&env.live)
        .await;
    let found = env
        .ok(method::SEARCH, json!({"query": "rust", "mode": "live"}))
        .await;
    assert_eq!(found["results"], json!([]));
    let notices = found["notices"].as_array().unwrap();
    assert!(
        notices
            .iter()
            .any(|n| n.as_str().unwrap().contains("SearXNG")),
        "{notices:?}"
    );

    // A page fetch that fails is an upstream error with a public message.
    let dead = env.site.uri();
    Mock::given(http_method("GET"))
        .and(path("/gone"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&env.site)
        .await;
    let e = env
        .err(method::PAGE_GET, json!({"url": format!("{dead}/gone")}))
        .await;
    assert_eq!(e.code, code::UPSTREAM);
    assert!(e.message.starts_with("fetch error"), "{}", e.message);
}

#[tokio::test]
async fn settings_get_never_returns_keys() {
    let mut env = Env::new().await;
    let updated = env
        .ok(
            method::SETTINGS_UPDATE,
            json!({"providers": [
                {"type": "brave", "api_key": "secret-k"},
                {"type": "tavily", "api_key": "secret-t"}
            ]}),
        )
        .await;
    assert!(!updated.to_string().contains("secret-k"), "{updated}");
    assert!(!updated.to_string().contains("secret-t"), "{updated}");
    let got = env.ok(method::SETTINGS_GET, json!({})).await;
    assert!(!got.to_string().contains("secret-k"), "{got}");
    assert!(!got.to_string().contains("secret-t"), "{got}");
    assert_eq!(
        got["providers"],
        json!([{"type": "brave", "key_set": true}, {"type": "tavily", "key_set": true}])
    );
    assert_eq!(got["http_port"], 47615);
    assert_eq!(got["budget_options"][0], 500_000_000);

    // A provider URL never comes back with its credentials, query or fragment.
    let with_secrets = json!({"providers": [
        {"type": "searxng", "base_url": "https://u:p@searx.example/?token=x#f"},
        {"type": "tavily"}
    ]});
    let updated = env.ok(method::SETTINGS_UPDATE, with_secrets).await;
    let got = env.ok(method::SETTINGS_GET, json!({})).await;
    for result in [&updated, &got] {
        let text = result.to_string();
        assert!(!text.contains("u:p") && !text.contains("token=x"), "{text}");
        assert_eq!(
            result["providers"][0],
            json!({"type": "searxng", "base_url": "https://searx.example/"})
        );
    }
    // Echoing the displayed (redacted) URL keeps the stored credentials; a new URL replaces it.
    let echoed = json!({"providers": [
        {"type": "searxng", "base_url": "https://searx.example/"},
        {"type": "tavily"}
    ]});
    let after = env.ok(method::SETTINGS_UPDATE, echoed).await;
    assert_eq!(after["providers"][0]["base_url"], "https://searx.example/");
    let cfg = std::fs::read_to_string(env._dir.path().join("furrowly.toml")).unwrap();
    assert!(
        cfg.contains("u:p@searx.example") && cfg.contains("token=x"),
        "{cfg}"
    );
    // Restore a key-less setup for the next check.
    env.ok(
        method::SETTINGS_UPDATE,
        json!({"providers": [{"type": "brave", "api_key": "secret-k"}]}),
    )
    .await;

    // A key-less patch for a provider keeps the stored key and still reports it set.
    let again = env
        .ok(
            method::SETTINGS_UPDATE,
            json!({"providers": [{"type": "brave"}]}),
        )
        .await;
    assert_eq!(
        again["providers"],
        json!([{"type": "brave", "key_set": true}])
    );
}

#[tokio::test]
async fn settings_update_drops_removed_duckduckgo_and_allows_none() {
    let mut env = Env::new().await;
    // Older clients may still send DuckDuckGo: accepted and dropped, not an error.
    let updated = env
        .ok(
            method::SETTINGS_UPDATE,
            json!({"providers": [{"type": "duckduckgo"}, {"type": "brave", "api_key": "k"}]}),
        )
        .await;
    assert_eq!(
        updated["providers"],
        json!([{"type": "brave", "key_set": true}])
    );
    let cfg = std::fs::read_to_string(env._dir.path().join("furrowly.toml")).unwrap();
    assert!(!cfg.contains("duckduckgo"), "{cfg}");

    // No provider at all is a valid setting: live search answers from the index.
    let none = env
        .ok(
            method::SETTINGS_UPDATE,
            json!({"providers": [{"type": "duckduckgo"}]}),
        )
        .await;
    assert_eq!(none["providers"], json!([]));
    let found = env
        .ok(method::SEARCH, json!({"query": "rust", "mode": "live"}))
        .await;
    assert_eq!(found["results"], json!([]));
    assert_eq!(
        found["notices"],
        json!([furrowly_core::engine::NO_PROVIDER_NOTICE])
    );
    assert!(env.live.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn settings_update_validation_is_invalid_params() {
    let mut env = Env::new().await;
    let e = env
        .err(method::SETTINGS_UPDATE, json!({"storage_budget_bytes": 1}))
        .await;
    assert_eq!(e.code, code::INVALID_PARAMS);
    assert!(e.message.contains("storage budget"), "{}", e.message);

    let e = env
        .err(
            method::SETTINGS_UPDATE,
            json!({"providers": [{"type": "searxng", "base_url": "ftp://x"}]}),
        )
        .await;
    assert_eq!(e.code, code::INVALID_PARAMS);
    assert!(!e.message.contains("ftp://x"), "{}", e.message);

    let e = env
        .err(
            method::SETTINGS_UPDATE,
            json!({"providers": [{"type": "nope"}]}),
        )
        .await;
    assert_eq!(e.code, code::INVALID_PARAMS);
}

#[tokio::test]
async fn settings_update_tells_the_core_when_http_is_toggled() {
    let mut env = Env::new().await;
    env.http_enabled.mark_unchanged();
    env.ok(method::SETTINGS_UPDATE, json!({"record_history": false}))
        .await;
    assert!(!env.http_enabled.has_changed().unwrap(), "no HTTP change");
    env.ok(method::SETTINGS_UPDATE, json!({"http_enabled": false}))
        .await;
    assert!(env.http_enabled.has_changed().unwrap());
    assert!(!*env.http_enabled.borrow_and_update());
}

#[tokio::test]
async fn index_clear_domain_removes_only_that_domain() {
    let mut env = Env::new().await;
    let other = MockServer::start().await;
    let a = env.serve_page("/a", ARTICLE).await;
    let b = serve_on(&other, "/b", ARTICLE).await;
    env.ok(method::INDEX_ADD, json!({"url": a})).await;
    env.ok(method::INDEX_ADD, json!({"url": b})).await;

    let domains = env.ok(method::INDEX_DOMAINS, json!({})).await;
    let hosts: Vec<String> = domains
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["domain"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(hosts.len(), 2, "{hosts:?}");
    let first = Url::parse(&a).unwrap();
    let mine = format!("{}:{}", first.host_str().unwrap(), first.port().unwrap());
    assert!(hosts.contains(&mine), "{hosts:?} {mine}");

    let cleared = env
        .ok(
            method::INDEX_CLEAR,
            json!({"scope": "domain", "domain": mine}),
        )
        .await;
    assert_eq!(cleared["removed_documents"], 1);
    let left = env.ok(method::INDEX_DOMAINS, json!({})).await;
    assert_eq!(left.as_array().unwrap().len(), 1);
    assert_ne!(left[0]["domain"], json!(mine));

    let cleared = env.ok(method::INDEX_CLEAR, json!({"scope": "all"})).await;
    assert_eq!(cleared["removed_documents"], 1);
    let status = env.ok(method::INDEX_STATUS, json!({})).await;
    assert_eq!(status["documents"], 0);

    let e = env
        .err(
            method::INDEX_CLEAR,
            json!({"scope": "domain", "domain": "a b/c"}),
        )
        .await;
    assert_eq!(e.code, code::INVALID_PARAMS);
}

#[tokio::test]
async fn feedback_set_changes_order() {
    let mut env = Env::new().await;
    env.serve_live().await;
    let query = json!({"query": "rust programming", "mode": "live", "record_history": false});
    let before = urls(&env.ok(method::SEARCH, query.clone()).await);
    assert!(before.len() > 2, "{before:?}");
    let last = before.last().unwrap().clone();

    env.ok(
        method::FEEDBACK_SET,
        json!({"query": "rust programming", "url": last, "vote": "up"}),
    )
    .await;
    let after = env.ok(method::SEARCH, query.clone()).await;
    assert_eq!(urls(&after)[0], last);
    assert_eq!(after["results"][0]["vote"], "up");

    // null clears the vote, reset clears everything.
    env.ok(
        method::FEEDBACK_SET,
        json!({"query": "rust programming", "url": last, "vote": null}),
    )
    .await;
    assert_eq!(urls(&env.ok(method::SEARCH, query.clone()).await), before);
    env.ok(
        method::FEEDBACK_SET,
        json!({"query": "rust programming", "url": last, "vote": "down"}),
    )
    .await;
    env.ok(method::FEEDBACK_RESET, json!({})).await;
    assert_eq!(urls(&env.ok(method::SEARCH, query).await), before);
}

#[tokio::test]
async fn http_token_matches_provider_and_rotates() {
    let mut env = Env::new().await;
    let first = env.ok(method::HTTP_TOKEN, json!({})).await;
    assert_eq!(first["token"], env.token.get());
    assert_eq!(first["token"], "initial-token");

    let rotated = env.ok(method::HTTP_ROTATE_TOKEN, json!({})).await;
    assert_ne!(rotated["token"], first["token"]);
    assert_eq!(rotated["token"], env.token.get());
    let again = env.ok(method::HTTP_TOKEN, json!({})).await;
    assert_eq!(again, rotated);
}

#[tokio::test]
async fn resources_reports_http_status() {
    let mut env = Env::new().await;
    {
        let mut status = env.status.write().unwrap();
        status.listening = false;
        status.error = Some("port in use".into());
    }
    let res = env.ok(method::RESOURCES_GET, json!({})).await;
    assert_eq!(res["http"]["error"], "port in use");
    assert_eq!(res["http"]["listening"], false);
    assert_eq!(res["http"]["port"], 47615);
    assert_eq!(res["storage_budget_bytes"], 500_000_000);
    assert_eq!(res["documents"], 0);
    assert!(res["core_rss_bytes"].as_u64().unwrap() > 0);
    assert_eq!(res["core_rss_bytes"].as_u64().unwrap() % 1_048_576, 0);
    assert_eq!(res["active_workers"], 0);
    assert_eq!(res["crawl_queue_len"], 0);
}

#[tokio::test]
async fn pins_add_list_remove() {
    let mut env = Env::new().await;
    let url = env.serve_page("/pin", ARTICLE).await;
    // Pinning an unindexed page indexes it first.
    env.ok(method::PINS_ADD, json!({"url": url})).await;
    let pins = env.ok(method::PINS_LIST, json!({})).await;
    assert_eq!(pins.as_array().unwrap().len(), 1);
    assert_eq!(pins[0]["title"], "Rust ownership guide");
    assert_eq!(pins[0]["url"], url);

    // A pinned page survives clearing everything.
    env.ok(method::INDEX_CLEAR, json!({"scope": "all"})).await;
    assert_eq!(
        env.ok(method::INDEX_STATUS, json!({})).await["documents"],
        1
    );

    env.ok(method::PINS_REMOVE, json!({"url": url})).await;
    assert_eq!(env.ok(method::PINS_LIST, json!({})).await, json!([]));
    // Unpinning something unknown is not an error.
    env.ok(
        method::PINS_REMOVE,
        json!({"url": "https://nowhere.example/x"}),
    )
    .await;
}

#[tokio::test]
async fn absent_capability_is_unavailable() {
    let mut env = Env::start(|_| {}, Some(vec!["pins"])).await;
    assert_eq!(env.hello["capabilities"], json!(["pins"]));
    for m in [method::CRAWL_QUEUE] {
        let e = env.err(m, json!({})).await;
        assert_eq!(e.code, code::UNAVAILABLE, "{m}");
    }
    env.ok(method::PINS_LIST, json!({})).await;
    // The live resource figures drop out; the rest stays.
    let res = env.ok(method::RESOURCES_GET, json!({})).await;
    for key in [
        "core_rss_bytes",
        "core_cpu_percent",
        "active_workers",
        "crawl_queue_len",
    ] {
        assert!(res.get(key).is_none(), "{key}");
    }
    assert_eq!(res["storage_budget_bytes"], 500_000_000);

    let mut none = Env::start(|_| {}, Some(vec![])).await;
    for m in [method::PINS_LIST, method::PINS_ADD, method::PINS_REMOVE] {
        let e = none.err(m, json!({"url": "https://a.example/"})).await;
        assert_eq!(e.code, code::UNAVAILABLE, "{m}");
    }
}

/// Collects every key of `fixture` that `live` lacks. Arrays compare their first element.
fn missing(fixture: &Value, live: &Value, at: &str, out: &mut Vec<String>) {
    match (fixture, live) {
        (Value::Object(f), Value::Object(l)) => {
            for (key, want) in f {
                match l.get(key) {
                    Some(got) => missing(want, got, &format!("{at}.{key}"), out),
                    None => out.push(format!("{at}.{key}")),
                }
            }
        }
        (Value::Array(f), Value::Array(l)) => {
            // An array of plain values has no keys to compare.
            if let Some(want) = f.first().filter(|v| v.is_object() || v.is_array()) {
                match l.first() {
                    Some(got) => missing(want, got, &format!("{at}[0]"), out),
                    None => out.push(format!("{at}[0]")),
                }
            }
        }
        (Value::Object(_) | Value::Array(_), _) => out.push(format!("{at}: wrong type")),
        _ => {}
    }
}

#[tokio::test]
async fn responses_match_fixture_shapes() {
    let mut env = Env::new().await;
    env.serve_live().await;
    let page = env.serve_page("/article", ARTICLE).await;
    // An approved domain also queues its home page, which fills crawl.queue and
    // settings.crawl_allowlist.
    env.engine
        .index_domain("127.0.0.1", None, None)
        .await
        .unwrap();

    let mut gaps = Vec::new();
    let mut seen = Vec::new();
    // (method, params override); a missing override uses the fixture request's params.
    let plan: Vec<(&str, Option<Value>)> = vec![
        (method::SEARCH, None),
        (method::INDEX_ADD, Some(json!({"url": page}))),
        (
            method::PAGE_GET,
            Some(json!({"url": page, "format": "html"})),
        ),
        (method::INDEX_STATUS, None),
        (method::INDEX_DOMAINS, None),
        (method::FEEDBACK_SET, None),
        (method::HISTORY_LIST, None),
        (method::PINS_ADD, Some(json!({"url": page}))),
        (method::PINS_LIST, None),
        (method::CRAWL_QUEUE, None),
        (method::RESOURCES_GET, None),
        (
            method::SETTINGS_UPDATE,
            Some(json!({"providers": [
                {"type": "searxng", "base_url": "https://searx.example"},
                {"type": "brave", "api_key": "k"},
                {"type": "tavily", "api_key": "k"}
            ]})),
        ),
        (method::SETTINGS_GET, None),
        (method::HTTP_TOKEN, None),
        (method::HTTP_ROTATE_TOKEN, None),
        (method::PINS_REMOVE, Some(json!({"url": page}))),
        (method::FEEDBACK_RESET, None),
        (method::HISTORY_CLEAR, None),
        (method::INDEX_CLEAR, None),
    ];
    for (name, over) in plan {
        let request = fixture(&format!("{name}.request.json"));
        let params = over.unwrap_or_else(|| request["params"].clone());
        let live = env.ok(name, params).await;
        let want = fixture(&format!("{name}.response.json"));
        missing(&want["result"], &live, name, &mut gaps);
        seen.push(name);
    }
    // hello is answered by the session itself.
    let want = fixture("hello.response.json");
    missing(&want["result"], &env.hello, "hello", &mut gaps);
    seen.push(method::HELLO);

    assert!(
        gaps.is_empty(),
        "live responses lack fixture keys: {gaps:?}"
    );
    // Every method has been exercised.
    for name in method::ALL {
        assert!(seen.contains(name), "{name} is not covered");
    }
}
