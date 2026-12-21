//! The embedding backlog against `fake_rerank_worker --task embed` (built with escargot): one
//! BLAKE3-derived unit vector per word, averaged, so texts sharing words are closer. A fake
//! installed model is a `manifest.sha256` plus empty listed files.

use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use furrowly_core::config::Config;
use furrowly_core::engine::{DocVectorState, Engine, EngineError, EngineOptions};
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
async fn manual_build_ignores_the_battery_pause_and_clear_keeps_other_models() {
    let on_battery = PowerState {
        on_battery: true,
        ..PowerState::default()
    };
    let e = env(None, true, on_battery).await;
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 0);
    assert_eq!(e.engine.embed_backlog_manual(16).await.unwrap(), 3);
    // One document's vectors now belong to another model (one row per document): a clear of
    // the configured model leaves it.
    {
        let mut store = open_store(e.dir.path());
        let (id, _, hash) = store.embed_backlog("other", 1).unwrap().remove(0);
        store
            .put_doc_vectors(
                id,
                "other",
                &hash,
                &furrowly_core::semantic::codec::pack(&[]),
            )
            .unwrap();
    }
    assert_eq!(e.engine.clear_vectors().await.unwrap(), 2);
    assert_eq!(backlog(&e), 3);
    assert_eq!(open_store(e.dir.path()).vector_stats("other").unwrap().0, 1);
    assert_eq!(e.engine.clear_vectors().await.unwrap(), 0);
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
    similar_env_with(dir, docs, semantic, allow_private, None).await
}

