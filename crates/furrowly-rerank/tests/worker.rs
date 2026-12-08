//! Worker tests. Model-dependent ones read `FURROWLY_TEST_MODEL_DIR` and skip when it is unset.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use furrowly_core::rerank::proto::{RerankRequest, RerankResponse, decode, encode};
use furrowly_core::worker::proto::{read_msg, write_msg};
use furrowly_rerank::model::CrossEncoder;

fn model_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("FURROWLY_TEST_MODEL_DIR").map(PathBuf::from);
    if dir.is_none() {
        println!("skipped: no model");
    }
    dir
}

struct Worker {
    child: Child,
    stdin: Option<ChildStdin>,
    stdout: ChildStdout,
}

impl Worker {
    fn spawn(dir: &std::path::Path, extra: &[&str]) -> Worker {
        let mut child = Command::new(env!("CARGO_BIN_EXE_furrowly-rerank"))
            .arg("--model-dir")
            .arg(dir)
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let (stdin, stdout) = (child.stdin.take(), child.stdout.take().unwrap());
        Worker {
            child,
            stdin,
            stdout,
        }
    }

    fn call(&mut self, req: &RerankRequest) -> RerankResponse {
        let stdin = self.stdin.as_mut().unwrap();
        write_msg(stdin, &encode(req), b"").unwrap();
        stdin.flush().unwrap();
        let (header, _) = read_msg(&mut self.stdout).unwrap().expect("reply");
        decode(&header).unwrap()
    }

    fn wait_exit(&mut self, within: Duration) -> i32 {
        let start = Instant::now();
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code().unwrap_or(-1);
            }
            assert!(start.elapsed() < within, "worker did not exit");
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn score_req(query: &str, docs: Vec<String>) -> RerankRequest {
    RerankRequest::Score {
        query: query.into(),
        docs,
    }
}

fn strs(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| (*s).to_owned()).collect()
}

#[test]
fn relevant_passage_scores_higher() {
    let Some(dir) = model_dir() else { return };
    let mut m = CrossEncoder::load(&dir, 2).unwrap();
    let docs = strs(&[
        "Spiders have eight legs and two main body segments.",
        "The Eiffel Tower is in Paris.",
    ]);
    let s = m
        .score("how many legs does a spider have", &docs, 256)
        .unwrap();
    assert!(s[0] > s[1], "{s:?}");
}

#[test]
fn one_score_per_doc_in_order() {
    let Some(dir) = model_dir() else { return };
    let mut m = CrossEncoder::load(&dir, 2).unwrap();
    let mut docs = strs(&[
        "Spiders have eight legs.",
        "The Eiffel Tower is in Paris.",
        "Insects have six legs and three body parts, a much longer sentence than the first one.",
        "Rust is a systems language.",
        "Octopuses have eight arms.",
    ]);
    let fwd = m
        .score("how many legs does a spider have", &docs, 256)
        .unwrap();
    assert_eq!(fwd.len(), docs.len());
    docs.reverse();
    let mut rev = m
        .score("how many legs does a spider have", &docs, 256)
        .unwrap();
    rev.reverse();
    for (a, b) in fwd.iter().zip(&rev) {
        assert!((a - b).abs() < 1e-4, "{a} vs {b}");
    }
}

#[test]
fn many_docs_span_sub_batches() {
    let Some(dir) = model_dir() else { return };
    let mut m = CrossEncoder::load(&dir, 2).unwrap();
    let docs: Vec<String> = (0..40)
        .map(|i| format!("filler document number {i}"))
        .collect();
    assert_eq!(m.score("q", &docs, 256).unwrap().len(), 40);
}

#[test]
fn long_query_across_sub_batches() {
    let Some(dir) = model_dir() else { return };
    let mut m = CrossEncoder::load(&dir, 2).unwrap();
    // ~825 chars is ~175 tokens: with max_len 32 the query itself is truncated.
    let query = "how many legs does a spider have ".repeat(25);
    let same = "Spiders have eight legs.";
    let mut docs: Vec<String> = (0..24)
        .map(|i| format!("document {i} about spiders"))
        .collect();
    docs[0] = same.into(); // sub-batch 1
    docs[20] = same.into(); // sub-batch 2
    let s = m.score(&query, &docs, 32).unwrap();
    assert_eq!(s.len(), 24);
    assert!(s.iter().all(|v| v.is_finite()));
    // Same truncation rule in every sub-batch: an identical doc scores alike (int8 batch drift measured ~0.046).
    assert!((s[0] - s[20]).abs() < 0.1, "{} vs {}", s[0], s[20]);
}

#[test]
fn oversized_frame_exits_2() {
    let Some(dir) = model_dir() else { return };
    let mut w = Worker::spawn(&dir, &[]);
    let stdin = w.stdin.as_mut().unwrap();
    stdin.write_all(&u32::MAX.to_le_bytes()).unwrap();
    stdin.flush().unwrap();
    assert_eq!(w.wait_exit(Duration::from_secs(5)), 2);
}

