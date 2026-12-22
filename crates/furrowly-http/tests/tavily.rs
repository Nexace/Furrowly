//! Tavily-compatible `POST /search` and `POST /extract`: a wiremock SearXNG for live
//! results and a wiremock site for the pages they point at.

use std::net::SocketAddr;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::{Request, Response, StatusCode};
use furrowly_core::browser::proxy::EgressPolicy;
use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_http::{ApiState, router};
use furrowly_testkit::searxng_response;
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
    live: MockServer,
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

async fn env() -> Env {
    env_with(None).await
}

/// Bidi overrides and isolates, zero-width, Unicode tags, C0 controls: everything
/// `research::sanitize` strips.
const HOSTILE_CHARS: [char; 8] = [
    '\u{202E}',
    '\u{2066}',
    '\u{200B}',
    '\u{FEFF}',
    '\u{E0041}',
    '\u{7}',
    '\u{1B}',
    '\u{2028}',
];

fn hostile_page() -> String {
    let h: String = HOSTILE_CHARS.iter().collect();
    format!(
        "<html><head><title>Ti{h}tle</title></head><body><article><h1>Hostile{h} page</h1>\
<p>Hostile body{h} explains the rust programming language in enough detail for extraction \
to keep this paragraph as the main content of the page. Ownership means every value has one \
owner,{h} and the borrow checker verifies the rules at compile time.</p></article></body></html>"
    )
}

/// Panics if any string (or key) in `v` holds a character `research::sanitize` strips.
fn assert_clean(v: &Value) {
    match v {
        Value::String(s) => assert!(
            !s.chars().any(|c| HOSTILE_CHARS.contains(&c)),
            "unsanitized text: {s:?}"
        ),
        Value::Array(a) => a.iter().for_each(assert_clean),
        Value::Object(o) => o.iter().for_each(|(k, v)| {
            assert_clean(&Value::String(k.clone()));
            assert_clean(v);
        }),
        _ => {}
    }
}

#[tokio::test]
async fn page_and_provider_text_is_sanitized() {
    let e = env().await;
    let v = ok(&e, "/search", json!({"query": "rust"})).await;
    let results = v["results"].as_array().unwrap();
    assert!(results.iter().any(|r| r["title"] == "Elsewhere"), "{v}");
    assert!(
        results.iter().any(|r| r["content"] == "Other site snippet"),
        "{v}"
    );
    assert_clean(&v);
    for format in ["markdown", "text"] {
        let url = format!("{}/h", e.site.uri());
        let v = ok(&e, "/extract", json!({"urls": [url], "format": format})).await;
        let raw = v["results"][0]["raw_content"].as_str().unwrap();
        assert!(raw.contains("Hostile body"), "{raw}");
        assert_clean(&v);
    }
}