/// [`similar_env`] with a SearXNG provider at `provider` (a wiremock base URL).
async fn similar_env_with(
    dir: &TempDir,
    docs: &[(&str, &str)],
    semantic: bool,
    allow_private: bool,
    provider: Option<String>,
) -> Engine {
    {
        let mut store = open_store(dir.path());
        for (url, text) in docs {
            store.upsert(&doc(url, text)).unwrap();
        }
    }
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        providers: provider
            .map(|base_url| furrowly_core::config::ProviderConfig::Searxng { base_url })
            .into_iter()
            .collect(),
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

// --- hybrid ---

use chrono::NaiveDate;
use furrowly_core::engine::{Mode, SearchRequest, SearchResponse};
use furrowly_core::filters::SearchFilters;
use furrowly_core::prefs::RuleAction;

const CAR: (&str, &str) = ("https://garage.example/car", "car mechanic");
const WATCH: (&str, &str) = ("https://time.example/watch", "watch repair shop");
const WINNER: (&str, &str) = ("https://win.example/w", "winner car mechanic winner");
const PARAPHRASE: &str = "automobile repair";
const TIMEOUT_NOTICE: &str =
    "semantic search unavailable (embedding timed out); keyword results only";

fn alias() -> Vec<(String, String)> {
    vec![("FURROWLY_FAKE_EMBED_ALIAS".into(), "automobile=car".into())]
}

fn urls(response: &SearchResponse) -> Vec<String> {
    response.results.iter().map(|r| r.url.to_string()).collect()
}

fn with_host(response: &SearchResponse, host: &str) -> bool {
    response
        .results
        .iter()
        .any(|r| r.url.host_str() == Some(host))
}

/// Semantic search on with the fake worker (`worker_env`), the model installed, and five
/// documents: the three of [`DOCS`] plus [`CAR`] and [`WATCH`]. `tweak` edits the config; a
/// reranker it enables gets a fake model and the fake worker. Nothing is embedded yet.
async fn hybrid(tweak: impl FnOnce(&mut Config), worker_env: Vec<(String, String)>) -> Env {
    let dir = TempDir::new().unwrap();
    {
        let mut store = open_store(dir.path());
        for (url, text) in DOCS.into_iter().chain([CAR, WATCH, WINNER]) {
            store.upsert(&doc(url, text)).unwrap();
        }
    }
    install_fake_model(dir.path());
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    config.semantic.enabled = true;
    tweak(&mut config);
    if config.rerank.enabled {
        let model = dir.path().join("models").join(&config.rerank.model);
        std::fs::create_dir_all(&model).unwrap();
        std::fs::write(model.join("model.onnx"), b"").unwrap();
        std::fs::write(
            model.join("manifest.sha256"),
            format!("{}  model.onnx\n", "0".repeat(64)),
        )
        .unwrap();
    }
    let engine = Engine::open_with_options(
        config,
        EngineOptions {
            power: Arc::new(FixedPower(PowerState::default())),
            ..EngineOptions::default()
        },
    )
    .await
    .unwrap()
    .with_rerank_worker(FAKE.clone(), Vec::new())
    .with_semantic_worker(FAKE.clone(), worker_env);
    Env { engine, dir }
}

/// [`hybrid`] with the backlog embedded.
async fn embedded(tweak: impl FnOnce(&mut Config), worker_env: Vec<(String, String)>) -> Env {
    let e = hybrid(tweak, worker_env).await;
    assert_eq!(e.engine.embed_backlog_tick(64).await.unwrap(), 6);
    e
}

/// An engine over the same data with semantic search off: the keyword-only behaviour.
async fn keyword_only(e: &Env) -> Engine {
    Engine::open_with_options(
        Config {
            data_dir: e.dir.path().to_path_buf(),
            ..Config::default()
        },
        EngineOptions::default(),
    )
    .await
    .unwrap()
}

fn doc_record(e: &Env, url: &str) -> furrowly_core::store::DocRecord {
    open_store(e.dir.path())
        .doc_by_url(&Url::parse(url).unwrap())
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn hybrid_finds_paraphrase_bm25_misses() {
    let e = embedded(|_| {}, alias()).await;
    // Keyword only: the car page shares no word with the query.
    let plain = keyword_only(&e)
        .await
        .search(SearchRequest::new(PARAPHRASE, Mode::Local, 10))
        .await
        .unwrap();
    assert_eq!(urls(&plain), [WATCH.0]);

    let found = e
        .engine
        .search(SearchRequest::new(PARAPHRASE, Mode::Local, 10))
        .await
        .unwrap();
    assert!(found.notices.is_empty(), "{:?}", found.notices);
    let mut top: Vec<String> = urls(&found).into_iter().take(2).collect();
    top.sort();
    assert_eq!(top, [CAR.0, WATCH.0], "{:?}", urls(&found));
    // The same through Hybrid mode with no provider: local results plus the usual notice.
    let hybrid_mode = e
        .engine
        .search(SearchRequest::new(PARAPHRASE, Mode::Hybrid, 10))
        .await
        .unwrap();
    assert!(urls(&hybrid_mode).iter().any(|u| u == CAR.0));
    assert_eq!(hybrid_mode.notices, [NO_PROVIDER_NOTICE]);
}

#[tokio::test]
async fn embed_timeout_falls_back_with_notice() {
    // The reply takes 300 ms and semantic.timeout_ms is 100: the backlog (30 s floor) still
    // embeds, a query does not.
    let slow = [
        alias(),
        vec![("FAKE_RERANK_DELAY_MS".to_owned(), "300".to_owned())],
    ]
    .concat();
    let e = embedded(|c| c.semantic.timeout_ms = 100, slow).await;
    for _ in 0..4 {
        let found = e
            .engine
            .search(SearchRequest::new(PARAPHRASE, Mode::Local, 10))
            .await
            .unwrap();
        assert_eq!(urls(&found), [WATCH.0], "keyword results");
        assert_eq!(found.notices, [TIMEOUT_NOTICE]);
    }
    // A timeout is not a worker failure: four of them do not turn semantic search off.
    assert!(e.engine.semantic_active());
    let state = e.engine.status().await.unwrap().vectors.unwrap().state;
    assert_ne!(state, "off: repeated worker failures");
}

#[tokio::test]
async fn crashes_give_a_public_notice_then_turn_semantic_off() {
    let e = env(Some("crash"), true, PowerState::default()).await;
    let failed = "semantic search unavailable (the embedding worker failed); keyword results only";
    for _ in 0..3 {
        let found = e
            .engine
            .search(SearchRequest::new("bread", Mode::Local, 10))
            .await
            .unwrap();
        assert_eq!(urls(&found), [DOCS[0].0]);
        assert_eq!(found.notices, [failed]);
    }
    let found = e
        .engine
        .search(SearchRequest::new("bread", Mode::Local, 10))
        .await
        .unwrap();
    assert_eq!(urls(&found), [DOCS[0].0]);
    assert_eq!(
        found.notices,
        [
            "semantic search unavailable (turned off after repeated worker failures); keyword results only"
        ]
    );
}

#[tokio::test]
async fn missing_model_gives_one_notice() {
    let e = env(None, false, PowerState::default()).await;
    let found = e
        .engine
        .search(SearchRequest::new("bread", Mode::Local, 10))
        .await
        .unwrap();
    assert_eq!(urls(&found), [DOCS[0].0]);
    assert_eq!(
        found.notices,
        [format!(
            "semantic search unavailable (embedding model not installed; run: furrowly models install {MODEL}); keyword results only"
        )]
    );
}

#[tokio::test]
async fn blocked_domain_not_reintroduced_by_vectors() {
    let e = embedded(|_| {}, alias()).await;
    assert!(with_host(
        &e.engine
            .search(SearchRequest::new(PARAPHRASE, Mode::Local, 10))
            .await
            .unwrap(),
        "garage.example"
    ));
    e.engine
        .set_rule("garage.example", RuleAction::Block)
        .await
        .unwrap();
    let found = e
        .engine
        .search(SearchRequest::new(PARAPHRASE, Mode::Local, 10))
        .await
        .unwrap();
    assert!(!with_host(&found, "garage.example"), "{:?}", urls(&found));
    assert!(with_host(&found, "time.example"));
    assert!(found.notices.is_empty(), "{:?}", found.notices);
}

#[tokio::test]
async fn date_filter_applies_to_vector_hits() {
    let e = embedded(|_| {}, alias()).await;
    {
        let mut store = open_store(e.dir.path());
        for (url, published) in [
            (CAR.0, 1_680_652_800),     // 2023-04-05
            (WATCH.0, 1_590_969_600),   // 2020-06-01
            (DOCS[1].0, 1_622_505_600), // 2021-06-01
        ] {
            let id = store
                .doc_by_url(&Url::parse(url).unwrap())
                .unwrap()
                .unwrap()
                .id;
            store.set_doc_meta(id, None, Some(published)).unwrap();
        }
    }
    let unfiltered = e
        .engine
        .search(SearchRequest::new(PARAPHRASE, Mode::Local, 10))
        .await
        .unwrap();
    assert!(urls(&unfiltered).len() >= 5, "{:?}", urls(&unfiltered));
    let filters = SearchFilters {
        date_from: NaiveDate::from_ymd_opt(2023, 1, 1),
        date_to: NaiveDate::from_ymd_opt(2023, 12, 31),
        ..SearchFilters::default()
    };
    let found = e
        .engine
        .search(SearchRequest::new(PARAPHRASE, Mode::Local, 10).with_filters(&filters))
        .await
        .unwrap();
    // The car page is a vector hit only, and the only dated page in range.
    assert_eq!(urls(&found), [CAR.0]);
    assert!(found.notices.is_empty(), "{:?}", found.notices);
}

#[tokio::test]
async fn semantic_off_is_the_keyword_search_unchanged() {
    // Model installed and worker attached, but `enabled = false`: nothing semantic happens.
    let e = hybrid(
        |c| c.semantic.enabled = false,
        vec![("FAKE_RERANK_MODE".into(), "crash".into())],
    )
    .await;
    let plain = keyword_only(&e).await;
    for query in [PARAPHRASE, "repair", "mechanic car"] {
        let off = e
            .engine
            .search(SearchRequest::new(query, Mode::Local, 10))
            .await
            .unwrap();
        let reference = plain
            .search(SearchRequest::new(query, Mode::Local, 10))
            .await
            .unwrap();
        assert!(off.notices.is_empty(), "{:?}", off.notices);
        assert_eq!(
            serde_json::to_string(&(&off.results, &off.notices)).unwrap(),
            serde_json::to_string(&(&reference.results, &reference.notices)).unwrap(),
            "{query}"
        );
    }
    assert!(e.engine.status().await.unwrap().vectors.is_none());
}

#[tokio::test]
async fn rerank_runs_on_the_fused_pool() {
    // The "winner" page is a vector hit only; the fake reranker scores it highest.
    let e = embedded(|c| c.rerank.enabled = true, alias()).await;
    let found = e
        .engine
        .search(SearchRequest::new(PARAPHRASE, Mode::Local, 10))
        .await
        .unwrap();
    assert!(found.notices.is_empty(), "{:?}", found.notices);
    let order = urls(&found);
    assert_eq!(order[0], WINNER.0, "{order:?}");
    assert!(order.iter().any(|u| u == CAR.0 || u == WATCH.0));
    let status = e.engine.status().await.unwrap();
    assert!(status.reranker.running);
    assert!(status.vectors.is_some());

    // Without the reranker the winner page is not first.
    let fused_only = embedded(|_| {}, alias()).await;
    let found = fused_only
        .engine
        .search(SearchRequest::new(PARAPHRASE, Mode::Local, 10))
        .await
        .unwrap();
    assert_ne!(urls(&found)[0], WINNER.0);
}

#[tokio::test]
async fn live_mode_never_embeds() {
    // A worker that crashes on any request: an embedding would show as a notice and a failure.
    let crash = vec![("FAKE_RERANK_MODE".to_owned(), "crash".to_owned())];
    let e = hybrid(|_| {}, crash).await;
    for _ in 0..4 {
        let found = e
            .engine
            .search(SearchRequest::new(PARAPHRASE, Mode::Live, 10))
            .await
            .unwrap();
        // No provider: Live answers from the index, still without embedding.
        assert_eq!(found.notices, [NO_PROVIDER_NOTICE]);
    }
    let state = e.engine.status().await.unwrap().vectors.unwrap().state;
    assert_eq!(state, "idle", "the worker was never started");
    assert!(e.engine.semantic_active());
    // Local mode does embed, and fails visibly.
    let found = e
        .engine
        .search(SearchRequest::new(PARAPHRASE, Mode::Local, 10))
        .await
        .unwrap();
    assert_eq!(found.notices.len(), 1, "{:?}", found.notices);
}

#[tokio::test]
async fn hybrid_touches_each_returned_document_once() {
    for personalize in [true, false] {
        let e = embedded(|c| c.ranking.personalize = personalize, alias()).await;
        let before = |url| doc_record(&e, url).access_count;
        let (car, watch) = (before(CAR.0), before(WATCH.0));
        let found = e
            .engine
            .search(SearchRequest::new(PARAPHRASE, Mode::Local, 10))
            .await
            .unwrap();
        assert!(urls(&found).iter().any(|u| u == CAR.0));
        // `ranking.personalize = false` refreshes recency but counts no access.
        let bump = i64::from(personalize);
        assert_eq!(
            doc_record(&e, CAR.0).access_count,
            car + bump,
            "{personalize}"
        );
        assert_eq!(
            doc_record(&e, WATCH.0).access_count,
            watch + bump,
            "{personalize}"
        );
    }
}

#[tokio::test]
async fn status_reports_vectors() {
    let e = hybrid(|_| {}, Vec::new()).await;
    let status = e.engine.status().await.unwrap().vectors.unwrap();
    assert_eq!(
        (
            status.model.as_str(),
            status.docs,
            status.bytes,
            status.backlog
        ),
        (MODEL, 0, 0, 6)
    );
    assert_eq!(status.state, "idle");
    assert_eq!(e.engine.embed_backlog_tick(64).await.unwrap(), 6);
    let status = e.engine.status().await.unwrap().vectors.unwrap();
    assert_eq!((status.docs, status.backlog), (6, 0));
    assert!(status.bytes > 0);
    assert_eq!(status.state, "running");

    let missing = env(None, false, PowerState::default()).await;
    let status = missing.engine.status().await.unwrap().vectors.unwrap();
    assert!(
        status.state.starts_with("unavailable: "),
        "{}",
        status.state
    );
}

#[tokio::test]
async fn blank_query_never_embeds() {
    // A worker that crashes on any request: an embedding would show as a notice and a failure.
    let crash = vec![("FAKE_RERANK_MODE".to_owned(), "crash".to_owned())];
    let e = hybrid(|_| {}, crash).await;
    for query in ["", "   ", "\t\n "] {
        // Live has no provider here: it answers from the index and says so, but never embeds.
        for (mode, notices) in [
            (Mode::Local, Vec::new()),
            (Mode::Live, vec![NO_PROVIDER_NOTICE]),
        ] {
            let found = e
                .engine
                .search(SearchRequest::new(query, mode, 10))
                .await
                .unwrap();
            assert_eq!(found.notices, notices, "{query:?} {mode:?}");
        }
    }
    let state = e.engine.status().await.unwrap().vectors.unwrap().state;
    assert_eq!(state, "idle", "the worker was never started");
    assert!(e.engine.semantic_active());
}

#[tokio::test]
async fn hybrid_touches_only_the_fused_pool() {
    let e = embedded(|_| {}, alias()).await;
    let docs = [DOCS[0], DOCS[1], DOCS[2], CAR, WATCH, WINNER];
    let counts = |e: &Env| -> Vec<i64> {
        docs.iter()
            .map(|d| doc_record(e, d.0).access_count)
            .collect()
    };
    let before = counts(&e);
    // limit 1 makes the pool 2 documents: the BM25 hit and the nearest vector-only hit.
    let found = e
        .engine
        .search(SearchRequest::new(PARAPHRASE, Mode::Local, 1))
        .await
        .unwrap();
    assert_eq!(urls(&found), [WATCH.0]);
    let touched: Vec<&str> = docs
        .iter()
        .zip(before.iter().zip(counts(&e)))
        .filter(|(_, (before, after))| *before != after)
        .map(|(d, _)| d.0)
        .collect();
    assert_eq!(touched, [CAR.0, WATCH.0]);
}

async fn status_backlog(e: &Env) -> u64 {
    e.engine.status().await.unwrap().vectors.unwrap().backlog
}

#[tokio::test]
async fn status_backlog_count_is_reused_and_refreshed_by_a_tick() {
    let e = hybrid(|_| {}, Vec::new()).await;
    assert_eq!(status_backlog(&e).await, 6);
    open_store(e.dir.path())
        .upsert(&doc("https://new.example/x", "new page"))
        .unwrap();
    // Counting scans every document, so a second status call within 30 s reuses the number.
    assert_eq!(status_backlog(&e).await, 6);
    // A tick that lists the whole backlog knows its size without a count: 7 listed, 7 stored.
    assert_eq!(e.engine.embed_backlog_tick(64).await.unwrap(), 7);
    assert_eq!(status_backlog(&e).await, 0);
}

/// The `q` of every search the provider received.
async fn provider_queries(provider: &MockServer) -> Vec<String> {
    provider
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.url.path() == "/search")
        .filter_map(|r| {
            r.url
                .query_pairs()
                .find(|(k, _)| k == "q")
                .map(|(_, v)| v.into_owned())
        })
        .collect()
}

#[tokio::test]
async fn web_query_never_carries_a_term_only_this_page_has() {
    let provider = MockServer::start().await;
    furrowly_testkit::mount_searxng(
        &provider,
        &[("https://web.example/x", "Web hit", "a snippet")],
    )
    .await;
    let dir = TempDir::new().unwrap();
    let docs = [
        (
            "https://src.example/s",
            "rust async tokio executor futures zorblax zorblax zorblax zorblax",
        ),
        RUST_B,
        RUST_C,
    ];
    let engine = similar_env_with(&dir, &docs, false, false, Some(provider.uri())).await;
    let similar = engine
        .find_similar(
            &SimilarRequest {
                url: "https://src.example/s".to_owned(),
                ..SimilarRequest::default()
            },
            true,
        )
        .await
        .unwrap();
    assert!(found(&similar).contains(&"https://web.example/x".to_owned()));
    let queries = provider_queries(&provider).await;
    assert_eq!(queries.len(), 1, "{queries:?}");
    assert!(!queries[0].contains("zorblax"), "{queries:?}");
    assert!(
        queries[0].contains("tokio") || queries[0].contains("rust"),
        "{queries:?}"
    );
}

// --- final review: write race, idle backoff, hybrid fallback ---

fn slow_worker() -> Vec<(String, String)> {
    vec![("FAKE_RERANK_DELAY_MS".to_owned(), "500".to_owned())]
}

/// Deletes the `three.example` document (the first in the backlog) while its batch is at the
/// worker, then stores a new one, which takes the freed id.
async fn replace_the_first_document(dir: &Path) {
    tokio::time::sleep(Duration::from_millis(150)).await;
    let dir = dir.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let mut store = open_store(&dir);
        let scope = furrowly_core::store::ClearScope::Domain("three.example".into());
        assert_eq!(store.delete_documents(&scope).unwrap(), 1);
        store
            .upsert(&doc("https://new.example/n", "brand new words"))
            .unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn a_document_replaced_while_embedding_is_skipped_not_an_error() {
    let e = env_with(None, true, PowerState::default(), None, slow_worker()).await;
    let (tick, ()) = tokio::join!(
        e.engine.embed_backlog_tick(16),
        replace_the_first_document(e.dir.path())
    );
    // The other two are stored; the vectors of the deleted document (its id is now the new
    // page's) are dropped, not written to the new page.
    assert_eq!(tick.unwrap(), 2);
    assert_eq!(backlog(&e), 1);
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 1);
    assert_eq!(backlog(&e), 0);
    assert_eq!(open_store(e.dir.path()).vector_stats(MODEL).unwrap().0, 3);
}

/// An engine over `DOCS` that can fetch loopback pages, semantic search on.
async fn idle_env() -> Env {
    let dir = TempDir::new().unwrap();
    {
        let mut store = open_store(dir.path());
        for (url, text) in DOCS {
            store.upsert(&doc(url, text)).unwrap();
        }
    }
    install_fake_model(dir.path());
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    config.semantic.enabled = true;
    let engine = Engine::open_with_options(
        config,
        EngineOptions {
            limits: FetchLimits {
                allow_private: true,
                timeout: Duration::from_secs(5),
                ..FetchLimits::default()
            },
            ..EngineOptions::default()
        },
    )
    .await
    .unwrap()
    .with_semantic_worker(FAKE.clone(), Vec::new());
    Env { engine, dir }
}

#[tokio::test]
async fn an_empty_backlog_is_not_scanned_again_until_a_document_is_written() {
    let e = idle_env().await;
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 3);
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 0);
    // A write this engine cannot see (another process): the idle tick does not scan for it...
    open_store(e.dir.path())
        .upsert(&doc("https://other.example/o", "written elsewhere"))
        .unwrap();
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 0);
    assert_eq!(backlog(&e), 1);
    // ...but the manual build always does.
    assert_eq!(e.engine.embed_backlog_manual(16).await.unwrap(), 1);

    // A document stored through the engine ends the idle spell at once.
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 0);
    let (_site, url) = page_site(&article("fresh page about gardening")).await;
    e.engine.index_url(&url).await.unwrap();
    assert_eq!(backlog(&e), 1);
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 1);
}

