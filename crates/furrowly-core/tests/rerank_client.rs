//! `Reranker` lifecycle against `fake_rerank_worker` (built with escargot).

use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use furrowly_core::rerank::{RerankError, Reranker, RerankerSpec, RerankerState};
use sysinfo::{Pid, ProcessesToUpdate, System};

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

fn spec(exe: &Path) -> RerankerSpec {
    RerankerSpec {
        exe: exe.to_path_buf(),
        model_dir: PathBuf::from("ignored"),
        idle_unload: Duration::from_secs(60),
        timeout: Duration::from_secs(10),
        max_seq_len: 256,
    }
}

fn reranker(mode: &str) -> Reranker {
    Reranker::new(spec(&FAKE)).with_env(vec![("FAKE_RERANK_MODE".into(), mode.into())])
}

fn docs() -> Vec<String> {
    vec!["a winner winner".into(), "nothing".into(), "winner".into()]
}

fn pid(r: &Reranker) -> u32 {
    match r.state() {
        RerankerState::Running { pid } => pid,
        other => panic!("not running: {other:?}"),
    }
}

fn alive(pid: u32) -> bool {
    let mut sys = System::new();
    let pid = Pid::from_u32(pid);
    sys.refresh_processes(ProcessesToUpdate::Some(&[pid]), true);
    // A zombie counts as alive: the parent must reap its children.
    sys.process(pid).is_some()
}

/// Polls until `pid` is gone; panics after `limit`.
async fn gone_within(pid: u32, limit: Duration) {
    let start = Instant::now();
    while alive(pid) {
        assert!(
            start.elapsed() < limit,
            "pid {pid} still alive after {limit:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn new_never_spawns() {
    let r = reranker("keyword");
    assert_eq!(r.state(), RerankerState::Idle);
}

#[tokio::test]
async fn first_call_spawns_then_reuses() {
    let r = reranker("keyword");
    assert_eq!(r.rerank("q", &docs()).await.unwrap(), vec![2.0, 0.0, 1.0]);
    let first = pid(&r);
    assert!(alive(first));
    r.rerank("q", &docs()).await.unwrap();
    assert_eq!(pid(&r), first);
    assert_eq!(r.stats().await.unwrap().pid, first);
}

#[tokio::test]
async fn idle_unload_ends_process() {
    let mut s = spec(&FAKE);
    s.idle_unload = Duration::from_secs(1);
    let r = Reranker::new(s);
    r.rerank("q", &docs()).await.unwrap();
    let first = pid(&r);
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!alive(first));
    assert_eq!(r.state(), RerankerState::Idle);
    r.rerank("q", &docs()).await.unwrap();
    assert_ne!(pid(&r), first);
}

#[tokio::test]
async fn timeout_kills_and_errors() {
    let mut s = spec(&FAKE);
    s.timeout = Duration::from_millis(300);
    let r = Reranker::new(s).with_env(vec![("FAKE_RERANK_MODE".into(), "sleep".into())]);
    // Sleep mode never replies: watch for the child while the call hangs.
    let start = Instant::now();
    let d = docs();
    let fut = r.rerank("q", &d);
    tokio::pin!(fut);
    let child = loop {
        tokio::select! {
            res = &mut fut => panic!("finished before the child was seen: {res:?}"),
            () = tokio::time::sleep(Duration::from_millis(10)) => {
                if let RerankerState::Running { pid } = r.state() { break pid; }
            }
        }
    };
    assert_eq!(fut.await, Err(RerankError::Timeout));
    assert!(
        start.elapsed() < Duration::from_secs(1),
        "{:?}",
        start.elapsed()
    );
    assert_eq!(r.state(), RerankerState::Idle);
    gone_within(child, Duration::from_secs(1)).await;
}

#[tokio::test]
async fn crash_then_respawn() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("crashed");
    let r = Reranker::new(spec(&FAKE)).with_env(vec![
        ("FAKE_RERANK_MODE".into(), "crash_once".into()),
        (
            "FAKE_RERANK_MARKER".into(),
            marker.to_string_lossy().into_owned(),
        ),
    ]);
    match r.rerank("q", &docs()).await {
        Err(RerankError::Crashed(msg)) => assert!(msg.starts_with("exit code 3"), "{msg}"),
        other => panic!("expected crash, got {other:?}"),
    }
    assert_eq!(r.state(), RerankerState::Idle);
    assert_eq!(r.rerank("q", &docs()).await.unwrap(), vec![2.0, 0.0, 1.0]);
}

#[tokio::test]
async fn three_failures_disable() {
    let r = reranker("crash");
    for _ in 0..3 {
        assert!(matches!(
            r.rerank("q", &docs()).await,
            Err(RerankError::Crashed(_))
        ));
    }
    assert!(matches!(
        r.rerank("q", &docs()).await,
        Err(RerankError::Disabled(_))
    ));
    match r.state() {
        RerankerState::Disabled { reason } => assert!(reason.contains("exit code 3"), "{reason}"),
        other => panic!("expected disabled, got {other:?}"),
    }
}

#[tokio::test]
async fn too_many_docs_is_invalid_input() {
    let r = reranker("keyword");
    let many = vec!["winner".to_string(); 65];
    assert!(matches!(
        r.rerank("q", &many).await,
        Err(RerankError::InvalidInput(_))
    ));
    assert_eq!(r.state(), RerankerState::Idle);
}

#[tokio::test]
async fn long_query_and_docs_are_cut_not_rejected() {
    let r = reranker("keyword");
    let query = "é".repeat(5_000);
    let docs = vec![
        // 4,000 chars exactly: kept whole.
        format!("{}winner", "é".repeat(3_994)),
        // "winner" starts at char 3,999: cut to "w".
        format!("{}winner", "é".repeat(3_999)),
        format!("{}winner", "x".repeat(10_000)),
    ];
    assert_eq!(r.rerank(&query, &docs).await.unwrap(), vec![1.0, 0.0, 0.0]);
}

#[tokio::test]
async fn missing_worker_binary() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir.path().join("no-such-worker");
    let r = Reranker::new(spec(&exe));
    assert_eq!(
        r.rerank("q", &docs()).await,
        Err(RerankError::WorkerMissing(exe))
    );
    assert_eq!(r.state(), RerankerState::Idle);
}

#[tokio::test]
async fn drop_kills_worker() {
    let r = reranker("keyword");
    r.rerank("q", &docs()).await.unwrap();
    let child = pid(&r);
    drop(r);
    gone_within(child, Duration::from_secs(2)).await;
}

#[tokio::test]
async fn concurrent_calls_are_serialized() {
    let r = reranker("keyword");
    let d = docs();
    let (a, b, c, e) = tokio::join!(
        r.rerank("q", &d),
        r.rerank("q", &d),
        r.rerank("q", &d),
        r.rerank("q", &d)
    );
    for res in [a, b, c, e] {
        assert_eq!(res.unwrap(), vec![2.0, 0.0, 1.0]);
    }
    let one = pid(&r);
    assert_eq!(r.stats().await.unwrap().pid, one);
}

#[tokio::test]
async fn worker_stderr_in_error() {
    let r = reranker("crash");
    match r.rerank("q", &docs()).await {
        Err(RerankError::Crashed(msg)) => assert!(msg.contains("boom"), "{msg}"),
        other => panic!("expected crash, got {other:?}"),
    }
}
