//! Query latency through the Engine with and without semantic search, for
//! `scripts/bench-phase7.sh`: the end-to-end re-measurement the semantic gate's latency proxy
//! (hybrid p95 minus BM25 p95 from two retrieval-only runs) still owes.
//!
//! `engine_semantic_latency <dataset_dir> <work_dir> [<worker_exe>]`
//!
//! `dataset_dir` holds the evaluation dataset (`corpus.jsonl` and `queries.jsonl`, as written by
//! `furrowly-eval build-dataset`). `work_dir` becomes a fresh data dir with that corpus indexed
//! (it must not exist, or hold a previous run's marker file; nothing else is ever deleted).
//! `worker_exe` is the `furrowly-rerank` worker (default: beside this example's `target/<profile>`
//! directory); `EMBED_MODEL_DIR` is the installed embedding model. Without either, only the
//! keyword numbers are printed.
//!
//! Method: `Engine::search_filtered(query, Local, 10)`, the first five queries run once and
//! discarded as warm-up, then every query timed once. Three passes: keyword only, semantic (after
//! the backlog has been embedded through the real worker, `embed_backlog_tick` until empty), and
//! keyword only again. The reported keyword-only p50 and p95 are the larger of the two runs (the
//! page cache differs between them; the output says so). Queries answered with a notice (the
//! worker failed or timed out) are counted in the semantic pass, because their latency is
//! keyword-only. Prints `key value` lines, or `skipped <why>` when the dataset is missing.

use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use furrowly_core::chunk::chunk;
use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineOptions, Mode};
use furrowly_core::filters::SearchFilters;
use furrowly_core::governor::{FixedPower, PowerState};
use furrowly_core::store::{DocSource, NewDocument, Store};
use furrowly_core::urlnorm::Url;
use serde_json::Value;

const MARKER: &str = ".engine_semantic_latency";
const WARMUP: usize = 5;
const LIMIT: usize = 10;
const MODEL: &str = "minilm-l6-embed-int8";

/// Nearest-rank percentile of sorted `samples`, as `furrowly-eval` computes it.
fn percentile(samples: &[f64], p: f64) -> f64 {
    let idx = (p / 100.0 * samples.len() as f64).ceil() as isize - 1;
    samples[idx.clamp(0, samples.len() as isize - 1) as usize]
}

fn lines(path: &Path) -> Result<Vec<Value>, Box<dyn Error>> {
    Ok(std::fs::read_to_string(path)?
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<_, _>>()?)
}

fn field<'a>(row: &'a Value, name: &str) -> &'a str {
    row[name].as_str().unwrap_or_default()
}

/// The corpus into `work/furrowly.db`, as the evaluation ingests it.
fn ingest(corpus: &[Value], work: &Path) -> Result<(), Box<dyn Error>> {
    let mut store = Store::open(&work.join("furrowly.db"))?;
    for batch in corpus.chunks(500) {
        let docs = batch
            .iter()
            .map(|d| {
                Ok(NewDocument {
                    url: Url::parse(&format!("https://eval.test/{}", field(d, "id")))?,
                    title: field(d, "title").to_owned(),
                    markdown: field(d, "text").to_owned(),
                    text: field(d, "text").to_owned(),
                    passages: chunk(field(d, "text")),
                    fetched_at: 0,
                    source: DocSource::Explicit,
                })
            })
            .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
        store.upsert_batch(&docs)?;
    }
    Ok(())
}

async fn open(
    work: &Path,
    semantic: bool,
    worker: Option<&Path>,
) -> Result<Engine, Box<dyn Error>> {
    let mut config = Config {
        data_dir: work.to_path_buf(),
        ..Config::default()
    };
    config.semantic.enabled = semantic;
    let engine = Engine::open_with_options(
        config,
        EngineOptions {
            // A fixed AC state: the benchmark must not pause on battery.
            power: Arc::new(FixedPower(PowerState::default())),
            ..EngineOptions::default()
        },
    )
    .await?
    .with_secrets_file(work.join("no-credentials.toml"));
    Ok(match worker {
        Some(exe) if semantic => engine.with_semantic_worker(exe.to_path_buf(), Vec::new()),
        _ => engine,
    })
}

/// `(p50 ms, p95 ms, queries that came back with a notice)`.
async fn measure(engine: &Engine, queries: &[String]) -> Result<(f64, f64, usize), Box<dyn Error>> {
    let filters = SearchFilters::default();
    for q in queries.iter().take(WARMUP) {
        engine
            .search_filtered(q, Mode::Local, LIMIT, &filters)
            .await?;
    }
    let (mut times, mut notices) = (Vec::new(), 0);
    for q in queries {
        let started = Instant::now();
        let found = engine
            .search_filtered(q, Mode::Local, LIMIT, &filters)
            .await?;
        times.push(started.elapsed().as_secs_f64() * 1000.0);
        notices += usize::from(!found.notices.is_empty());
    }
    times.sort_by(f64::total_cmp);
    // Called for each pass in turn (keyword, semantic, keyword again), in that order.
    println!("pass_p99_ms {:.2}", percentile(&times, 99.0));
    Ok((percentile(&times, 50.0), percentile(&times, 95.0), notices))
}