#[tokio::test]
async fn an_idle_engine_looks_again_after_the_recheck_interval() {
    let e = idle_env().await;
    // A recheck interval much longer than the steps below, so a slow CI machine cannot reach it
    // early (200 ms made the "still idle" tick flaky).
    let engine = e.engine.with_backlog_recheck(Duration::from_secs(3));
    assert_eq!(engine.embed_backlog_tick(16).await.unwrap(), 3);
    assert_eq!(engine.embed_backlog_tick(16).await.unwrap(), 0);
    open_store(e.dir.path())
        .upsert(&doc("https://other.example/o", "written elsewhere"))
        .unwrap();
    assert_eq!(engine.embed_backlog_tick(16).await.unwrap(), 0);
    tokio::time::sleep(Duration::from_millis(3200)).await;
    assert_eq!(engine.embed_backlog_tick(16).await.unwrap(), 1);
}

#[tokio::test]
async fn clearing_vectors_ends_the_idle_spell() {
    let e = idle_env().await;
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 3);
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 0);
    assert_eq!(e.engine.clear_vectors().await.unwrap(), 3);
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 3);
}

#[tokio::test]
async fn documents_that_failed_do_not_keep_the_backlog_busy() {
    // Only a poison document is left: the scan that finds nothing but skipped documents counts
    // as an empty one.
    let e = env_with(
        None,
        true,
        PowerState::default(),
        None,
        vec![("FAKE_EMBED_POISON".into(), "sourdough".into())],
    )
    .await;
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 2);
    // The next scan lists only the poison document, which is skipped: the backlog is idle.
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 0);
    open_store(e.dir.path())
        .upsert(&doc("https://other.example/o", "written elsewhere"))
        .unwrap();
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 0);
    assert_eq!(backlog(&e), 2);
}