/// The env with `llm.base_url` pointing at `llm`, when given.
async fn env_with(llm: Option<&MockServer>) -> Env {
    let site = MockServer::start().await;
    for (p, body) in [
        ("/a", ALPHA.to_owned()),
        ("/b", BETA.to_owned()),
        ("/zebra", zebra()),
        ("/h", hostile_page()),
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

    let live = MockServer::start().await;
    let links = [
        (
            format!("{}/a", site.uri()),
            "Alpha".to_owned(),
            "Alpha snippet".to_owned(),
        ),
        (
            format!("{}/b", site.uri()),
            "Beta".to_owned(),
            "Beta snippet".to_owned(),
        ),
        (
            "https://elsewhere.example/x".to_owned(),
            // Hostile text from the provider: sanitized on the way out.
            "Else\u{202E}where\u{E0041}".to_owned(),
            "Other\u{200B} site\u{2066} snippet\u{7}".to_owned(),
        ),
    ];
    Mock::given(method("GET"))
        .respond_with(searxng_response(&links))
        .mount(&live)
        .await;

    let dir = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        providers: vec![ProviderConfig::Searxng {
            base_url: live.uri(),
        }],
        ..Config::default()
    };
    if let Some(llm) = llm {
        config.llm.base_url = Some(format!("{}/v1", llm.uri()).parse().unwrap());
        config.llm.model = Some("test-model".into());
        config.llm.timeout_secs = 5;
    }
    let secrets = dir.path().join("credentials.toml");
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
                egress_policy: EgressPolicy {
                    allow: vec![addr],
                    ..EgressPolicy::default()
                },
                ..EngineOptions::default()
            },
        )
        .await
        .unwrap()
        .with_secrets_file(secrets),
    );
    let state = ApiState {
        engine: engine.clone(),
        token: Arc::new(RwLock::new(TOK.to_string())),
        port: PORT,
        jobs_notify: Arc::new(tokio::sync::Notify::new()),
        hook: None,
        last_search: Default::default(),
    };
    Env {
        app: router(state),
        site,
        live,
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
    e.live.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&e.live)
        .await;
    let (status, resp) = call(&e.app, "/search", json!({"query": "rust"})).await;
    assert_eq!(status, StatusCode::OK);
    let notices = resp.headers()["x-furrowly-notices"].to_str().unwrap();
    assert!(notices.contains("HTTP status 500"), "{notices}");
    assert!(
        notices.contains("SearXNG: outage"),
        "the degraded class propagates: {notices}"
    );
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
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let v = body_json(resp).await;
    assert!(
        v["detail"]["error"].as_str().unwrap().contains("language"),
        "{v}"
    );

    let (status, resp) = call(
        &e.app,
        "/search",
        json!({"query": "rust", "country": "not-a-country"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let v = body_json(resp).await;
    assert!(
        v["detail"]["error"].as_str().unwrap().contains("country"),
        "{v}"
    );
}

fn llm_reply(answer: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({"choices": [{"message":
        {"content": json!({"answer": answer}).to_string()}}]}))
}

#[tokio::test]
async fn tavily_include_answer_with_mock_llm() {
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(llm_reply(
            "Rust uses ownership [S1] and borrowing [S2]. ![x](https://evil.example/p.png?q=1) \
             See [more](https://evil.example/l) [S9]",
        ))
        .expect(2)
        .mount(&llm)
        .await;
    let e = env_with(Some(&llm)).await;
    for include in [json!(true), json!("advanced")] {
        let (status, resp) = call(
            &e.app,
            "/search",
            json!({"query": "rust", "include_answer": include}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resp.headers()["x-furrowly-content"], "untrusted");
        assert!(resp.headers().get("x-furrowly-ignored").is_none());
        let v = body_json(resp).await;
        let answer = v["answer"].as_str().unwrap();
        assert!(answer.contains("[1]") && answer.contains("[2]"), "{answer}");
        // Injected image and link markup, a foreign URL and an unknown citation are gone.
        for bad in ["evil", "![", "](", "[S", "[9]"] {
            assert!(!answer.contains(bad), "{bad} in {answer}");
        }
        assert_eq!(v["results"].as_array().unwrap().len(), 3);
    }
}

#[tokio::test]
async fn tavily_include_answer_without_llm_unchanged() {
    let e = env().await;
    let (status, resp) = call(
        &e.app,
        "/search",
        json!({"query": "rust", "include_answer": "basic"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resp.headers()["x-furrowly-content"], "untrusted");
    assert!(
        resp.headers()["x-furrowly-ignored"]
            .to_str()
            .unwrap()
            .contains("include_answer")
    );
    let v = body_json(resp).await;
    assert!(v.get("answer").is_none());
    assert_eq!(v["results"].as_array().unwrap().len(), 3);
}

#[tokio::test]
async fn no_llm_call_without_config() {
    // No `llm.base_url`: nothing can be sent; an answer request is a notice and no answer.
    // (That no request is made without the flag is `answer_only_attempted_when_asked`.)
    let e = env().await;
    let (_, resp) = call(
        &e.app,
        "/search",
        json!({"query": "rust", "include_answer": "advanced"}),
    )
    .await;
    let notices = resp.headers()["x-furrowly-notices"].to_str().unwrap();
    assert!(
        notices.contains("include_answer needs llm.base_url"),
        "{notices}"
    );
    assert!(body_json(resp).await.get("answer").is_none());
}

#[tokio::test]
async fn answer_only_attempted_when_asked() {
    let llm = MockServer::start().await;
    Mock::given(wiremock::matchers::any())
        .respond_with(llm_reply("x [S1]"))
        .expect(0)
        .mount(&llm)
        .await;
    let e = env_with(Some(&llm)).await;
    for body in [
        json!({"query": "rust"}),
        json!({"query": "rust", "include_answer": false}),
        json!({"query": "rust", "include_answer": null}),
    ] {
        let v = ok(&e, "/search", body).await;
        assert!(v.get("answer").is_none());
    }
}

/// Mounts `/slow` on `server`, answering after `delay`.
async fn mount_slow(server: &MockServer, delay: Duration) {
    Mock::given(method("GET"))
        .and(path("/slow"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(ALPHA.as_bytes().to_vec(), "text/html; charset=utf-8")
                .set_delay(delay),
        )
        .mount(server)
        .await;
}

#[tokio::test]
async fn extract_timeout_is_end_to_end_and_reports_budget_exhausted() {
    let e = env().await;
    mount_slow(&e.site, Duration::from_secs(3)).await;
    let mut urls = vec![format!("{}/a", e.site.uri())];
    for i in 0..5 {
        urls.push(format!("{}/slow?n={i}", e.site.uri()));
    }
    let started = std::time::Instant::now();
    let v = ok(&e, "/extract", json!({"urls": urls, "timeout": 1.0})).await;
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_millis(2_000), "{elapsed:?}");
    let results = v["results"].as_array().unwrap();
    assert_eq!(results.len(), 1, "{v}");
    assert!(results[0]["url"].as_str().unwrap().ends_with("/a"));
    let failed = v["failed_results"].as_array().unwrap();
    assert_eq!(failed.len(), 5, "{v}");
    for f in failed {
        assert_eq!(f["status"], "budget_exhausted", "{f}");
        assert_eq!(f["retryable"], true, "{f}");
    }
}

#[tokio::test]
async fn search_timeout_is_end_to_end_with_a_notice() {
    let e = env().await;
    e.live.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3)))
        .mount(&e.live)
        .await;
    let started = std::time::Instant::now();
    let (status, resp) = call(&e.app, "/search", json!({"query": "rust", "timeout": 1})).await;
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_millis(2_000), "{elapsed:?}");
    assert_eq!(status, StatusCode::OK);
    let notices = resp.headers()["x-furrowly-notices"].to_str().unwrap();
    assert!(notices.contains("budget_exhausted"), "{notices}");
    assert!(resp.headers().get("x-furrowly-ignored").is_none());
    let v = body_json(resp).await;
    assert_eq!(v["results"], json!([]));
}

