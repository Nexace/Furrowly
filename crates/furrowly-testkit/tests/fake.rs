//! Drives `fake_rerank_worker` over the real frame protocol.

use std::io::Write;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use furrowly_core::rerank::proto::{RerankRequest, RerankResponse, decode, encode};
use furrowly_core::worker::proto::{read_msg, write_msg};

const EXE: &str = env!("CARGO_BIN_EXE_fake_rerank_worker");

fn spawn(mode: &str, args: &[&str]) -> Child {
    spawn_env(mode, args, &[])
}

fn spawn_env(mode: &str, args: &[&str], env: &[(&str, &str)]) -> Child {
    let mut cmd = Command::new(EXE);
    cmd.args(["--model-dir", "ignored", "--max-len", "256"])
        .args(args)
        .envs(env.iter().copied())
        .env("FAKE_RERANK_MODE", mode)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    cmd.spawn().unwrap()
}

fn send(child: &mut Child, req: &RerankRequest) {
    let stdin = child.stdin.as_mut().unwrap();
    write_msg(stdin, &encode(req), b"").unwrap();
    stdin.flush().unwrap();
}

/// Next response frame, or `None` if the worker closed stdout.
fn recv(child: &mut Child) -> Option<RerankResponse> {
    let (header, _) = read_msg(child.stdout.as_mut().unwrap()).unwrap()?;
    Some(decode(&header).unwrap())
}

fn call(child: &mut Child, req: &RerankRequest) -> RerankResponse {
    send(child, req);
    recv(child).unwrap()
}

fn shutdown(child: &mut Child) {
    send(child, &RerankRequest::Shutdown);
    let status = wait(child, Duration::from_secs(3));
    assert_eq!(status.code(), Some(0), "status {status:?}");
}