fn break_with_sql(e: &Env, sql: &str) {
    rusqlite::Connection::open(e.dir.path().join("furrowly.db"))
        .unwrap()
        .execute_batch(sql)
        .unwrap();
}

#[tokio::test]
async fn hybrid_keeps_keyword_results_when_the_vector_table_is_gone() {
    let e = embedded(|_| {}, alias()).await;
    break_with_sql(&e, "DROP TABLE doc_vectors");
    let found = e
        .engine
        .search(SearchRequest::new("watch repair", Mode::Local, 10))
        .await
        .unwrap();
    assert_eq!(urls(&found), [WATCH.0]);
    assert_eq!(
        found.notices,
        ["semantic search unavailable (the vector scan failed); keyword results only"]
    );
}

#[tokio::test]
async fn web_query_for_a_fetched_page_carries_only_words_the_index_knows() {
    let provider = MockServer::start().await;
    furrowly_testkit::mount_searxng(&provider, &[("https://web.example/x", "Web hit", "s")]).await;
    let dir = TempDir::new().unwrap();
    let engine = similar_env_with(&dir, &six_docs(), false, true, Some(provider.uri())).await;
    let (_site, url) = page_site(&article(
        "Rust async tokio executor futures quuxify quuxify quuxify quuxify quuxify",
    ))
    .await;
    engine
        .find_similar(
            &SimilarRequest {
                url,
                ..SimilarRequest::default()
            },
            false,
        )
        .await
        .unwrap();
    let queries = provider_queries(&provider).await;
    assert_eq!(queries.len(), 1, "{queries:?}");
    assert!(!queries[0].contains("quuxify"), "{queries:?}");

    // A page sharing no word with the index sends nothing at all.
    let (_site, url) = page_site(&article("xyzzyqq plughh quuxify frobnitz")).await;
    engine
        .find_similar(
            &SimilarRequest {
                url,
                ..SimilarRequest::default()
            },
            false,
        )
        .await
        .unwrap();
    assert_eq!(provider_queries(&provider).await.len(), 1);
}

