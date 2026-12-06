//! Tavily-compatible `POST /search` and `POST /extract`: wiremock DuckDuckGo for live
//! results and a wiremock site for the pages they point at.

use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, Response, StatusCode};
use furrowly_core::browser::proxy::EgressPolicy;
use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::urlnorm::Url;
use furrowly_http::{ApiState, router};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PORT: u16 = 47615;
const TOK: &str = "tok_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmn";

const ALPHA: &str = "<html><head><title>Alpha</title></head><body><article><h1>Alpha</h1>\
<p>Alpha body begins with the word octopus and explains the rust programming language in \
enough detail for extraction to keep this paragraph as the main content of the page. \
Ownership means every value has one owner, and the borrow checker verifies the rules at \
compile time. This second sentence makes the paragraph long enough to survive readability.</p>\
</article></body></html>";

const BETA: &str = "<html><head><title>Beta</title></head><body><article><h1>Beta</h1>\
<p>Beta body talks about borrowing and lifetimes in the rust programming language with \
enough words for extraction to keep this paragraph as the main content of the page. \
A second sentence makes sure the paragraph survives the readability pass.</p>\
</article></body></html>";

struct Env {
    app: Router,
    site: MockServer,
    _ddg: MockServer,
    _dir: TempDir,
}

/// One page of `words` repeated, so each paragraph becomes its own passage.
fn long(words: &str, count: usize) -> String {
    std::iter::repeat_n(words, count)
        .collect::<Vec<_>>()
        .join(" ")
}

fn zebra() -> String {
    format!(
        "<html><head><title>Zebra</title></head><body><article>\
         <p>{}</p><p>{} zebra {}</p><p>{}</p></article></body></html>",
        long("aardvark", 170),
        long("filler", 85),
        long("sentence", 84),
        long("capybara", 170),
    )
}

fn ddg_html(links: &[(String, &str, &str)]) -> String {
    let mut html = String::from("<html><body>");
    for (url, title, snippet) in links {
        html.push_str(&format!(
            "<div class=\"result\"><a class=\"result__a\" href=\"{url}\">{title}</a>\
             <a class=\"result__snippet\">{snippet}</a></div>"
        ));
    }
    html.push_str("</body></html>");
    html
}

async fn env() -> Env {
    let site = MockServer::start().await;
    for (p, body) in [
        ("/a", ALPHA.to_owned()),
        ("/b", BETA.to_owned()),
        ("/zebra", zebra()),
    ] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(body.into_bytes(), "text/html; charset=utf-8"),
            )
            .mount(&site)
            .await;
    }

    let ddg = MockServer::start().await;
    let links = [
        (format!("{}/a", site.uri()), "Alpha", "Alpha snippet"),
        (format!("{}/b", site.uri()), "Beta", "Beta snippet"),
        (
            "https://elsewhere.example/x".to_owned(),
            "Elsewhere",
            "Other site snippet",
        ),
    ];
    Mock::given(method("GET"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(ddg_html(&links).into_bytes(), "text/html; charset=utf-8"),
        )
        .mount(&ddg)
        .await;

    let dir = TempDir::new().unwrap();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        ddg_min_interval_secs: 0,
        ..Config::default()
    };
    let addr: SocketAddr = *site.address();
    let engine = Arc::new(
        Engine::open_with_options(
            config,
            EngineOptions {
                limits: FetchLimits {
                    allow_private: true,
                    timeout: Duration::from_secs(5),
                    ..FetchLimits::default()
                },
                provider_base_override: Some(Url::parse(&format!("{}/html/", ddg.uri())).unwrap()),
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
        engine: engine.clone(),
        token: Arc::new(RwLock::new(TOK.to_string())),
        port: PORT,
        jobs_notify: Arc::new(tokio::sync::Notify::new()),
        hook: None,
    };
    Env {
        app: router(state),
        site,
        _ddg: ddg,
        _dir: dir,
    }
}

fn post(path: &str, token: bool, body: &str) -> Request<Body> {
    let mut b = Request::builder()
        .method("POST")
        .uri(path)
        .header("host", format!("127.0.0.1:{PORT}"))
        .header("content-type", "application/json");
    if token {
        b = b.header("authorization", format!("Bearer {TOK}"));
    }
    b.body(Body::from(body.to_owned())).unwrap()
}

async fn call(app: &Router, path: &str, body: Value) -> (StatusCode, Response<Body>) {
    let resp = app
        .clone()
        .oneshot(post(path, true, &body.to_string()))
        .await
        .unwrap();
    (resp.status(), resp)
}

async fn body_json(resp: Response<Body>) -> Value {
    let b = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&b).unwrap()
}

