//! Brute-force int8 vector scan: top 50 over 300,000 single-passage vectors in a temp SQLite DB.
//!
//! Plain `main` (no Criterion): it prints p50/p95 of the warm per-query scan time. The data is
//! synthetic and seeded, so every run scans the same vectors.

use std::time::Instant;

use furrowly_core::semantic::codec::{DIMS, pack};
use furrowly_core::store::Store;
use rusqlite::{Connection, params};

const VECTORS: usize = 300_000;
const QUERIES: usize = 60;
const WARMUP: usize = 5;
const TOP_K: usize = 50;
const MODEL: &str = "bench";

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
                "INSERT INTO documents (id, url, title, markdown, content_hash, source, fetched_at, last_accessed)
                 VALUES (?1, ?2, 't', 'm', ?3, 'agent_fetch', 1, 1)",
            )
            .expect("prepare doc");
        let mut vec = tx
            .prepare(
                "INSERT INTO doc_vectors (doc_id, model, content_hash, dims, count, vecs)
                 VALUES (?1, ?2, ?3, ?4, 1, ?5)",
            )
            .expect("prepare vec");
        for id in 1..=VECTORS as i64 {
            let hash = format!("h{id}");
            doc.execute(params![id, format!("https://b.test/{id}"), hash])
                .expect("insert doc");
            let blob = pack(&[rng.vector()]);
            vec.execute(params![id, MODEL, hash, DIMS as i64, blob])
                .expect("insert vectors");
        }
    }
    tx.commit().expect("commit");
    drop(conn);

    let store = Store::open(&path).expect("reopen store");
    let mut times = Vec::new();
    for i in 0..WARMUP + QUERIES {
        let query = rng.vector();
        let start = Instant::now();
        let top = store
            .vector_search(MODEL, &query, TOP_K, None)
            .expect("vector search");
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(top.len(), TOP_K);
        if i >= WARMUP {
            times.push(ms);
        }
    }
    times.sort_by(f64::total_cmp);
    println!(
        "vector_scan: {VECTORS} vectors, top {TOP_K}, {QUERIES} warm queries: p50 {:.1} ms, p95 {:.1} ms",
        percentile(&times, 0.50),
        percentile(&times, 0.95)
    );
}
