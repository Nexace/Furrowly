//! The real worker under the real client, so the per-OS child limits in
//! `furrowly_core::worker::limits` apply (Linux: `RLIMIT_AS` 600 MiB). On macOS and
//! Windows that address-space cap is not what is enforced, so the Linux limit is only
//! exercised when this test runs on Linux CI. Skips when `FURROWLY_TEST_MODEL_DIR` is unset.

use std::path::PathBuf;
use std::time::Duration;

use furrowly_core::rerank::{Reranker, RerankerSpec};

#[tokio::test(flavor = "multi_thread")]
async fn real_worker_scores_64_docs_under_limits() {
    let Some(model_dir) = std::env::var_os("FURROWLY_TEST_MODEL_DIR").map(PathBuf::from) else {
        println!("skipped: no model");
        return;
    };
    let reranker = Reranker::new(RerankerSpec {
        exe: PathBuf::from(env!("CARGO_BIN_EXE_furrowly-rerank")),
        model_dir,
        idle_unload: Duration::from_secs(30),
        // Debug builds load and score slowly; this is a limits test, not a latency one.
        timeout: Duration::from_secs(120),
        max_seq_len: 256,
    });
    let docs: Vec<String> = (0..64)
        .map(|i| {
            format!("Document {i} about rivers, bridges and the history of the city. ").repeat(40)
        })
        .collect();
    let scores = reranker
        .rerank("when was the old bridge built", &docs)
        .await
        .expect("real worker scores under the child limits");
    assert_eq!(scores.len(), 64);
    assert!(scores.iter().all(|s| s.is_finite()), "{scores:?}");

    let stats = reranker.stats().await.unwrap();
    if let Some(peak) = stats.peak_rss_bytes {
        assert!(peak < 500 * 1024 * 1024, "worker peak RSS {peak} B");
    }
}