/// The worker beside the `target/<profile>` directory this example was built into.
fn default_worker() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let name = format!("furrowly-rerank{}", std::env::consts::EXE_SUFFIX);
    Some(exe.parent()?.parent()?.join(name))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let (Some(dataset), Some(work)) = (args.next(), args.next()) else {
        return Err(
            "usage: engine_semantic_latency <dataset_dir> <work_dir> [<worker_exe>]".into(),
        );
    };
    let (dataset, work) = (PathBuf::from(dataset), PathBuf::from(work));
    let worker = args.next().map(PathBuf::from).or_else(default_worker);
    let (corpus_file, query_file) = (dataset.join("corpus.jsonl"), dataset.join("queries.jsonl"));
    if !corpus_file.is_file() || !query_file.is_file() {
        println!("skipped no dataset at {}", dataset.display());
        return Ok(());
    }
    if work.exists() {
        if !work.join(MARKER).exists() {
            return Err(format!(
                "{} exists and is not a previous run's directory",
                work.display()
            )
            .into());
        }
        std::fs::remove_dir_all(&work)?;
    }
    std::fs::create_dir_all(&work)?;
    std::fs::write(work.join(MARKER), b"")?;

    let corpus = lines(&corpus_file)?;
    let queries: Vec<String> = lines(&query_file)?
        .iter()
        .map(|q| field(q, "text").to_owned())
        .filter(|q| !q.is_empty())
        .collect();
    let started = Instant::now();
    ingest(&corpus, &work)?;
    println!("docs {}", corpus.len());
    println!("queries {}", queries.len());
    println!("warmup {WARMUP}");
    println!("ingest_seconds {:.1}", started.elapsed().as_secs_f64());

    let engine = open(&work, false, None).await?;
    let first = measure(&engine, &queries).await?;
    drop(engine);

    // The model must sit where the engine looks for it: <work>/models/<name>.
    let model_src = std::env::var_os("EMBED_MODEL_DIR").map(PathBuf::from);
    let (Some(model_src), Some(worker)) = (
        model_src.filter(|d| d.is_dir()),
        worker.filter(|w| w.is_file()),
    ) else {
        println!("semantic_skipped no EMBED_MODEL_DIR or no furrowly-rerank worker");
        report_off(first, None);
        return Ok(());
    };
    let model_dir = work.join("models").join(MODEL);
    std::fs::create_dir_all(&model_dir)?;
    for entry in std::fs::read_dir(&model_src)? {
        let entry = entry?;
        if entry.file_type()?.is_file() {
            std::fs::copy(entry.path(), model_dir.join(entry.file_name()))?;
        }
    }
    let engine = open(&work, true, Some(&worker)).await?;
    if !engine.semantic_active() {
        println!("semantic_skipped semantic search is not active (model or worker unusable)");
        report_off(first, None);
        return Ok(());
    }
    let started = Instant::now();
    let mut embedded = 0;
    loop {
        let done = engine.embed_backlog_tick(64).await?;
        if done == 0 {
            break;
        }
        embedded += done;
    }
    println!("embed_docs {embedded}");
    println!("embed_seconds {:.1}", started.elapsed().as_secs_f64());
    let (p50, p95, notices) = measure(&engine, &queries).await?;
    println!("semantic_on_p50_ms {p50:.2}");
    println!("semantic_on_p95_ms {p95:.2}");
    println!("semantic_on_notice_queries {notices}");
    drop(engine);

    // Keyword search again, on the grown database (the vectors stay but are not used).
    let engine = open(&work, false, None).await?;
    let last = measure(&engine, &queries).await?;
    report_off(first, Some(last));
    Ok(())
}

/// The keyword-only numbers. Run once before and once after the semantic run, the larger p95
/// (and larger p50) is reported, because the first run and the second differ by the page cache
/// the embedding pass left behind, and the semantic overhead is the difference to this number.
fn report_off(first: (f64, f64, usize), last: Option<(f64, f64, usize)>) {
    println!("semantic_off_first_p50_ms {:.2}", first.0);
    println!("semantic_off_first_p95_ms {:.2}", first.1);
    let (mut p50, mut p95) = (first.0, first.1);
    if let Some(last) = last {
        println!("semantic_off_last_p50_ms {:.2}", last.0);
        println!("semantic_off_last_p95_ms {:.2}", last.1);
        (p50, p95) = (p50.max(last.0), p95.max(last.1));
    }
    println!("semantic_off_p50_ms {p50:.2}");
    println!("semantic_off_p95_ms {p95:.2}");
    if last.is_some() {
        println!(
            "semantic_off_note max of the keyword-only runs before and after the semantic run (page-cache bias)"
        );
    } else {
        println!("semantic_off_note one keyword-only run, no semantic run to compare with");
    }
}
