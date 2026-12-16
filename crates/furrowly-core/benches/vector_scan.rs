//! Brute-force int8 vector scan: top 50 over 300,000 vectors in a temp SQLite DB
//! (BENCH_DOCS x BENCH_PASSAGES env vars; default 300,000 single-passage documents).
//!
//! Run history (Apple M5, 10 cores, release/bench profile; a loaded machine: load average 15-30
//! from parallel builds, so single numbers are noisy; "again" is a repeat of the same search later
//! in the same run). Times are ms, p50 / p95. `loop` = scoring over one in-memory blob, `stream` =
//! row streaming without scoring (default pragmas / mmap_size 512M + cache 64M).
//!
//! | # | shape (docs x passages) | kernel, opt-level of furrowly-core | search | again | loop | stream | stream mmap |
//! |---|---|---|---|---|---|---|---|
//! | 1 | 300000 x 1 | i32 norm, "s" | 187 / 393 | | | | |
//! | 2 | 300000 x 1 | i32 norm, "s" (load 32) | 734 / 1043 | | 714 / 892 | 373 / 547 | |
//! | 3 | 300000 x 1 | f32 norm, "s" | 228 / 277 | | 163 / 209 | 178 / 387 | 138 / 766 |
//! | 4 | 300000 x 1 | f32 norm, 3 (load 30) | 216 / 425 | | 27 / 32 | 75 / 112 | 53 / 85 |
//! | 5 | 30000 x 10 | f32 norm, 3 | 96 / 130 | 62 / 63 | 30 / 38 | 48 / 54 | 18 / 25 |
//! | 6 | 30000 x 10 | f32 norm, "s" (committed) | 310 / 580 | 161 / 143 | 115 / 142 | 39 / 44 | 16 / 18 |
//!
//! | 7 | 30000 x 10 | kernel-only crate `furrowly-vecdot` at 3, core "s" (load 8.9) | 140 / 221 | 195 / 148 | 101 / 106 | 58 / 60 | 21 / 23 |
//! | 8 | 30000 x 10 | scan loop + kernel in `furrowly-vecdot` at 3, core "s" (load 25-33) | 138 / 141 | 152 / 135 | 97 / 121 | 39 / 58 | 16 / 17 |
//! | 9 | 30000 x 10 | as 8 plus furrowly-core at 3 (load 5.7) | 65 / 70 | 65 / 65 | 22 / 22 | 44 / 46 | 17 / 18 |
//! | 10 | 30000 x 10 | as 8 (committed; load 7.6) | 145 / 218 | 154 / 132 | 92 / 123 | 43 / 59 | 18 / 26 |
//! | 11 | 300000 x 1 | as 8 (committed; load 5.8) | 170 / 251 | 251 / 320 | 140 / 152 | 121 / 280 | 86 / 229 |
//!
//! | 12 | 30000 x 10 | row 10 plus parallel scan, 4 threads (load 6.4 start / 10.6 end) | 117 / 216 | 165 / 142 | 196 / 483 | 35 / 45 | 16 / 18 |
//! | 13 | 30000 x 10 | as 12 (load 3.6) | 115 / 191 | 117 / 111 | 103 / 106 | 33 / 38 | 15 / 16 |
//! | 14 | 30000 x 10 | as 12, 8 threads (diagnostic, load 3.4 -> 8.9) | 100 / 134 | 105 / 118 | 103 / 104 | 48 / 72 | 20 / 33 |
//! | 15 | 300000 x 1 | as 12 (load 7.6) | 195 / 304 | 133 / 114 | 105 / 115 | 72 / 74 | 67 / 68 |
//!
//! Rows 12-15: "loop" and "stream" are still single-threaded passes; only "search" is parallel
//! (file-backed store, at least 20,000 doc ids: up to 4 threads, one read-only connection each).
//! Timing inside the threads (row 13 setup, debug prints, removed): connection open ~0.3 ms, each
//! thread ~80 ms for a quarter of the vectors, so on this loaded machine the four threads ran
//! about 2x slower per vector than the single-thread pass and the net gain was small (115 ms vs
//! ~140 ms). In the 300000 x 1 shape, row streaming (~72 ms) is about 40% of a single-thread scan.
//!
//! Release `furrowly` size: 16,069,712 B before; 16,086,256 B with the kernel-only crate (+16.5 KB);
//! 18,369,808 B with furrowly-core at opt-level 3 (+2.30 MB, rejected).
//!
//! Finding: with the release profile's fat LTO, the final crate's opt-level ("s") decides how the
//! merged module is vectorized, so a speed-optimised leaf crate does not help (row 9 vs rows 7, 8,
//! 10, 11; a standalone rustc harness reproduces it: leaf at 3, binary at "s" or "2" with LTO is
//! 92 ms per 300k vectors, binary at 3 is 22 ms). Only furrowly-core at level 3 (row 9) made the
//! scan fast, at +2.3 MB, which was rejected; the `furrowly-vecdot` profile override was removed.
//! `mmap_size` roughly halves row streaming but is not enabled (another process truncating the
//! file while mapped can SIGBUS).
//!
//! Plain `main` (no Criterion): it prints p50/p95 of the warm per-query scan time. The data is
//! synthetic and seeded, so every run scans the same vectors.