fn wait(child: &mut Child, limit: Duration) -> ExitStatus {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if start.elapsed() > limit {
            child.kill().ok();
            panic!("worker did not exit within {limit:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn keyword_mode_scores_winner() {
    let mut child = spawn("keyword", &[]);
    let resp = call(
        &mut child,
        &RerankRequest::Score {
            query: "q".into(),
            docs: vec!["a winner".into(), "b".into(), "winner winner".into()],
        },
    );
    assert_eq!(
        resp,
        RerankResponse::Scores {
            scores: vec![1.0, 0.0, 2.0]
        }
    );
    shutdown(&mut child);
}

#[test]
fn stats_reports_real_pid() {
    let mut child = spawn("keyword", &[]);
    let pid = child.id();
    let resp = call(&mut child, &RerankRequest::Stats);
    assert_eq!(
        resp,
        RerankResponse::Stats {
            pid,
            rss_bytes: 0,
            peak_rss_bytes: Some(0),
            model_load_ms: 0,
        }
    );
    shutdown(&mut child);
}

#[test]
fn exits_after_idle() {
    let mut child = spawn("keyword", &["--idle-secs", "1"]);
    let status = wait(&mut child, Duration::from_secs(3));
    assert_eq!(status.code(), Some(0));
}

#[test]
fn exits_on_stdin_eof() {
    let mut child = spawn("keyword", &[]);
    drop(child.stdin.take());
    let status = wait(&mut child, Duration::from_secs(3));
    assert_eq!(status.code(), Some(0));
}

#[test]
fn crash_mode_exits_3() {
    let mut child = spawn("crash", &[]);
    send(
        &mut child,
        &RerankRequest::Score {
            query: "q".into(),
            docs: vec!["a".into()],
        },
    );
    let status = wait(&mut child, Duration::from_secs(3));
    assert_eq!(status.code(), Some(3));
}

#[test]
fn crash_once_then_behaves_like_keyword() {
    let marker = std::env::temp_dir().join(format!("rerank_marker_{}", std::process::id()));
    std::fs::remove_file(&marker).ok();

    let mut first = Command::new(EXE)
        .args(["--idle-secs", "5"])
        .env("FAKE_RERANK_MODE", "crash_once")
        .env("FAKE_RERANK_MARKER", &marker)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    send(
        &mut first,
        &RerankRequest::Score {
            query: "q".into(),
            docs: vec!["a".into()],
        },
    );
    assert_eq!(wait(&mut first, Duration::from_secs(3)).code(), Some(3));
    assert!(marker.exists(), "marker must be created before exiting");

    let mut second = Command::new(EXE)
        .args(["--idle-secs", "5"])
        .env("FAKE_RERANK_MODE", "crash_once")
        .env("FAKE_RERANK_MARKER", &marker)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let resp = call(
        &mut second,
        &RerankRequest::Score {
            query: "q".into(),
            docs: vec!["a winner".into(), "b".into()],
        },
    );
    assert_eq!(
        resp,
        RerankResponse::Scores {
            scores: vec![1.0, 0.0]
        }
    );
    shutdown(&mut second);
    std::fs::remove_file(&marker).ok();
}

fn embed(child: &mut Child, texts: &[&str]) -> Vec<Vec<f32>> {
    let texts = texts.iter().map(|t| (*t).to_owned()).collect();
    match call(child, &RerankRequest::Embed { texts }) {
        RerankResponse::Vectors { dims, vectors } => {
            assert_eq!(dims, 384);
            assert!(vectors.iter().all(|v| v.len() == dims));
            vectors
        }
        other => panic!("{other:?}"),
    }
}

fn cos(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

#[test]
fn embed_mode_returns_deterministic_unit_vectors() {
    let mut child = spawn("keyword", &["--task", "embed"]);
    let a = embed(&mut child, &["How to Bake bread", "tax", ""]);
    assert_eq!(a.len(), 3);
    for v in &a {
        assert!((cos(v, v) - 1.0).abs() < 1e-4, "{}", cos(v, v));
    }
    // Same text, same vector; case does not matter.
    let b = embed(&mut child, &["how to bake BREAD"]);
    assert_eq!(a[0], b[0]);
    assert!(cos(&a[0], &a[1]).abs() < 0.3);
    shutdown(&mut child);
}

#[test]
fn embed_mode_shared_words_are_closer() {
    let mut child = spawn("keyword", &["--task", "embed"]);
    let v = embed(
        &mut child,
        &[
            "sourdough bread baking guide",
            "bread baking tips",
            "corporate tax deadline",
        ],
    );
    assert!(cos(&v[0], &v[1]) > cos(&v[0], &v[2]) + 0.3);
    shutdown(&mut child);
}

#[test]
fn embed_alias_makes_synonyms_identical() {
    let alias = [("FURROWLY_FAKE_EMBED_ALIAS", "automobile=car, Truck=car")];
    let mut child = spawn_env("keyword", &["--task", "embed"], &alias);
    let v = embed(
        &mut child,
        &["fast car", "fast automobile", "fast truck", "fast boat"],
    );
    assert_eq!(v[0], v[1]);
    assert_eq!(v[0], v[2]);
    assert!(cos(&v[0], &v[3]) < 0.9);
    shutdown(&mut child);
}

#[test]
fn embed_mode_refuses_score_and_too_many_texts_and_keeps_serving() {
    let mut child = spawn("keyword", &["--task", "embed"]);
    let r = call(
        &mut child,
        &RerankRequest::Score {
            query: "q".into(),
            docs: vec!["a winner".into()],
        },
    );
    assert!(matches!(r, RerankResponse::Error { .. }), "{r:?}");
    let r = call(
        &mut child,
        &RerankRequest::Embed {
            texts: vec!["t".into(); 65],
        },
    );
    assert!(matches!(r, RerankResponse::Error { .. }), "{r:?}");
    assert_eq!(embed(&mut child, &["still serving"]).len(), 1);
    assert!(matches!(
        call(&mut child, &RerankRequest::Stats),
        RerankResponse::Stats { .. }
    ));
    shutdown(&mut child);
}

#[test]
fn rerank_mode_refuses_embed() {
    let mut child = spawn("keyword", &[]);
    let r = call(
        &mut child,
        &RerankRequest::Embed {
            texts: vec!["t".into()],
        },
    );
    assert!(matches!(r, RerankResponse::Error { .. }), "{r:?}");
    let r = call(
        &mut child,
        &RerankRequest::Score {
            query: "q".into(),
            docs: vec!["a winner".into()],
        },
    );
    assert_eq!(r, RerankResponse::Scores { scores: vec![1.0] });
    shutdown(&mut child);
}

#[test]
fn unknown_task_exits_2() {
    let mut child = spawn("keyword", &["--task", "bogus"]);
    assert_eq!(wait(&mut child, Duration::from_secs(3)).code(), Some(2));
}
