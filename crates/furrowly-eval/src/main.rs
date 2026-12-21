use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

use clap::{Parser, Subcommand};
use furrowly_core::config::Config;
use furrowly_core::rerank::RerankerSpec;
use furrowly_eval::dataset::{
    NQ_ZIP_SHA256, NQ_ZIP_URL, build_nq_subset, check_manifest, load_dataset, sha256_file,
    write_dataset,
};
use furrowly_eval::gate::{
    GATE_DATASETS, GateInputs, GateVerdict, SemanticGateInputs, gate, incomplete_run, semantic_gate,
};
use furrowly_eval::live::{self, LiveSystem, read_queries};
use furrowly_eval::livescore;
use furrowly_eval::metrics::{
    Bootstrap, Qrels, mrr_at, ndcg_at, paired_bootstrap, per_query, recall_at,
};
use furrowly_eval::report::{fmt_score, mean_score, render_report, render_semantic};
use furrowly_eval::semantic::{self, EmbedSpec, ScanStats};
use furrowly_eval::systems::{self, SystemKind, SystemResult};
use furrowly_eval::{EvalError, read_trec_run};

/// Offline retrieval evaluation for Furrowly search runs.
#[derive(Debug, Parser)]
#[command(version)]
struct Cli {
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Debug, Subcommand)]
enum Cmd {
    /// Build a reproducible Natural Questions subset from the BEIR archive.
    BuildDataset {
        #[arg(long, value_parser = parse_size)]
        size: usize,
        #[arg(long, default_value_t = 42)]
        seed: u64,
        #[arg(long)]
        out: PathBuf,
        /// Use this archive instead of `~/.cache/furrowly-eval/nq.zip`.
        #[arg(long)]
        source_zip: Option<PathBuf>,
    },
    /// Live track: seed the index, then run each system over the live queries.
    Live {
        #[command(subcommand)]
        command: LiveCommand,
    },
    /// Blindly judge the pooled runs, resuming where a previous session stopped.
    Judge {
        #[arg(long)]
        queries: PathBuf,
        #[arg(long, required = true, num_args = 1..)]
        runs: Vec<PathBuf>,
        /// Seeded index for titles; defaults to FURROWLY_DATA_DIR or the Furrowly data directory.
        #[arg(long)]
        data_dir: Option<PathBuf>,
        #[arg(long)]
        out: PathBuf,
    },
    /// Write the blind judging pool (JSON lines plus a `.tsv` of pairs) for external judges.
    Pool {
        #[arg(long)]
        queries: PathBuf,
        #[arg(long, required = true, num_args = 1..)]
        runs: Vec<PathBuf>,
        /// Seeded index; opened read-only for titles and excerpts.
        #[arg(long)]
        data_dir: PathBuf,
        #[arg(long)]
        out: PathBuf,
        #[arg(long, default_value_t = 10)]
        depth: usize,
        #[arg(long, default_value_t = 1500)]
        excerpt_chars: usize,
    },
    /// Score the live runs per judge, with judge agreement and a consensus judge.
    LiveScore {
        #[arg(long)]
        queries: PathBuf,
        #[arg(long, required = true, num_args = 1..)]
        runs: Vec<PathBuf>,
        /// `NAME=FILE` of a `qid<TAB>url<TAB>grade` file; repeat per judge.
        #[arg(long, required = true, num_args = 1.., value_parser = parse_judgments)]
        judgments: Vec<(String, PathBuf)>,
        #[arg(long)]
        out: Option<PathBuf>,
    },
    /// Build one system's index over a dataset.
    Ingest {
        #[arg(long)]
        dataset: PathBuf,
        #[arg(long, value_enum)]
        system: SystemKind,
        #[arg(long)]
        index_dir: PathBuf,
    },
    /// Run one system over a dataset's queries and write its result as JSON.
    Run {
        #[arg(long)]
        dataset: PathBuf,
        #[arg(long, value_enum)]
        system: SystemKind,
        #[arg(long)]
        index_dir: PathBuf,
        #[arg(long)]
        out: PathBuf,
        /// Reranker model directory (furrowly-rerank only). The worker is the
        /// `furrowly-rerank` binary next to this one.
        #[arg(long)]
        model_dir: Option<PathBuf>,
        /// Rerank candidate pool size (furrowly-rerank only).
        #[arg(long, default_value_t = 10)]
        candidates: usize,
        /// Model max sequence length 8..=512: reranker default 128; semantic systems default
        /// 256 and must match the length the passages were embedded with.
        #[arg(long, value_parser = parse_max_seq_len)]
        max_seq_len: Option<usize>,
    },
    /// Embed the passages of a `furrowly-bm25` index with the embed worker (`furrowly-rerank
    /// --task embed` next to this binary) and record time, throughput, RSS and vector bytes.
    Embed {
        #[arg(long)]
        dataset: PathBuf,
        /// The `furrowly-bm25` index directory; vectors are stored in it.
        #[arg(long)]
        index_dir: PathBuf,
        /// Embed model directory (`minilm-l6-embed-int8`).
        #[arg(long)]
        model_dir: PathBuf,
        #[arg(long, default_value_t = SEMANTIC_MAX_SEQ_LEN, value_parser = parse_max_seq_len)]
        max_seq_len: usize,
    },
    /// Time brute-force top-50 scans over seeded synthetic vectors; prints `{p50_ms, p95_ms, ..}`.
    VectorScan {
        /// Vectors in total (documents x passages per document).
        #[arg(long, default_value_t = 300_000)]
        n: usize,
        #[arg(long, default_value_t = 42)]
        seed: u64,
        #[arg(long, default_value_t = 1)]
        passages_per_doc: usize,
        /// Timed queries, after 5 discarded warm-up queries.
        #[arg(long, default_value_t = 100)]
        queries: usize,
        /// Also write the JSON here.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Scratch directory for the temporary database; cleared at start and removed after.
        #[arg(long, default_value = "target/eval/scan/tmp")]
        tmp_dir: PathBuf,
    },
    /// Exit 0 when every semantic gate condition holds, 1 on FAIL, 2 on error.
    SemanticGate {
        #[arg(long)]
        results_dir: PathBuf,
        /// Dataset directories; defaults to the results directory's parent.
        #[arg(long)]
        datasets_dir: Option<PathBuf>,
        /// `vector-scan --n 300000` JSON output.
        #[arg(long)]
        scan: Option<PathBuf>,
    },
    /// Export result feedback as a qrels set (`queries.jsonl` and `qrels.tsv`).
    ExportFeedback {
        #[arg(long)]
        db: PathBuf,
        #[arg(long)]
        out_dir: PathBuf,
    },
    /// Score a result file's nDCG@10, MRR@10 and recall@10 against a dataset.
    Score {
        #[arg(long)]
        dataset: PathBuf,
        #[arg(long)]
        result: PathBuf,
    },
    /// Compare two result files on one dataset with a paired bootstrap.
    Compare {
        #[arg(long)]
        dataset: PathBuf,
        #[arg(long)]
        a: PathBuf,
        #[arg(long)]
        b: PathBuf,
    },
    /// Exit 0 when every reranker gate condition holds, 1 on FAIL, 2 on error.
    Gate {
        #[arg(long)]
        results_dir: PathBuf,
        /// Dataset directories; defaults to the results directory's parent.
        #[arg(long)]
        datasets_dir: Option<PathBuf>,
    },
    /// Print a Markdown report for every result in a directory.
    Report {
        #[arg(long)]
        results_dir: PathBuf,
        /// Dataset directories; defaults to the results directory's parent.
        #[arg(long)]
        datasets_dir: Option<PathBuf>,
        /// `vector-scan --n 300000` JSON output, for the semantic gate section.
        #[arg(long)]
        scan: Option<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
enum LiveCommand {
    /// Search live and index every result, simulating an agent that read them.
    Seed {
        #[arg(long)]
        queries: PathBuf,
        #[arg(long)]
        data_dir: PathBuf,
    },
    /// Run one system over the queries and write its TREC run.
    Run {
        #[arg(long)]
        queries: PathBuf,
        #[arg(long)]
        data_dir: PathBuf,
        #[arg(long, value_enum)]
        system: LiveSystem,
        #[arg(long)]
        out: PathBuf,
    },
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(code) => code,
        Err(err) => {
            eprintln!("furrowly-eval: {err}");
            // 1 is reserved for a gate FAIL; tooling/IO/parse errors are 2.
            ExitCode::from(2)
        }
    }
}

async fn run(cli: Cli) -> Result<ExitCode, Box<dyn std::error::Error>> {
    match cli.command {
        Cmd::BuildDataset {
            size,
            seed,
            out,
            source_zip,
        } => {
            let zip = match source_zip {
                Some(path) => path,
                None => cached_zip()?,
            };
            verify_zip(&zip)?;
            let source_sha256 = sha256_file(&zip)?;

            let ds = build_nq_subset(&zip, size, seed)?;
            let mut manifest = write_dataset(&ds, &out)?;
            manifest.source_sha256 = source_sha256;
            manifest.seed = seed;
            manifest.size = size;
            fs::write(
                out.join("manifest.json"),
                serde_json::to_string_pretty(&manifest)?,
            )?;

            // Anchored at the crate so the check works from any working directory.
            let committed = Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/../../eval/datasets"))
                .join(format!("nq-{}k.manifest.json", size / 1000));
            if committed.exists() {
                check_manifest(&committed, &manifest)?;
            } else {
                eprintln!(
                    "no committed manifest at {}, skipping equality check",
                    committed.display()
                );
            }
            println!(
                "wrote {} docs and {} queries to {}",
                ds.corpus.len(),
                ds.queries.len(),
                out.display()
            );
        }
        Cmd::Live { command } => match command {
            LiveCommand::Seed { queries, data_dir } => {
                let queries = read_queries(&queries)?;
                let indexed = live::seed(&queries, &data_dir).await?;
                println!("seeded {indexed} pages from {} queries", queries.len());
            }
            LiveCommand::Run {
                queries,
                data_dir,
                system,
                out,
            } => {
                let queries = read_queries(&queries)?;
                let runs = live::run(system, &queries, &data_dir).await?;
                live::write_run(&out, &runs, system)?;
                println!("wrote {} queries to {}", runs.len(), out.display());
            }
        },
        Cmd::Judge {
            queries,
            runs,
            data_dir,
            out,
        } => {
            let queries = read_queries(&queries)?;
            let runs = runs
                .iter()
                .map(|path| read_trec_run(path))
                .collect::<Result<Vec<_>, _>>()?;
            let data_dir = match data_dir {
                Some(dir) => dir,
                None => Config::load(None)
                    .map(|c| c.data_dir)
                    .unwrap_or_else(|_| Config::default().data_dir),
            };
            let input = io::stdin();
            let judged = live::judge(
                &queries,
                &runs,
                &data_dir.join("furrowly.db"),
                &out,
                input.lock(),
                io::stdout(),
            )?;
            println!("judged {judged} pairs");
        }
        Cmd::Pool {
            queries,
            runs,
            data_dir,
            out,
            depth,
            excerpt_chars,
        } => {
            let queries = read_queries(&queries)?;
            let runs = runs
                .iter()
                .map(|path| read_trec_run(path))
                .collect::<Result<Vec<_>, _>>()?;
            let db = data_dir.join("furrowly.db");
            let pairs = live::write_pool(&queries, &runs, &db, depth, excerpt_chars, &out)?;
            println!("wrote {pairs} pairs to {}", out.display());
        }
        Cmd::LiveScore {
            queries,
            runs,
            judgments,
            out,
        } => {
            let queries = read_queries(&queries)?;
            let runs = runs
                .iter()
                .map(|path| {
                    let system = path.file_stem().unwrap_or_default().to_string_lossy();
                    Ok((system.into_owned(), read_trec_run(path)?))
                })
                .collect::<Result<Vec<_>, EvalError>>()?;
            let mut names: Vec<&String> = judgments.iter().map(|(name, _)| name).collect();
            names.sort();
            if names.windows(2).any(|w| w[0] == w[1]) {
                return Err(EvalError::Parse("duplicate judge name".to_owned()).into());
            }
            let judges = judgments
                .iter()
                .map(|(name, path)| Ok((name.clone(), livescore::read_grades(path)?)))
                .collect::<Result<Vec<_>, EvalError>>()?;
            let report = livescore::render(&queries, &runs, &judges);
            print!("{report}");
            if let Some(out) = out {
                fs::write(out, report)?;
            }
        }
        Cmd::Ingest {
            dataset,
            system,
            index_dir,
        } => {
            let stats = systems::ingest(system, &load_dataset(&dataset)?, &index_dir)?;
            println!(
                "{}: ingested {} docs in {:.1}s, {} bytes on disk",
                system.name(),
                stats.docs,
                stats.seconds,
                stats.disk_bytes
            );
        }
        Cmd::Run {
            dataset,
            system,
            index_dir,
            out,
            model_dir,
            candidates,
            max_seq_len,
        } => {
            let ds = load_dataset(&dataset)?;
            let result = if system.is_semantic() {
                let model_dir = model_dir.ok_or_else(|| {
                    EvalError::Parse(format!("{} needs --model-dir", system.name()))
                })?;
                let spec = embed_spec(model_dir, max_seq_len.unwrap_or(SEMANTIC_MAX_SEQ_LEN))?;
                systems::run_vec(system, &ds, &index_dir, spec).await?
            } else {
                let spec = model_dir
                    .map(|dir| rerank_spec(dir, max_seq_len.unwrap_or(RERANK_MAX_SEQ_LEN)))
                    .transpose()?;
                systems::run_with(system, &ds, &index_dir, spec, candidates).await?
            };
            fs::write(&out, serde_json::to_string_pretty(&result)?)?;
            println!(
                "{}: {} queries, p50 {:.2} ms, p95 {:.2} ms -> {}",
                system.name(),
                result.runs.len(),
                result.p50_ms,
                result.p95_ms,
                out.display()
            );
        }
        Cmd::Embed {
            dataset,
            index_dir,
            model_dir,
            max_seq_len,
        } => {
            let spec = embed_spec(model_dir, max_seq_len)?;
            let stats = semantic::embed_index(&load_dataset(&dataset)?, &index_dir, &spec).await?;
            println!("{}", serde_json::to_string(&stats)?);
        }
        Cmd::VectorScan {
            n,
            seed,
            passages_per_doc,
            queries,
            out,
            tmp_dir: dir,
        } => {
            if dir.exists() {
                fs::remove_dir_all(&dir)?;
            }
            fs::create_dir_all(&dir)?;
            let stats =
                semantic::vector_scan(&dir.join("scan.db"), n, passages_per_doc, seed, queries);
            let _ = fs::remove_dir_all(&dir);
            let json = serde_json::to_string(&stats?)?;
            println!("{json}");
            if let Some(out) = out {
                fs::write(out, &json)?;
            }
        }
        Cmd::SemanticGate {
            results_dir,
            datasets_dir,
            scan,
        } => {
            let datasets_dir = datasets_dir.unwrap_or_else(|| default_datasets_dir(&results_dir));
            let qrels = gate_qrels(&datasets_dir)?;
            let verdict = semantic_verdict(&results_dir, &qrels, scan.as_deref())?;
            println!(
                "semantic gate: {}",
                if verdict.pass { "PASS" } else { "FAIL" }
            );
            for detail in &verdict.details {
                println!("  {detail}");
            }
            for reason in &verdict.reasons {
                println!("- {reason}");
            }
            if !verdict.pass {
                return Ok(ExitCode::FAILURE);
            }
        }
        Cmd::ExportFeedback { db, out_dir } => {
            let (queries, pairs) = live::export_feedback(&db, &out_dir)?;
            println!(
                "wrote {pairs} feedback pairs for {queries} queries to {}",
                out_dir.display()
            );
        }
        Cmd::Score { dataset, result } => {
            let ds = load_dataset(&dataset)?;
            let result = read_result(&result)?;
            println!(
                "{} on {}: nDCG@10 {}, MRR@10 {}, R@10 {}, p50 {:.1} ms, p95 {:.1} ms",
                result.system,
                ds.name,
                fmt_score(mean_score(ndcg_at, &result.runs, &ds.qrels, 10)),
                fmt_score(mean_score(mrr_at, &result.runs, &ds.qrels, 10)),
                fmt_score(mean_score(recall_at, &result.runs, &ds.qrels, 10)),
                result.p50_ms,
                result.p95_ms,
            );
        }
        Cmd::Compare { dataset, a, b } => {
            let ds = load_dataset(&dataset)?;
            let (a, b) = (read_result(&a)?, read_result(&b)?);
            let boot = compare(&ds.qrels, &a, &b);
            println!(
                "nDCG@10 {} - {} on {}: mean {:.4}, 95% CI [{:.4}, {:.4}]",
                b.system, a.system, ds.name, boot.mean_delta, boot.ci_low, boot.ci_high
            );
        }
        Cmd::Gate {
            results_dir,
            datasets_dir,
        } => {
            let datasets_dir = datasets_dir.unwrap_or_else(|| default_datasets_dir(&results_dir));
            let qrels = gate_qrels(&datasets_dir)?;
            let verdict = gate_verdict(&results_dir, &qrels)?;
            println!("gate: {}", if verdict.pass { "PASS" } else { "FAIL" });
            for detail in &verdict.details {
                println!("  {detail}");
            }
            for reason in &verdict.reasons {
                println!("- {reason}");
            }
            if !verdict.pass {
                return Ok(ExitCode::FAILURE);
            }
        }
        Cmd::Report {
            results_dir,
            datasets_dir,
            scan,
        } => {
            let datasets_dir = datasets_dir.unwrap_or_else(|| default_datasets_dir(&results_dir));
            let results = read_results(&results_dir)?;
            let mut qrels = BTreeMap::new();
            for result in &results {
                if !qrels.contains_key(&result.dataset) {
                    let dir = datasets_dir.join(&result.dataset);
                    if !dir.exists() {
                        return Err(EvalError::Parse(format!(
                            "no dataset at {}; pass --datasets-dir",
                            dir.display()
                        ))
                        .into());
                    }
                    qrels.insert(result.dataset.clone(), load_dataset(&dir)?.qrels);
                }
            }
            let verdict = gate_verdict(&results_dir, &qrels)?;
            print!("{}", render_report(&results, &qrels, &verdict));
            if results.iter().any(|r| r.embed.is_some()) {
                let semantic = semantic_verdict(&results_dir, &qrels, scan.as_deref())?;
                print!("{}", render_semantic(&results, &semantic));
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

/// Read a system result written by `run`.
fn read_result(path: &Path) -> Result<SystemResult, EvalError> {
    serde_json::from_str(&fs::read_to_string(path)?)
        .map_err(|err| EvalError::Parse(format!("{}: {err}", path.display())))
}

/// Read a `<dataset>.<system>.json` result and require the fields inside to
/// match the names the file implies.
fn read_result_named(path: &Path) -> Result<SystemResult, EvalError> {
    let result = read_result(path)?;
    let implied = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .and_then(|stem| stem.split_once('.'));
    if let Some((dataset, system)) = implied
        && (result.dataset != dataset || result.system != system)
    {
        return Err(EvalError::Parse(format!(
            "{}: contains dataset {:?} / system {:?}, filename implies {dataset:?} / {system:?}",
            path.display(),
            result.dataset,
            result.system
        )));
    }
    Ok(result)
}

/// Every `<dataset>.<system>.json` result in `dir`, ordered by dataset then system.
fn read_results(dir: &Path) -> Result<Vec<SystemResult>, EvalError> {
    let mut results = Vec::new();
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "json") {
            results.push(read_result_named(&path)?);
        }
    }
    results.sort_by(|a, b| {
        a.dataset
            .cmp(&b.dataset)
            .then_with(|| a.system.cmp(&b.system))
    });
    Ok(results)
}

/// Qrels for whatever gate datasets exist under `datasets_dir`; a missing
/// dataset is left out so the gate reports it instead of erroring.
fn gate_qrels(datasets_dir: &Path) -> Result<BTreeMap<String, Qrels>, EvalError> {
    let mut qrels = BTreeMap::new();
    for dataset in GATE_DATASETS {
        let dir = datasets_dir.join(dataset);
        if dir.exists() {
            qrels.insert(dataset.to_string(), load_dataset(&dir)?.qrels);
        }
    }
    Ok(qrels)
}

/// Paired bootstrap of `b - a` nDCG@10 over the queries both can score.
fn compare(qrels: &Qrels, a: &SystemResult, b: &SystemResult) -> Bootstrap {
    let a = per_query(&a.runs, qrels, ndcg_at, 10);
    let b = per_query(&b.runs, qrels, ndcg_at, 10);
    let mut xs = Vec::new();
    let mut ys = Vec::new();
    for (qid, x) in &a {
        if let Some(y) = b.get(qid) {
            xs.push(*x);
            ys.push(*y);
        }
    }
    paired_bootstrap(&xs, &ys, 10_000, 42)
}

/// Build the gate inputs from the `furrowly-bm25` and `furrowly-rerank`
/// results in `results_dir`; a missing pair leaves its comparison absent.
fn gate_verdict(
    results_dir: &Path,
    qrels: &BTreeMap<String, Qrels>,
) -> Result<GateVerdict, EvalError> {
    let mut inputs = GateInputs {
        ndcg: BTreeMap::new(),
        p95_added_ms_10k: None,
        worker_peak_rss: None,
    };
    // Peak RSS is the max over both datasets' rerank runs; a missing one
    // leaves the gate input unmeasured so the gate fails.
    let mut peaks: Vec<Option<u64>> = Vec::new();
    let mut incomplete = Vec::new();
    for dataset in GATE_DATASETS {
        let bm25 = results_dir.join(format!("{dataset}.furrowly-bm25.json"));
        let rerank = results_dir.join(format!("{dataset}.furrowly-rerank.json"));
        let rerank = if rerank.exists() {
            Some(read_result_named(&rerank)?)
        } else {
            None
        };
        peaks.push(rerank.as_ref().and_then(|r| r.peak_rss_bytes));
        let Some(qrels) = qrels.get(dataset) else {
            continue;
        };
        let Some(rerank) = rerank else {
            continue;
        };
        if !bm25.exists() {
            continue;
        }
        let bm25 = read_result_named(&bm25)?;
        incomplete.extend(incomplete_run(dataset, qrels, &bm25.runs, &rerank.runs));
        inputs
            .ndcg
            .insert(dataset.to_string(), compare(qrels, &bm25, &rerank));
        if dataset == "nq-10k" {
            inputs.p95_added_ms_10k = Some(rerank.p95_ms - bm25.p95_ms);
        }
    }
    inputs.worker_peak_rss = peaks
        .into_iter()
        .collect::<Option<Vec<u64>>>()
        .and_then(|v| v.into_iter().max());
    let mut verdict = gate(&inputs);
    if !incomplete.is_empty() {
        verdict.pass = false;
        verdict.reasons.extend(incomplete);
    }
    Ok(verdict)
}

/// Semantic gate inputs: `furrowly-hybrid-vec` against `furrowly-bm25` per gate dataset, the
/// worker peak over both datasets' hybrid runs (embedding pass included), nq-10k vector and BM25
/// bytes from its embedding run, and the scan p95 from `scan` (at least 300,000 vectors).
fn semantic_verdict(
    results_dir: &Path,
    qrels: &BTreeMap<String, Qrels>,
    scan: Option<&Path>,
) -> Result<GateVerdict, EvalError> {
    let mut inputs = SemanticGateInputs {
        ndcg: BTreeMap::new(),
        p95_added_ms_10k: None,
        scan_p95_ms_300k: None,
        worker_peak_rss: None,
        vector_bytes_10k: 0,
        bm25_bytes_10k: 0,
    };
    let mut peaks: Vec<Option<u64>> = Vec::new();
    let mut incomplete = Vec::new();
    for dataset in GATE_DATASETS {
        let hybrid = results_dir.join(format!("{dataset}.furrowly-hybrid-vec.json"));
        let hybrid = if hybrid.exists() {
            Some(read_result_named(&hybrid)?)
        } else {
            None
        };
        peaks.push(hybrid.as_ref().and_then(|r| r.peak_rss_bytes));
        let Some(hybrid) = hybrid else {
            continue;
        };
        if dataset == "nq-10k"
            && let Some(embed) = &hybrid.embed
        {
            inputs.vector_bytes_10k = embed.vector_bytes;
            inputs.bm25_bytes_10k = embed.bm25_bytes;
        }
        let bm25 = results_dir.join(format!("{dataset}.furrowly-bm25.json"));
        let (Some(qrels), true) = (qrels.get(dataset), bm25.exists()) else {
            continue;
        };
        let bm25 = read_result_named(&bm25)?;
        incomplete.extend(incomplete_run(dataset, qrels, &bm25.runs, &hybrid.runs));
        inputs
            .ndcg
            .insert(dataset.to_string(), compare(qrels, &bm25, &hybrid));
        if dataset == "nq-10k" {
            inputs.p95_added_ms_10k = Some(hybrid.p95_ms - bm25.p95_ms);
        }
    }
    inputs.worker_peak_rss = peaks
        .into_iter()
        .collect::<Option<Vec<u64>>>()
        .and_then(|v| v.into_iter().max());
    if let Some(path) = scan {
        let stats: ScanStats = serde_json::from_str(&fs::read_to_string(path)?)
            .map_err(|err| EvalError::Parse(format!("{}: {err}", path.display())))?;
        if stats.n >= 300_000 {
            inputs.scan_p95_ms_300k = Some(stats.p95_ms);
        }
    }
    let mut verdict = semantic_gate(&inputs);
    if !incomplete.is_empty() {
        verdict.pass = false;
        verdict.reasons.extend(incomplete);
    }
    Ok(verdict)
}

fn default_datasets_dir(results_dir: &Path) -> PathBuf {
    results_dir
        .parent()
        .map_or_else(|| results_dir.to_path_buf(), Path::to_path_buf)
}

const RERANK_MAX_SEQ_LEN: usize = 128;
const SEMANTIC_MAX_SEQ_LEN: usize = 256;

/// The `furrowly-rerank` worker next to this binary (it also serves `--task embed`).
fn worker_exe() -> Result<PathBuf, EvalError> {
    Ok(std::env::current_exe()?
        .with_file_name("furrowly-rerank")
        .with_extension(std::env::consts::EXE_EXTENSION))
}

fn embed_spec(model_dir: PathBuf, max_seq_len: usize) -> Result<EmbedSpec, EvalError> {
    Ok(EmbedSpec {
        exe: worker_exe()?,
        model_dir,
        max_seq_len,
        // A cold first call loads the model.
        timeout: Duration::from_secs(30),
    })
}

fn rerank_spec(model_dir: PathBuf, max_seq_len: usize) -> Result<RerankerSpec, EvalError> {
    Ok(RerankerSpec {
        exe: worker_exe()?,
        model_dir,
        idle_unload: Duration::from_secs(600),
        // A cold first call loads the model.
        timeout: Duration::from_secs(30),
        max_seq_len,
    })
}

fn parse_max_seq_len(value: &str) -> Result<usize, String> {
    match value.parse::<usize>() {
        Ok(n @ 8..=512) => Ok(n),
        _ => Err("max-seq-len must be 8..=512".to_string()),
    }
}

fn parse_size(value: &str) -> Result<usize, String> {
    match value.parse::<usize>() {
        Ok(size @ (1000 | 10000)) => Ok(size),
        _ => Err("size must be 1000 or 10000".to_string()),
    }
}

fn parse_judgments(value: &str) -> Result<(String, PathBuf), String> {
    match value.split_once('=') {
        Some((name, path)) if !name.is_empty() && !path.is_empty() => {
            Ok((name.to_owned(), PathBuf::from(path)))
        }
        _ => Err("expected NAME=FILE".to_owned()),
    }
}

fn cached_zip() -> Result<PathBuf, EvalError> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .ok_or_else(|| {
            EvalError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "neither HOME nor USERPROFILE is set",
            ))
        })?;
    let path = home.join(".cache/furrowly-eval/nq.zip");
    if !path.exists() {
        fs::create_dir_all(path.parent().expect("cache path has a parent"))?;
        download(&path)?;
    }
    Ok(path)
}

