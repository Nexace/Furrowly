//! The embedding backlog against `fake_rerank_worker --task embed` (built with escargot): one
//! BLAKE3-derived unit vector per word, averaged, so texts sharing words are closer. A fake
//! installed model is a `manifest.sha256` plus empty listed files.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineError, EngineOptions};
use furrowly_core::governor::{FixedPower, PowerState};
use furrowly_core::rerank::RerankerState;
use furrowly_core::semantic::codec::DIMS;
use furrowly_core::semantic::embed::{Embedder, EmbedderSpec, SemanticError};
use furrowly_core::store::{DocSource, NewDocument, Store};
use furrowly_core::urlnorm::Url;
use tempfile::TempDir;

const MODEL: &str = "minilm-l6-embed-int8";

static FAKE: LazyLock<PathBuf> = LazyLock::new(|| {
    escargot::CargoBuild::new()
        .package("furrowly-testkit")
        .bin("fake_rerank_worker")
        .current_release()
        .current_target()
        .run()
        .expect("build fake_rerank_worker")
        .path()
        .to_path_buf()
});

const DOCS: [(&str, &str); 3] = [
    ("https://one.example/a", "sourdough bread baking guide"),
    ("https://two.example/b", "corporate tax filing deadline"),
    ("https://three.example/c", "async rust runtime tasks"),
];

fn doc(url: &str, text: &str) -> NewDocument {
    NewDocument {
        url: Url::parse(url).unwrap(),
        title: text.to_owned(),
        markdown: text.to_owned(),
        text: text.to_owned(),
        passages: vec![text.to_owned()],
        fetched_at: 100,
        source: DocSource::AgentFetch,
    }
}

fn open_store(dir: &Path) -> Store {
    Store::open(&dir.join("furrowly.db")).unwrap()
}

fn install_fake_model(dir: &Path) -> PathBuf {
    let model = dir.join("models").join(MODEL);
    std::fs::create_dir_all(&model).unwrap();
    std::fs::write(model.join("model.onnx"), b"").unwrap();
    std::fs::write(
        model.join("manifest.sha256"),
        format!("{}  model.onnx\n", "0".repeat(64)),
    )
    .unwrap();
    model
}

struct Env {
    engine: Engine,
    dir: TempDir,
}

/// Semantic search on with the fake worker (`mode`: `FAKE_RERANK_MODE`, None for the default);
/// three documents seeded, the model installed unless `installed` is false.
async fn env(mode: Option<&str>, installed: bool, power: PowerState) -> Env {
    env_with(mode, installed, power, None, Vec::new()).await
}

/// [`env`] with `semantic.timeout_ms` and more worker environment.
async fn env_with(
    mode: Option<&str>,
    installed: bool,
    power: PowerState,
    timeout_ms: Option<u64>,
    extra_env: Vec<(String, String)>,
) -> Env {
    let dir = TempDir::new().unwrap();
    {
        let mut store = open_store(dir.path());
        for (url, text) in DOCS {
            store.upsert(&doc(url, text)).unwrap();
        }
    }
    if installed {
        install_fake_model(dir.path());
    }
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    config.semantic.enabled = true;
    if let Some(ms) = timeout_ms {
        config.semantic.timeout_ms = ms;
    }
    let engine = Engine::open_with_options(
        config,
        EngineOptions {
            power: Arc::new(FixedPower(power)),
            ..EngineOptions::default()
        },
    )
    .await
    .unwrap();
    let mut env: Vec<(String, String)> = mode
        .map(|m| vec![("FAKE_RERANK_MODE".to_owned(), m.to_owned())])
        .unwrap_or_default();
    env.extend(extra_env);
    Env {
        engine: engine.with_semantic_worker(FAKE.clone(), env),
        dir,
    }
}

fn backlog(e: &Env) -> usize {
    open_store(e.dir.path())
        .embed_backlog(MODEL, 100)
        .unwrap()
        .len()
}

fn embedder_within(dir: &Path, timeout: Duration, env: Vec<(String, String)>) -> Embedder {
    Embedder::new(EmbedderSpec {
        exe: FAKE.clone(),
        model_dir: dir.join("models").join(MODEL),
        idle_unload: Duration::from_secs(60),
        timeout,
    })
    .with_env(env)
}

fn embedder(dir: &Path, env: Vec<(String, String)>) -> Embedder {
    embedder_within(dir, Duration::from_secs(10), env)
}

