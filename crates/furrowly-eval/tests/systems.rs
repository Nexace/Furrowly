//! Systems runner over a 50-doc synthetic dataset; rerank tests use `fake_rerank_worker`.

use std::path::PathBuf;
use std::sync::LazyLock;
use std::time::Duration;

use furrowly_core::rerank::RerankerSpec;
use furrowly_eval::dataset::{Dataset, Doc, Query};
use furrowly_eval::systems::{SystemKind, ingest, run, run_with};
use tempfile::TempDir;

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

fn spec() -> RerankerSpec {
    RerankerSpec {
        exe: FAKE.clone(),
        model_dir: PathBuf::from("ignored"),
        idle_unload: Duration::from_secs(60),
        timeout: Duration::from_secs(10),
        max_seq_len: 256,
    }
}

/// 50 docs; each has a unique title word `topicN`; docs 0..20 share the body word `shared`.
/// Doc 7 also says "winner", so the fake reranker puts it first.
fn dataset(queries: &[&str]) -> Dataset {
    let corpus = (0..50)
        .map(|i| Doc {
            id: format!("d{i}"),
            title: format!("topic{i} guide"),
            text: format!(
                "{} background text about subject{i}. {}",
                if i < 20 { "shared" } else { "other" },
                if i == 7 { "winner winner" } else { "" }
            ),
        })
        .collect();
    Dataset {
        name: "synthetic".into(),
        corpus,
        queries: queries
            .iter()
            .enumerate()
            .map(|(i, q)| Query {
                id: format!("q{i}"),
                text: (*q).into(),
            })
            .collect(),
        qrels: Default::default(),
    }
}

fn built(kind: SystemKind, ds: &Dataset) -> TempDir {
    let dir = TempDir::new().unwrap();
    let stats = ingest(kind, ds, dir.path()).unwrap();
    assert_eq!(stats.docs, 50);
    assert!(stats.disk_bytes > 0);
    dir
}

#[tokio::test]
async fn bm25_finds_exact_title_match() {
    let ds = dataset(&["topic12"]);
    let dir = built(SystemKind::FurrowlyBm25, &ds);
    let r = run(SystemKind::FurrowlyBm25, &ds, dir.path(), None)
        .await
        .unwrap();
    assert_eq!(r.runs["q0"][0], "d12");
}

#[tokio::test]
async fn tantivy_finds_exact_title_match() {
    let ds = dataset(&["topic12"]);
    let dir = built(SystemKind::TantivyBm25, &ds);
    let r = run(SystemKind::TantivyBm25, &ds, dir.path(), None)
        .await
        .unwrap();
    assert_eq!(r.runs["q0"][0], "d12");
}

#[tokio::test]
async fn tantivy_query_never_errors() {
    let ds = dataset(&["\"", "a*", "(x", "AND", "🔥", "東京"]);
    for kind in [SystemKind::TantivyBm25, SystemKind::FurrowlyBm25] {
        let dir = built(kind, &ds);
        let r = run(kind, &ds, dir.path(), None).await.unwrap();
        assert_eq!(r.runs.len(), 6, "{}", kind.name());
    }
}

#[tokio::test]
async fn runs_have_at_most_10_unique_per_query() {
    let ds = dataset(&["shared", "guide", "topic3"]);
    for kind in [SystemKind::FurrowlyBm25, SystemKind::TantivyBm25] {
        let dir = built(kind, &ds);
        let r = run(kind, &ds, dir.path(), None).await.unwrap();
        for ids in r.runs.values() {
            let unique: std::collections::BTreeSet<_> = ids.iter().collect();
            assert!(ids.len() <= 10 && unique.len() == ids.len(), "{ids:?}");
        }
        assert_eq!(r.runs["q0"].len(), 10, "{}", kind.name());
    }
}

#[tokio::test]
async fn one_latency_sample_per_query() {
    let ds = dataset(&["topic1", "topic2", "shared"]);
    let dir = built(SystemKind::FurrowlyBm25, &ds);
    let r = run(SystemKind::FurrowlyBm25, &ds, dir.path(), None)
        .await
        .unwrap();
    assert_eq!(r.latency_ms.len(), 3);
    assert!(r.p50_ms <= r.p95_ms);
    assert!(r.cold_ms.is_none() && r.worker.is_none());
}

#[tokio::test]
async fn rerank_with_fake_worker_reorders() {
    let ds = dataset(&["shared"]);
    let dir = built(SystemKind::FurrowlyBm25, &ds);
    let plain = run(SystemKind::FurrowlyBm25, &ds, dir.path(), None)
        .await
        .unwrap();
    let r = run(SystemKind::FurrowlyRerank, &ds, dir.path(), Some(spec()))
        .await
        .unwrap();
    assert_ne!(plain.runs["q0"][0], "d7", "doc 7 must not already lead");
    assert_eq!(r.runs["q0"][0], "d7");
    assert!(r.cold_ms.is_some());
    assert!(r.worker.is_some());
}

#[tokio::test]
async fn rerank_top10_subset_of_bm25_top30() {
    let ds = dataset(&["guide", "shared"]);
    let dir = built(SystemKind::FurrowlyBm25, &ds);
    let r = run(SystemKind::FurrowlyRerank, &ds, dir.path(), Some(spec()))
        .await
        .unwrap();
    // The 30-candidate pool equals BM25's top 30; recompute it through the public API.
    let store = furrowly_core::store::Store::open(&dir.path().join("furrowly.db")).unwrap();
    for q in &ds.queries {
        let pool: Vec<String> = furrowly_core::local::search_candidates(&store, &q.text, 30)
            .unwrap()
            .into_iter()
            .map(|c| c.hit.url.path().rsplit('/').next().unwrap().to_owned())
            .collect();
        assert!(pool.len() >= 10);
        assert_eq!(r.runs[&q.id].len(), 10);
        assert!(r.runs[&q.id].iter().all(|id| pool.contains(id)));
    }
}

