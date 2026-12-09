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