async fn ok(env: &Env, path: &str, body: Value) -> Value {
    let (status, resp) = call(&env.app, path, body).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resp.headers()["x-furrowly-content"], "untrusted");
    body_json(resp).await
}

#[tokio::test]
async fn search_shape_matches_tavily() {
    let e = env().await;
    let (status, resp) = call(&e.app, "/search", json!({"query": "rust"})).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resp.headers()["x-furrowly-content"], "untrusted");
    let v = body_json(resp).await;

    assert_eq!(v["query"], "rust");
    assert_eq!(v["images"], json!([]));
    assert!(v.get("answer").is_none());
    assert!(v["response_time"].is_number());
    let id = v["request_id"].as_str().unwrap();
    assert_eq!(id.len(), 36, "{id}");
    assert_eq!(id.as_bytes()[14], b'4', "{id}");

    let results = v["results"].as_array().unwrap();
    assert_eq!(results.len(), 3);
    for r in results {
        assert!(r["title"].is_string(), "{r}");
        assert!(r["url"].as_str().unwrap().starts_with("http"));
        assert!(r["content"].is_string(), "{r}");
        let score = r["score"].as_f64().unwrap();
        assert!(score > 0.0 && score <= 1.0, "{r}");
    }
    assert_eq!(results[0]["score"].as_f64(), Some(1.0));
}

#[tokio::test]
async fn search_with_domains_and_time_range() {
    let e = env().await;
    let v = ok(
        &e,
        "/search",
        json!({
            "query": "rust",
            "max_results": 5,
            "include_domains": ["127.0.0.1"],
            "exclude_domains": ["elsewhere.example"],
            "time_range": "week"
        }),
    )
    .await;
    let results = v["results"].as_array().unwrap();
    assert!(!results.is_empty());
    assert!(results.len() <= 2, "{results:?}");
    for r in results {
        assert!(r["url"].as_str().unwrap().starts_with(&e.site.uri()), "{r}");
    }
}

#[tokio::test]
async fn include_raw_content_fetches_pages() {
    let e = env().await;
    let v = ok(
        &e,
        "/search",
        json!({"query": "rust", "max_results": 1, "include_raw_content": "markdown"}),
    )
    .await;
    let results = v["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    let raw = results[0]["raw_content"].as_str().unwrap();
    assert!(raw.contains("Alpha body"), "{raw}");
}

#[tokio::test]
async fn failed_provider_is_named_in_the_notices_header() {
    let e = env().await;
    e._ddg.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&e._ddg)
        .await;
    let (status, resp) = call(&e.app, "/search", json!({"query": "rust"})).await;
    assert_eq!(status, StatusCode::OK);
    let notices = resp.headers()["x-furrowly-notices"].to_str().unwrap();
    assert!(notices.contains("HTTP status 500"), "{notices}");
    assert!(notices.len() <= 512 && notices.is_ascii(), "{notices}");
    let v = body_json(resp).await;
    assert_eq!(v["results"], json!([]));

    // Nothing to say: no header.
    let quiet = env().await;
    let (_, resp) = call(&quiet.app, "/search", json!({"query": "rust"})).await;
    assert!(resp.headers().get("x-furrowly-notices").is_none());
}

