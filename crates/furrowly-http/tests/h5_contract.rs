//! H5 frozen-contract goldens for the HTTP surfaces (docs/contracts/).
//! A breaking change to any asserted shape, header, status or error text fails here.

use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use furrowly_core::browser::proxy::EgressPolicy;
use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_http::{ApiState, router};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PORT: u16 = 47615;
const TOK: &str = "tok_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmn";

const PAGE: &str = "<html><head><title>Golden</title></head><body><article><h1>Golden</h1>\
<p>Ownership is the central idea of Rust and every value has a single owner with enough \
ordinary words in this paragraph to survive extraction as the main content of the page \
today.</p></article></body></html>";

struct Env {
    app: Router,
    site: MockServer,
    _dir: TempDir,
}

async fn env(providers: Vec<ProviderConfig>) -> Env {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(PAGE, "text/html; charset=utf-8"))
        .mount(&site)
        .await;
    let dir = TempDir::new().unwrap();
    let addr: SocketAddr = *site.address();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        providers,
        ..Config::default()
    };
    let engine = Arc::new(
        Engine::open_with_options(
            config,
            EngineOptions {
                limits: FetchLimits {
                    allow_private: true,
                    timeout: Duration::from_secs(5),
                    ..FetchLimits::default()
                },
                egress_policy: EgressPolicy {
                    allow: vec![addr],
                    ..EgressPolicy::default()
                },
                ..EngineOptions::default()
            },
        )
        .await
        .unwrap(),
    );
    let state = ApiState {
        engine,
        token: Arc::new(RwLock::new(TOK.to_string())),
        port: PORT,
        jobs_notify: Arc::new(Notify::new()),
        hook: None,
        last_search: Default::default(),
    };
    Env {
        app: router(state),
        site,
        _dir: dir,
    }
}

fn request(verb: &str, uri: &str, body: Option<Value>) -> Request<Body> {
    Request::builder()
        .method(verb)
        .uri(uri)
        .header("host", format!("127.0.0.1:{PORT}"))
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {TOK}"))
        .body(Body::from(
            body.as_ref().map(Value::to_string).unwrap_or_default(),
        ))
        .unwrap()
}

async fn send(
    e: &Env,
    verb: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, HeaderMap, Value) {
    let resp = e
        .app
        .clone()
        .oneshot(request(verb, uri, body))
        .await
        .unwrap();
    let (status, headers) = (resp.status(), resp.headers().clone());
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    (
        status,
        headers,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

#[tokio::test]
async fn firecrawl_v2_golden_warning_and_unsupported_error() {
    let e = env(vec![]).await;
    let url = format!("{}/page", e.site.uri());
    // Unknown field: accepted, named in data.warning (frozen).
    let (s, _, v) = send(
        &e,
        "POST",
        "/v2/scrape",
        Some(json!({"url": url, "futureThing": 1})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["success"], true);
    let warning = v["data"]["warning"].as_str().unwrap_or("");
    assert!(warning.contains("futureThing"), "{v}");
    assert!(
        v["data"]["markdown"]
            .as_str()
            .unwrap()
            .contains("Ownership"),
        "{v}"
    );

    // Unsupported format: documented 400 error naming the format (frozen).
    let (s, _, v) = send(
        &e,
        "POST",
        "/v2/scrape",
        Some(json!({"url": url, "formats": ["summary"]})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["success"], false);
    assert!(v["error"].as_str().unwrap().contains("summary"), "{v}");

    // v1 shares the contract.
    let (s, _, v) = send(
        &e,
        "POST",
        "/v1/scrape",
        Some(json!({"url": url, "formats": ["summary"]})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST, "{v}");
    assert_eq!(v["success"], false);
}

#[tokio::test]
async fn tavily_golden_ignored_header_and_provider_notice() {
    // Closed-port stub provider: the live failure must surface as a notice, not vanish.
    let e = env(vec![ProviderConfig::Searxng {
        base_url: "http://127.0.0.1:1".to_owned(),
    }])
    .await;
    let (s, h, v) = send(
        &e,
        "POST",
        "/search",
        Some(json!({"query": "rust ownership", "futureField": 1, "safe_search": true})),
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert!(
        v["results"].is_array() && v["request_id"].is_string(),
        "{v}"
    );
    let ignored = h
        .get("x-furrowly-ignored")
        .and_then(|x| x.to_str().ok())
        .unwrap_or("");
    assert!(ignored.contains("futureField"), "headers: {h:?}");
    assert!(ignored.contains("safe_search"), "headers: {h:?}");
    let notices = h
        .get("x-furrowly-notices")
        .and_then(|x| x.to_str().ok())
        .unwrap_or("");
    assert!(!notices.is_empty(), "provider failure was silent: {h:?}");
}

#[tokio::test]
async fn native_tools_golden_and_body_ceiling() {
    let e = env(vec![]).await;
    let (s, _, v) = send(&e, "GET", "/api/v1/tools", None).await;
    assert_eq!(s, StatusCode::OK);
    let tools = v.as_array().unwrap();
    let get_passage = tools
        .iter()
        .find(|t| t["name"] == "get_passage")
        .expect("get_passage listed");
    assert_eq!(get_passage["input_schema"]["required"], json!(["ref"]));
    let sp = tools
        .iter()
        .find(|t| t["name"] == "search_passages")
        .expect("search_passages listed");
    for prop in ["byte_budget", "cursor"] {
        assert!(sp["input_schema"]["properties"][prop].is_object(), "{sp}");
    }

    // Unknown tool: frozen 404 {"error": "unknown tool: …"}.
    let (s, _, v) = send(&e, "POST", "/api/v1/tools/nope_tool", Some(json!({}))).await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    assert!(v["error"].as_str().unwrap().contains("unknown tool"), "{v}");

    // Unknown passage ref: still the frozen 502 and text, plus the additive `kind`.
    let (s, _, v) = send(
        &e,
        "POST",
        "/api/v1/tools/get_passage",
        Some(json!({"ref": "doc:99999#p0"})),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_GATEWAY, "{v}");
    assert_eq!(v["error"], "no passage for ref doc:99999#p0", "{v}");
    assert_eq!(v["kind"], "not_found", "{v}");

    // Response-size ceiling on requests: >1 MiB body is rejected, never partially parsed.
    let big = json!({"query": "x".repeat(1_100_000)});
    let (s, _, v) = send(&e, "POST", "/api/v1/tools/web_search", Some(big)).await;
    assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE, "{v}");
}

#[tokio::test]
async fn firecrawl_job_cancel_and_status_golden() {
    let e = env(vec![]).await;
    let url = format!("{}/page", e.site.uri());
    // No job runner: the crawl stays queued, so cancel is deterministic.
    let (s, _, v) = send(&e, "POST", "/v2/crawl", Some(json!({"url": url}))).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    let id = v["id"].as_str().unwrap().to_string();
    let (s, _, v) = send(&e, "GET", &format!("/v2/crawl/{id}"), None).await;
    assert_eq!(s, StatusCode::OK, "{v}");
    assert_eq!(v["success"], true);
    assert!(v["status"].is_string(), "{v}");
    assert!(v["total"].is_number() && v["completed"].is_number(), "{v}");
    let (s, _, v) = send(&e, "DELETE", &format!("/v2/crawl/{id}"), None).await;
    assert_eq!(
        (s, v.clone()),
        (StatusCode::OK, json!({"status": "cancelled"})),
        "{v}"
    );
    let (s, _, v) = send(
        &e,
        "GET",
        "/v2/crawl/00000000-0000-0000-0000-000000000000",
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND, "{v}");
    assert_eq!(v["success"], false);
}
