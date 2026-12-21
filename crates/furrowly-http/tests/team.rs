//! The opt-in team listener: TLS, team keys, scopes, rate limits and the audit log, over real
//! sockets (a reqwest client trusting the fixture certificate for `team.test`).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use furrowly_core::browser::proxy::EgressPolicy;
use furrowly_core::config::{Config, ProviderConfig, TeamConfig};
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::team::{AuditEntry, Scope};
use furrowly_core::urlnorm::Url;
use furrowly_http::team::serve_team_on;
use furrowly_http::{ApiState, HttpError, RequestHook, router};
use furrowly_testkit::searxng_response;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const TOK: &str = "tok_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmn";
const CERT: &[u8] = include_bytes!("fixtures/team-cert.pem");
const KEY: &[u8] = include_bytes!("fixtures/team-key.pem");
const LOCAL_PORT: u16 = 47615;
/// Well-formed but unknown: exercises the full verify path.
const WRONG_KEY: &str = "fwk_abcdefgh_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";

const PAGE: &str = "<html><head><title>Alpha</title></head><body><article><h1>Alpha</h1>\
<p>Alpha body explains the rust programming language in enough detail for extraction to \
keep this paragraph as the main content of the page. Ownership means every value has one \
owner, and the borrow checker verifies the rules at compile time. A second sentence makes \
the paragraph long enough to survive the readability pass.</p></article></body></html>";

struct Team {
    base: String,
    addr: SocketAddr,
    client: reqwest::Client,
    st: ApiState,
    site: MockServer,
    shutdown: CancellationToken,
    task: JoinHandle<Result<(), HttpError>>,
    _live: MockServer,
    _llm: MockServer,
    _dir: TempDir,
}

async fn site() -> MockServer {
    let site = MockServer::start().await;
    for p in ["/a", "/b", "/c"] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(PAGE.as_bytes(), "text/html; charset=utf-8"),
            )
            .mount(&site)
            .await;
    }
    site
}

/// An engine reaching `site` (pages), a SearXNG mock pointing at it and an LLM mock.
async fn state(dir: &TempDir, site: &MockServer) -> (ApiState, MockServer, MockServer) {
    state_with(dir, site, |_| {}).await
}

async fn state_with(
    dir: &TempDir,
    site: &MockServer,
    tweak: impl FnOnce(&mut Config),
) -> (ApiState, MockServer, MockServer) {
    let live = MockServer::start().await;
    let links: Vec<(String, String, String)> = ["/a", "/b", "/c"]
        .iter()
        .map(|p| {
            (
                format!("{}{p}", site.uri()),
                "Alpha".to_owned(),
                "Alpha snippet about rust".to_owned(),
            )
        })
        .collect();
    Mock::given(method("GET"))
        .respond_with(searxng_response(&links))
        .mount(&live)
        .await;
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"content": json!({"answer": "Rust is a language [S1]."}).to_string()}}]
        })))
        .mount(&llm)
        .await;
    let mut config = Config {
        data_dir: dir.path().join("data"),
        providers: vec![ProviderConfig::Searxng {
            base_url: live.uri(),
        }],
        ..Config::default()
    };
    config.llm.base_url = Some(Url::parse(&format!("{}/v1", llm.uri())).unwrap());
    // The operator's local webhook origin (the ownership tests check a key cannot use it).
    config.api.webhook_allow_local = vec![site.uri()];
    tweak(&mut config);
    let engine = Engine::open_with_options(
        config,
        EngineOptions {
            limits: FetchLimits {
                allow_private: true,
                timeout: Duration::from_secs(5),
                ..FetchLimits::default()
            },
            egress_policy: EgressPolicy {
                allow: vec![*site.address(), *llm.address()],
                ..EgressPolicy::default()
            },
            ..EngineOptions::default()
        },
    )
    .await
    .unwrap();
    let st = ApiState {
        engine: Arc::new(engine),
        token: Arc::new(RwLock::new(TOK.to_owned())),
        port: LOCAL_PORT,
        jobs_notify: Arc::new(tokio::sync::Notify::new()),
        hook: None,
        last_search: Default::default(),
    };
    (st, live, llm)
}

/// The fixture pair copied into `dir`, the key at mode 0600 (git does not keep modes).
fn fixtures(dir: &TempDir) -> (PathBuf, PathBuf) {
    let (cert, key) = (dir.path().join("cert.pem"), dir.path().join("key.pem"));
    std::fs::write(&cert, CERT).unwrap();
    std::fs::write(&key, KEY).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    (cert, key)
}

fn client(addr: SocketAddr) -> reqwest::Client {
    reqwest::Client::builder()
        .tls_certs_only([reqwest::Certificate::from_pem(CERT).unwrap()])
        .resolve("team.test", addr)
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap()
}

async fn team() -> Team {
    team_with(|_| {}).await
}

async fn team_with(tweak: impl FnOnce(&mut Config)) -> Team {
    let site = site().await;
    let dir = TempDir::new().unwrap();
    let (st, live, llm) = state_with(&dir, &site, tweak).await;
    let (cert, key) = fixtures(&dir);
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let cfg = TeamConfig {
        bind: Some(addr),
        tls_cert: Some(cert),
        tls_key: Some(key),
        public_hosts: vec!["team.test".to_owned()],
    };
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(serve_team_on(st.clone(), cfg, listener, shutdown.clone()));
    Team {
        base: format!("https://team.test:{}", addr.port()),
        addr,
        client: client(addr),
        st,
        site,
        shutdown,
        task,
        _live: live,
        _llm: llm,
        _dir: dir,
    }
}

impl Team {
    fn url(&self, p: &str) -> String {
        format!("{}{p}", self.base)
    }

    fn page(&self, p: &str) -> String {
        format!("{}{p}", self.site.uri())
    }

    async fn key(&self, scope: Scope) -> String {
        self.key_with(scope, None).await
    }

    async fn key_with(&self, scope: Scope, rate: Option<u32>) -> String {
        self.st
            .engine
            .create_api_key("test".to_owned(), scope, rate, None)
            .await
            .unwrap()
            .key
    }

    async fn post(&self, key: &str, p: &str, body: Value) -> reqwest::Response {
        self.client
            .post(self.url(p))
            .bearer_auth(key)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap()
    }

    async fn get(&self, key: &str, p: &str) -> reqwest::Response {
        self.client
            .get(self.url(p))
            .bearer_auth(key)
            .send()
            .await
            .unwrap()
    }

    async fn tool(&self, key: &str, name: &str, args: Value) -> reqwest::Response {
        self.post(key, &format!("/api/v1/tools/{name}"), args).await
    }

    async fn docs(&self) -> u64 {
        self.st.engine.status().await.unwrap().documents
    }

    async fn audit(&self) -> Vec<AuditEntry> {
        self.st.engine.audit_since(0, 1000).await.unwrap()
    }
}

fn retry_after(r: &reqwest::Response) -> u64 {
    r.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap()
}