/// Download to `nq.zip.part` and rename only on success, so an interrupted
/// download never leaves a truncated `nq.zip` behind.
fn download(path: &Path) -> Result<(), EvalError> {
    let part = path.with_extension("zip.part");
    // shortcut: shells out to curl; swap for an HTTP crate if one is added anyway.
    let status = Command::new("curl")
        .args([
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--fail",
            "-sSL",
            "-o",
        ])
        .arg(&part)
        .arg(NQ_ZIP_URL)
        .status()
        .map_err(|err| {
            EvalError::Parse(format!(
                "curl is required to download {NQ_ZIP_URL} (or pass --source-zip): {err}"
            ))
        })?;
    if !status.success() {
        let _ = fs::remove_file(&part);
        return Err(EvalError::Parse(format!(
            "downloading {NQ_ZIP_URL} failed: {status}"
        )));
    }
    fs::rename(&part, path)?;
    Ok(())
}

fn verify_zip(path: &Path) -> Result<(), EvalError> {
    if NQ_ZIP_SHA256.is_empty() {
        eprintln!("warning: NQ_ZIP_SHA256 is not pinned yet; skipping archive verification");
        return Ok(());
    }
    let got = sha256_file(path)?;
    if got != NQ_ZIP_SHA256 {
        return Err(EvalError::Checksum(format!(
            "{}: expected {}, got {got}",
            path.display(),
            NQ_ZIP_SHA256
        )));
    }
    Ok(())
}
