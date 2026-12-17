//! Criterion benchmarks for Phase 3: package-scoped passage search, rustdoc JSON parsing, and a
//! 10,000-document pack write followed by a full verified read.
//!
//! The corpus comes from a fixed-seed LCG, so every run measures the same documents and the
//! same 20 queries (the pattern of `benches/local_search.rs`; no `rand` dependency).

use std::hint::black_box;
use std::path::Path;
use std::time::Duration;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use furrowly_core::chunk::chunk;
use furrowly_core::docs::rustdoc::rustdoc_documents;
use furrowly_core::docs::{Ecosystem, PackageRef};
use furrowly_core::local::search_package_passages;
use furrowly_core::pack::read::{read_documents, read_manifest};
use furrowly_core::pack::write::{PackMeta, PackWriter};
use furrowly_core::pack::{PackDocument, PackPackage};
use furrowly_core::store::{DocSource, NewDocument, Store};
use furrowly_core::urlnorm::Url;

const SEED: u64 = 0x00C0_FFEE_1234_5678;
const VOCABULARY: usize = 5_000;
/// Search corpus: 1,000 documents spread over 10 packages.
const DOCUMENTS: usize = 1_000;
const PACKAGES: usize = 10;
/// Pack corpus: the brief's 10,000 documents, one package.
const PACK_DOCUMENTS: usize = 10_000;
const QUERIES: usize = 20;
const MIN_BYTES: usize = 2_000;
const MAX_BYTES: usize = 6_000;
const TOKEN_BUDGET: usize = 2_000;
const MAX_PASSAGES: usize = 5;
const FETCHED_AT: i64 = 1_700_000_000;
/// Well after `FETCHED_AT`, so every bench document validates as not future-dated.
const NOW: i64 = 1_800_000_000;
const SAMPLE_SIZE: usize = 10;
const ITOA: &[u8] = include_bytes!("../tests/fixtures/rustdoc/itoa-1.0.19.json");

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

/// Fill a temp store with 1,000 documents (2-6 KB each) in 10 packages; returns the packages.
fn seeded_store(dir: &Path, rng: &mut Lcg, vocabulary: &[String]) -> (Store, Vec<i64>) {
    let mut store = Store::open(&dir.join("bench.sqlite3")).expect("open bench store");
    let packages: Vec<PackageRef> = (0..PACKAGES)
        .map(|index| PackageRef {
            ecosystem: Ecosystem::Crates,
            name: format!("bench{index}"),
            version: "1.0.0".into(),
        })
        .collect();
    let package_ids: Vec<i64> = packages
        .iter()
        .map(|package| {
            store
                .upsert_package(package, "generated benchmark corpus", "")
                .expect("seed bench package")
        })
        .collect();

    let per_package = DOCUMENTS / PACKAGES;
    let mut index = 0;
    for &package_id in &package_ids {
        let mut ids = Vec::with_capacity(per_package);
        for _ in 0..per_package {
            let size = MIN_BYTES + rng.below(MAX_BYTES - MIN_BYTES + 1);
            let text = page(rng, vocabulary, size);
            let doc = NewDocument {
                url: Url::parse(&format!("https://docs.rs/bench/1.0.0/doc{index}"))
                    .expect("bench URL"),
                title: format!("Benchmark document {index}"),
                markdown: text.clone(),
                passages: chunk(&text),
                text,
                fetched_at: FETCHED_AT,
                source: DocSource::Explicit,
            };
            ids.push(store.upsert(&doc).expect("seed bench store"));
            index += 1;
        }
        store.link_docs(package_id, &ids).expect("link bench docs");
    }
    (store, package_ids)
}

/// 20 fixed single-word queries drawn from the same vocabulary.
fn queries(rng: &mut Lcg, vocabulary: &[String]) -> Vec<String> {
    (0..QUERIES)
        .map(|_| vocabulary[rng.below(vocabulary.len())].clone())
        .collect()
}