#[tokio::test]
async fn search_key_can_search_over_tls() {
    let t = team().await;
    let key = t.key(Scope::Search).await;
    let r = t
        .tool(
            &key,
            "web_search",
            json!({"query": "rust", "mode": "local"}),
        )
        .await;
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["x-furrowly-content"], "untrusted");
    assert_eq!(r.headers()["content-security-policy"], furrowly_http::CSP);
    let body: Value = serde_json::from_str(&r.text().await.unwrap()).unwrap();
    assert!(body["content"].is_array(), "{body}");
    // Tavily with the key in the body, the way older tavily-python sends it.
    let r = t
        .client
        .post(t.url("/search"))
        .header("content-type", "application/json")
        .body(json!({"api_key": key, "query": "rust", "max_results": 0}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let ping = t.client.get(t.url("/api/v1/ping")).send().await.unwrap();
    assert_eq!(ping.status(), 200, "ping is open");
}

#[tokio::test]
async fn plaintext_to_tls_port_fails() {
    let t = team().await;
    let plain = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .unwrap();
    let r = plain
        .get(format!("http://127.0.0.1:{}/api/v1/ping", t.addr.port()))
        .send()
        .await;
    assert!(r.is_err(), "{r:?}");
}

#[tokio::test]
async fn admin_routes_absent_on_team_listener() {
    let t = team().await;
    let admin = t.key(Scope::Admin).await;
    for p in ["/api/v1/admin/audit", "/api/v1/admin/keys"] {
        assert_eq!(t.get(&admin, p).await.status(), 404, "{p}");
    }
    let id = &admin[4..12];
    let r = t
        .post(
            &admin,
            &format!("/api/v1/admin/keys/{id}/revoke"),
            json!({}),
        )
        .await;
    assert_eq!(r.status(), 404);
    let rows = t.audit().await;
    assert!(rows.iter().all(|r| r.status == 404), "{rows:?}");
    assert_eq!(
        rows.len(),
        1,
        "a key's 404s are audited once per 10 s: {rows:?}"
    );
    assert!(
        rows.iter()
            .all(|r| !r.route.contains("admin") && r.key_id.as_deref() == Some(id)),
        "{rows:?}"
    );
}

#[tokio::test]
async fn admin_routes_on_loopback_need_local_token() {
    let t = team().await;
    let admin = t.key(Scope::Admin).await;
    let id = admin[4..12].to_owned();
    let app = router(t.st.clone());
    let send = |auth: String, method: &str, p: &str| {
        Request::builder()
            .method(method)
            .uri(p)
            .header("host", format!("127.0.0.1:{LOCAL_PORT}"))
            .header("authorization", auth)
            .body(Body::empty())
            .unwrap()
    };
    for p in ["/api/v1/admin/keys", "/api/v1/admin/audit"] {
        let r = app
            .clone()
            .oneshot(send(format!("Bearer {admin}"), "GET", p))
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{p}");
    }
    let r = app
        .clone()
        .oneshot(send(format!("Bearer {TOK}"), "GET", "/api/v1/admin/keys"))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let keys: Value =
        serde_json::from_slice(&to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(keys[0]["id"], id.as_str());
    assert_eq!(keys[0]["scope"], "admin");
    assert!(!keys.to_string().contains(&admin[13..]), "no secret");

    // A remote failure, then the audit through the local token.
    assert_eq!(t.get(WRONG_KEY, "/api/v1/tools").await.status(), 401);
    let r = app
        .clone()
        .oneshot(send(
            format!("Bearer {TOK}"),
            "GET",
            "/api/v1/admin/audit?since=0&limit=10",
        ))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    let rows: Value =
        serde_json::from_slice(&to_bytes(r.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(rows[0]["status"], 401);
    assert_eq!(rows[0]["route"], "/api/v1/tools");
    let bad = app
        .clone()
        .oneshot(send(
            format!("Bearer {TOK}"),
            "GET",
            "/api/v1/admin/audit?limit=5000",
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::BAD_REQUEST);

    let revoke = format!("/api/v1/admin/keys/{id}/revoke");
    let r = app
        .clone()
        .oneshot(send(format!("Bearer {TOK}"), "POST", &revoke))
        .await
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(
        t.get(&admin, "/api/v1/tools").await.status(),
        401,
        "revoked"
    );
    let again = app
        .clone()
        .oneshot(send(format!("Bearer {TOK}"), "POST", &revoke))
        .await
        .unwrap();
    assert_eq!(again.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn local_token_refused_on_team_listener() {
    let t = team().await;
    let r = t.get(TOK, "/api/v1/tools").await;
    assert_eq!(r.status(), 401);
    let body = r.text().await.unwrap();
    let wrong = t
        .get(WRONG_KEY, "/api/v1/tools")
        .await
        .text()
        .await
        .unwrap();
    assert_eq!(body, wrong, "the same answer as any bad key");
    // Tavily body key too.
    let r = t
        .client
        .post(t.url("/search"))
        .header("content-type", "application/json")
        .body(json!({"api_key": TOK, "query": "rust"}).to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let rows = t.audit().await;
    assert_eq!(rows.len(), 3, "{rows:?}");
    assert!(
        rows.iter()
            .all(|r| r.status == 401 && r.key_id.is_none() && r.peer.is_loopback())
    );
    // Only the audit row tells the local token from another bad key.
    assert_eq!(rows[0].route, "/api/v1/tools (local API token)");
    assert_eq!(rows[1].route, "/api/v1/tools");
    assert_eq!(rows[2].route, "/search (local API token)");
    assert_eq!(rows[0].method, "GET");
}

#[tokio::test]
async fn browser_tools_refused_on_team_listener() {
    let t = team().await;
    let admin = t.key(Scope::Admin).await;
    for tool in ["browser_open", "browser_snapshot", "browser_close"] {
        let r = t
            .tool(&admin, tool, json!({"url": "https://example.com/"}))
            .await;
        assert_eq!(r.status(), 404, "{tool}");
    }
    let list: Value =
        serde_json::from_str(&t.get(&admin, "/api/v1/tools").await.text().await.unwrap()).unwrap();
    let names: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"index_url"), "{names:?}");
    assert!(
        !names.iter().any(|n| n.starts_with("browser_")),
        "{names:?}"
    );
    let rows = t.audit().await;
    assert_eq!(rows[0].tool.as_deref(), Some("browser_open"));
    assert_eq!(rows[0].status, 404);
}

#[tokio::test]
async fn tools_list_filtered_by_scope() {
    let t = team().await;
    let key = t.key(Scope::Search).await;
    let list: Value =
        serde_json::from_str(&t.get(&key, "/api/v1/tools").await.text().await.unwrap()).unwrap();
    let names: Vec<&str> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"web_search") && names.contains(&"fetch_page"));
    for hidden in ["index_url", "index_docs", "browser_open"] {
        assert!(!names.contains(&hidden), "{hidden} listed: {names:?}");
    }
}

#[tokio::test]
async fn pages_and_visit_not_mounted() {
    let t = team().await;
    let admin = t.key(Scope::Admin).await;
    for (m, p) in [
        ("GET", "/"),
        ("GET", "/search?q=x"),
        ("GET", "/read?url=https://example.com/"),
        ("GET", "/opensearch.xml"),
        ("GET", "/static/style.css"),
        ("POST", "/api/v1/visit"),
        ("POST", "/api/v1/index"),
        ("POST", "/read"),
        ("POST", "/feedback"),
    ] {
        let r = t
            .client
            .request(m.parse().unwrap(), t.url(p))
            .bearer_auth(&admin)
            .body("{}")
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 404, "{m} {p}");
    }
}

#[tokio::test]
async fn search_key_cannot_index() {
    let t = team().await;
    let key = t.key(Scope::Search).await;
    let r = t
        .tool(&key, "index_url", json!({"url": t.page("/a")}))
        .await;
    assert_eq!(r.status(), 403);
    for (p, body) in [
        ("/v2/crawl", json!({"url": t.page("/a")})),
        ("/v1/crawl", json!({"url": t.page("/a")})),
        ("/v2/batch/scrape", json!({"urls": [t.page("/a")]})),
        ("/v2/extract", json!({"urls": [t.page("/a")]})),
    ] {
        assert_eq!(t.post(&key, p, body).await.status(), 403, "{p}");
    }
    // A fresh key: the five calls above used up the index bucket's burst.
    let other = t.key(Scope::Search).await;
    let status = t
        .get(&other, "/v2/crawl/00000000-0000-0000-0000-000000000000")
        .await;
    assert_eq!(status.status(), 403);
    assert_eq!(t.docs().await, 0);
    let rows = t.audit().await;
    let first = &rows[0];
    assert_eq!(first.tool.as_deref(), Some("index_url"));
    assert_eq!(first.status, 403);
    assert_eq!(first.route, "/api/v1/tools/{name}");
    assert_eq!(first.target_host.as_deref(), Some("127.0.0.1"));
    assert_eq!(rows.len(), 6, "{rows:?}");
    assert!(rows.iter().any(|r| r.route == "/v2/crawl/{id}"));
}

#[tokio::test]
async fn index_key_indexes_and_is_audited() {
    let t = team().await;
    let key = t.key(Scope::Index).await;
    let r = t
        .tool(&key, "index_url", json!({"url": t.page("/a")}))
        .await;
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    assert_eq!(t.docs().await, 1);
    let r = t
        .post(&key, "/v2/crawl", json!({"url": t.page("/b"), "limit": 1}))
        .await;
    assert_eq!(r.status(), 200, "{}", r.text().await.unwrap());
    let rows = t.audit().await;
    assert_eq!(rows.len(), 2, "{rows:?}");
    assert_eq!(rows[0].status, 200);
    assert_eq!(rows[0].tool.as_deref(), Some("index_url"));
    assert_eq!(rows[1].route, "/v2/crawl");
    assert_eq!(rows[1].target_host.as_deref(), Some("127.0.0.1"));
    assert!(
        rows.iter()
            .all(|r| r.key_id.as_deref() == Some(&key[4..12]))
    );
    // A search-scope call that succeeds is not audited.
    let r = t
        .tool(&key, "search_local_index", json!({"query": "rust"}))
        .await;
    assert_eq!(r.status(), 200);
    assert_eq!(t.audit().await.len(), 2);
}

#[tokio::test]
async fn search_key_scrape_does_not_store() {
    let t = team().await;
    let key = t.key(Scope::Search).await;
    for (p, body) in [
        ("/v2/scrape", json!({"url": t.page("/a")})),
        ("/v1/scrape", json!({"url": t.page("/b")})),
        (
            "/v2/scrape",
            json!({"url": t.page("/c"), "formats": [{"type": "json", "prompt": "title"}]}),
        ),
    ] {
        let r = t.post(&key, p, body).await;
        assert!(
            r.status() == 200 || r.status() == 400,
            "{p}: {}",
            r.status()
        );
    }
    let r = t
        .post(&key, "/extract", json!({"urls": [t.page("/a")]}))
        .await;
    assert_eq!(r.status(), 200);
    let r = t
        .post(
            &key,
            "/search",
            json!({"query": "rust", "include_raw_content": true}),
        )
        .await;
    assert_eq!(r.status(), 200);
    for tool in ["fetch_page", "extract"] {
        let r = t
            .tool(&key, tool, json!({"url": t.page("/a"), "index": true}))
            .await;
        assert!(r.status() == 200 || r.status() == 400, "{tool}");
    }
    assert_eq!(t.docs().await, 0, "a search key never stores pages");
    // Control: an index key's scrape does store.
    let index = t.key(Scope::Index).await;
    let r = t
        .post(&index, "/v2/scrape", json!({"url": t.page("/a")}))
        .await;
    assert_eq!(r.status(), 200);
    assert_eq!(t.docs().await, 1);
}

#[tokio::test]
async fn search_key_advanced_answer_does_not_store() {
    let t = team().await;
    let key = t.key(Scope::Search).await;
    let r = t
        .post(
            &key,
            "/search",
            json!({"query": "rust", "include_answer": "advanced", "include_raw_content": "text"}),
        )
        .await;
    assert_eq!(r.status(), 200);
    assert_eq!(t.docs().await, 0);
    // An advanced answer costs the index bucket (burst 5, 20/min), not the search one.
    let fresh = t.key(Scope::Search).await;
    let body = json!({"query": "rust", "include_answer": "advanced", "max_results": 0});
    for _ in 0..5 {
        assert_eq!(t.post(&fresh, "/search", body.clone()).await.status(), 200);
    }
    let r = t.post(&fresh, "/search", body).await;
    assert_eq!(r.status(), 429);
    assert_eq!(retry_after(&r), 3);
    let basic = json!({"query": "rust", "include_answer": "basic", "max_results": 0});
    assert_eq!(t.post(&fresh, "/search", basic).await.status(), 200);
}

#[tokio::test]
async fn rate_limit_429_with_retry_after() {
    let t = team().await;
    let key = t.key(Scope::Search).await;
    let search = json!({"query": "rust"});
    for i in 0..20 {
        let r = t.tool(&key, "search_local_index", search.clone()).await;
        assert_eq!(r.status(), 200, "request {i}");
    }
    let r = t.tool(&key, "search_local_index", search.clone()).await;
    assert_eq!(r.status(), 429);
    assert_eq!(retry_after(&r), 1, "60/min refills one a second");
    let rows = t.audit().await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0].status, 429);
    // `rate_per_min` overrides the search rate (and caps the burst).
    let slow = t.key_with(Scope::Search, Some(6)).await;
    for _ in 0..6 {
        assert_eq!(
            t.tool(&slow, "search_local_index", search.clone())
                .await
                .status(),
            200
        );
    }
    let r = t.tool(&slow, "search_local_index", search).await;
    assert_eq!(r.status(), 429);
    assert_eq!(retry_after(&r), 10);
    // Index bucket (job starts and cancels): burst 5, 20/min.
    let index = t.key(Scope::Index).await;
    let job = t.url("/v2/crawl/00000000-0000-0000-0000-000000000000");
    let cancel = || t.client.delete(&job).bearer_auth(&index).send();
    for _ in 0..5 {
        assert_eq!(cancel().await.unwrap().status(), 404);
    }
    let r = cancel().await.unwrap();
    assert_eq!(r.status(), 429);
    assert_eq!(retry_after(&r), 3);
}

/// Polling a job needs index scope but costs search tokens and writes no audit rows.
#[tokio::test]
async fn job_polls_use_the_search_bucket_and_are_not_audited() {
    let t = team().await;
    let key = t.key(Scope::Index).await;
    let started: Value = serde_json::from_str(
        &t.post(&key, "/v2/crawl", json!({"url": t.page("/a"), "limit": 1}))
            .await
            .text()
            .await
            .unwrap(),
    )
    .unwrap();
    let id = started["id"].as_str().unwrap().to_owned();
    assert_eq!(t.audit().await.len(), 1, "the start is audited");
    for (p, n) in [
        (format!("/v2/crawl/{id}"), 25),
        (format!("/v2/crawl/{id}/errors"), 5),
    ] {
        for i in 0..n {
            let r = t.get(&key, &p).await;
            assert_eq!(r.status(), 200, "{p} poll {i}");
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    }
    let rows = t.audit().await;
    assert_eq!(rows.len(), 1, "{rows:?}");
    // A failed poll is audited.
    let r = t
        .get(&key, "/v2/crawl/00000000-0000-0000-0000-000000000000")
        .await;
    assert_eq!(r.status(), 404);
    assert_eq!(t.audit().await.len(), 2);
}

#[tokio::test]
async fn auth_bruteforce_429() {
    let t = team().await;
    let good = t.key(Scope::Search).await;
    for i in 0..10 {
        let wrong = if i % 2 == 0 { WRONG_KEY } else { "garbage" };
        assert_eq!(t.get(wrong, "/api/v1/tools").await.status(), 401, "{i}");
    }
    // Blocked: bad and malformed keys get 429 ...
    let r = t.get(WRONG_KEY, "/api/v1/tools").await;
    assert_eq!(r.status(), 429);
    assert_eq!(retry_after(&r), 300);
    for bad in ["garbage", TOK, WRONG_KEY] {
        let again = t.get(bad, "/api/v1/tools").await;
        assert_eq!(again.status(), 429, "{bad}");
        assert!((1..=300).contains(&retry_after(&again)));
    }
    let r = t.client.get(t.url("/api/v1/tools")).send().await.unwrap();
    assert_eq!(r.status(), 429, "no key at all");
    // ... but a key that verifies is still served (a reverse proxy is one address).
    assert_eq!(t.get(&good, "/api/v1/tools").await.status(), 200);
    let rows = t.audit().await;
    assert_eq!(
        rows.iter().map(|r| r.status).collect::<Vec<_>>(),
        [vec![401; 10], vec![429]].concat(),
        "one 429 row per block, so a flood cannot fill the log"
    );
}

#[tokio::test]
async fn key_in_query_string_not_accepted() {
    let t = team().await;
    let good = t.key(Scope::Search).await;
    for q in ["api_key", "key", "token", "access_token"] {
        let r = t
            .client
            .get(t.url(&format!("/api/v1/tools?{q}={good}")))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401, "{q}");
    }
    assert!(t.audit().await.iter().all(|r| r.route == "/api/v1/tools"));
}

#[tokio::test]
async fn host_not_in_public_hosts_421() {
    let t = team().await;
    let key = t.key(Scope::Search).await;
    for host in [
        "evil.example",
        "team.test.evil.example",
        "127.0.0.1",
        &format!("127.0.0.1:{}", t.addr.port()),
        &format!("team.test:{}", t.addr.port() + 1),
    ] {
        let r = t
            .client
            .get(t.url("/api/v1/tools"))
            .bearer_auth(&key)
            .header("host", host)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 421, "{host}");
    }
    let ok = t
        .client
        .get(t.url("/api/v1/tools"))
        .bearer_auth(&key)
        .header("host", "TEAM.test")
        .send()
        .await
        .unwrap();
    assert_eq!(ok.status(), 200, "without the port, any case");
    // A web page's Origin is refused; a browser extension's is not.
    let r = t
        .client
        .get(t.url("/api/v1/tools"))
        .bearer_auth(&key)
        .header("origin", "https://evil.example")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 403);
    let r = t
        .client
        .get(t.url("/api/v1/tools"))
        .bearer_auth(&key)
        .header("origin", "chrome-extension://abcdef")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let r = t
        .client
        .request(reqwest::Method::OPTIONS, t.url("/api/v1/tools"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 405);
}