#[tokio::test]
async fn backlog_tick_embeds_and_is_idempotent() {
    let e = env(None, true, PowerState::default()).await;
    assert!(e.engine.semantic_active());
    assert_eq!(backlog(&e), 3);
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 3);
    assert_eq!(backlog(&e), 0);
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 0);

    // The stored vectors belong to the right documents: a query sharing words finds its page.
    let store = open_store(e.dir.path());
    assert_eq!(store.vector_stats(MODEL).unwrap().0, 3);
    let query = embedder(e.dir.path(), Vec::new())
        .embed(&["async rust".to_owned()])
        .await
        .unwrap();
    let hits = store.vector_search(MODEL, &query[0], 3, None).unwrap();
    let top = store
        .doc_by_url(&Url::parse(DOCS[2].0).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(hits[0].0, top.id);
}

#[tokio::test]
async fn tick_respects_the_per_tick_limit() {
    let e = env(None, true, PowerState::default()).await;
    assert_eq!(e.engine.embed_backlog_tick(2).await.unwrap(), 2);
    assert_eq!(backlog(&e), 1);
    assert_eq!(e.engine.embed_backlog_tick(2).await.unwrap(), 1);
}

#[tokio::test]
async fn changed_doc_is_re_embedded() {
    let e = env(None, true, PowerState::default()).await;
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 3);
    open_store(e.dir.path())
        .upsert(&doc(DOCS[0].0, "entirely new words about gardening"))
        .unwrap();
    assert_eq!(backlog(&e), 1);
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 1);
    assert_eq!(backlog(&e), 0);
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 0);
}

#[tokio::test]
async fn empty_document_leaves_the_backlog_with_an_empty_blob() {
    let e = env(None, true, PowerState::default()).await;
    {
        let mut store = open_store(e.dir.path());
        let mut empty = doc("https://empty.example/", "");
        empty.passages = Vec::new();
        store.upsert(&empty).unwrap();
    }
    assert_eq!(backlog(&e), 4);
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 4);
    assert_eq!(backlog(&e), 0);
    let (docs, bytes) = open_store(e.dir.path()).vector_stats(MODEL).unwrap();
    assert_eq!(docs, 4);
    assert_eq!(bytes, 3 * (4 + DIMS) as u64);
}

#[tokio::test]
async fn missing_worker_is_error_not_panic() {
    let e = env(None, true, PowerState::default()).await;
    let engine = e
        .engine
        .with_semantic_worker(e.dir.path().join("no-such-worker"), Vec::new());
    let err = engine.embed_backlog_tick(16).await.unwrap_err();
    assert!(
        matches!(err, EngineError::Semantic(SemanticError::WorkerMissing(_))),
        "{err:?}"
    );
    // A missing program is not a worker failure: nothing was stored, nothing is turned off.
    assert!(engine.semantic_active());
    assert_eq!(open_store(e.dir.path()).vector_stats(MODEL).unwrap().0, 0);
}

#[tokio::test]
async fn model_not_installed_is_error_not_panic() {
    let e = env(None, false, PowerState::default()).await;
    assert!(!e.engine.semantic_active());
    let err = e.engine.embed_backlog_tick(16).await.unwrap_err();
    assert!(
        matches!(err, EngineError::Semantic(SemanticError::NotInstalled(_))),
        "{err:?}"
    );
}

#[tokio::test]
async fn semantic_off_in_config_is_refused() {
    let dir = TempDir::new().unwrap();
    install_fake_model(dir.path());
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    let engine = Engine::open_with_options(config, EngineOptions::default())
        .await
        .unwrap()
        .with_semantic_worker(FAKE.clone(), Vec::new());
    assert!(!engine.semantic_active());
    let err = engine.embed_backlog_tick(16).await.unwrap_err();
    assert!(
        matches!(err, EngineError::Semantic(SemanticError::Disabled)),
        "{err:?}"
    );
}

#[tokio::test]
async fn three_failures_turn_semantic_off() {
    let e = env(Some("crash"), true, PowerState::default()).await;
    for _ in 0..3 {
        assert!(e.engine.semantic_active());
        let err = e.engine.embed_backlog_tick(16).await.unwrap_err();
        assert!(
            matches!(err, EngineError::Semantic(SemanticError::Crashed(_))),
            "{err:?}"
        );
    }
    assert!(!e.engine.semantic_active());
    let err = e.engine.embed_backlog_tick(16).await.unwrap_err();
    assert!(
        matches!(err, EngineError::Semantic(SemanticError::Off(_))),
        "{err:?}"
    );
    assert_eq!(backlog(&e), 3);
}