#[test]
fn max_len_over_512_exits_2() {
    let out = Command::new(env!("CARGO_BIN_EXE_furrowly-rerank"))
        .args(["--model-dir", "/nonexistent", "--max-len", "513"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn scores_non_ascii_without_error() {
    let Some(dir) = model_dir() else { return };
    let mut m = CrossEncoder::load(&dir, 2).unwrap();
    let docs = vec![
        "蜘蛛有八条腿".repeat(20),
        "😀🕷️🕸️ spiders 🕷️".into(),
        "العنكبوت لديه ثماني أرجل".into(),
        "x".repeat(10_000),
        String::new(),
    ];
    // A query longer than max_len exercises the truncation fallback.
    for q in ["蜘蛛 spider", &"long query ".repeat(100)] {
        let s = m.score(q, &docs, 256).unwrap();
        assert_eq!(s.len(), docs.len());
        assert!(s.iter().all(|v| v.is_finite()), "{s:?}");
    }
}

#[test]
fn empty_docs_returns_empty() {
    let Some(dir) = model_dir() else { return };
    let mut m = CrossEncoder::load(&dir, 1).unwrap();
    assert!(m.score("q", &[], 256).unwrap().is_empty());
    let mut w = Worker::spawn(&dir, &[]);
    assert_eq!(
        w.call(&score_req("q", vec![])),
        RerankResponse::Scores { scores: vec![] }
    );
}

#[test]
fn too_many_docs_returns_error_response() {
    let Some(dir) = model_dir() else { return };
    let mut w = Worker::spawn(&dir, &[]);
    let r = w.call(&score_req("q", vec!["d".into(); 65]));
    assert!(matches!(r, RerankResponse::Error { .. }), "{r:?}");
    // Still serving.
    let r = w.call(&score_req("q", strs(&["a doc"])));
    assert!(
        matches!(r, RerankResponse::Scores { ref scores } if scores.len() == 1),
        "{r:?}"
    );
}

fn run_on(dir: &std::path::Path) -> (Option<i32>, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_furrowly-rerank"))
        .arg("--model-dir")
        .arg(dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    (
        out.status.code(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    )
}

#[test]
fn checksum_mismatch_exits_3() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("minilm-l6-int8");
    std::fs::create_dir(&dir).unwrap();
    let Ok(pinned) = furrowly_rerank::model::pinned_files(&dir) else {
        println!("skipped: no pinned model for this architecture");
        return;
    };
    // The pinned names, sizes and hashes in the manifest, but zero-filled files.
    let mut manifest = String::new();
    for f in &pinned {
        std::fs::write(dir.join(&f.path), vec![0u8; f.size as usize]).unwrap();
        manifest.push_str(&format!("{}  {}\n", f.sha256, f.path));
    }
    std::fs::write(dir.join("manifest.sha256"), manifest).unwrap();
    let (code, stderr) = run_on(&dir);
    assert_eq!(code, Some(3));
    assert!(stderr.contains("checksum mismatch"), "{stderr}");
}

#[test]
fn unpinned_model_directory_exits_3() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("tokenizer.json"), b"{}").unwrap();
    std::fs::write(dir.path().join("model.onnx"), b"not a model").unwrap();
    std::fs::write(dir.path().join("manifest.sha256"), "").unwrap();
    let (code, stderr) = run_on(dir.path());
    assert_eq!(code, Some(3));
    assert!(stderr.contains("unknown model directory"), "{stderr}");
}

#[test]
fn bad_arguments_exit_2() {
    let out = Command::new(env!("CARGO_BIN_EXE_furrowly-rerank"))
        .arg("--bogus")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn exits_on_stdin_eof() {
    let Some(dir) = model_dir() else { return };
    let mut w = Worker::spawn(&dir, &[]);
    drop(w.stdin.take());
    assert_eq!(w.wait_exit(Duration::from_secs(5)), 0);
}

#[test]
fn exits_on_shutdown() {
    let Some(dir) = model_dir() else { return };
    let mut w = Worker::spawn(&dir, &[]);
    let stdin = w.stdin.as_mut().unwrap();
    write_msg(stdin, &encode(&RerankRequest::Shutdown), b"").unwrap();
    stdin.flush().unwrap();
    assert_eq!(w.wait_exit(Duration::from_secs(5)), 0);
}

#[test]
fn exits_after_idle() {
    let Some(dir) = model_dir() else { return };
    let mut w = Worker::spawn(&dir, &["--idle-secs", "1"]);
    assert_eq!(w.wait_exit(Duration::from_secs(3)), 0);
}

#[test]
fn peak_rss_under_500mb() {
    let Some(dir) = model_dir() else { return };
    let mut w = Worker::spawn(&dir, &[]);
    let docs: Vec<String> = (0..64)
        .map(|i| {
            format!("{i} spiders have eight legs. ")
                .chars()
                .cycle()
                .take(4000)
                .collect()
        })
        .collect();
    let r = w.call(&score_req("how many legs does a spider have", docs));
    assert!(
        matches!(r, RerankResponse::Scores { ref scores } if scores.len() == 64),
        "{r:?}"
    );
    match w.call(&RerankRequest::Stats) {
        RerankResponse::Stats {
            peak_rss_bytes,
            model_load_ms,
            ..
        } => {
            println!("model_load_ms={model_load_ms} peak_rss={peak_rss_bytes:?}");
            if cfg!(unix) {
                let peak = peak_rss_bytes.expect("peak on unix");
                assert!(peak < 500_000_000, "peak rss {peak}");
            }
        }
        other => panic!("{other:?}"),
    }
}