#[tokio::test]
async fn search_timeout_keeps_results_when_raw_content_runs_late() {
    let e = env().await;
    mount_slow(&e.site, Duration::from_secs(3)).await;
    e.live.reset().await;
    let hits = [
        (
            format!("{}/a", e.site.uri()),
            "Alpha".to_owned(),
            "Alpha snippet".to_owned(),
        ),
        (
            format!("{}/slow", e.site.uri()),
            "Slow".to_owned(),
            "Slow snippet".to_owned(),
        ),
    ];
    Mock::given(method("GET"))
        .respond_with(searxng_response(&hits))
        .mount(&e.live)
        .await;
    let started = std::time::Instant::now();
    let (status, resp) = call(
        &e.app,
        "/search",
        json!({"query": "rust", "timeout": 1, "include_raw_content": true}),
    )
    .await;
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_millis(2_000), "{elapsed:?}");
    assert_eq!(status, StatusCode::OK);
    let notices = resp.headers()["x-furrowly-notices"].to_str().unwrap();
    assert!(notices.contains("budget_exhausted"), "{notices}");
    let v = body_json(resp).await;
    let results = v["results"].as_array().unwrap();
    assert_eq!(results.len(), 2, "{v}");
    assert!(
        results[0]["raw_content"]
            .as_str()
            .unwrap()
            .contains("Alpha body")
    );
    assert!(
        results[1].get("raw_content").is_none_or(Value::is_null),
        "{v}"
    );
}

#[tokio::test]
async fn search_out_of_range_timeout_is_clamped_not_refused() {
    let e = env().await;
    for timeout in [json!(120), json!(61), json!(0), json!(-5), json!(0.25)] {
        let (status, resp) = call(
            &e.app,
            "/search",
            json!({"query": "rust", "timeout": timeout}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "timeout {timeout}");
        assert!(
            resp.headers().get("x-furrowly-ignored").is_none(),
            "timeout {timeout}"
        );
    }
    // A low value is clamped up to 1 s: the request is still cut at about 1 s.
    e.live.reset().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(3)))
        .mount(&e.live)
        .await;
    let started = std::time::Instant::now();
    let (status, resp) = call(&e.app, "/search", json!({"query": "rust", "timeout": 0})).await;
    let elapsed = started.elapsed();
    assert_eq!(status, StatusCode::OK);
    assert!(elapsed >= Duration::from_millis(900), "{elapsed:?}");
    assert!(elapsed < Duration::from_millis(2_000), "{elapsed:?}");
    let notices = resp.headers()["x-furrowly-notices"].to_str().unwrap();
    assert!(notices.contains("budget_exhausted"), "{notices}");
}

#[tokio::test]
async fn search_non_numeric_timeout_is_ignored_not_refused() {
    let e = env().await;
    for timeout in [json!("x"), json!(true), json!({"s": 1}), json!([1])] {
        let (status, resp) = call(
            &e.app,
            "/search",
            json!({"query": "rust", "timeout": timeout}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "timeout {timeout}");
        let ignored = resp.headers()["x-furrowly-ignored"].to_str().unwrap();
        assert!(ignored.contains("timeout"), "{ignored}");
        assert!(resp.headers().get("x-furrowly-notices").is_none());
    }
}