#[tokio::test]
async fn paused_tick_does_nothing() {
    // On battery with the default `pause_on_battery`. The worker would crash if it were asked.
    let on_battery = PowerState {
        on_battery: true,
        ..PowerState::default()
    };
    let e = env(Some("crash"), true, on_battery).await;
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 0);
    assert_eq!(backlog(&e), 3);
    assert!(e.engine.semantic_active());
}

#[tokio::test]
async fn worker_returning_wrong_dims_is_a_protocol_error() {
    let e = env(Some("bad_dims"), true, PowerState::default()).await;
    let err = e.engine.embed_backlog_tick(16).await.unwrap_err();
    assert!(
        matches!(err, EngineError::Semantic(SemanticError::Protocol(_))),
        "{err:?}"
    );
    assert_eq!(backlog(&e), 3, "nothing stored from a bad reply");
    // Each of the three documents was a failure, so the worker is turned off.
    assert!(!e.engine.semantic_active());
}

#[tokio::test]
async fn embedder_batches_past_the_worker_limit_and_never_spawns_for_nothing() {
    let dir = TempDir::new().unwrap();
    install_fake_model(dir.path());
    let embedder = embedder(dir.path(), Vec::new());
    assert!(embedder.embed(&[]).await.unwrap().is_empty());
    assert_eq!(embedder.state(), RerankerState::Idle);
    // 70 texts: the worker accepts 64 per request, so the client must split them.
    let texts: Vec<String> = (0..70).map(|i| format!("word{i}")).collect();
    let vectors = embedder.embed(&texts).await.unwrap();
    assert_eq!(vectors.len(), 70);
    assert!(vectors.iter().all(|v| v.len() == DIMS));
    // Order is kept: the same text embeds to the same vector at another position.
    let again = embedder.embed(&texts[69..]).await.unwrap();
    assert_eq!(again[0], vectors[69]);
}

#[tokio::test]
async fn alias_env_reaches_the_worker_only_through_with_env() {
    let dir = TempDir::new().unwrap();
    install_fake_model(dir.path());
    let plain = embedder(dir.path(), Vec::new());
    let aliased = embedder(
        dir.path(),
        vec![("FURROWLY_FAKE_EMBED_ALIAS".into(), "automobile=car".into())],
    );
    let (car, auto) = (["car".to_owned()], ["automobile".to_owned()]);
    let plain_car = plain.embed(&car).await.unwrap();
    assert_ne!(plain_car, plain.embed(&auto).await.unwrap());
    assert_eq!(plain_car, aliased.embed(&auto).await.unwrap());
}

#[tokio::test]
async fn backlog_batches_outlast_the_query_timeout() {
    let slow = vec![("FAKE_RERANK_DELAY_MS".to_owned(), "300".to_owned())];
    // semantic.timeout_ms = 100 would time out a 300 ms reply, but the backlog waits longer.
    let e = env_with(None, true, PowerState::default(), Some(100), slow.clone()).await;
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 3);
    assert!(e.engine.semantic_active());

    // The query path keeps the configured timeout; the document path has the floor.
    let embedder = embedder_within(e.dir.path(), Duration::from_millis(100), slow);
    let text = ["async rust".to_owned()];
    assert_eq!(
        embedder.embed(&text).await.unwrap_err(),
        SemanticError::Timeout
    );
    assert_eq!(embedder.embed_documents(&text).await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_poison_document_is_skipped_and_the_tick_goes_on() {
    let e = env_with(
        None,
        true,
        PowerState::default(),
        None,
        vec![("FAKE_EMBED_POISON".into(), "poison".into())],
    )
    .await;
    // Stored last, so first in the backlog.
    open_store(e.dir.path())
        .upsert(&doc("https://bad.example/p", "a poison page"))
        .unwrap();
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 3);
    assert_eq!(backlog(&e), 1, "only the poison document is left");
    // Skipped from now on: it is not tried (and counted as a failure) again, so semantic
    // search stays on however many ticks follow.
    for _ in 0..4 {
        assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 0);
    }
    assert!(e.engine.semantic_active());
}

