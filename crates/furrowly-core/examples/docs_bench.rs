//! Phase 3 docs and pack benchmark helper for `scripts/bench-phase3.sh`.
//!
//! - `docs_bench seed <data_dir> [documents]` fills a fresh data dir with generated markdown
//!   documents (2-6 KB each, default 10,000) linked to `crates:benchdemo@1.0.0`.
//! - `docs_bench export <data_dir> <out.fpack>` exports that package and prints its counts.
//! - `docs_bench import <data_dir> <pack>` imports it into an empty data dir and prints the
//!   wall time, the resulting `db_bytes` and the import factor (`db_bytes /
//!   uncompressed_bytes`).
//!
//! The corpus comes from a fixed-seed LCG, so every run seeds the same documents.

use std::error::Error;
use std::path::Path;
use std::time::Instant;

use furrowly_core::chunk::chunk;
use furrowly_core::config::Config;
use furrowly_core::docs::{Ecosystem, PackageRef, PackageSpec};
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::pack::engine::PackSelection;
use furrowly_core::pack::read::read_manifest;
use furrowly_core::pack::write::PackMeta;
use furrowly_core::store::{DocSource, NewDocument, Store};
use furrowly_core::urlnorm::Url;

const SEED: u64 = 0x00C0_FFEE_1234_5678;
const VOCABULARY: usize = 5_000;
const DEFAULT_DOCUMENTS: usize = 10_000;
const BATCH: usize = 500;
const MIN_BYTES: usize = 2_000;
const MAX_BYTES: usize = 6_000;
const FETCHED_AT: i64 = 1_700_000_000;

const ONSETS: [&str; 10] = ["b", "d", "f", "g", "k", "l", "m", "n", "r", "s"];
const NUCLEI: [&str; 5] = ["a", "e", "i", "o", "u"];

/// Fixed-seed LCG (no `rand` dependency), so corpus generation is repeatable.
struct Lcg(u64);

impl Lcg {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, bound: usize) -> usize {
        self.next() as usize % bound
    }
}

/// 5,000 distinct words built from LCG-drawn syllables.
fn vocabulary(rng: &mut Lcg) -> Vec<String> {
    (0..VOCABULARY)
        .map(|index| {
            let mut word = String::with_capacity(10);
            for _ in 0..3 {
                word.push_str(ONSETS[rng.below(ONSETS.len())]);
                word.push_str(NUCLEI[rng.below(NUCLEI.len())]);
            }
            word.push_str(&index.to_string());
            word
        })
        .collect()
}

/// A markdown page of about `target` bytes, drawn from `vocabulary`.
fn page(rng: &mut Lcg, vocabulary: &[String], target: usize) -> String {
    let mut out = String::with_capacity(target + 256);
    while out.len() < target {
        out.push_str("## Section\n\n");
        for _ in 0..8 {
            for word in 0..12 {
                if word > 0 {
                    out.push(' ');
                }
                out.push_str(&vocabulary[rng.below(vocabulary.len())]);
            }
            out.push_str(".\n\n");
        }
    }
    out
}

fn bench_package() -> PackageRef {
    PackageRef {
        ecosystem: Ecosystem::Crates,
        name: "benchdemo".into(),
        version: "1.0.0".into(),
    }
}

