//! Stand-in reranker for tests: speaks the real frame protocol, never loads a model.
//!
//! `FAKE_RERANK_MODE` picks the behaviour: `keyword` (default) scores each doc by
//! occurrences of `"winner"`, `sleep` never replies, `crash` exits 3 on the first
//! request, and `crash_once` does that only while `FAKE_RERANK_MARKER` is absent.

use std::io::{self, Write};
use std::sync::mpsc;
use std::time::Duration;

use furrowly_core::rerank::proto::{RerankRequest, RerankResponse, decode, encode};
use furrowly_core::worker::proto::{read_msg, write_msg};

const DEFAULT_IDLE: Duration = Duration::from_secs(600);

fn main() {
    let mut idle = DEFAULT_IDLE;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--idle-secs" => {
                idle = Duration::from_secs(args.next().and_then(|v| v.parse().ok()).unwrap_or(600));
            }
            // Accepted for CLI compatibility; the fake ignores both.
            "--model-dir" | "--max-len" => {
                args.next();
            }
            _ => {}
        }
    }
    let mode = std::env::var("FAKE_RERANK_MODE").unwrap_or_else(|_| "keyword".into());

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
                if let Ok(marker) = std::env::var("FAKE_RERANK_MARKER") {
                    if !std::path::Path::new(&marker).exists() {
                        let _ = std::fs::write(&marker, b"");
                        eprintln!("boom");
                        std::process::exit(3);
                    }
                }
                score(req)
            }
            "sleep" => continue,
            _ => score(req),
        };
        if write_msg(&mut out, &encode(&reply), b"").is_err() || out.flush().is_err() {
            return;
        }
    }
}

fn score(req: RerankRequest) -> RerankResponse {
    match req {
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
        RerankRequest::Shutdown => unreachable!("handled before scoring"),
    }
}