/// N7 sweep: a word found only on a page of a block-ruled host counts as unknown, so it is not
/// sent in the web query (its document frequency leaves out hidden pages).
#[tokio::test]
async fn web_query_leaves_out_words_known_only_from_hidden_pages() {
    let provider = MockServer::start().await;
    furrowly_testkit::mount_searxng(&provider, &[("https://web.example/x", "Web hit", "s")]).await;
    let dir = TempDir::new().unwrap();
    let mut docs = six_docs();
    docs.push(("https://hid.example/h", "quuxify notes"));
    let engine = similar_env_with(&dir, &docs, false, true, Some(provider.uri())).await;
    engine
        .set_rule("hid.example", furrowly_core::prefs::RuleAction::Block)
        .await
        .unwrap();
    let (_site, url) = page_site(&article(
        "Rust async tokio executor futures quuxify quuxify quuxify quuxify quuxify",
    ))
    .await;
    engine
        .find_similar(
            &SimilarRequest {
                url,
                ..SimilarRequest::default()
            },
            false,
        )
        .await
        .unwrap();
    let queries = provider_queries(&provider).await;
    assert_eq!(queries.len(), 1, "{queries:?}");
    assert!(!queries[0].contains("quuxify"), "{queries:?}");
}

/// N7 sweep: pages of a hidden host nearer to the source than every visible page do not use up
/// the vector scan's depth, so the visible neighbour is still found.
#[tokio::test]
async fn hidden_neighbours_do_not_crowd_out_the_vector_method() {
    let dir = TempDir::new().unwrap();
    let mut docs = vec![
        ("https://x.example/a", "async rust runtime tasks"),
        (
            "https://y.example/b",
            "async rust futures runtime scheduler",
        ),
        ("https://z.example/c", "sourdough bread baking guide"),
    ];
    let hidden: Vec<String> = (0..6).map(|i| format!("https://hid.example/{i}")).collect();
    docs.extend(
        hidden
            .iter()
            .map(|u| (u.as_str(), "async rust runtime tasks")),
    );
    let engine = similar_env(&dir, &docs, true, false).await;
    engine
        .set_rule("hid.example", furrowly_core::prefs::RuleAction::Block)
        .await
        .unwrap();
    let similar = engine
        .find_similar(
            &SimilarRequest {
                limit: 1,
                ..local_only("https://x.example/a")
            },
            true,
        )
        .await
        .unwrap();
    assert_eq!(similar.method, SimilarMethod::Vector);
    assert_eq!(found(&similar), ["https://y.example/b"]);
}