#[tokio::test]
async fn audit_has_no_bodies_or_queries() {
    let t = team().await;
    let search = t.key(Scope::Search).await;
    let index = t.key(Scope::Index).await;
    let secret = "octarine secret phrase";
    let enc = "octarine%20secret%20phrase";
    t.tool(
        &search,
        "web_search",
        json!({"query": secret, "mode": "local"}),
    )
    .await;
    t.tool(
        &search,
        "index_url",
        json!({"url": format!("{}?q={enc}", t.page("/a"))}),
    )
    .await;
    t.post(
        &index,
        "/v2/crawl",
        json!({"url": format!("{}?q={enc}", t.page("/a")), "limit": 1}),
    )
    .await;
    t.client
        .get(t.url(&format!("/api/v1/tools?q={enc}")))
        .header("x-note", secret)
        .send()
        .await
        .unwrap();
    t.post(WRONG_KEY, "/search", json!({"query": secret})).await;
    t.client
        .post(t.url(&format!("/api/v1/tools/{enc}")))
        .bearer_auth(&search)
        .body("{}")
        .send()
        .await
        .unwrap();
    let rows = t.audit().await;
    assert!(rows.len() >= 5, "{rows:?}");
    let text = serde_json::to_string(&rows).unwrap();
    assert!(!text.contains("octarine"), "{text}");
    assert!(
        !text.contains(&search[13..]) && !text.contains(&index[13..]),
        "{text}"
    );
}