/// Fill a fresh data dir with `documents` generated documents linked to `bench_package()`.
fn seed(data_dir: &Path, documents: usize) -> Result<(), Box<dyn Error>> {
    std::fs::create_dir_all(data_dir)?;
    let db = data_dir.join("furrowly.db");
    if db.exists() {
        return Err(format!(
            "{} already has an index; seed a fresh data dir",
            data_dir.display()
        )
        .into());
    }
    let mut store = Store::open(&db)?;
    let package_id = store.upsert_package(&bench_package(), "generated benchmark corpus", "")?;
    let mut rng = Lcg::new(SEED);
    let vocabulary = vocabulary(&mut rng);
    let started = Instant::now();
    let mut written = 0;
    while written < documents {
        let count = BATCH.min(documents - written);
        let mut batch = Vec::with_capacity(count);
        for index in written..written + count {
            let size = MIN_BYTES + rng.below(MAX_BYTES - MIN_BYTES + 1);
            let markdown = page(&mut rng, &vocabulary, size);
            batch.push(NewDocument {
                url: Url::parse(&format!("https://docs.rs/benchdemo/1.0.0/doc{index}"))?,
                title: format!("Benchmark document {index}"),
                passages: chunk(&markdown),
                text: markdown.clone(),
                markdown,
                fetched_at: FETCHED_AT,
                source: DocSource::Explicit,
            });
        }
        let ids = store.upsert_batch(&batch)?;
        store.link_docs(package_id, &ids)?;
        written += count;
    }
    println!(
        "seeded {written} documents in {:.2} s",
        started.elapsed().as_secs_f64()
    );
    Ok(())
}

fn meta() -> PackMeta {
    PackMeta {
        name: "benchdemo".into(),
        title: "Benchmark demo".into(),
        description: String::new(),
        pack_version: "1.0.0".into(),
        author: None,
        license: None,
        created_at: FETCHED_AT,
    }
}

fn selection() -> PackSelection {
    PackSelection {
        packages: vec![PackageSpec {
            ecosystem: Ecosystem::Crates,
            name: "benchdemo".into(),
            version: Some("1.0.0".into()),
        }],
        ..PackSelection::default()
    }
}

/// Offline engine: no worker isolation, no power probing, no network calls.
async fn open_engine(data_dir: &Path) -> Result<Engine, Box<dyn Error>> {
    let config = Config {
        data_dir: data_dir.to_path_buf(),
        ..Config::default()
    };
    Ok(Engine::open_with_options(config, EngineOptions::default()).await?)
}

async fn export(data_dir: &Path, out: &Path) -> Result<(), Box<dyn Error>> {
    let engine = open_engine(data_dir).await?;
    let report = engine.export_pack(out, meta(), selection()).await?;
    println!(
        "documents {}, file_bytes {}, uncompressed_bytes {}",
        report.documents, report.file_bytes, report.uncompressed_bytes
    );
    Ok(())
}

async fn import(data_dir: &Path, pack: &Path) -> Result<(), Box<dyn Error>> {
    let (manifest, _) = read_manifest(pack)?;
    let engine = open_engine(data_dir).await?;
    let started = Instant::now();
    engine.import_pack(pack).await?;
    let elapsed = started.elapsed();
    let status = engine.status().await?;
    println!("elapsed {:.2} s", elapsed.as_secs_f64());
    println!("db_bytes {}", status.db_bytes);
    let factor = match manifest.uncompressed_bytes {
        0 => "n/a".to_owned(),
        bytes => format!("{:.2}", status.db_bytes as f64 / bytes as f64),
    };
    println!("import_factor {factor}");
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let mut args = std::env::args().skip(1);
    let command = args.next().ok_or(
        "usage: docs_bench seed <data_dir> [documents] | export <data_dir> <out.fpack> | \
         import <data_dir> <pack>",
    )?;
    let data_dir = std::path::PathBuf::from(args.next().ok_or("missing <data_dir>")?);
    match command.as_str() {
        "seed" => {
            let documents = match args.next() {
                Some(value) => value.parse()?,
                None => DEFAULT_DOCUMENTS,
            };
            seed(&data_dir, documents)
        }
        "export" => {
            let out: std::path::PathBuf = args.next().ok_or("missing <out.fpack>")?.into();
            export(&data_dir, &out).await
        }
        "import" => {
            let pack: std::path::PathBuf = args.next().ok_or("missing <pack>")?.into();
            import(&data_dir, &pack).await
        }
        other => Err(format!("unknown command: {other}").into()),
    }
}
