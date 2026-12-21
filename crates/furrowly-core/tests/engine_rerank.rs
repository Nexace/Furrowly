//! Engine reranking against `fake_rerank_worker` (built with escargot): the worker scores a
//! document by its count of "winner". A fake installed model is a `manifest.sha256` plus
//! empty listed files.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use furrowly_core::config::Config;
use furrowly_core::engine::{
    Engine, EngineOptions, Mode, PassageSearchRequest, SearchRequest, SearchResponse,
};
use furrowly_core::local::est_tokens;
use furrowly_core::prefs::RuleAction;
use furrowly_core::rerank::RerankerStatus;
use furrowly_core::store::{DocSource, NewDocument, Store};
use furrowly_core::urlnorm::Url;
use tempfile::TempDir;

const QUERY: &str = "async";
const MISSING: &str =
    "Reranker enabled but model not installed; run: furrowly models install minilm-l6-int8";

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

/// BM25 puts the two `async`-heavy pages first; the "winner" page matches once.
const DOCS: [(&str, &str, &str); 3] = [
    (
        "https://one.example/a",
        "async async guide",
        "async async async runtime tasks and async executors",
    ),
    (
        "https://two.example/b",
        "async primer",
        "async tasks, async await and async streams",
    ),
    (
        "https://winner.example/c",
        "notes",
        "this winner page mentions async only once",
    ),
];

fn seed(dir: &Path) {
    let mut store = Store::open(&dir.join("furrowly.db")).unwrap();
    for (url, title, text) in DOCS {
        store
            .upsert(&NewDocument {
                url: Url::parse(url).unwrap(),
                title: title.to_owned(),
                markdown: text.to_owned(),
                text: text.to_owned(),
                passages: vec![text.to_owned()],
                fetched_at: 100,
                source: DocSource::AgentFetch,
            })
            .unwrap();
    }
}

fn install_fake_model(dir: &Path) {
    let model = dir.join("models").join("minilm-l6-int8");
    std::fs::create_dir_all(&model).unwrap();
    std::fs::write(model.join("model.onnx"), b"").unwrap();
    std::fs::write(
        model.join("manifest.sha256"),
        format!("{}  model.onnx\n", "0".repeat(64)),
    )
    .unwrap();
}

struct Env {
    engine: Engine,
    dir: TempDir,
}

/// `mode` None: reranking off. Otherwise on, with the fake worker in that mode.
async fn env(mode: Option<&str>, installed: bool, idle_secs: u64) -> Env {
    let dir = TempDir::new().unwrap();
    seed(dir.path());
    if installed {
        install_fake_model(dir.path());
    }
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    config.rerank.enabled = mode.is_some();
    config.rerank.idle_unload_secs = idle_secs;
    let engine = Engine::open_with_options(config, EngineOptions::default())
        .await
        .unwrap();
    let engine = match mode {
        Some(mode) => {
            engine.with_rerank_worker(FAKE.clone(), vec![("FAKE_RERANK_MODE".into(), mode.into())])
        }
        None => engine,
    };
    Env { engine, dir }
}

fn urls(response: &SearchResponse) -> Vec<String> {
    response.results.iter().map(|r| r.url.to_string()).collect()
}

fn is_winner(url: &str) -> bool {
    url.contains("winner.example")
}

async fn search(env: &Env) -> SearchResponse {
    env.engine
        .search(SearchRequest::new(QUERY, Mode::Local, 10))
        .await
        .unwrap()
}

#[tokio::test]
async fn disabled_by_default_no_worker_spawned() {
    let e = env(None, true, 60).await;
    let response = search(&e).await;
    assert_eq!(response.results.len(), 3);
    assert!(response.notices.is_empty(), "{:?}", response.notices);
    e.engine
        .search_passages(PassageSearchRequest::new(QUERY, 1000, 5))
        .await
        .unwrap();
    let status = e.engine.status().await.unwrap();
    assert_eq!(
        status.reranker,
        RerankerStatus {
            enabled: false,
            installed: true,
            running: false,
            disabled_reason: None
        }
    );
    assert_eq!(status.model_bytes, 0);
}

#[tokio::test]
async fn disabled_does_not_touch_the_model_directory() {
    let e = env(None, false, 60).await;
    search(&e).await;
    assert!(!e.dir.path().join("models").exists());
}

#[tokio::test]
async fn enabled_without_model_gives_notice() {
    let e = env(Some("keyword"), false, 60).await;
    let baseline = urls(&env(None, false, 60).await.engine_search().await);
    let response = search(&e).await;
    assert_eq!(response.notices, [MISSING]);
    assert_eq!(urls(&response), baseline);
    let status = e.engine.status().await.unwrap();
    assert!(status.reranker.enabled && !status.reranker.installed && !status.reranker.running);
}

