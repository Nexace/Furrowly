//! Phase 6 API benchmark helper for `scripts/bench-phase6.sh`. Runs the API router in-process
//! (driven with `tower`, no socket) against in-process wiremock sites.
//!
//! - `api_bench batch` makes a 20-URL Firecrawl batch scrape and prints its wall time. The
//!   script samples this process's peak RSS, which includes the wiremock server.
//! - `api_bench render` prints the cold browser launch to first rendered page, the wall time of
//!   10 rendered versus 10 plain scrapes, and the browser's own RSS (an external process).
//!
//! Example-only: the engine may reach loopback (`allow_private` and an egress policy that
//! allows the wiremock site); the shipped binary has no switch for that.

use std::net::SocketAddr;
use std::process::Command;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use axum::body::{Body, to_bytes};
use axum::http::Request;
use furrowly_core::browser::discover::discover;
use furrowly_core::browser::proxy::EgressPolicy;
use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::jobs::runner::JobRunner;
use furrowly_http::{ApiState, router};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

const PORT: u16 = 47615;
const TOKEN: &str = "tok_ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmn";

/// An article of about 20 KB, distinct per `n`.
fn article(n: usize) -> String {
    let mut body = format!(
        "<html><head><title>Bench {n}</title></head><body><article><h1>Bench page {n}</h1>"
    );
    while body.len() < 20_000 {
        body.push_str(&format!(
            "<p>Ownership is the central idea of Rust, page {n}. Every value has a single owner \
             and borrowing is checked at compile time, so programs avoid data races.</p>"
        ));
    }
    body.push_str("</article></body></html>");
    body
}

struct Bench {
    app: axum::Router,
    site: MockServer,
    data_dir: std::path::PathBuf,
    notify: Arc<tokio::sync::Notify>,
    stop: CancellationToken,
    _dir: tempfile::TempDir,
}

async fn open() -> Bench {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/(page|plain|render)/\d+$"))
        .respond_with(|req: &wiremock::Request| {
            let n = req.url.path().rsplit('/').next().unwrap().parse().unwrap();
            ResponseTemplate::new(200).set_body_raw(article(n).into_bytes(), "text/html")
        })
        .mount(&site)
        .await;
    let fixtures = format!(
        "{}/../furrowly-core/tests/fixtures/browser",
        env!("CARGO_MANIFEST_DIR")
    );
    for (name, mime) in [
        ("spa.html", "text/html"),
        ("spa.js", "application/javascript"),
    ] {
        let body = std::fs::read(format!("{fixtures}/{name}")).unwrap();
        Mock::given(method("GET"))
            .and(wiremock::matchers::path(format!("/{name}")))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, mime))
            .mount(&site)
            .await;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    config.crawl.per_host_delay_ms = 0;
    let addr: SocketAddr = *site.address();
    let engine = Arc::new(
        Engine::open_with_options(
            config,
            EngineOptions {
                limits: FetchLimits {
                    allow_private: true,
                    timeout: Duration::from_secs(10),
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
    let notify = Arc::new(tokio::sync::Notify::new());
    let stop = CancellationToken::new();
    drop(JobRunner::start(engine.clone(), notify.clone(), stop.clone()).unwrap());
    let state = ApiState {
        engine,
        token: Arc::new(RwLock::new(TOKEN.to_owned())),
        port: PORT,
        jobs_notify: notify.clone(),
        hook: None,
        last_search: Default::default(),
    };
    Bench {
        app: router(state),
        site,
        data_dir: dir.path().to_path_buf(),
        notify,
        stop,
        _dir: dir,
    }
}

impl Bench {
    async fn call(&self, verb: &str, uri: &str, body: Option<Value>) -> Value {
        let request = Request::builder()
            .method(verb)
            .uri(uri)
            .header("host", format!("127.0.0.1:{PORT}"))
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {TOKEN}"))
            .body(Body::from(body.map(|b| b.to_string()).unwrap_or_default()))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        assert!(status.is_success(), "{verb} {uri}: {status} {value}");
        value
    }

    fn url(&self, p: &str) -> String {
        format!("{}{p}", self.site.uri())
    }

    async fn scrape(&self, p: &str, wait_for: u64) -> Duration {
        let started = Instant::now();
        let v = self
            .call(
                "POST",
                "/v2/scrape",
                Some(json!({"url": self.url(p), "waitFor": wait_for, "storeInCache": false})),
            )
            .await;
        assert!(
            v["data"]["markdown"]
                .as_str()
                .is_some_and(|m| !m.is_empty()),
            "{v}"
        );
        started.elapsed()
    }
}

/// Resident set of every process whose command line mentions the browser profile directory,
/// in MB. `ps` is available on macOS and Linux.
fn browser_rss_mb(profile_dir: &std::path::Path) -> f64 {
    let out = Command::new("ps")
        .args(["-axo", "rss=,command="])
        .output()
        .expect("ps");
    let needle = profile_dir.join("browser").to_string_lossy().into_owned();
    let kib: u64 = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|line| line.contains(&needle))
        .filter_map(|line| line.split_whitespace().next()?.parse::<u64>().ok())
        .sum();
    kib as f64 / 1024.0
}

async fn batch(b: &Bench) {
    let urls: Vec<String> = (0..20).map(|n| b.url(&format!("/page/{n}"))).collect();
    let started = Instant::now();
    let v = b
        .call("POST", "/v2/batch/scrape", Some(json!({"urls": urls})))
        .await;
    let uri = format!("/v2/batch/scrape/{}", v["id"].as_str().unwrap());
    b.notify.notify_one();
    let done = loop {
        let v = b.call("GET", &uri, None).await;
        if v["status"] == "completed" {
            break v;
        }
        assert!(
            started.elapsed() < Duration::from_secs(120),
            "batch stalled: {v}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    println!("batch_urls {}", done["total"]);
    println!("batch_completed {}", done["completed"]);
    println!("batch_elapsed_s {:.2}", started.elapsed().as_secs_f64());
}

async fn render(b: &Bench) {
    if discover(None).is_none() {
        println!("render_skipped no browser");
        return;
    }
    // The first render pays the browser launch.
    let cold = b.scrape("/spa.html", 1).await;
    println!("cold_launch_to_first_render_s {:.2}", cold.as_secs_f64());
    let started = Instant::now();
    for n in 0..10 {
        b.scrape(&format!("/render/{n}"), 1).await;
    }
    let rendered = started.elapsed();
    let started = Instant::now();
    for n in 0..10 {
        b.scrape(&format!("/plain/{n}"), 0).await;
    }
    let plain = started.elapsed();
    println!("render_10_s {:.2}", rendered.as_secs_f64());
    println!("plain_10_s {:.2}", plain.as_secs_f64());
    println!("browser_rss_mb {:.1}", browser_rss_mb(&b.data_dir));
}

#[tokio::main]
async fn main() {
    let mode = std::env::args().nth(1).unwrap_or_default();
    if !matches!(mode.as_str(), "batch" | "render") {
        eprintln!("usage: api_bench batch|render");
        std::process::exit(2);
    }
    let b = open().await;
    match mode.as_str() {
        "batch" => batch(&b).await,
        _ => render(&b).await,
    }
    b.stop.cancel();
}