#[tokio::test]
async fn hybrid_keeps_keyword_results_when_the_hit_lookup_fails() {
    let e = embedded(|_| {}, alias()).await;
    // The scan finds this document; reading it back fails on its stored URL.
    break_with_sql(
        &e,
        "UPDATE documents SET url = 'not a url' WHERE url = 'https://win.example/w'",
    );
    let found = e
        .engine
        .search(SearchRequest::new("watch repair", Mode::Local, 10))
        .await
        .unwrap();
    assert_eq!(urls(&found), [WATCH.0]);
    assert_eq!(
        found.notices,
        ["semantic search unavailable (the vector lookup failed); keyword results only"]
    );
}

// ---- Phase 8 (H2-A): vector consistency, backlog state, filters before ranking ----

/// A filter that few documents pass still gets all of them: the scan applies it before ranking.
/// 60 pages say the same as the three on `docs.example` and have lower ids, so with
/// `semantic.candidates` = 50 a post-filtered top 50 would hold none of the three.
#[tokio::test]
async fn a_selective_domain_filter_returns_every_eligible_vector_hit() {
    let e = hybrid(|_| {}, alias()).await;
    {
        let mut store = open_store(e.dir.path());
        for i in 0..60 {
            store
                .upsert(&doc(&format!("https://other.example/{i}"), CAR.1))
                .unwrap();
        }
        for i in 0..3 {
            store
                .upsert(&doc(&format!("https://docs.example/{i}"), CAR.1))
                .unwrap();
        }
    }
    assert_eq!(e.engine.embed_backlog_tick(200).await.unwrap(), 69);
    let filters = SearchFilters {
        include_domains: vec!["docs.example".into()],
        ..SearchFilters::default()
    };
    let found = e
        .engine
        .search(SearchRequest::new(PARAPHRASE, Mode::Local, 10).with_filters(&filters))
        .await
        .unwrap();
    let mut got = urls(&found);
    got.sort();
    assert_eq!(
        got,
        [
            "https://docs.example/0",
            "https://docs.example/1",
            "https://docs.example/2"
        ]
    );
    assert!(found.notices.is_empty(), "{:?}", found.notices);
    // Exact filtered scan == filtered vector results: brute force over the stored vectors.
    let store = open_store(e.dir.path());
    let query = embedder(e.dir.path(), alias())
        .embed(&[PARAPHRASE.to_owned()])
        .await
        .unwrap()
        .remove(0);
    let only = furrowly_core::local::LocalFilter {
        include_domains: vec!["docs.example".into()],
        ..Default::default()
    }
    .scan_filter();
    let filtered = store
        .vector_search_filtered(MODEL, &query, 10, &only)
        .unwrap();
    let docs_ids: Vec<i64> = (0..3)
        .map(|i| doc_record(&e, &format!("https://docs.example/{i}")).id)
        .collect();
    let mut brute: Vec<i64> = store
        .vector_search(MODEL, &query, usize::MAX, None)
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .filter(|id| docs_ids.contains(id))
        .collect();
    brute.truncate(10);
    assert_eq!(filtered.iter().map(|f| f.0).collect::<Vec<_>>(), brute);
    assert_eq!(brute.len(), 3);
}