#[tokio::test]
async fn tls_1_0_and_1_1_refused() {
    let t = team().await;
    for (version, want_server_hello) in [([3, 1], false), ([3, 2], false), ([3, 3], true)] {
        let mut s = TcpStream::connect(t.addr).await.unwrap();
        s.write_all(&client_hello(version)).await.unwrap();
        let mut buf = [0u8; 5];
        let n = tokio::time::timeout(Duration::from_secs(5), s.read(&mut buf))
            .await
            .unwrap()
            .unwrap_or(0);
        let server_hello = n > 0 && buf[0] == 0x16;
        assert_eq!(
            server_hello,
            want_server_hello,
            "{version:?}: {:?}",
            &buf[..n]
        );
        if !want_server_hello {
            assert!(
                n == 0 || buf[0] == 0x15,
                "an alert or a close: {:?}",
                &buf[..n]
            );
        }
    }
}

/// A TLS ClientHello with `version` as its only offered version (no `supported_versions`
/// extension), ECDHE-ECDSA suites, SNI `team.test` and P-256.
fn client_hello(version: [u8; 2]) -> Vec<u8> {
    let mut body = version.to_vec();
    body.extend_from_slice(&[7; 32]);
    body.push(0);
    // TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256, TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA
    body.extend_from_slice(&[0, 4, 0xc0, 0x2b, 0xc0, 0x09]);
    body.extend_from_slice(&[1, 0]);
    let name = b"team.test";
    let mut ext = vec![0, 0];
    ext.extend_from_slice(&((name.len() + 5) as u16).to_be_bytes());
    ext.extend_from_slice(&((name.len() + 3) as u16).to_be_bytes());
    ext.push(0);
    ext.extend_from_slice(&(name.len() as u16).to_be_bytes());
    ext.extend_from_slice(name);
    ext.extend_from_slice(&[0, 10, 0, 4, 0, 2, 0, 23]); // supported_groups: secp256r1
    ext.extend_from_slice(&[0, 11, 0, 2, 1, 0]); // ec_point_formats: uncompressed
    ext.extend_from_slice(&[0, 13, 0, 4, 0, 2, 4, 3]); // signature_algorithms
    body.extend_from_slice(&(ext.len() as u16).to_be_bytes());
    body.extend(ext);
    let mut hs = vec![1];
    hs.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
    hs.extend(body);
    let mut record = vec![0x16, 3, 1];
    record.extend_from_slice(&(hs.len() as u16).to_be_bytes());
    record.extend(hs);
    record
}

#[tokio::test]
async fn overlong_header_refused() {
    let t = team().await;
    let key = t.key(Scope::Search).await;
    let big = "a".repeat(100_000);
    let r = t
        .client
        .get(t.url("/api/v1/tools"))
        .bearer_auth(&key)
        .header("x-big", big)
        .send()
        .await;
    if let Ok(r) = r {
        assert_eq!(r.status(), 431);
    }
    let mut many = t.client.get(t.url("/api/v1/tools")).bearer_auth(&key);
    for i in 0..150 {
        many = many.header(format!("x-h{i}"), "v");
    }
    if let Ok(r) = many.send().await {
        assert_eq!(r.status(), 431);
    }
    assert_eq!(
        t.get(&key, "/api/v1/tools").await.status(),
        200,
        "still serving"
    );
}

#[tokio::test]
async fn stalled_handshake_dropped_within_timeout() {
    let t = team().await;
    let mut stalled = TcpStream::connect(t.addr).await.unwrap();
    // A record header that promises a ClientHello which never comes.
    stalled.write_all(&[0x16, 3, 1, 0, 200, 1]).await.unwrap();
    let started = Instant::now();
    let mut buf = [0u8; 16];
    let closed = tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            match stalled.read(&mut buf).await {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "the server kept a stalled handshake open");
    let took = started.elapsed();
    assert!(
        took >= Duration::from_secs(8) && took <= Duration::from_secs(15),
        "{took:?}"
    );
}

/// A TCP connection to `to` from `from` (any port).
async fn connect_from(from: Ipv4Addr, to: SocketAddr) -> std::io::Result<TcpStream> {
    let socket = tokio::net::TcpSocket::new_v4()?;
    socket.bind(SocketAddr::from((from, 0)))?;
    socket.connect(to).await
}

