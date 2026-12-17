//! `furrowly-rerank`: scores (query, document) pairs with an ONNX cross-encoder over stdio, or
//! with `--task embed` turns texts into sentence-embedding vectors.
//!
//! Exit codes: 0 on EOF, `Shutdown` or idle timeout; 2 on bad arguments; 3 when the model
//! directory does not match the pinned `models.toml` entry (names, sizes, SHA-256) or the
//! model cannot be loaded.

use std::io::{self, Write};
use std::path::PathBuf;
use std::process::exit;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use furrowly_core::rerank::proto::{MAX_DOCS, RerankRequest, RerankResponse, decode, encode};
use furrowly_core::worker::proto::{read_msg, write_msg};
use furrowly_rerank::embed::{DIMS, Embedder};
use furrowly_rerank::model::{CrossEncoder, pinned_files, verify_dir};

#[derive(Clone, Copy, PartialEq)]
enum Task {
    Rerank,
    Embed,
}

/// What the worker serves: one model per process, chosen by `--task`.
enum Model {
    Rerank(CrossEncoder),
    Embed(Embedder),
}

struct Args {
    task: Task,
    model_dir: PathBuf,
    idle: Duration,
    max_len: usize,
    threads: usize,
}

fn parse_args() -> Result<Args, String> {
    let mut model_dir = None;
    let mut task = Task::Rerank;
    let (mut idle, mut max_len) = (60u64, 256usize);
    let mut threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(4);
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut value = || it.next().ok_or_else(|| format!("{flag} needs a value"));
        let num = |v: String| {
            v.parse::<u64>()
                .map_err(|_| format!("bad number for {flag}: {v}"))
        };
        match flag.as_str() {
            "--model-dir" => model_dir = Some(PathBuf::from(value()?)),
            "--task" => {
                task = match value()?.as_str() {
                    "rerank" => Task::Rerank,
                    "embed" => Task::Embed,
                    other => return Err(format!("--task must be rerank or embed, not {other}")),
                }
            }
            "--idle-secs" => idle = num(value()?)?,
            "--max-len" => max_len = num(value()?)? as usize,
            "--threads" => threads = num(value()?)? as usize,
            _ => return Err(format!("unknown argument: {flag}")),
        }
    }
    if !(8..=512).contains(&max_len) || threads == 0 {
        return Err("--max-len must be 8 to 512 and --threads at least 1".into());
    }
    Ok(Args {
        task,
        model_dir: model_dir.ok_or("--model-dir is required")?,
        idle: Duration::from_secs(idle),
        max_len,
        threads,
    })
}

fn refused(request: &str, task: &str) -> RerankResponse {
    RerankResponse::Error {
        message: format!("{request} is not available in {task} mode"),
    }
}

/// Runs `f`; a panic in a dependency must not take the worker down.
fn guarded<T>(what: &str, f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err(format!("{what} panicked")))
}

fn peak_rss() -> Option<u64> {
    #[cfg(unix)]
    {
        // SAFETY: getrusage fills the zeroed struct we hand it.
        let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) } != 0 {
            return None;
        }
        let max = u64::try_from(ru.ru_maxrss).ok()?;
        // macOS reports bytes, Linux kilobytes.
        Some(if cfg!(target_os = "macos") {
            max
        } else {
            max * 1024
        })
    }
    #[cfg(not(unix))]
    None
}

fn main() {
    let args = parse_args().unwrap_or_else(|e| {
        eprintln!("furrowly-rerank: {e}");
        exit(2)
    });
    // Fallback cap for the tokenizers (rayon) pool when the parent did not set one.
    if std::env::var_os("RAYON_NUM_THREADS").is_none() {
        // SAFETY: no other thread exists yet, so nothing reads the environment concurrently.
        unsafe { std::env::set_var("RAYON_NUM_THREADS", args.threads.to_string()) };
    }
    let started = Instant::now();
    let mut model = pinned_files(&args.model_dir)
        .and_then(|pinned| verify_dir(&args.model_dir, &pinned))
        .and_then(|()| match args.task {
            Task::Rerank => CrossEncoder::load(&args.model_dir, args.threads).map(Model::Rerank),
            Task::Embed => Embedder::load(&args.model_dir, args.threads).map(Model::Embed),
        })
        .unwrap_or_else(|e| {
            eprintln!("furrowly-rerank: {}", e.replace('\n', " "));
            exit(3)
        });
    let model_load_ms = started.elapsed().as_millis() as u64;

    let (tx, rx) = mpsc::sync_channel::<Result<Vec<u8>, io::Error>>(1);
    std::thread::spawn(move || {
        let mut stdin = io::stdin().lock();
        loop {
            match read_msg(&mut stdin) {
                Ok(Some((header, _))) => {
                    if tx.send(Ok(header)).is_err() {
                        return;
                    }
                }
                // Clean EOF drops `tx`, which ends the loop below with exit 0.
                Ok(None) => return,
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            }
        }
    });

    let mut out = io::stdout().lock();
    // recv_timeout also fails on a closed channel, so EOF and idle both exit 0.
    while let Ok(frame) = rx.recv_timeout(args.idle) {
        let header = match frame {
            Ok(header) => header,
            Err(e) => {
                eprintln!("furrowly-rerank: bad frame on stdin: {e}");
                exit(2)
            }
        };
        let reply = match decode::<RerankRequest>(&header) {
            Ok(RerankRequest::Shutdown) => return,
            Ok(RerankRequest::Stats) => RerankResponse::Stats {
                pid: std::process::id(),
                rss_bytes: memory_stats::memory_stats().map_or(0, |m| m.physical_mem as u64),
                peak_rss_bytes: peak_rss(),
                model_load_ms,
            },
            Ok(RerankRequest::Score { query, docs }) => match &mut model {
                Model::Rerank(_) if docs.len() > MAX_DOCS => RerankResponse::Error {
                    message: format!("too many documents: {} (max {MAX_DOCS})", docs.len()),
                },
                Model::Rerank(m) => {
                    match guarded("scoring", || m.score(&query, &docs, args.max_len)) {
                        Ok(scores) => RerankResponse::Scores { scores },
                        Err(message) => RerankResponse::Error { message },
                    }
                }
                Model::Embed(_) => refused("score", "embed"),
            },
            Ok(RerankRequest::Embed { texts }) => match &mut model {
                Model::Embed(_) if texts.len() > MAX_DOCS => RerankResponse::Error {
                    message: format!("too many texts: {} (max {MAX_DOCS})", texts.len()),
                },
                Model::Embed(m) => match guarded("embedding", || m.embed(&texts, args.max_len)) {
                    Ok(vectors) => RerankResponse::Vectors {
                        dims: DIMS,
                        vectors,
                    },
                    Err(message) => RerankResponse::Error { message },
                },
                Model::Rerank(_) => refused("embed", "rerank"),
            },
            Err(e) => RerankResponse::Error {
                message: e.to_string(),
            },
        };
        if write_msg(&mut out, &encode(&reply), b"").is_err() || out.flush().is_err() {
            return;
        }
    }
}
