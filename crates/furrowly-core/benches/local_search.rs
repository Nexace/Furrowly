//! Criterion benchmarks for local BM25 search over a synthetic index.
//!
//! The corpus is generated from a fixed-seed LCG, so every run measures the
//! same 1,000 documents and the same 22 queries (20 random plus the 2 most frequent words).

use std::hint::black_box;
use std::path::Path;
use std::time::Duration;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use furrowly_core::chunk::chunk;
use furrowly_core::local::{search_docs, search_passages};
use furrowly_core::store::{DocSource, NewDocument, Store};
use furrowly_core::urlnorm::Url;

const SEED: u64 = 0x00C0_FFEE_1234_5678;
const VOCABULARY: usize = 5_000;
const DOCUMENTS: usize = 1_000;
const MIN_WORDS: usize = 400;
const MAX_WORDS: usize = 1_500;
const QUERIES: usize = 20;
const TOKEN_BUDGET: usize = 2_000;
const MAX_PASSAGES: usize = 5;
const SAMPLE_SIZE: usize = 20;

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

/// Fill a temp SQLite store with 1,000 documents of 400–1,500 words each. Also returns the 2
/// most frequent vocabulary words, which match the most documents and passages.
fn seeded_store(dir: &Path, rng: &mut Lcg, vocabulary: &[String]) -> (Store, Vec<String>) {
    let mut store = Store::open(&dir.join("bench.sqlite3")).expect("open bench store");
    let mut counts = vec![0usize; vocabulary.len()];
    for index in 0..DOCUMENTS {
        let words = MIN_WORDS + rng.below(MAX_WORDS - MIN_WORDS + 1);
        let mut text = String::with_capacity(words * 8);
        for word in 0..words {
            if word > 0 {
                text.push(' ');
            }
            let pick = rng.below(vocabulary.len());
            counts[pick] += 1;
            text.push_str(&vocabulary[pick]);
        }
        let doc = NewDocument {
            url: Url::parse(&format!("https://bench.test/{index}")).expect("bench URL"),
            title: format!("Benchmark document {index}"),
            markdown: text.clone(),
            passages: chunk(&text),
            text,
            fetched_at: 1_700_000_000 + index as i64,
            source: DocSource::AgentFetch,
        };
        store.upsert(&doc).expect("seed bench store");
    }
    let mut order: Vec<usize> = (0..vocabulary.len()).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(counts[i]));
    let common = order[..2].iter().map(|&i| vocabulary[i].clone()).collect();
    (store, common)
}

/// 20 fixed single-word queries drawn from the same vocabulary.
fn queries(rng: &mut Lcg, vocabulary: &[String]) -> Vec<String> {
    (0..QUERIES)
        .map(|_| vocabulary[rng.below(vocabulary.len())].clone())
        .collect()
}

fn bench_local_search(c: &mut Criterion) {
    let dir = tempfile::tempdir().expect("bench temp dir");
    let mut rng = Lcg::new(SEED);
    let vocabulary = vocabulary(&mut rng);
    let (store, common) = seeded_store(dir.path(), &mut rng, &vocabulary);
    let mut queries = queries(&mut rng, &vocabulary);
    // `ranked()` has no LIMIT, so common terms exercise the worst case.
    queries.extend(common);

    let mut docs = c.benchmark_group("search_docs");
    docs.warm_up_time(Duration::from_secs(1));
    docs.measurement_time(Duration::from_secs(3));
    docs.sample_size(SAMPLE_SIZE);
    for (index, query) in queries.iter().enumerate() {
        docs.bench_with_input(BenchmarkId::new("q", index), query, |b, query| {
            b.iter(|| black_box(search_docs(&store, black_box(query), 10).expect("search docs")));
        });
    }
    docs.finish();

    let mut passages = c.benchmark_group("search_passages");
    passages.warm_up_time(Duration::from_secs(1));
    passages.measurement_time(Duration::from_secs(3));
    passages.sample_size(SAMPLE_SIZE);
    for (index, query) in queries.iter().enumerate() {
        passages.bench_with_input(BenchmarkId::new("q", index), query, |b, query| {
            b.iter(|| {
                black_box(
                    search_passages(&store, black_box(query), TOKEN_BUDGET, MAX_PASSAGES)
                        .expect("search passages"),
                )
            });
        });
    }
    passages.finish();
}

criterion_group!(benches, bench_local_search);
criterion_main!(benches);