#[tokio::test]
async fn a_crashing_document_ends_the_tick_and_is_skipped_after() {
    let marker = TempDir::new().unwrap();
    let marker = marker.path().join("crashed");
    // The worker crashes on its first request only.
    let e = env_with(
        Some("crash_once"),
        true,
        PowerState::default(),
        None,
        vec![(
            "FAKE_RERANK_MARKER".into(),
            marker.to_string_lossy().into_owned(),
        )],
    )
    .await;
    let err = e.engine.embed_backlog_tick(16).await.unwrap_err();
    assert!(
        matches!(err, EngineError::Semantic(SemanticError::Crashed(_))),
        "{err:?}"
    );
    // The crashed document is skipped; the other two go through.
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 2);
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 0);
    assert_eq!(backlog(&e), 1);
    assert!(e.engine.semantic_active());
}

#[test]
fn off_error_message_has_no_worker_text() {
    let e = EngineError::Semantic(SemanticError::Off("exit code 3: /Users/me/x".into()));
    assert_eq!(
        e.public_message(),
        "semantic search turned off for this process after repeated worker failures"
    );
}

// --- similar ---

use furrowly_core::engine::NO_PROVIDER_NOTICE;
use furrowly_core::fetch::FetchLimits;
use furrowly_core::semantic::similar::{SimilarMethod, SimilarRequest};
use furrowly_core::worker::Isolation;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const RUST_A: (&str, &str) = (
    "https://a.example/rust-async",
    "Rust async runtime guide: tokio executor schedules futures and tasks, await points yield",
);
const RUST_B: (&str, &str) = (
    "https://b.example/rust-futures",
    "Understanding rust futures: async await state machines, executor polls tasks on a tokio runtime",
);
const RUST_C: (&str, &str) = (
    "https://c.example/rust-executor",
    "Building a rust async executor from scratch: tasks, futures polling and a tokio style runtime",
);
const OTHERS: [(&str, &str); 3] = [
    (
        "https://d.example/bread",
        "Sourdough bread baking: flour water salt starter dough proof oven crust",
    ),
    (
        "https://e.example/tax",
        "Corporate tax filing deadline: income deductions quarterly returns accountant",
    ),
    (
        "https://f.example/garden",
        "Garden tomatoes watering schedule: soil compost sunlight seedlings",
    ),
];

/// An engine over a store seeded with `docs`; loopback pages fetchable when `allow_private`.
/// `semantic` turns on the fake embedder (model installed) and embeds the backlog.
async fn similar_env(
    dir: &TempDir,
    docs: &[(&str, &str)],
    semantic: bool,
    allow_private: bool,
) -> Engine {
    {
        let mut store = open_store(dir.path());
        for (url, text) in docs {
            store.upsert(&doc(url, text)).unwrap();
        }
    }
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    if semantic {
        install_fake_model(dir.path());
        config.semantic.enabled = true;
    }
    let engine = Engine::open_with_options(
        config,
        EngineOptions {
            limits: FetchLimits {
                allow_private,
                timeout: Duration::from_secs(5),
                ..FetchLimits::default()
            },
            isolation: Isolation::InProcess,
            ..EngineOptions::default()
        },
    )
    .await
    .unwrap();
    if !semantic {
        return engine;
    }
    let engine = engine.with_semantic_worker(FAKE.clone(), Vec::new());
    engine.embed_backlog_tick(64).await.unwrap();
    engine
}

fn local_only(url: &str) -> SimilarRequest {
    SimilarRequest {
        url: url.to_owned(),
        include_web: false,
        ..SimilarRequest::default()
    }
}

fn found(similar: &furrowly_core::semantic::similar::Similar) -> Vec<String> {
    similar
        .results
        .iter()
        .map(|r| r.url.as_str().to_owned())
        .collect()
}

fn sorted(mut urls: Vec<String>) -> Vec<String> {
    urls.sort();
    urls
}

fn article(text: &str) -> String {
    format!(
        "<html><head><title>Rust page</title></head><body><article><h1>Rust page</h1>\
         <p>{text}</p></article></body></html>"
    )
}

async fn page_site(body: &str) -> (MockServer, String) {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(body.as_bytes().to_vec(), "text/html; charset=utf-8"),
        )
        .mount(&server)
        .await;
    let url = format!("{}/page", server.uri());
    (server, url)
}

/// Requests for the page itself (indexing also reads robots.txt).
async fn page_requests(site: &MockServer) -> usize {
    site.received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/page")
        .count()
}