fn bench_package_search(c: &mut Criterion) {
    let dir = tempfile::tempdir().expect("bench temp dir");
    let mut rng = Lcg::new(SEED);
    let vocabulary = vocabulary(&mut rng);
    let (store, package_ids) = seeded_store(dir.path(), &mut rng, &vocabulary);
    let queries = queries(&mut rng, &vocabulary);

    let mut group = c.benchmark_group("search_package_passages");
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(3));
    group.sample_size(20);
    for (index, query) in queries.iter().enumerate() {
        // Rotate through the 10 packages, so every package is searched twice.
        let package_id = package_ids[index % package_ids.len()];
        group.bench_with_input(BenchmarkId::new("q", index), query, |b, query| {
            b.iter(|| {
                black_box(
                    search_package_passages(
                        &store,
                        package_id,
                        black_box(query),
                        TOKEN_BUDGET,
                        MAX_PASSAGES,
                    )
                    .expect("search package passages"),
                )
            });
        });
    }
    group.finish();
}

fn bench_rustdoc(c: &mut Criterion) {
    let docs_rs = Url::parse("https://docs.rs/").expect("static URL");
    let version = semver::Version::parse("1.0.19").expect("static version");
    let mut group = c.benchmark_group("rustdoc_documents");
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(3));
    group.sample_size(20);
    group.bench_function("itoa_1.0.19", |b| {
        b.iter(|| {
            black_box(
                rustdoc_documents(black_box(ITOA), &docs_rs, "itoa", &version)
                    .expect("rustdoc documents"),
            )
        });
    });
    group.finish();
}

/// 10,000 generated documents in one package, 2-6 KB each.
fn pack_documents(rng: &mut Lcg, vocabulary: &[String]) -> Vec<PackDocument> {
    let package = PackageRef {
        ecosystem: Ecosystem::Crates,
        name: "benchdemo".into(),
        version: "1.0.0".into(),
    };
    (0..PACK_DOCUMENTS)
        .map(|index| {
            let size = MIN_BYTES + rng.below(MAX_BYTES - MIN_BYTES + 1);
            let markdown = page(rng, vocabulary, size);
            PackDocument {
                url: format!("https://docs.rs/benchdemo/1.0.0/doc{index}"),
                title: format!("Benchmark document {index}"),
                text: markdown.clone(),
                markdown,
                fetched_at: FETCHED_AT,
                package: Some(package.clone()),
            }
        })
        .collect()
}

fn bench_pack(c: &mut Criterion) {
    let dir = tempfile::tempdir().expect("bench temp dir");
    let mut rng = Lcg::new(SEED);
    let vocabulary = vocabulary(&mut rng);
    let documents = pack_documents(&mut rng, &vocabulary);
    let meta = PackMeta {
        name: "benchdemo".into(),
        title: "Benchmark demo".into(),
        description: String::new(),
        pack_version: "1.0.0".into(),
        author: None,
        license: None,
        created_at: FETCHED_AT,
    };
    let packages = vec![PackPackage {
        ecosystem: Ecosystem::Crates,
        name: "benchdemo".into(),
        version: "1.0.0".into(),
        source: "generated benchmark corpus".into(),
    }];

    let mut group = c.benchmark_group("pack_documents");
    group.warm_up_time(Duration::from_secs(1));
    group.measurement_time(Duration::from_secs(5));
    group.sample_size(SAMPLE_SIZE);
    group.bench_function("write_and_read_10000", |b| {
        b.iter(|| {
            let out = dir.path().join("bench.fpack");
            // The writer refuses an existing file, and the previous iteration left one.
            let _ = std::fs::remove_file(&out);
            let mut writer = PackWriter::create(&out).expect("create pack");
            for document in &documents {
                writer.push(document).expect("push document");
            }
            let report = writer.finish(&meta, packages.clone()).expect("finish pack");
            let (manifest, _) = read_manifest(&out).expect("read manifest");
            let mut read = 0u64;
            read_documents(&out, &manifest, NOW, &mut |_| {
                read += 1;
                Ok(())
            })
            .expect("read documents");
            assert_eq!(read, report.documents, "every document read back");
            black_box((report.file_bytes, read))
        });
    });
    group.finish();
}

criterion_group!(benches, bench_package_search, bench_rustdoc, bench_pack);
criterion_main!(benches);