#[tokio::test]
async fn passages_hand_the_notice_back_when_the_model_is_missing() {
    let e = env(Some("keyword"), false, 60).await;
    let found = e
        .engine
        .search_passages(PassageSearchRequest::new(QUERY, 1000, 5))
        .await
        .unwrap();
    assert_eq!(found.notice.as_deref(), Some(MISSING));
    assert!(!found.hits.is_empty());

    // Reranking off: nothing to say.
    let off = env(None, false, 60).await;
    let found = off
        .engine
        .search_passages(PassageSearchRequest::new(QUERY, 1000, 5))
        .await
        .unwrap();
    assert_eq!(found.notice, None);
}

#[tokio::test]
async fn rerank_reorders_local_results() {
    let baseline = urls(&env(None, true, 60).await.engine_search().await);
    assert!(!is_winner(&baseline[0]), "{baseline:?}");
    let e = env(Some("keyword"), true, 60).await;
    let response = search(&e).await;
    assert!(response.notices.is_empty(), "{:?}", response.notices);
    assert!(is_winner(&urls(&response)[0]), "{:?}", urls(&response));
    assert_eq!(response.results.len(), 3);
    let status = e.engine.status().await.unwrap();
    assert!(status.reranker.enabled && status.reranker.installed && status.reranker.running);
    assert_eq!(status.model_bytes, 0);
}

#[tokio::test]
async fn worker_failure_falls_back_with_notice() {
    let baseline = urls(&env(None, true, 60).await.engine_search().await);
    let e = env(Some("crash"), true, 60).await;
    let response = search(&e).await;
    assert_eq!(urls(&response), baseline);
    assert_eq!(response.notices.len(), 1, "{:?}", response.notices);
    assert!(
        response.notices[0].starts_with("Reranker unavailable (")
            && response.notices[0].ends_with("); showing keyword ranking."),
        "{:?}",
        response.notices
    );
}

#[tokio::test]
async fn passages_budget_applied_after_rerank() {
    let e = env(Some("keyword"), true, 60).await;
    let winner_tokens = est_tokens(DOCS[2].2);
    let budget = winner_tokens * 2;
    let passages = e
        .engine
        .search_passages(PassageSearchRequest::new(QUERY, budget, 5))
        .await
        .unwrap()
        .hits;
    assert!(is_winner(passages[0].url.as_str()), "{passages:?}");
    assert!(passages.iter().map(|p| p.est_tokens).sum::<usize>() <= budget);
    assert!(
        passages.len() < 3,
        "budget must cut something: {passages:?}"
    );
}

#[tokio::test]
async fn lowered_domain_applies_after_rerank() {
    let e = env(Some("keyword"), true, 60).await;
    assert!(is_winner(&urls(&search(&e).await)[0]));
    e.engine
        .set_rule("winner.example", RuleAction::Lower)
        .await
        .unwrap();
    let after = urls(&search(&e).await);
    assert!(!is_winner(&after[0]), "{after:?}");
    assert!(after.iter().any(|u| is_winner(u)));
}

#[tokio::test]
async fn blocked_domain_not_reintroduced() {
    let e = env(Some("keyword"), true, 60).await;
    e.engine
        .set_rule("winner.example", RuleAction::Block)
        .await
        .unwrap();
    let after = urls(&search(&e).await);
    assert_eq!(after.len(), 2, "{after:?}");
    assert!(!after.iter().any(|u| is_winner(u)));
    let passages = e
        .engine
        .search_passages(PassageSearchRequest::new(QUERY, 1000, 5))
        .await
        .unwrap()
        .hits;
    assert!(!passages.iter().any(|p| is_winner(p.url.as_str())));
}

#[tokio::test]
async fn worker_exits_after_idle() {
    let e = env(Some("keyword"), true, 1).await;
    search(&e).await;
    assert!(e.engine.status().await.unwrap().reranker.running);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!e.engine.status().await.unwrap().reranker.running);
}

impl Env {
    async fn engine_search(&self) -> SearchResponse {
        search(self).await
    }
}