/// A new engine over the same data, as another process or a restart would see it: no cached
/// backlog count, no skipped documents.
async fn reopened(e: &Env) -> Engine {
    let mut config = Config {
        data_dir: e.dir.path().to_path_buf(),
        ..Config::default()
    };
    config.semantic.enabled = true;
    Engine::open_with_options(
        config,
        EngineOptions {
            power: Arc::new(FixedPower(PowerState::default())),
            ..EngineOptions::default()
        },
    )
    .await
    .unwrap()
    .with_semantic_worker(FAKE.clone(), alias())
}

const API: &str = "https://api.example/reference";

/// Plan example: page A changes from API v1 to v2. Its old vectors are gone with the update, so
/// no v1 evidence ranks, the page is still found by keyword while re-embedding is pending, and
/// the search says so.
#[tokio::test]
async fn a_changed_page_never_returns_old_vectors_and_keyword_search_keeps_serving_it() {
    let e = embedded(|_| {}, alias()).await;
    let url = Url::parse(API).unwrap();
    {
        let mut store = open_store(e.dir.path());
        store
            .upsert(&doc(API, "xmlrpc legacy endpoint reference version one"))
            .unwrap();
    }
    assert_eq!(e.engine.embed_backlog_tick(64).await.unwrap(), 1);
    assert_eq!(
        e.engine.vector_doc_state(&url).await.unwrap(),
        Some(DocVectorState::Ready)
    );
    let id = doc_record(&e, API).id;
    let v1 = embedder(e.dir.path(), alias())
        .embed(&["xmlrpc legacy endpoint".to_owned()])
        .await
        .unwrap()
        .remove(0);
    let store = open_store(e.dir.path());
    assert!(
        store
            .vector_search(MODEL, &v1, 100, None)
            .unwrap()
            .iter()
            .any(|(d, _)| *d == id)
    );

    // Version two replaces the text.
    open_store(e.dir.path())
        .upsert(&doc(API, "graphql modern schema reference version two"))
        .unwrap();
    let engine = reopened(&e).await;
    assert_eq!(
        engine.vector_doc_state(&url).await.unwrap(),
        Some(DocVectorState::Pending)
    );
    // No vector of the page ranks, so no v1 evidence can be served for it.
    assert!(
        !store
            .vector_search(MODEL, &v1, 100, None)
            .unwrap()
            .iter()
            .any(|(d, _)| *d == id)
    );
    // Keyword search still serves the new text, and tells the user one page is pending.
    let found = engine
        .search(SearchRequest::new("graphql", Mode::Local, 10))
        .await
        .unwrap();
    assert_eq!(urls(&found).first().map(String::as_str), Some(API));
    assert_eq!(
        found.notices,
        [
            "semantic search: 1 document is not embedded yet and matches on keywords only (run: furrowly vectors build)"
        ]
    );
    let status = engine.status().await.unwrap().vectors.unwrap();
    assert_eq!((status.backlog, status.ready, status.failed), (1, 6, 0));

    // Re-embedding is idempotent: a second tick has nothing to do, the page ranks again.
    assert_eq!(engine.embed_backlog_tick(64).await.unwrap(), 1);
    assert_eq!(engine.embed_backlog_tick(64).await.unwrap(), 0);
    assert_eq!(
        engine.vector_doc_state(&url).await.unwrap(),
        Some(DocVectorState::Ready)
    );
    let v2 = embedder(e.dir.path(), alias())
        .embed(&["graphql modern schema".to_owned()])
        .await
        .unwrap()
        .remove(0);
    let hits = store.vector_search(MODEL, &v2, 1, None).unwrap();
    assert_eq!(hits[0].0, id);
    let found = engine
        .search(SearchRequest::new("graphql", Mode::Local, 10))
        .await
        .unwrap();
    assert!(found.notices.is_empty(), "{:?}", found.notices);
    assert_eq!(
        engine
            .vector_doc_state(&Url::parse("https://nowhere.example/").unwrap())
            .await
            .unwrap(),
        None
    );
}