fn six_docs() -> Vec<(&'static str, &'static str)> {
    [RUST_A, RUST_B, RUST_C].into_iter().chain(OTHERS).collect()
}

#[tokio::test]
async fn terms_method_without_model() {
    let dir = TempDir::new().unwrap();
    let engine = similar_env(&dir, &six_docs(), false, false).await;
    assert!(!engine.semantic_active());

    let similar = engine
        .find_similar(&local_only(RUST_A.0), true)
        .await
        .unwrap();
    assert_eq!(similar.method, SimilarMethod::Terms);
    assert_eq!(
        sorted(found(&similar)),
        sorted(vec![RUST_B.0.to_owned(), RUST_C.0.to_owned()])
    );

    // The web half with no provider configured only adds the notice; local results stay.
    let web = engine
        .find_similar(
            &SimilarRequest {
                url: RUST_A.0.to_owned(),
                ..SimilarRequest::default()
            },
            true,
        )
        .await
        .unwrap();
    assert_eq!(sorted(found(&web)), sorted(found(&similar)));
    assert!(
        web.notices.iter().any(|n| n == NO_PROVIDER_NOTICE),
        "{:?}",
        web.notices
    );
    assert_eq!(serde_json::to_value(web.method).unwrap(), "terms");
}

#[tokio::test]
async fn similar_is_no_access_signal() {
    let dir = TempDir::new().unwrap();
    let engine = similar_env(&dir, &six_docs(), false, false).await;
    let db = rusqlite::Connection::open(dir.path().join("furrowly.db")).unwrap();
    db.execute(
        "UPDATE documents SET last_accessed = 5, access_count = 0",
        [],
    )
    .unwrap();
    let similar = engine
        .find_similar(&local_only(RUST_A.0), true)
        .await
        .unwrap();
    assert_eq!(similar.results.len(), 2);
    let touched: i64 = db
        .query_row(
            "SELECT count(*) FROM documents WHERE last_accessed != 5 OR access_count != 0",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(touched, 0);
}

#[tokio::test]
async fn vector_method_without_passages_falls_back_to_terms_with_a_notice() {
    let dir = TempDir::new().unwrap();
    let engine = similar_env(&dir, &[RUST_B], true, false).await;
    {
        let mut store = open_store(dir.path());
        let mut empty = doc("https://empty.example/", "");
        empty.passages = Vec::new();
        store.upsert(&empty).unwrap();
    }
    engine.embed_backlog_tick(16).await.unwrap();
    let similar = engine
        .find_similar(&local_only("https://empty.example/"), true)
        .await
        .unwrap();
    assert_eq!(similar.method, SimilarMethod::Terms);
    assert!(
        similar.notices.iter().any(|n| n.contains("no passages")),
        "{:?}",
        similar.notices
    );
}

#[tokio::test]
async fn vector_method_with_fake_embedder() {
    let dir = TempDir::new().unwrap();
    let docs = [
        ("https://x.example/a", "async rust runtime tasks"),
        (
            "https://y.example/b",
            "async rust futures runtime scheduler",
        ),
        ("https://z.example/c", "sourdough bread baking guide"),
        ("https://w.example/d", "corporate tax filing deadline"),
    ];
    let engine = similar_env(&dir, &docs, true, false).await;
    assert!(engine.semantic_active());

    let similar = engine
        .find_similar(&local_only("https://x.example/a"), true)
        .await
        .unwrap();
    assert_eq!(similar.method, SimilarMethod::Vector);
    let urls = found(&similar);
    assert_eq!(urls[0], "https://y.example/b", "{urls:?}");
    assert!(!urls.contains(&"https://x.example/a".to_owned()));
    assert_eq!(serde_json::to_value(similar.method).unwrap(), "vector");
}

#[tokio::test]
async fn excludes_self_and_caps_per_host() {
    let dir = TempDir::new().unwrap();
    let mut docs = vec![(
        "https://src.example/s",
        "rust async tokio executor futures runtime tasks",
    )];
    let many: Vec<(String, String)> = (1..=5)
        .map(|i| {
            (
                format!("https://many.example/{i}"),
                format!("rust async tokio executor futures notes {i}"),
            )
        })
        .collect();
    docs.extend(many.iter().map(|(u, t)| (u.as_str(), t.as_str())));
    docs.push(("https://other.example/o", "tokio runtime futures overview"));
    let engine = similar_env(&dir, &docs, false, false).await;

    let similar = engine
        .find_similar(&local_only("https://src.example/s"), true)
        .await
        .unwrap();
    let urls = found(&similar);
    assert!(
        !urls.contains(&"https://src.example/s".to_owned()),
        "{urls:?}"
    );
    let same_host = urls.iter().filter(|u| u.contains("many.example")).count();
    assert_eq!(same_host, 3, "{urls:?}");
    assert!(
        urls.contains(&"https://other.example/o".to_owned()),
        "{urls:?}"
    );

    // The limit is honoured and clamped to at least one.
    let one = engine
        .find_similar(
            &SimilarRequest {
                limit: 0,
                ..local_only("https://src.example/s")
            },
            true,
        )
        .await
        .unwrap();
    assert_eq!(one.results.len(), 1);
}

#[tokio::test]
async fn unindexed_url_is_fetched_first() {
    let dir = TempDir::new().unwrap();
    let engine = similar_env(&dir, &six_docs(), false, true).await;
    let (site, url) = page_site(&article(
        "Rust async runtime internals: the tokio executor polls futures and tasks at await points.",
    ))
    .await;
    let page = Url::parse(&url).unwrap();
    assert!(open_store(dir.path()).doc_by_url(&page).unwrap().is_none());

    let similar = engine.find_similar(&local_only(&url), true).await.unwrap();
    assert_eq!(similar.method, SimilarMethod::Terms);
    assert!(
        found(&similar).contains(&RUST_A.0.to_owned()),
        "{:?}",
        found(&similar)
    );
    // Fetched once and indexed; the page itself is not among its own results.
    assert_eq!(page_requests(&site).await, 1);
    assert!(open_store(dir.path()).doc_by_url(&page).unwrap().is_some());
    assert!(!found(&similar).contains(&page.as_str().to_owned()));
    // Now indexed: the next call does not fetch again.
    engine.find_similar(&local_only(&url), true).await.unwrap();
    assert_eq!(page_requests(&site).await, 1);
}

#[tokio::test]
async fn search_scope_fetches_without_storing() {
    let dir = TempDir::new().unwrap();
    let engine = similar_env(&dir, &six_docs(), false, true).await;
    let (site, url) = page_site(&article(
        "Rust async runtime internals: the tokio executor polls futures and tasks at await points.",
    ))
    .await;
    let similar = engine.find_similar(&local_only(&url), false).await.unwrap();
    // The terms come from the fetched text alone, and nothing is stored.
    assert_eq!(similar.method, SimilarMethod::Terms);
    assert!(
        found(&similar).contains(&RUST_A.0.to_owned()),
        "{:?}",
        found(&similar)
    );
    assert_eq!(site.received_requests().await.unwrap().len(), 1);
    assert!(
        open_store(dir.path())
            .doc_by_url(&Url::parse(&url).unwrap())
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn search_scope_vector_embeds_the_page_on_the_fly() {
    let dir = TempDir::new().unwrap();
    let docs = [
        (
            "https://y.example/b",
            "async rust futures runtime scheduler",
        ),
        ("https://z.example/c", "sourdough bread baking guide"),
        ("https://w.example/d", "corporate tax filing deadline"),
    ];
    let engine = similar_env(&dir, &docs, true, true).await;
    let (_site, url) = page_site(&article("async rust runtime scheduler")).await;
    let similar = engine.find_similar(&local_only(&url), false).await.unwrap();
    assert_eq!(similar.method, SimilarMethod::Vector);
    assert_eq!(
        found(&similar)[0],
        "https://y.example/b",
        "{:?}",
        found(&similar)
    );
    assert!(
        open_store(dir.path())
            .doc_by_url(&Url::parse(&url).unwrap())
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn private_url_refused() {
    let dir = TempDir::new().unwrap();
    // Default limits: loopback and private addresses are never fetched.
    let engine = similar_env(&dir, &six_docs(), false, false).await;
    let site = MockServer::start().await;
    for index in [true, false] {
        for url in [
            "http://127.0.0.1/".to_owned(),
            format!("{}/page", site.uri()),
        ] {
            assert!(
                engine.find_similar(&local_only(&url), index).await.is_err(),
                "{url} index={index}"
            );
        }
    }
    assert!(site.received_requests().await.unwrap().is_empty());
    // Not a URL at all.
    assert!(
        engine
            .find_similar(&local_only("not a url"), true)
            .await
            .is_err()
    );
}
