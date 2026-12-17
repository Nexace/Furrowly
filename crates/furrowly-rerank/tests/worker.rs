//! Worker tests. Model-dependent ones read `FURROWLY_TEST_MODEL_DIR` (cross-encoder) or
//! `FURROWLY_TEST_EMBED_MODEL_DIR` (embedder) and skip when it is unset.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::time::{Duration, Instant};

use furrowly_core::rerank::proto::{RerankRequest, RerankResponse, decode, encode};
use furrowly_core::worker::proto::{read_msg, write_msg};
use furrowly_rerank::embed::Embedder;
use furrowly_rerank::model::CrossEncoder;

fn model_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("FURROWLY_TEST_MODEL_DIR").map(PathBuf::from);
    if dir.is_none() {
        println!("skipped: no model");
    }
    dir
}

fn embed_model_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("FURROWLY_TEST_EMBED_MODEL_DIR").map(PathBuf::from);
    if dir.is_none() {
        println!("skipped: no embed model");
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
    assert_eq!(w.wait_exit(Duration::from_secs(30)), 2);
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
    run_args(&[], dir)
}

fn run_args(extra: &[&str], dir: &std::path::Path) -> (Option<i32>, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_furrowly-rerank"))
        .arg("--model-dir")
        .arg(dir)
        .args(extra)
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
    assert_eq!(w.wait_exit(Duration::from_secs(30)), 0);
}

#[test]
fn exits_on_shutdown() {
    let Some(dir) = model_dir() else { return };
    let mut w = Worker::spawn(&dir, &[]);
    let stdin = w.stdin.as_mut().unwrap();
    write_msg(stdin, &encode(&RerankRequest::Shutdown), b"").unwrap();
    stdin.flush().unwrap();
    assert_eq!(w.wait_exit(Duration::from_secs(30)), 0);
}