/// 256 connections from 8 peers (32 each) take every slot; the 257th waits for one.
/// Needs 127.0.0.2-10 as source addresses (Linux has them; macOS skips).
#[tokio::test]
async fn connection_257_is_handled() {
    let t = team().await;
    let key = t.key(Scope::Search).await;
    let mut held = Vec::new();
    for peer in 2..10u8 {
        for _ in 0..32 {
            match connect_from(Ipv4Addr::new(127, 0, 0, peer), t.addr).await {
                Ok(s) => held.push(s),
                Err(e) => {
                    eprintln!("skipped: cannot open 256 sockets from 127.0.0.x here ({e})");
                    return;
                }
            }
        }
    }
    // Let the server accept all of them, so every connection slot is taken.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let started = Instant::now();
    let other = reqwest::Client::builder()
        .tls_certs_only([reqwest::Certificate::from_pem(CERT).unwrap()])
        .resolve("team.test", t.addr)
        .local_address(IpAddr::V4(Ipv4Addr::new(127, 0, 0, 10)))
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    let r = other
        .get(t.url("/api/v1/tools"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let took = started.elapsed();
    assert!(
        took >= Duration::from_secs(5),
        "served before a slot freed: {took:?}"
    );
    drop(held);
}

#[tokio::test]
async fn ipv6_peer_in_the_failure_window() {
    let Ok(listener) = TcpListener::bind((Ipv6Addr::LOCALHOST, 0)).await else {
        eprintln!("skipped: no IPv6 loopback");
        return;
    };
    let site = site().await;
    let dir = TempDir::new().unwrap();
    let (st, _live, _llm) = state(&dir, &site).await;
    let addr = listener.local_addr().unwrap();
    // Loopback without a certificate: plaintext, Host checked against the loopback names.
    let cfg = TeamConfig {
        bind: Some(addr),
        ..TeamConfig::default()
    };
    let shutdown = CancellationToken::new();
    let _server = tokio::spawn(serve_team_on(st.clone(), cfg, listener, shutdown.clone()));
    let good = st
        .engine
        .create_api_key("v6".to_owned(), Scope::Search, None, None)
        .await
        .unwrap()
        .key;
    let c = reqwest::Client::new();
    let url = format!("http://[::1]:{}/api/v1/tools", addr.port());
    assert_eq!(
        c.get(&url)
            .bearer_auth(&good)
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    for _ in 0..10 {
        let r = c.get(&url).bearer_auth(WRONG_KEY).send().await.unwrap();
        assert_eq!(r.status(), 401);
    }
    let r = c.get(&url).bearer_auth(WRONG_KEY).send().await.unwrap();
    assert_eq!(r.status(), 429);
    assert_eq!(retry_after(&r), 300);
    let r = c.get(&url).bearer_auth(&good).send().await.unwrap();
    assert_eq!(
        r.status(),
        200,
        "a verified key is never throttled by the window"
    );
    let rows = st.engine.audit_since(0, 100).await.unwrap();
    assert!(
        rows.iter().all(|r| r.peer == Ipv6Addr::LOCALHOST),
        "{rows:?}"
    );
    shutdown.cancel();
}

#[tokio::test]
async fn shutdown_stops_the_listener() {
    let t = team().await;
    assert_eq!(
        t.client
            .get(t.url("/api/v1/ping"))
            .send()
            .await
            .unwrap()
            .status(),
        200
    );
    t.shutdown.cancel();
    let Team { task, .. } = t;
    let done = tokio::time::timeout(Duration::from_secs(15), task).await;
    assert!(matches!(done, Ok(Ok(Ok(())))), "{done:?}");
}

struct Count(AtomicUsize);

impl RequestHook for Count {
    fn started(&self) {
        self.0.fetch_add(1, Ordering::SeqCst);
    }

    fn finished(&self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// `furrowly serve` stays up while the team listener runs: it holds the request hook.
#[tokio::test]
async fn team_listener_keeps_the_core_busy_while_it_runs() {
    let site = site().await;
    let dir = TempDir::new().unwrap();
    let (mut st, _live, _llm) = state(&dir, &site).await;
    let count = Arc::new(Count(AtomicUsize::new(0)));
    st.hook = Some(count.clone());
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let cfg = TeamConfig {
        bind: Some(listener.local_addr().unwrap()),
        ..TeamConfig::default()
    };
    let shutdown = CancellationToken::new();
    let server = tokio::spawn(serve_team_on(st, cfg, listener, shutdown.clone()));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(count.0.load(Ordering::SeqCst), 1);
    shutdown.cancel();
    server.await.unwrap().unwrap();
    assert_eq!(count.0.load(Ordering::SeqCst), 0);
}

/// One peer gets at most 32 open connections; the 33rd is closed at once.
#[tokio::test]
async fn per_peer_connection_cap() {
    let t = team().await;
    let key = t.key(Scope::Search).await;
    let mut held = Vec::new();
    for _ in 0..32 {
        held.push(TcpStream::connect(t.addr).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut extra = TcpStream::connect(t.addr).await.unwrap();
    let mut buf = [0u8; 1];
    let closed = tokio::time::timeout(Duration::from_secs(3), extra.read(&mut buf)).await;
    assert!(
        matches!(closed, Ok(Ok(0) | Err(_))),
        "the 33rd connection stayed open: {closed:?}"
    );
    drop(held);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(t.get(&key, "/api/v1/tools").await.status(), 200);
}

/// A TLS connection to the team listener, for requests reqwest cannot make (a body that never
/// arrives).
async fn tls_to(addr: SocketAddr) -> tokio_rustls::client::TlsStream<TcpStream> {
    use rustls_pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    for cert in rustls_pki_types::CertificateDer::pem_slice_iter(CERT) {
        roots.add(cert.unwrap()).unwrap();
    }
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let tcp = TcpStream::connect(addr).await.unwrap();
    let name = rustls_pki_types::ServerName::try_from("team.test").unwrap();
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .unwrap()
}

/// Requests without a key that trickle a Tavily body cannot hold the in-flight cap: a keyed
/// request is served meanwhile, and the slow ones end in 408 within 2 s.
#[tokio::test]
async fn slow_bodies_do_not_block_keyed_requests() {
    let t = team().await;
    let key = t.key(Scope::Search).await;
    let head = format!(
        "POST /search HTTP/1.1\r\nHost: team.test:{}\r\nContent-Type: application/json\r\n\
         Content-Length: 1000\r\n\r\n{{",
        t.addr.port()
    );
    let mut slow = Vec::new();
    for _ in 0..20 {
        let mut s = tls_to(t.addr).await;
        s.write_all(head.as_bytes()).await.unwrap();
        s.flush().await.unwrap();
        slow.push(s);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let started = Instant::now();
    let r = t.get(&key, "/api/v1/tools").await;
    assert_eq!(r.status(), 200);
    assert!(started.elapsed() < Duration::from_millis(1500));
    let mut buf = vec![0u8; 64];
    let n = tokio::time::timeout(Duration::from_secs(5), slow[0].read(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let line = String::from_utf8_lossy(&buf[..n]).into_owned();
    assert!(line.starts_with("HTTP/1.1 408"), "{line}");
    let rows = t.audit().await;
    assert!(
        !rows.is_empty() && rows.iter().all(|r| r.status == 408 && r.key_id.is_none()),
        "slow bodies are refusals: {rows:?}"
    );
    // A key still works from the peer they blocked.
    assert_eq!(t.get(&key, "/api/v1/tools").await.status(), 200);
}

/// A search key's searches never feed the crawl frontier (`crawl.discover_from_search`).
#[tokio::test]
async fn search_key_does_not_feed_the_frontier() {
    let t = team_with(|c| c.crawl.discover_from_search = true).await;
    let key = t.key(Scope::Search).await;
    let r = t.post(&key, "/search", json!({"query": "rust"})).await;
    assert_eq!(r.status(), 200);
    let r = t.tool(&key, "web_search", json!({"query": "rust"})).await;
    assert_eq!(r.status(), 200);
    assert!(t.st.engine.crawl_queue(50).await.unwrap().is_empty());
    let index = t.key(Scope::Index).await;
    let r = t.post(&index, "/search", json!({"query": "rust"})).await;
    assert_eq!(r.status(), 200);
    assert!(!t.st.engine.crawl_queue(50).await.unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn world_readable_key_file_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new().unwrap();
    let (cert, key) = fixtures(&dir);
    furrowly_http::team::load_tls(&cert, &key).unwrap();
    for mode in [0o644, 0o640, 0o604, 0o660] {
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(mode)).unwrap();
        let err = furrowly_http::team::load_tls(&cert, &key).unwrap_err();
        assert!(err.to_string().contains("chmod 600"), "{mode:o}: {err}");
    }
}

#[test]
fn bad_pem_is_refused_without_echoing_it() {
    let dir = TempDir::new().unwrap();
    let (cert, key) = fixtures(&dir);
    std::fs::write(&key, "-----BEGIN PRIVATE KEY-----\nc2VjcmV0IGxpbmU=\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let err = furrowly_http::team::load_tls(&cert, &key)
        .unwrap_err()
        .to_string();
    assert!(!err.contains("c2VjcmV0"), "{err}");
}

// --- ownership ---
mod ownership {
    use super::*;
    use furrowly_core::team::Caller;
    use furrowly_core::tools::{call_tool, call_tool_as};
    use reqwest::Method;

    trait Js {
        async fn js(self) -> Value;
    }

    impl Js for reqwest::Response {
        async fn js(self) -> Value {
            serde_json::from_slice(&self.bytes().await.unwrap()).unwrap()
        }
    }

    /// Valid, never issued.
    const UNKNOWN: &str = "00000000-0000-4000-8000-000000000000";

    /// What a client sees, minus the headers that differ for every response.
    #[derive(Debug, PartialEq)]
    struct Seen {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    async fn seen(r: reqwest::Response) -> Seen {
        let status = r.status().as_u16();
        let mut headers: Vec<(String, String)> = r
            .headers()
            .iter()
            .filter(|(k, _)| !matches!(k.as_str(), "date" | "x-request-id"))
            .map(|(k, v)| (k.as_str().to_owned(), format!("{v:?}")))
            .collect();
        headers.sort();
        Seen {
            status,
            headers,
            body: r.bytes().await.unwrap().to_vec(),
        }
    }

    fn caller(key: &str, scope: Scope) -> Caller {
        Caller {
            key_id: Some(key[4..12].to_owned()),
            scope,
            remote: true,
        }
    }

    impl Team {
        async fn send(&self, key: &str, method: Method, p: &str) -> reqwest::Response {
            self.client
                .request(method, self.url(p))
                .bearer_auth(key)
                .send()
                .await
                .unwrap()
        }

        /// Starts a job and returns its id.
        async fn start(&self, key: &str, p: &str, body: Value) -> String {
            let r = self.post(key, p, body).await;
            assert_eq!(r.status(), 200, "{p}");
            let v: Value = r.js().await;
            v["id"].as_str().unwrap().to_owned()
        }

        async fn crawl(&self, key: &str) -> String {
            self.start(
                key,
                "/v2/crawl",
                json!({"url": self.page("/a"), "limit": 1}),
            )
            .await
        }

        /// A request from the local user on the loopback listener.
        async fn local(
            &self,
            method: &str,
            p: &str,
            body: Option<Value>,
        ) -> axum::response::Response {
            let req = Request::builder()
                .method(method)
                .uri(p)
                .header("host", format!("127.0.0.1:{LOCAL_PORT}"))
                .header("authorization", format!("Bearer {TOK}"))
                .header("content-type", "application/json")
                .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
                .unwrap();
            router(self.st.clone()).oneshot(req).await.unwrap()
        }

        /// A fresh key asking for `template` with `id` (another key's job) gets the answer an
        /// unknown id gets, byte for byte, apart from date and request id.
        async fn hidden(&self, method: Method, template: &str, id: &str) {
            let other = self.key(Scope::Index).await;
            let foreign = seen(
                self.send(&other, method.clone(), &template.replace("{}", id))
                    .await,
            )
            .await;
            let unknown = seen(
                self.send(&other, method, &template.replace("{}", UNKNOWN))
                    .await,
            )
            .await;
            assert_eq!(foreign.status, 404, "{template}");
            assert_eq!(foreign, unknown, "{template}");
        }

        /// The same for a tool: `foreign` and `unknown` are the two argument objects.
        async fn tool_hidden(&self, name: &str, foreign: Value, unknown: Value) -> Seen {
            let other = self.key(Scope::Index).await;
            let f = seen(self.tool(&other, name, foreign).await).await;
            let u = seen(self.tool(&other, name, unknown).await).await;
            assert_eq!(f, u, "{name}");
            f
        }
    }

    #[tokio::test]
    async fn key_a_cannot_see_key_b_job() {
        let t = team().await;
        let a = t.key(Scope::Index).await;
        let schema = json!({"type": "object", "properties": {"title": {"type": "string"}}});
        let crawl = t.crawl(&a).await;
        let batch = t
            .start(&a, "/v2/batch/scrape", json!({"urls": [t.page("/a")]}))
            .await;
        let extract = t
            .start(
                &a,
                "/v2/extract",
                json!({"urls": [t.page("/a")], "schema": schema}),
            )
            .await;
        for (method, template, id) in [
            (Method::GET, "/v2/crawl/{}", &crawl),
            (Method::GET, "/v2/crawl/{}/errors", &crawl),
            (Method::DELETE, "/v2/crawl/{}", &crawl),
            (Method::GET, "/v1/crawl/{}", &crawl),
            (Method::GET, "/v1/crawl/{}/errors", &crawl),
            (Method::DELETE, "/v1/crawl/{}", &crawl),
            (Method::GET, "/v2/batch/scrape/{}", &batch),
            (Method::GET, "/v2/batch/scrape/{}/errors", &batch),
            (Method::DELETE, "/v2/batch/scrape/{}", &batch),
            (Method::GET, "/v2/extract/{}", &extract),
        ] {
            t.hidden(method, template, id).await;
        }
        // The refused cancels changed nothing, and the owner still sees the job.
        let r = t.get(&a, &format!("/v2/crawl/{crawl}")).await;
        assert_eq!(r.status(), 200);
        let v: Value = r.js().await;
        assert_eq!(v["status"], "scraping");
    }

    #[tokio::test]
    async fn admin_key_sees_all_jobs() {
        let t = team().await;
        let a = t.key(Scope::Index).await;
        let admin = t.key(Scope::Admin).await;
        let id = t.crawl(&a).await;
        let r = t.get(&admin, &format!("/v2/crawl/{id}")).await;
        assert_eq!(r.status(), 200);
        let v: Value = r.js().await;
        assert_eq!(v["status"], "scraping");
        let r = t
            .send(&admin, Method::DELETE, &format!("/v2/crawl/{id}"))
            .await;
        assert_eq!(r.status(), 200, "an admin key may cancel any job");
        let v: Value = t.get(&a, &format!("/v2/crawl/{id}")).await.js().await;
        assert_eq!(v["status"], "cancelled");
    }

    #[tokio::test]
    async fn local_caller_sees_all() {
        let t = team().await;
        let a = t.key(Scope::Index).await;
        let id = t.crawl(&a).await;
        let app = router(t.st.clone());
        let send = |method: &str| {
            Request::builder()
                .method(method)
                .uri(format!("/v2/crawl/{id}"))
                .header("host", format!("127.0.0.1:{LOCAL_PORT}"))
                .header("authorization", format!("Bearer {TOK}"))
                .body(Body::empty())
                .unwrap()
        };
        let r = app.clone().oneshot(send("GET")).await.unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        let r = app.oneshot(send("DELETE")).await.unwrap();
        assert_eq!(
            r.status(),
            StatusCode::OK,
            "the local user may cancel any job"
        );
    }

    #[tokio::test]
    async fn per_key_active_job_cap() {
        let t = team().await;
        let a = t.key(Scope::Index).await;
        let b = t.key(Scope::Index).await;
        for _ in 0..5 {
            t.crawl(&a).await;
        }
        // The index bucket refills one call every 3 s: wait for the sixth.
        tokio::time::sleep(Duration::from_millis(3300)).await;
        let r = t
            .post(&a, "/v2/crawl", json!({"url": t.page("/a"), "limit": 1}))
            .await;
        assert_eq!(r.status(), 429);
        let v: Value = r.js().await;
        assert_eq!(v["error"], "job limit for this key reached", "{v}");
        // The cap is per key: another key still starts jobs.
        t.crawl(&b).await;
    }

    #[tokio::test]
    async fn monitors_per_key_cap() {
        let t = team().await;
        let (a, b) = (t.key(Scope::Index).await, t.key(Scope::Index).await);
        let owner = caller(&a, Scope::Index);
        let add = |i: usize, who: &Caller| {
            let engine = Arc::clone(&t.st.engine);
            let who = who.clone();
            async move {
                call_tool_as(
                    &engine,
                    "monitor_add",
                    json!({"url": format!("https://example.com/p{i}")}),
                    &who,
                )
                .await
            }
        };
        for i in 0..50 {
            add(i, &owner).await.unwrap();
        }
        let r = t
            .tool(
                &a,
                "monitor_add",
                json!({"url": "https://example.com/over"}),
            )
            .await;
        assert_eq!(r.status(), 429);
        let body = r.text().await.unwrap();
        assert!(
            body.contains("monitor limit for this key reached") && !body.contains("invalid input"),
            "{body}"
        );
        // Per key: another key and the local user still add monitors.
        let r = t
            .tool(&b, "monitor_add", json!({"url": "https://example.com/b"}))
            .await;
        assert_eq!(r.status(), 200);
        add(99, &Caller::local()).await.unwrap();
        // Removing one frees a slot.
        let list = call_tool_as(&t.st.engine, "monitor_list", json!({}), &owner)
            .await
            .unwrap();
        let first = list.structured["monitors"][0]["id"].clone();
        call_tool_as(&t.st.engine, "monitor_remove", json!({"id": first}), &owner)
            .await
            .unwrap();
        add(100, &owner).await.unwrap();
    }

    #[tokio::test]
    async fn dataset_tools_hide_other_keys_datasets() {
        let t = team().await;
        let a = t.key(Scope::Index).await;
        let admin = t.key(Scope::Admin).await;
        let r = t
            .tool(
                &a,
                "dataset_start",
                json!({
                    "description": "pages",
                    "seed_urls": [t.page("/a")],
                    "schema": {"type": "object", "properties": {"title": {"type": "string"}}},
                    "key": "title",
                }),
            )
            .await;
        assert_eq!(r.status(), 200);
        let v: Value = r.js().await;
        let id = v["structured"]["id"].as_str().unwrap().to_owned();
        let get = |id: &str| json!({"id": id});
        for name in ["dataset_get", "dataset_cancel"] {
            let hidden = t.tool_hidden(name, get(&id), get(UNKNOWN)).await;
            assert_eq!(hidden.status, 502, "{name}");
            assert!(String::from_utf8_lossy(&hidden.body).contains("dataset not found"));
        }
        // The owner and an admin key read it; the refused cancel did not cancel it.
        for key in [&a, &admin] {
            let r = t.tool(key, "dataset_get", get(&id)).await;
            assert_eq!(r.status(), 200);
            let v: Value = r.js().await;
            assert_eq!(v["structured"]["status"], "queued");
        }
        let r = t.tool(&admin, "dataset_cancel", get(&id)).await;
        assert_eq!(r.status(), 200);
        // The same through the call a local caller makes.
        let local = call_tool(&t.st.engine, "dataset_get", get(&id))
            .await
            .unwrap();
        assert_eq!(local.structured["status"], "cancelled");
    }

    #[tokio::test]
    async fn monitor_tools_hide_other_keys_monitors() {
        let t = team().await;
        let a = t.key(Scope::Index).await;
        let admin = t.key(Scope::Admin).await;
        let r = t
            .tool(&a, "monitor_add", json!({"url": "https://example.com/p"}))
            .await;
        assert_eq!(r.status(), 200);
        let v: Value = r.js().await;
        let id = v["structured"]["monitor"]["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let arg = |id: &str| json!({"id": id});
        let removed = t
            .tool_hidden("monitor_remove", arg(&id), arg(UNKNOWN))
            .await;
        assert_eq!(removed.status, 200);
        let checked = t.tool_hidden("monitor_check", arg(&id), arg(UNKNOWN)).await;
        assert_eq!(checked.status, 502);
        assert!(String::from_utf8_lossy(&checked.body).contains("monitor not found"));
        // The log's text carries the time; its data is what must match.
        let other = t.key(Scope::Search).await;
        let events = |id: &str| {
            let (t, other) = (&t, other.clone());
            let id = id.to_owned();
            async move {
                let r = t.tool(&other, "monitor_log", json!({"id": id})).await;
                let v: Value = r.js().await;
                v["structured"].clone()
            }
        };
        assert_eq!(events(&id).await, events(UNKNOWN).await);
        let list = |key: String| {
            let t = &t;
            async move {
                let v: Value = t.tool(&key, "monitor_list", json!({})).await.js().await;
                v["structured"]["monitors"].as_array().unwrap().len()
            }
        };
        assert_eq!(list(other).await, 0);
        // The refused remove and check changed nothing; the owner and an admin see it.
        assert_eq!(list(a).await, 1);
        assert_eq!(list(admin).await, 1);
    }
    #[tokio::test]
    async fn remote_webhooks_cannot_use_the_local_allow_list() {
        let t = team().await;
        let key = t.key(Scope::Index).await;
        let hook = format!("{}/hook", t.site.uri());
        let crawl = |hook: &str| json!({"url": t.page("/a"), "limit": 1, "webhook": {"url": hook}});
        // An ordinary private address and the allow-listed origin are refused alike: the
        // answer gives no hint that an allow-list exists.
        let private = seen(
            t.post(&key, "/v2/crawl", crawl("http://10.0.0.1/hook"))
                .await,
        )
        .await;
        let listed = seen(t.post(&key, "/v2/crawl", crawl(&hook)).await).await;
        assert_eq!(private.status, 400);
        assert!(String::from_utf8_lossy(&private.body).contains("private or reserved address"));
        assert_eq!(private, listed);
        // The local user may use it.
        let r = t.local("POST", "/v2/crawl", Some(crawl(&hook))).await;
        assert_eq!(r.status(), StatusCode::OK);
        // The same for a monitor, and again for the local user.
        let monitor =
            |hook: &str| json!({"url": "https://example.com/p", "webhook": {"url": hook}});
        let other = t.key(Scope::Index).await;
        let private = seen(
            t.tool(&other, "monitor_add", monitor("http://10.0.0.1/hook"))
                .await,
        )
        .await;
        let listed = seen(t.tool(&other, "monitor_add", monitor(&hook)).await).await;
        assert!(String::from_utf8_lossy(&private.body).contains("private or reserved address"));
        assert_eq!(private, listed);
        call_tool(&t.st.engine, "monitor_add", monitor(&hook))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn remote_jobs_hold_fifteen_of_the_twenty_slots() {
        let t = team().await;
        // Three keys at their own cap of five fill the remote share.
        for _ in 0..3 {
            let key = t.key(Scope::Index).await;
            for _ in 0..5 {
                t.crawl(&key).await;
            }
        }
        let late = t.key(Scope::Index).await;
        let r = t
            .post(&late, "/v2/crawl", json!({"url": t.page("/a"), "limit": 1}))
            .await;
        assert_eq!(r.status(), 429);
        let v: Value = r.js().await;
        assert_eq!(v["error"], "job limit for remote callers reached", "{v}");
        // The local user still starts jobs: five slots are theirs.
        for _ in 0..5 {
            let body = json!({"url": t.page("/a"), "limit": 1});
            let r = t.local("POST", "/v2/crawl", Some(body)).await;
            assert_eq!(r.status(), StatusCode::OK);
        }
    }

    #[tokio::test]
    async fn job_links_name_the_listener_the_client_used() {
        let t = team().await;
        let key = t.key(Scope::Index).await;
        let body = json!({"url": t.page("/a"), "limit": 1});
        let v = t.post(&key, "/v2/crawl", body.clone()).await.js().await;
        let id = v["id"].as_str().unwrap();
        // The team listener's TLS origin, not the loopback API's port.
        assert_eq!(v["url"], format!("{}/v2/crawl/{id}", t.base));
        let v = t.post(&key, "/v1/crawl", body.clone()).await.js().await;
        let id = v["id"].as_str().unwrap();
        assert_eq!(v["url"], format!("{}/v1/crawl/{id}", t.base));
        let batch = json!({"urls": [t.page("/a")]});
        let v = t.post(&key, "/v2/batch/scrape", batch).await.js().await;
        let id = v["id"].as_str().unwrap();
        assert_eq!(v["url"], format!("{}/v2/batch/scrape/{id}", t.base));
        // The loopback listener is unchanged.
        let r = t.local("POST", "/v2/crawl", Some(body)).await;
        let bytes = to_bytes(r.into_body(), usize::MAX).await.unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        let id = v["id"].as_str().unwrap();
        let local = format!("http://127.0.0.1:{LOCAL_PORT}/v2/crawl/{id}");
        assert_eq!(v["url"], local);
    }
}

// --- final review ---
mod final_review {
    use super::*;

    /// A page whose text only a script would fill in: `render: auto` would open the browser.
    const JS_PAGE: &str = "<html><head><title>JS</title><script>document.title='x'</script>\
        </head><body><div id=\"app\"></div>\
        <p>Loading the app.</p></body></html>";

    async fn mount_js(t: &Team) {
        Mock::given(method("GET"))
            .and(path("/js"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(JS_PAGE.as_bytes(), "text/html; charset=utf-8"),
            )
            .mount(&t.site)
            .await;
    }

    fn assert_no_browser(t: &Team) {
        let status = t.st.engine.browser().status();
        assert!(!status.running && status.sessions == 0, "{status:?}");
    }

    #[tokio::test]
    async fn remote_profile_refused_the_same_whether_it_exists() {
        let t = team().await;
        std::fs::create_dir_all(t._dir.path().join("data/browser/profiles/work")).unwrap();
        assert!(
            t.st.engine
                .browser()
                .profiles()
                .contains(&"work".to_owned())
        );
        let key = t.key(Scope::Index).await;
        let mut texts = Vec::new();
        for name in ["work", "nosuch", "../bad name"] {
            for p in ["/v2/scrape", "/v1/scrape"] {
                let body = json!({"url": t.page("/a"), "profile": {"name": name}});
                let r = t.post(&key, p, body).await;
                assert_eq!(r.status(), 400, "{p} {name}");
                texts.push(r.text().await.unwrap());
            }
            let crawl = json!({"url": t.page("/a"), "scrapeOptions": {"profile": {"name": name}}});
            let r = t.post(&key, "/v2/crawl", crawl).await;
            assert_eq!(r.status(), 400, "crawl {name}");
            texts.push(r.text().await.unwrap());
        }
        assert!(texts.iter().all(|x| x == &texts[0]), "{texts:?}");
        assert!(
            texts[0].contains("not available on the team listener"),
            "{}",
            texts[0]
        );
        assert_no_browser(&t);
    }

    #[tokio::test]
    async fn remote_actions_and_screenshots_refused() {
        let t = team().await;
        let key = t.key(Scope::Index).await;
        for body in [
            json!({"url": t.page("/a"), "actions": [{"type": "wait", "milliseconds": 10}]}),
            json!({"url": t.page("/a"), "formats": ["markdown", "screenshot"]}),
        ] {
            let r = t.post(&key, "/v2/scrape", body.clone()).await;
            assert_eq!(r.status(), 400, "{body}");
            let text = r.text().await.unwrap();
            assert!(
                text.contains("not available on the team listener"),
                "{text}"
            );
        }
        let batch = json!({"urls": [t.page("/a")], "scrapeOptions": {"actions": [{"type": "wait", "milliseconds": 10}]}});
        assert_eq!(t.post(&key, "/v2/batch/scrape", batch).await.status(), 400);
        let r = t
            .tool(
                &key,
                "fetch_page",
                json!({"url": t.page("/a"), "screenshot": true}),
            )
            .await;
        assert_eq!(r.status(), 400);
        assert_no_browser(&t);
    }

    #[tokio::test]
    async fn remote_render_is_always_never() {
        let t = team().await;
        mount_js(&t).await;
        let key = t.key(Scope::Index).await;
        // The shell has no text and a remote caller never gets a render: each route reports a
        // failed extraction (502, or a failed result on /extract), never a launched browser.
        for (p, body, want) in [
            ("/v2/scrape", json!({"url": t.page("/js")}), 502),
            (
                "/v2/scrape",
                json!({"url": t.page("/js"), "waitFor": 500}),
                502,
            ),
            ("/v1/scrape", json!({"url": t.page("/js")}), 502),
            (
                "/extract",
                json!({"urls": [t.page("/js")], "extract_depth": "advanced"}),
                200,
            ),
        ] {
            let r = t.post(&key, p, body.clone()).await;
            assert_eq!(r.status(), want, "{p} {body}");
        }
        let r = t
            .tool(
                &key,
                "fetch_page",
                json!({"url": t.page("/js"), "render": "always"}),
            )
            .await;
        let status = r.status();
        let text = r.text().await.unwrap();
        assert_eq!(status, 502, "{text}");
        assert!(text.contains("JavaScript"), "{text}");
        let r = t
            .tool(
                &key,
                "extract",
                json!({"urls": [t.page("/js")], "render": "always",
                       "schema": {"type": "object", "properties": {"title": {"type": "string"}}}}),
            )
            .await;
        assert_eq!(r.status(), 200);
        let monitor = json!({"url": t.page("/js"), "render": "always"});
        let r = t.tool(&key, "monitor_add", monitor).await;
        assert_eq!(r.status(), 200);
        assert_no_browser(&t);
    }

    #[tokio::test]
    async fn remote_search_docs_refuses_project_dir() {
        let t = team().await;
        let key = t.key(Scope::Search).await;
        let args = json!({"ecosystem": "crates", "package": "serde", "query": "derive",
                          "project_dir": "/etc"});
        let r = t.tool(&key, "search_docs", args).await;
        assert_eq!(r.status(), 400);
        let text = r.text().await.unwrap();
        assert!(
            text.contains("project_dir is not available to remote callers"),
            "{text}"
        );
        let args = json!({"ecosystem": "crates", "package": "serde", "query": "derive"});
        let r = t.tool(&key, "search_docs", args).await;
        assert!(!r.text().await.unwrap().contains("project_dir"));
    }

    /// Calls that use the language model cost index tokens (burst 5, then 429 Retry-After 3),
    /// even when the call itself then fails.
    #[tokio::test]
    async fn llm_calls_cost_the_index_bucket() {
        let t = team().await;
        let cases = [
            ("/api/v1/tools/research", json!({})),
            ("/api/v1/tools/extract", json!({})),
            (
                "/api/v1/tools/web_search",
                json!({"query": "", "include_answer": "advanced"}),
            ),
            (
                "/v2/scrape",
                json!({"url": "not a url", "formats": [{"type": "json", "prompt": "x"}]}),
            ),
            (
                "/v1/scrape",
                json!({"url": "not a url", "formats": ["extract"]}),
            ),
            (
                "/search",
                json!({"query": "rust", "include_answer": "advanced", "max_results": 0}),
            ),
        ];
        for (p, body) in cases {
            let key = t.key(Scope::Search).await;
            for i in 0..5 {
                let r = t.post(&key, p, body.clone()).await;
                assert_ne!(r.status(), 429, "{p} call {i}");
            }
            let r = t.post(&key, p, body).await;
            assert_eq!(r.status(), 429, "{p}");
            assert_eq!(retry_after(&r), 3, "{p}");
        }
        // Without the model they cost search tokens.
        let key = t.key(Scope::Search).await;
        for (p, body) in [
            (
                "/api/v1/tools/web_search",
                json!({"query": "", "include_answer": "basic"}),
            ),
            (
                "/v2/scrape",
                json!({"url": "not a url", "formats": ["markdown"]}),
            ),
        ] {
            for _ in 0..6 {
                assert_ne!(t.post(&key, p, body.clone()).await.status(), 429, "{p}");
            }
        }
    }

    async fn signals(t: &Team, url: &str) -> (Value, Value) {
        let out =
            furrowly_core::tools::call_tool(&t.st.engine, "index_inspect", json!({ "url": url }))
                .await
                .unwrap();
        let doc = &out.structured["document"];
        (doc["last_accessed"].clone(), doc["access_count"].clone())
    }

    /// A key that may not write to the index cannot move the shared ranking and eviction
    /// signals by searching, and does not see them.
    #[tokio::test]
    async fn remote_searches_leave_access_signals_alone() {
        let t = team().await;
        let page = t.page("/a");
        t.st.engine.index_url(&page).await.unwrap();
        let before = signals(&t, &page).await;
        let key = t.key(Scope::Search).await;
        let calls = [
            (
                "/api/v1/tools/web_search",
                json!({"query": "rust", "mode": "local"}),
            ),
            ("/api/v1/tools/web_search", json!({"query": "rust"})),
            ("/api/v1/tools/search_local_index", json!({"query": "rust"})),
            ("/api/v1/tools/search_passages", json!({"query": "rust"})),
            ("/search", json!({"query": "rust"})),
            ("/v2/scrape", json!({"url": page, "maxAge": 600_000})),
        ];
        for (p, body) in calls {
            let r = t.post(&key, p, body).await;
            assert_eq!(r.status(), 200, "{p}");
        }
        assert_eq!(signals(&t, &page).await, before);
        let r = t.tool(&key, "index_inspect", json!({ "url": page })).await;
        let body: Value = serde_json::from_str(&r.text().await.unwrap()).unwrap();
        let doc = &body["structured"]["document"];
        assert!(doc["url"].is_string(), "{body}");
        assert!(doc.get("last_accessed").is_none() && doc.get("access_count").is_none());
        // Control: the local user's search does count.
        furrowly_core::tools::call_tool(
            &t.st.engine,
            "search_local_index",
            json!({"query": "rust"}),
        )
        .await
        .unwrap();
        assert_ne!(signals(&t, &page).await.1, before.1);
    }

    /// The team listener's ping says only that it is up; the loopback one keeps its version.
    #[tokio::test]
    async fn team_ping_has_no_version() {
        let t = team().await;
        let r = t.client.get(t.url("/api/v1/ping")).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let body: Value = serde_json::from_str(&r.text().await.unwrap()).unwrap();
        assert_eq!(body, json!({"status": "ok"}));
        let local = router(t.st.clone())
            .oneshot(
                Request::builder()
                    .uri("/api/v1/ping")
                    .header("host", format!("127.0.0.1:{LOCAL_PORT}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body: Value =
            serde_json::from_slice(&to_bytes(local.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert!(body["server"].as_str().unwrap().starts_with("furrowly/"));
    }

    /// Before a key is known, a Tavily body is read only up to 16 KiB; more is a refusal,
    /// counted and audited like a bad key.
    #[tokio::test]
    async fn pre_auth_tavily_body_capped_at_16_kib() {
        let t = team().await;
        let big = json!({"query": "x".repeat(17 * 1024)}).to_string();
        let r = t
            .client
            .post(t.url("/search"))
            .header("content-type", "application/json")
            .body(big.clone())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 413);
        let rows = t.audit().await;
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].status, rows[0].key_id.clone()), (413, None));
        // With a key in the header the full body limit applies.
        let key = t.key(Scope::Search).await;
        let r = t
            .client
            .post(t.url("/search"))
            .bearer_auth(&key)
            .header("content-type", "application/json")
            .body(big)
            .send()
            .await
            .unwrap();
        assert_ne!(r.status(), 413);
    }
}

#[tokio::test]
async fn a_revoked_key_is_refused_on_its_next_request() {
    let t = team().await;
    let (key, id) = {
        let k =
            t.st.engine
                .create_api_key("doomed".to_owned(), Scope::Search, None, None)
                .await
                .unwrap();
        (k.key, k.id)
    };
    assert_eq!(t.get(&key, "/api/v1/tools").await.status(), 200);
    assert!(t.st.engine.revoke_api_key(id).await.unwrap());
    assert_eq!(t.get(&key, "/api/v1/tools").await.status(), 401);
    let r = t.tool(&key, "index_status", json!({})).await;
    assert_eq!(r.status(), 401);
}

#[tokio::test]
async fn an_oversize_body_with_a_valid_key_is_refused_and_stores_nothing() {
    let t = team().await;
    let key = t.key(Scope::Index).await;
    let big = json!({"url": t.page("/a"), "pad": "x".repeat(2 * 1024 * 1024)});
    let r = t.tool(&key, "index_url", big).await;
    assert_eq!(r.status(), 413);
    assert_eq!(t.docs().await, 0);
}

#[tokio::test]
async fn a_search_key_is_refused_on_every_index_scope_tool() {
    let t = team().await;
    for tool in [
        "index_url",
        "index_docs",
        "monitor_add",
        "monitor_remove",
        "monitor_check",
        "dataset_start",
        "dataset_cancel",
    ] {
        // One key per call: the refusals share the index bucket's burst.
        let key = t.key(Scope::Search).await;
        let r = t.tool(&key, tool, json!({"url": t.page("/a")})).await;
        assert_eq!(r.status(), 403, "{tool}");
    }
    assert_eq!(t.docs().await, 0);
}

#[tokio::test]
async fn a_tool_the_listener_never_serves_looks_like_an_unknown_one() {
    let t = team().await;
    let key = t.key(Scope::Admin).await;
    let browser = t.tool(&key, "browser_open", json!({})).await;
    let unknown = t.tool(&key, "no_such_tool", json!({})).await;
    assert_eq!(browser.status(), unknown.status());
    let (b, u) = (browser.text().await.unwrap(), unknown.text().await.unwrap());
    assert_eq!(
        b.replace("browser_open", "X"),
        u.replace("no_such_tool", "X")
    );
}

/// No compat or native tool route reveals the owner's exclusion list to a team key (a key can
/// still infer by elimination for a URL it guesses; accepted risk R23). The owner (local
/// token) keeps the reason.
#[tokio::test]
async fn compat_routes_do_not_reveal_exclusions_to_a_key() {
    let t = team().await;
    t.st.engine.add_excluded_domain("127.0.0.1").await.unwrap();
    let key = t.key(Scope::Index).await;
    let page = t.page("/a");
    let requests = [
        ("/api/v1/tools/fetch_page", json!({"url": page})),
        ("/api/v1/tools/map_site", json!({"url": page})),
        ("/v2/scrape", json!({"url": page})),
        ("/v1/scrape", json!({"url": page})),
        ("/v2/map", json!({"url": page})),
        ("/v1/map", json!({"url": page})),
        ("/extract", json!({"urls": [page]})),
        (
            "/v2/extract",
            json!({"urls": [t.page("/*")], "schema": {"type": "object"}}),
        ),
    ];
    for (p, body) in &requests {
        let r = t.post(&key, p, body.clone()).await;
        let text = r.text().await.unwrap();
        assert!(!text.contains("exclu"), "{p}: {text}");
        assert!(
            text.contains("refused by this server's policy"),
            "{p}: {text}"
        );
    }
    let app = router(t.st.clone());
    for (p, body) in &requests {
        let r = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(*p)
                    .header("host", format!("127.0.0.1:{LOCAL_PORT}"))
                    .header("authorization", format!("Bearer {TOK}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let text =
            String::from_utf8(to_bytes(r.into_body(), usize::MAX).await.unwrap().to_vec()).unwrap();
        assert!(text.contains("excluded domain"), "owner {p}: {text}");
    }
}

#[tokio::test]
async fn untrusted_header_consistent_across_native_and_compat_routes() {
    let t = team().await;
    let key = t.key(Scope::Search).await;
    let page = t.page("/a");
    for (p, body) in [
        ("/api/v1/tools/fetch_page", json!({"url": page})),
        ("/v2/scrape", json!({"url": page})),
        ("/v1/scrape", json!({"url": page})),
        ("/v2/map", json!({"url": page})),
        ("/v1/map", json!({"url": page})),
        ("/search", json!({"query": "rust"})),
        ("/extract", json!({"urls": [page]})),
    ] {
        let r = t.post(&key, p, body).await;
        assert_eq!(r.status(), 200, "{p}");
        assert_eq!(r.headers()["x-furrowly-content"], "untrusted", "{p}");
    }
}
