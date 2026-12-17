//! Stand-in reranker for tests: speaks the real frame protocol, never loads a model.
//!
//! `FAKE_RERANK_MODE` picks the behaviour: `keyword` (default) scores each doc by
//! occurrences of `"winner"`, `sleep` never replies, `crash` exits 3 on the first
//! request, `crash_once` does that only while `FAKE_RERANK_MARKER` is absent, and `bad_dims`
//! answers `Embed` with 3-value vectors. `FAKE_RERANK_DELAY_MS` delays every reply that long,
//! and `FAKE_EMBED_POISON=<word>` answers an `Embed` holding that word with an error frame.
//!
//! `--task embed` answers `Embed` with 384-dimension unit vectors instead of scores: the
//! mean of one BLAKE3-derived unit vector per lowercased word, normalised, so texts that share
//! words are closer. `FURROWLY_FAKE_EMBED_ALIAS="automobile=car,..."` rewrites words before
//! hashing, which stages synonyms. `Score` in embed mode and `Embed` in rerank mode are errors.

use std::io::{self, Write};
use std::sync::mpsc;
use std::time::Duration;

use furrowly_core::rerank::proto::{MAX_DOCS, RerankRequest, RerankResponse, decode, encode};
use furrowly_core::worker::proto::{read_msg, write_msg};

const DEFAULT_IDLE: Duration = Duration::from_secs(600);
const DIMS: usize = 384;

fn main() {
    let mut idle = DEFAULT_IDLE;
    let mut embed = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--idle-secs" => {
                idle = Duration::from_secs(args.next().and_then(|v| v.parse().ok()).unwrap_or(600));
            }
            "--task" => match args.next().as_deref() {
                Some("embed") => embed = true,
                Some("rerank") => embed = false,
                other => {
                    eprintln!("--task must be rerank or embed, not {other:?}");
                    std::process::exit(2)
                }
            },
            // Accepted for CLI compatibility; the fake ignores these.
            "--model-dir" | "--max-len" | "--threads" => {
                args.next();
            }
            _ => {}
        }
    }
    let mode = std::env::var("FAKE_RERANK_MODE").unwrap_or_else(|_| "keyword".into());
    let delay = std::env::var("FAKE_RERANK_DELAY_MS")
        .ok()
        .and_then(|ms| ms.parse().ok())
        .map(Duration::from_millis);
    let poison = std::env::var("FAKE_EMBED_POISON").ok();
    let aliases = parse_aliases(&std::env::var("FURROWLY_FAKE_EMBED_ALIAS").unwrap_or_default());

    let (tx, rx) = mpsc::channel::<Vec<u8>>();
    std::thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        while let Ok(Some((header, _))) = read_msg(&mut stdin) {
            if tx.send(header).is_err() {
                return;
            }
        }
        // EOF or a broken frame drops `tx`, ending the loop below.
    });

    let mut out = io::stdout().lock();
    loop {
        let Ok(header) = rx.recv_timeout(idle) else {
            return;
        };
        let Ok(req) = decode::<RerankRequest>(&header) else {
            continue;
        };
        if req == RerankRequest::Shutdown {
            return;
        }

        let reply = match mode.as_str() {
            "crash" => {
                eprintln!("boom");
                std::process::exit(3)
            }
            "crash_once" => {
                if let Ok(marker) = std::env::var("FAKE_RERANK_MARKER")
                    && !std::path::Path::new(&marker).exists()
                {
                    let _ = std::fs::write(&marker, b"");
                    eprintln!("boom");
                    std::process::exit(3);
                }
                answer(req, embed, &aliases)
            }
            "sleep" => continue,
            // Embed replies of the wrong dimension.
            "bad_dims" => match answer(req, embed, &aliases) {
                RerankResponse::Vectors { vectors, .. } => RerankResponse::Vectors {
                    dims: 3,
                    vectors: vectors.iter().map(|_| vec![1.0; 3]).collect(),
                },
                other => other,
            },
            _ => poisoned(&req, poison.as_deref()).unwrap_or_else(|| answer(req, embed, &aliases)),
        };
        if let Some(delay) = delay {
            std::thread::sleep(delay);
        }
        if write_msg(&mut out, &encode(&reply), b"").is_err() || out.flush().is_err() {
            return;
        }
    }
}

/// An error frame for an `Embed` holding the poison word.
fn poisoned(req: &RerankRequest, word: Option<&str>) -> Option<RerankResponse> {
    let word = word?;
    let RerankRequest::Embed { texts } = req else {
        return None;
    };
    texts
        .iter()
        .any(|t| t.contains(word))
        .then(|| RerankResponse::Error {
            message: format!("cannot embed text with {word}"),
        })
}

fn answer(req: RerankRequest, embed: bool, aliases: &[(String, String)]) -> RerankResponse {
    let refused = |what: &str, mode: &str| RerankResponse::Error {
        message: format!("{what} is not available in {mode} mode"),
    };
    match req {
        RerankRequest::Score { .. } if embed => refused("score", "embed"),
        RerankRequest::Embed { .. } if !embed => refused("embed", "rerank"),
        RerankRequest::Embed { texts } if texts.len() > MAX_DOCS => RerankResponse::Error {
            message: format!("too many texts: {} (max {MAX_DOCS})", texts.len()),
        },
        RerankRequest::Embed { texts } => RerankResponse::Vectors {
            dims: DIMS,
            vectors: texts.iter().map(|t| embed_text(t, aliases)).collect(),
        },
        RerankRequest::Score { docs, .. } => RerankResponse::Scores {
            scores: docs
                .iter()
                .map(|d| d.matches("winner").count() as f32)
                .collect(),
        },
        RerankRequest::Stats => RerankResponse::Stats {
            pid: std::process::id(),
            rss_bytes: 0,
            peak_rss_bytes: Some(0),
            model_load_ms: 0,
        },
        RerankRequest::Shutdown => unreachable!("handled before answering"),
    }
}

/// `"a=b, C=d"` into lowercase `(from, to)` pairs; malformed entries are skipped.
fn parse_aliases(spec: &str) -> Vec<(String, String)> {
    spec.split(',')
        .filter_map(|pair| pair.split_once('='))
        .map(|(from, to)| (from.trim().to_lowercase(), to.trim().to_lowercase()))
        .collect()
}

fn normalized(mut v: Vec<f32>) -> Vec<f32> {
    let norm = v.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-12);
    v.iter_mut().for_each(|x| *x /= norm);
    v
}

/// A fixed pseudo-random unit vector per word (empty text hashes the empty word).
fn word_vector(word: &str) -> Vec<f32> {
    let mut bytes = [0u8; DIMS];
    blake3::Hasher::new()
        .update(word.as_bytes())
        .finalize_xof()
        .fill(&mut bytes);
    normalized(bytes.iter().map(|&b| f32::from(b as i8)).collect())
}

fn embed_text(text: &str, aliases: &[(String, String)]) -> Vec<f32> {
    let lower = text.to_lowercase();
    let mut sum = vec![0f32; DIMS];
    let mut words = 0;
    for word in lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let word = aliases
            .iter()
            .find(|(from, _)| from == word)
            .map_or(word, |(_, to)| to.as_str());
        sum.iter_mut()
            .zip(word_vector(word))
            .for_each(|(s, x)| *s += x);
        words += 1;
    }
    if words == 0 {
        return word_vector("");
    }
    normalized(sum)
}