#[tokio::test]
async fn rerank_candidates_out_of_range_is_an_error() {
    let ds = dataset(&["shared"]);
    let dir = built(SystemKind::FurrowlyBm25, &ds);
    for n in [0, 65] {
        assert!(
            run_with(SystemKind::FurrowlyRerank, &ds, dir.path(), Some(spec()), n)
                .await
                .is_err()
        );
    }
}

#[tokio::test]
async fn rerank_without_spec_is_an_error() {
    let ds = dataset(&["shared"]);
    let dir = built(SystemKind::FurrowlyBm25, &ds);
    assert!(
        run(SystemKind::FurrowlyRerank, &ds, dir.path(), None)
            .await
            .is_err()
    );
    assert!(ingest(SystemKind::FurrowlyRerank, &ds, dir.path()).is_err());
}

fn embed_spec() -> furrowly_eval::semantic::EmbedSpec {
    furrowly_eval::semantic::EmbedSpec {
        exe: FAKE.clone(),
        model_dir: PathBuf::from("ignored"),
        max_seq_len: 256,
        timeout: Duration::from_secs(10),
    }
}

#[tokio::test]
async fn hybrid_vec_runs_on_tiny_dataset() {
    let mut ds = dataset(&["topic3", "shared subject", "winner", "nothing matches zzz"]);
    ds.corpus.truncate(20);
    let dir = TempDir::new().unwrap();
    ingest(SystemKind::FurrowlyBm25, &ds, dir.path()).unwrap();

    // Semantic systems need the embedding pass first.
    assert!(
        furrowly_eval::run_vec(SystemKind::FurrowlyHybridVec, &ds, dir.path(), embed_spec())
            .await
            .is_err()
    );
    assert!(ingest(SystemKind::FurrowlyHybridVec, &ds, dir.path()).is_err());

    let stats = furrowly_eval::semantic::embed_index(&ds, dir.path(), &embed_spec())
        .await
        .unwrap();
    assert_eq!(stats.docs, 20);
    assert!(stats.passages >= 20 && stats.passages_per_sec > 0.0);
    assert_eq!(stats.vector_blob_bytes, (stats.passages * 388) as u64);
    assert!(stats.bm25_bytes > 0 && stats.vector_bytes > 0);
    // A second pass over an index that already holds vectors is refused (sizes would be wrong).
    assert!(
        furrowly_eval::semantic::embed_index(&ds, dir.path(), &embed_spec())
            .await
            .is_err()
    );

    for kind in [SystemKind::FurrowlyVec, SystemKind::FurrowlyHybridVec] {
        let r = furrowly_eval::run_vec(kind, &ds, dir.path(), embed_spec())
            .await
            .unwrap();
        assert_eq!(r.system, kind.name());
        assert_eq!(r.runs.len(), ds.queries.len(), "a run for every query");
        assert_eq!(r.latency_ms.len(), ds.queries.len());
        for ids in r.runs.values() {
            let unique: std::collections::BTreeSet<_> = ids.iter().collect();
            assert!(!ids.is_empty() && ids.len() <= 10 && unique.len() == ids.len());
        }
        assert!(r.cold_ms.is_some() && r.worker.is_some());
        assert_eq!(r.embed.as_ref(), Some(&stats));
    }
    // BM25's exact title match survives the fusion.
    let hybrid =
        furrowly_eval::run_vec(SystemKind::FurrowlyHybridVec, &ds, dir.path(), embed_spec())
            .await
            .unwrap();
    assert_eq!(hybrid.runs["q0"][0], "d3");

    // Query and passage settings must match: max_seq_len, model directory and model.onnx.
    let mut other = embed_spec();
    other.max_seq_len = 128;
    assert!(
        furrowly_eval::run_vec(SystemKind::FurrowlyVec, &ds, dir.path(), other)
            .await
            .is_err()
    );
    let models = TempDir::new().unwrap();
    for (name, bytes) in [("a", b"model a"), ("b", b"model b")] {
        std::fs::create_dir(models.path().join(name)).unwrap();
        std::fs::write(models.path().join(name).join("model.onnx"), bytes).unwrap();
    }
    let with_model = |name: &str| {
        let mut spec = embed_spec();
        spec.model_dir = models.path().join(name);
        spec
    };
    let fresh = TempDir::new().unwrap();
    ingest(SystemKind::FurrowlyBm25, &ds, fresh.path()).unwrap();
    let stats = furrowly_eval::semantic::embed_index(&ds, fresh.path(), &with_model("a"))
        .await
        .unwrap();
    assert_eq!(stats.model_sha256.as_ref().map(String::len), Some(64));
    assert!(
        furrowly_eval::run_vec(SystemKind::FurrowlyVec, &ds, fresh.path(), with_model("a"))
            .await
            .is_ok()
    );
    std::fs::write(models.path().join("b").join("model.onnx"), b"model a").unwrap();
    assert!(
        furrowly_eval::run_vec(SystemKind::FurrowlyVec, &ds, fresh.path(), with_model("b"))
            .await
            .is_err(),
        "another directory with the same bytes is still another model directory"
    );
    std::fs::write(models.path().join("a").join("model.onnx"), b"changed").unwrap();
    assert!(
        furrowly_eval::run_vec(SystemKind::FurrowlyVec, &ds, fresh.path(), with_model("a"))
            .await
            .is_err(),
        "same directory, different model.onnx"
    );
}