/// 80 pages on distinct hosts; "w-head" and "w-tail" both mention "winner" but BM25 puts
/// "w-head" inside the first 64 results and "w-tail" outside them.
async fn many(rerank: bool) -> Env {
    let dir = TempDir::new().unwrap();
    {
        let mut store = Store::open(&dir.path().join("furrowly.db")).unwrap();
        for i in 0..80 {
            let text = match i {
                30 => format!("winner {}", "async ".repeat(50)),
                79 => format!("winner winner async {}", "lorem ".repeat(400)),
                _ => format!("async {}", "async ".repeat(80 - i)),
            };
            let name = match i {
                30 => "w-head".to_owned(),
                79 => "w-tail".to_owned(),
                _ => format!("p{i}"),
            };
            store
                .upsert(&NewDocument {
                    url: Url::parse(&format!("https://{name}.example/")).unwrap(),
                    title: format!("page {i}"),
                    markdown: text.clone(),
                    text: text.clone(),
                    passages: vec![text],
                    fetched_at: 100,
                    source: DocSource::AgentFetch,
                })
                .unwrap();
        }
    }
    install_fake_model(dir.path());
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    config.rerank.enabled = rerank;
    // Not clamped here (that happens on load): deeper than the worker accepts.
    config.rerank.candidates = 100;
    let engine = Engine::open_with_options(config, EngineOptions::default())
        .await
        .unwrap();
    let engine = if rerank {
        engine.with_rerank_worker(
            FAKE.clone(),
            vec![("FAKE_RERANK_MODE".into(), "keyword".into())],
        )
    } else {
        engine
    };
    Env { engine, dir }
}

#[tokio::test]
async fn pool_over_64_reranks_the_head_and_keeps_the_tail_order() {
    let off = many(false).await;
    let baseline = urls(
        &off.engine
            .search(SearchRequest::new(QUERY, Mode::Local, 100))
            .await
            .unwrap(),
    );
    let pos = |list: &[String], name: &str| list.iter().position(|u| u.contains(name)).unwrap();
    assert_eq!(baseline.len(), 80);
    let (head, tail) = (pos(&baseline, "w-head"), pos(&baseline, "w-tail"));
    assert!((1..64).contains(&head) && tail >= 64, "{head} {tail}");

    let on = many(true).await;
    let response = on
        .engine
        .search(SearchRequest::new(QUERY, Mode::Local, 100))
        .await
        .unwrap();
    assert!(response.notices.is_empty(), "{:?}", response.notices);
    let got = urls(&response);
    let mut want = baseline.clone();
    let winner = want.remove(head);
    want.insert(0, winner);
    assert_eq!(got, want);

    let passages = on
        .engine
        .search_passages(PassageSearchRequest::new(QUERY, usize::MAX, 100))
        .await
        .unwrap()
        .hits;
    assert!(passages[0].url.as_str().contains("w-head"));
    assert!(
        passages[64..]
            .iter()
            .any(|p| p.url.as_str().contains("w-tail"))
    );
}

/// 6 pages on one host that BM25 ranks first, then 20 pages on other hosts.
async fn one_host_first(mode: Option<&str>) -> Env {
    let dir = TempDir::new().unwrap();
    {
        let mut store = Store::open(&dir.path().join("furrowly.db")).unwrap();
        let pages = (0..6)
            .map(|i| {
                (
                    format!("https://same.example/{i}"),
                    "async async async".to_owned(),
                )
            })
            .chain((0..20).map(|i| {
                (
                    format!("https://o{i}.example/"),
                    format!("async notes {i} with some longer filler text about other things"),
                )
            }));
        for (url, text) in pages {
            store
                .upsert(&NewDocument {
                    url: Url::parse(&url).unwrap(),
                    title: "page".to_owned(),
                    markdown: text.clone(),
                    text: text.clone(),
                    passages: vec![text],
                    fetched_at: 100,
                    source: DocSource::AgentFetch,
                })
                .unwrap();
        }
    }
    install_fake_model(dir.path());
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    config.rerank.enabled = mode.is_some();
    let engine = Engine::open_with_options(config, EngineOptions::default())
        .await
        .unwrap();
    let engine = match mode {
        Some(mode) => {
            engine.with_rerank_worker(FAKE.clone(), vec![("FAKE_RERANK_MODE".into(), mode.into())])
        }
        None => engine,
    };
    Env { engine, dir }
}

/// Reranking must not shrink the pool the ranking rules see: diversity and a lowered domain
/// act on the same `limit * 2` pool with reranking off, on, and failing.
#[tokio::test]
async fn ranking_rules_see_the_full_pool_with_reranking() {
    for mode in [None, Some("keyword"), Some("crash")] {
        let e = one_host_first(mode).await;
        let same = |urls: &[String]| urls.iter().filter(|u| u.contains("same.example")).count();
        let got = urls(&search(&e).await);
        assert_eq!(got.len(), 10, "{mode:?}: {got:?}");
        assert_eq!(same(&got[..7]), 3, "{mode:?}: {got:?}");
        e.engine
            .set_rule("same.example", RuleAction::Lower)
            .await
            .unwrap();
        // Lowered, the host falls below the 14 other pages in the pool and out of the top 10.
        let got = urls(&search(&e).await);
        assert_eq!(got.len(), 10, "{mode:?}: {got:?}");
        assert_eq!(same(&got), 0, "{mode:?}: {got:?}");
    }
}