#[test]
fn exits_after_idle() {
    let Some(dir) = model_dir() else { return };
    let mut w = Worker::spawn(&dir, &["--idle-secs", "1"]);
    // Model load in a debug build on a busy runner can take seconds before the idle clock starts.
    assert_eq!(w.wait_exit(Duration::from_secs(30)), 0);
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

fn cos(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

#[test]
fn embed_dims_and_norm() {
    let Some(dir) = embed_model_dir() else { return };
    let mut m = Embedder::load(&dir, 2).unwrap();
    let texts = strs(&["spiders have eight legs", "", "蜘蛛有八条腿 😀"]);
    let v = m.embed(&texts, 128).unwrap();
    assert_eq!(v.len(), 3);
    for e in &v {
        assert_eq!(e.len(), 384);
        let norm = e.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-3, "{norm}");
    }
    assert!(m.embed(&[], 128).unwrap().is_empty());
}

#[test]
fn related_texts_closer() {
    let Some(dir) = embed_model_dir() else { return };
    let mut m = Embedder::load(&dir, 2).unwrap();
    let v = m
        .embed(
            &strs(&[
                "how to bake sourdough bread",
                "sourdough baking guide",
                "corporate tax filing deadline",
            ]),
            128,
        )
        .unwrap();
    let (near, far) = (cos(&v[0], &v[1]), cos(&v[0], &v[2]));
    println!("near={near:.3} far={far:.3}");
    assert!(near > far + 0.2, "{near} vs {far}");
}

#[test]
fn deterministic() {
    let Some(dir) = embed_model_dir() else { return };
    let mut m = Embedder::load(&dir, 2).unwrap();
    let texts = strs(&["the quick brown fox", "jumps over the lazy dog"]);
    let a = m.embed(&texts, 128).unwrap();
    assert_eq!(a, m.embed(&texts, 128).unwrap());
    // A fresh process gives the same vectors through the worker.
    let mut w = Worker::spawn(&dir, &["--task", "embed"]);
    let req = RerankRequest::Embed { texts };
    let first = w.call(&req);
    assert_eq!(first, w.call(&req));
    match first {
        RerankResponse::Vectors { dims, vectors } => {
            assert_eq!(dims, 384);
            assert_eq!(vectors, a);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn long_text_is_cut_not_an_error() {
    let Some(dir) = embed_model_dir() else { return };
    let mut m = Embedder::load(&dir, 2).unwrap();
    let long = "river bridge history ".repeat(2000);
    let v = m
        .embed(&[long.clone(), long[..4000].to_owned()], 128)
        .unwrap();
    // Cut to 4,000 characters first, so the two are the same text.
    assert!(cos(&v[0], &v[1]) > 0.999, "{}", cos(&v[0], &v[1]));
}

#[test]
fn too_many_texts_is_error_not_crash() {
    let Some(dir) = embed_model_dir() else { return };
    let mut w = Worker::spawn(&dir, &["--task", "embed"]);
    let r = w.call(&RerankRequest::Embed {
        texts: vec!["t".into(); 65],
    });
    assert!(matches!(r, RerankResponse::Error { .. }), "{r:?}");
    // Still serving, and 64 is the largest accepted batch.
    let r = w.call(&RerankRequest::Embed {
        texts: vec!["a text".into(); 64],
    });
    assert!(
        matches!(r, RerankResponse::Vectors { dims: 384, ref vectors } if vectors.len() == 64),
        "{r:?}"
    );
}

#[test]
fn score_refused_in_embed_mode() {
    let Some(dir) = embed_model_dir() else { return };
    let mut w = Worker::spawn(&dir, &["--task", "embed"]);
    let r = w.call(&score_req("q", strs(&["a doc"])));
    assert!(matches!(r, RerankResponse::Error { .. }), "{r:?}");
    assert!(matches!(
        w.call(&RerankRequest::Stats),
        RerankResponse::Stats { .. }
    ));
    let r = w.call(&RerankRequest::Embed {
        texts: strs(&["still serving"]),
    });
    assert!(matches!(r, RerankResponse::Vectors { .. }), "{r:?}");
}

#[test]
fn embed_refused_in_rerank_mode() {
    let Some(dir) = model_dir() else { return };
    let mut w = Worker::spawn(&dir, &[]);
    let r = w.call(&RerankRequest::Embed {
        texts: strs(&["a text"]),
    });
    assert!(matches!(r, RerankResponse::Error { .. }), "{r:?}");
    let r = w.call(&score_req("q", strs(&["a doc"])));
    assert!(matches!(r, RerankResponse::Scores { .. }), "{r:?}");
}

#[test]
fn embed_mode_exits_3_on_a_cross_encoder_directory() {
    let Some(dir) = model_dir() else { return };
    let (code, stderr) = run_args(&["--task", "embed"], &dir);
    assert_eq!(code, Some(3), "{stderr}");
    assert!(stderr.contains("last_hidden_state"), "{stderr}");
}

#[test]
fn unknown_task_exits_2() {
    let out = Command::new(env!("CARGO_BIN_EXE_furrowly-rerank"))
        .args(["--model-dir", "/nonexistent", "--task", "bogus"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn embed_mode_checks_the_pinned_manifest() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("manifest.sha256"), "").unwrap();
    let (code, stderr) = run_args(&["--task", "embed"], dir.path());
    assert_eq!(code, Some(3));
    assert!(stderr.contains("unknown model directory"), "{stderr}");
}

#[test]
fn embed_mode_exits_on_shutdown() {
    let Some(dir) = embed_model_dir() else { return };
    let mut w = Worker::spawn(&dir, &["--task", "embed"]);
    let stdin = w.stdin.as_mut().unwrap();
    write_msg(stdin, &encode(&RerankRequest::Shutdown), b"").unwrap();
    stdin.flush().unwrap();
    assert_eq!(w.wait_exit(Duration::from_secs(30)), 0);
}

#[test]
fn embed_peak_rss_under_500mb() {
    let Some(dir) = embed_model_dir() else { return };
    let mut w = Worker::spawn(&dir, &["--task", "embed"]);
    let texts: Vec<String> = (0..64)
        .map(|i| {
            format!("{i} spiders have eight legs. ")
                .chars()
                .cycle()
                .take(4000)
                .collect()
        })
        .collect();
    // Default --max-len (256) in the worker, as the client would run it.
    let r = w.call(&RerankRequest::Embed { texts });
    assert!(
        matches!(r, RerankResponse::Vectors { ref vectors, .. } if vectors.len() == 64),
        "{r:?}"
    );
    match w.call(&RerankRequest::Stats) {
        RerankResponse::Stats {
            peak_rss_bytes,
            model_load_ms,
            ..
        } => {
            println!("embed model_load_ms={model_load_ms} peak_rss={peak_rss_bytes:?}");
            if cfg!(unix) {
                let peak = peak_rss_bytes.expect("peak on unix");
                assert!(peak < 500_000_000, "peak rss {peak}");
            }
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn rerank_mode_exits_3_on_an_embedding_directory() {
    // The embed model has no `logits` output; the cross-encoder model is not needed.
    let Some(dir) = embed_model_dir() else { return };
    assert!(CrossEncoder::load(&dir, 1).is_err_and(|e| e.contains("logits")));
    let (code, stderr) = run_args(&[], &dir);
    assert_eq!(code, Some(3), "{stderr}");
    assert!(stderr.contains("logits"), "{stderr}");
}