use std::time::Instant;

fn include(host: &str) -> furrowly_core::semantic::codec::DocFilter {
    furrowly_core::local::LocalFilter {
        include_domains: vec![host.into()],
        ..Default::default()
    }
    .scan_filter()
}

fn exclude(host: &str) -> furrowly_core::semantic::codec::DocFilter {
    furrowly_core::local::LocalFilter {
        exclude_domains: vec![host.into()],
        ..Default::default()
    }
    .scan_filter()
}

use furrowly_core::semantic::codec::{DIMS, pack, score_packed};
use furrowly_core::store::Store;
use rusqlite::{Connection, params};

const QUERIES: usize = 60;
const WARMUP: usize = 5;
const TOP_K: usize = 50;
const MODEL: &str = "bench";

fn env(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

struct Lcg(u64);

impl Lcg {
    fn next_f32(&mut self) -> f32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
    }

    fn vector(&mut self) -> Vec<f32> {
        (0..DIMS).map(|_| self.next_f32()).collect()
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    let rank = (p * sorted.len() as f64).ceil() as usize;
    sorted[rank.clamp(1, sorted.len()) - 1]
}

fn main() {
    // BENCH_DOCS x BENCH_PASSAGES vectors; defaults are 300,000 single-passage documents.
    let docs = env("BENCH_DOCS", 300_000);
    let passages = env("BENCH_PASSAGES", 1);
    let vectors = docs * passages;
    let mut all = Vec::new();
    let target = std::env::var("CARGO_TARGET_DIR").unwrap_or_else(|_| "target".to_owned());
    let tmp = std::path::Path::new(&target).join("tmp");
    std::fs::create_dir_all(&tmp).expect("create tmp dir");
    let dir = tempfile::tempdir_in(&tmp).expect("temp dir");
    let path = dir.path().join("store.db");
    drop(Store::open(&path).expect("open store"));

    let mut rng = Lcg(42);
    let mut conn = Connection::open(&path).expect("open sqlite");
    conn.execute_batch("PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF;")
        .expect("pragmas");
    let tx = conn.transaction().expect("tx");
    {
        let mut doc = tx
            .prepare(
                "INSERT INTO documents (id, url, title, markdown, content_hash, source, fetched_at, last_accessed, host)
                 VALUES (?1, ?2, 't', 'm', ?3, 'agent_fetch', 1, 1, ?4)",
            )
            .expect("prepare doc");
        let mut vec = tx
            .prepare(
                "INSERT INTO doc_vectors (doc_id, model, content_hash, dims, count, vecs,
                                          model_version, chunker_version)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5, ?6, ?7)",
            )
            .expect("prepare vec");
        for id in 1..=docs as i64 {
            let hash = format!("h{id}");
            doc.execute(params![
                id,
                format!("https://h{}.b.test/{id}", id % 100),
                hash,
                format!("h{}.b.test", id % 100)
            ])
            .expect("insert doc");
            let blob = pack(&(0..passages).map(|_| rng.vector()).collect::<Vec<_>>());
            all.extend_from_slice(&blob);
            vec.execute(params![
                id,
                MODEL,
                hash,
                DIMS as i64,
                blob,
                furrowly_core::semantic::codec::model_version(MODEL),
                furrowly_core::chunk::CHUNKER_VERSION
            ])
            .expect("insert vectors");
        }
    }
    tx.commit().expect("commit");
    drop(conn);

    let store = Store::open(&path).expect("reopen store");
    let mut times = Vec::new();
    let mut loop_times = Vec::new();
    let mut queries = Vec::new();
    for i in 0..WARMUP + QUERIES {
        let query = rng.vector();
        let start = Instant::now();
        let top = store
            .vector_search(MODEL, &query, TOP_K, None)
            .expect("vector search");
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(top.len(), TOP_K.min(docs));
        if i >= WARMUP {
            times.push(ms);
            queries.push(query);
        }
    }
    // Breakdown: the scoring loop alone over one in-memory blob, and row streaming alone.
    for q in queries.iter().take(20) {
        let start = Instant::now();
        std::hint::black_box(score_packed(&all, q));
        loop_times.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    // The same search again, after the other passes, to separate machine noise from the code.
    let mut again = Vec::new();
    for q in queries.iter().take(20) {
        let start = Instant::now();
        std::hint::black_box(store.vector_search(MODEL, q, TOP_K, None).expect("search"));
        again.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    // Filtered scans: one host in a hundred (1%), and every host but one (99%).
    let mut narrow = Vec::new();
    let mut broad = Vec::new();
    for q in queries.iter().take(20) {
        for (only, out) in [
            (include("h7.b.test"), &mut narrow),
            (exclude("h7.b.test"), &mut broad),
        ] {
            let start = Instant::now();
            std::hint::black_box(
                store
                    .vector_search_filtered(MODEL, q, TOP_K, &only)
                    .expect("filtered search"),
            );
            out.push(start.elapsed().as_secs_f64() * 1000.0);
        }
    }
    let conn = Connection::open(&path).expect("open sqlite");
    let mut stream_times = Vec::new();
    let mut mmap_times = Vec::new();
    for round in 0..20 {
        let mmap = round % 2 == 1;
        conn.execute_batch(if mmap {
            "PRAGMA mmap_size = 536870912; PRAGMA cache_size = -65536;"
        } else {
            "PRAGMA mmap_size = 0; PRAGMA cache_size = -2000;"
        })
        .expect("pragma");
        let start = Instant::now();
        let mut stmt = conn
            .prepare("SELECT doc_id, vecs FROM doc_vectors WHERE model = ?1")
            .expect("prepare");
        let mut rows = stmt.query([MODEL]).expect("query");
        let mut bytes = 0;
        while let Some(row) = rows.next().expect("row") {
            bytes += row
                .get_ref(1)
                .expect("col")
                .as_blob()
                .map_or(0, <[u8]>::len);
        }
        std::hint::black_box(bytes);
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        if mmap {
            &mut mmap_times
        } else {
            &mut stream_times
        }
        .push(ms);
    }
    for t in [
        &mut times,
        &mut narrow,
        &mut broad,
        &mut loop_times,
        &mut stream_times,
        &mut mmap_times,
    ] {
        t.sort_by(f64::total_cmp);
    }
    println!(
        "vector_scan: {docs} docs x {passages} passages = {vectors} vectors, top {TOP_K}, {} warm queries",
        times.len()
    );
    for (name, t) in [
        ("store.vector_search", &times),
        ("store.vector_search again (20)", &again),
        ("filtered, 1% of documents (20)", &narrow),
        ("filtered, 99% of documents (20)", &broad),
        ("score loop only (in memory)", &loop_times),
        ("row streaming only (default pragmas)", &stream_times),
        ("row streaming only (mmap 512M, cache 64M)", &mmap_times),
    ] {
        println!(
            "  {name}: p50 {:.1} ms, p95 {:.1} ms",
            percentile(t, 0.50),
            percentile(t, 0.95)
        );
    }
}