#[tokio::test]
async fn include_answer_ignored_header() {
    let e = env().await;
    let (status, resp) = call(
        &e.app,
        "/search",
        json!({"query": "rust", "include_answer": "advanced", "safe_search": true}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resp.headers()["x-furrowly-content"], "untrusted");
    let ignored = resp.headers()["x-furrowly-ignored"].to_str().unwrap();
    assert!(ignored.contains("include_answer"), "{ignored}");
    assert!(ignored.contains("safe_search"), "{ignored}");
    let v = body_json(resp).await;
    assert!(v.get("answer").is_none());
    assert_eq!(v["images"], json!([]));
}

#[tokio::test]
async fn extract_reports_failed_results() {
    let e = env().await;
    let v = ok(
        &e,
        "/extract",
        json!({"urls": [format!("{}/a", e.site.uri()), format!("{}/missing", e.site.uri())]}),
    )
    .await;

    let results = v["results"].as_array().unwrap();
    assert_eq!(results.len(), 1);
    assert!(
        results[0]["raw_content"]
            .as_str()
            .unwrap()
            .contains("Alpha body")
    );

    let failed = v["failed_results"].as_array().unwrap();
    assert_eq!(failed.len(), 1);
    assert!(
        failed[0]["url"].as_str().unwrap().ends_with("/missing"),
        "{failed:?}"
    );
    let error = failed[0]["error"].as_str().unwrap();
    assert!(!error.is_empty() && error.len() < 300, "{error}");
}

#[tokio::test]
async fn extract_query_reranks_chunks() {
    let e = env().await;
    let v = ok(
        &e,
        "/extract",
        json!({
            "urls": format!("{}/zebra", e.site.uri()),
            "query": "zebra",
            "chunks_per_source": 1
        }),
    )
    .await;
    let content = v["results"][0]["raw_content"].as_str().unwrap();
    assert!(content.contains("zebra"), "{content}");
    assert!(!content.contains("aardvark"), "{content}");
}

#[tokio::test]
async fn extract_more_than_20_urls_400() {
    let e = env().await;
    let urls: Vec<String> = (0..21).map(|i| format!("{}/a?{i}", e.site.uri())).collect();
    let (status, resp) = call(&e.app, "/extract", json!({"urls": urls})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let v = body_json(resp).await;
    assert!(v["detail"]["error"].is_string(), "{v}");
}

#[tokio::test]
async fn body_api_key_auth_works() {
    let e = env().await;
    let body = json!({"query": "rust", "api_key": TOK}).to_string();
    let resp = e
        .app
        .clone()
        .oneshot(post("/search", false, &body))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(body_json(resp).await["query"], "rust");
}

#[tokio::test]
async fn request_without_token_is_401() {
    let e = env().await;
    for p in ["/search", "/extract"] {
        let resp = e.app.clone().oneshot(post(p, false, "{}")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let v = body_json(resp).await;
        assert!(v["detail"]["error"].is_string(), "{v}");
    }
}

#[tokio::test]
async fn validation_errors_use_422_detail_list() {
    let e = env().await;

    let (status, resp) = call(
        &e.app,
        "/search",
        json!({"query": "rust", "max_results": 21}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let v = body_json(resp).await;
    let detail = v["detail"].as_array().unwrap();
    assert_eq!(detail[0]["loc"], json!(["body", "max_results"]));
    assert!(detail[0]["msg"].is_string());

    let resp = e
        .app
        .clone()
        .oneshot(post("/search", true, "{not json"))
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert!(body_json(resp).await["detail"].is_array());

    let (status, resp) = call(&e.app, "/search", json!({"query": "rust"})).await;
    assert_eq!(status, StatusCode::OK);
    assert!(body_json(resp).await.get("detail").is_none());

    let (status, resp) = call(
        &e.app,
        "/search",
        json!({"query": "rust", "language": "klingon"}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let v = body_json(resp).await;
    assert_eq!(v["detail"][0]["loc"], json!(["body", "language"]));
    assert!(v["detail"][0]["msg"].as_str().unwrap().contains("language"));
}