/// Vectors written by an older build (no generation recorded) stay in the table, are listed as
/// pending and are re-embedded, not deleted and not ranked meanwhile.
#[tokio::test]
async fn vectors_of_an_unknown_generation_are_pending_until_re_embedded() {
    let e = embedded(|_| {}, alias()).await;
    break_with_sql(
        &e,
        "UPDATE doc_vectors SET model_version = '', chunker_version = 0",
    );
    let engine = reopened(&e).await;
    let status = engine.status().await.unwrap().vectors.unwrap();
    assert_eq!((status.docs, status.backlog), (6, 6));
    assert_eq!(engine.embed_backlog_tick(64).await.unwrap(), 6);
    let status = engine.status().await.unwrap().vectors.unwrap();
    assert_eq!((status.docs, status.backlog, status.ready), (6, 0, 6));
}

/// A poison document is counted as failed, and stays pending.
#[tokio::test]
async fn a_poison_document_shows_as_failed() {
    let e = env_with(
        None,
        true,
        PowerState::default(),
        None,
        vec![("FAKE_EMBED_POISON".into(), "poison".into())],
    )
    .await;
    open_store(e.dir.path())
        .upsert(&doc("https://bad.example/p", "a poison page"))
        .unwrap();
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 3);
    let status = e.engine.status().await.unwrap().vectors.unwrap();
    assert_eq!((status.backlog, status.failed, status.ready), (1, 1, 3));
    assert_eq!(
        e.engine
            .vector_doc_state(&Url::parse("https://bad.example/p").unwrap())
            .await
            .unwrap(),
        Some(DocVectorState::Failed)
    );
}

/// A document skipped as failed stops counting as failed once its text changes, is embedded or
/// is deleted: `failed` does not overstate, and the pending notice comes back for work a build
/// can still do.
#[tokio::test]
async fn a_failed_document_that_changes_is_pending_again_then_embedded() {
    let e = env_with(
        None,
        true,
        PowerState::default(),
        None,
        vec![("FAKE_EMBED_POISON".into(), "poison".into())],
    )
    .await;
    let bad = "https://bad.example/p";
    open_store(e.dir.path())
        .upsert(&doc(bad, "a poison page"))
        .unwrap();
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 3);
    let status = e.engine.status().await.unwrap().vectors.unwrap();
    assert_eq!((status.backlog, status.failed), (1, 1));
    // Only the failed document waits: no notice (a build cannot fix it).
    let found = e
        .engine
        .search(SearchRequest::new("page", Mode::Local, 10))
        .await
        .unwrap();
    assert!(found.notices.is_empty(), "{:?}", found.notices);

    // The page changes: it is pending again, not failed, and the notice is back.
    open_store(e.dir.path())
        .upsert(&doc(bad, "a healthy page now"))
        .unwrap();
    let url = Url::parse(bad).unwrap();
    assert_eq!(
        e.engine.vector_doc_state(&url).await.unwrap(),
        Some(DocVectorState::Pending)
    );
    let status = e.engine.status().await.unwrap().vectors.unwrap();
    assert_eq!((status.backlog, status.failed), (1, 0));
    let found = e
        .engine
        .search(SearchRequest::new("page", Mode::Local, 10))
        .await
        .unwrap();
    assert_eq!(
        found.notices,
        [
            "semantic search: 1 document is not embedded yet and matches on keywords only (run: furrowly vectors build)"
        ]
    );

    // The next tick embeds it; nothing is failed or pending.
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 1);
    assert_eq!(
        e.engine.vector_doc_state(&url).await.unwrap(),
        Some(DocVectorState::Ready)
    );
    let status = e.engine.status().await.unwrap().vectors.unwrap();
    assert_eq!((status.backlog, status.failed), (0, 0));
}

/// A failed document that is deleted no longer counts as failed.
#[tokio::test]
async fn a_deleted_failed_document_is_not_counted() {
    let e = env_with(
        None,
        true,
        PowerState::default(),
        None,
        vec![("FAKE_EMBED_POISON".into(), "poison".into())],
    )
    .await;
    let bad = "https://bad.example/p";
    open_store(e.dir.path())
        .upsert(&doc(bad, "a poison page"))
        .unwrap();
    assert_eq!(e.engine.embed_backlog_tick(16).await.unwrap(), 3);
    assert_eq!(e.engine.status().await.unwrap().vectors.unwrap().failed, 1);
    let id = doc_record(&e, bad).id;
    open_store(e.dir.path()).delete_doc(id).unwrap();
    assert_eq!(e.engine.status().await.unwrap().vectors.unwrap().failed, 0);
}
