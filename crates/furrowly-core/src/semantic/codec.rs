//! Int8 passage vectors: pack, score and the brute-force scan over `doc_vectors`.
//!
//! A packed blob holds one record per passage: the scale as `f32` little-endian, then `DIMS`
//! signed bytes. Cosine against a query is `dot(q, x) / (|q| |x|)`, so the scale cancels and
//! only the stored bytes and the query matter.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;

use rusqlite::{OptionalExtension, params};

use crate::store::{Store, StoreError};
use crate::urlnorm::Url;

pub const DIMS: usize = 384;
pub const MAX_PASSAGES_PER_DOC: usize = 64;
pub const BYTES_PER_VECTOR: usize = 4 + DIMS;

/// Quantize to int8 with `scale = max|x| / 127`; a zero (or non-finite) vector gets scale 0.
pub fn quantize(v: &[f32]) -> (f32, Vec<i8>) {
    let max = v.iter().fold(0.0_f32, |m, x| m.max(x.abs()));
    if max == 0.0 || !max.is_finite() {
        return (0.0, vec![0; v.len()]);
    }
    let scale = max / 127.0;
    let q = v
        .iter()
        // Clamped to the i8 range first, so the cast cannot truncate.
        .map(|x| (x / scale).round().clamp(-127.0, 127.0) as i8)
        .collect();
    (scale, q)
}

/// Pack vectors as `scale f32 LE` + `DIMS` i8 each. Embedders return exactly `DIMS` values; a
/// wrong-length vector is zero-padded or cut rather than corrupting the record stride.
pub fn pack(vs: &[Vec<f32>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vs.len() * BYTES_PER_VECTOR);
    for v in vs {
        let (scale, mut q) = quantize(v);
        q.resize(DIMS, 0);
        out.extend_from_slice(&scale.to_le_bytes());
        out.extend(q.iter().map(|b| *b as u8));
    }
    out
}

/// Number of vectors in `packed`, or `None` when the length is not a whole number of records.
pub fn vector_count(packed: &[u8]) -> Option<usize> {
    packed
        .len()
        .is_multiple_of(BYTES_PER_VECTOR)
        .then_some(packed.len() / BYTES_PER_VECTOR)
}

/// A query scaled to unit length, so scoring needs only the stored vector's norm.
pub fn unit_query(query: &[f32]) -> Option<Vec<f32>> {
    if query.len() != DIMS || query.iter().any(|x| !x.is_finite()) {
        return None;
    }
    let norm = query.iter().map(|x| x * x).sum::<f32>().sqrt();
    (norm > 0.0 && norm.is_finite()).then(|| query.iter().map(|x| x / norm).collect())
}

/// Cosine of one record's int8 payload against a unit query; 0 for an all-zero vector.
fn cosine(q: &[u8], unit: &[f32]) -> f32 {
    const LANES: usize = 16;
    let mut dot = [0.0_f32; LANES];
    let mut sq = [0.0_f32; LANES];
    // Fixed-size chunks with independent accumulators let the compiler vectorize this. The int8
    // values go through f32 once: squares stay exact (127^2 * 384 < 2^24), and the f32-only loop
    // vectorizes best under the workspace's `opt-level = "s"`.
    for (qc, xc) in q
        .as_chunks::<LANES>()
        .0
        .iter()
        .zip(unit.as_chunks::<LANES>().0)
    {
        for i in 0..LANES {
            let v = f32::from(qc[i] as i8);
            dot[i] += v * xc[i];
            sq[i] += v * v;
        }
    }
    let norm = sq.iter().sum::<f32>();
    if norm == 0.0 {
        0.0
    } else {
        dot.iter().sum::<f32>() / norm.sqrt()
    }
}

/// Best cosine and its index over a packed blob, against an already normalized query.
fn best_of(packed: &[u8], unit: &[f32]) -> Option<(usize, f32)> {
    vector_count(packed).filter(|n| *n > 0)?;
    let mut best = (0, f32::NEG_INFINITY);
    for (i, rec) in packed.as_chunks::<BYTES_PER_VECTOR>().0.iter().enumerate() {
        let s = cosine(&rec[4..], unit);
        if s > best.1 {
            best = (i, s);
        }
    }
    Some(best)
}

/// Best passage index and cosine for `query`; `None` for a malformed or empty blob or query.
pub fn score_packed(packed: &[u8], query: &[f32]) -> Option<(usize, f32)> {
    best_of(packed, &unit_query(query)?)
}

/// Heap entry ordered by score, then lower doc id wins a tie.
struct Scored(f32, i64);

impl PartialEq for Scored {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Scored {}
impl PartialOrd for Scored {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Scored {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.total_cmp(&other.0).then(other.1.cmp(&self.1))
    }
}

impl Store {
    /// Store (replace) a document's packed vectors. Refuses a blob that is not whole records or
    /// holds more than `MAX_PASSAGES_PER_DOC`; the dimension is fixed at `DIMS` by the record size.
    pub fn put_doc_vectors(
        &mut self,
        doc_id: i64,
        model: &str,
        content_hash: &str,
        packed: &[u8],
    ) -> Result<(), StoreError> {
        let count = vector_count(packed).ok_or_else(|| {
            StoreError::Invalid(format!(
                "vector blob of {} bytes is not a multiple of {BYTES_PER_VECTOR}",
                packed.len()
            ))
        })?;
        if count > MAX_PASSAGES_PER_DOC {
            return Err(StoreError::Invalid(format!(
                "{count} passage vectors exceed the limit of {MAX_PASSAGES_PER_DOC}"
            )));
        }
        self.conn().execute(
            "INSERT INTO doc_vectors (doc_id, model, content_hash, dims, count, vecs)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (doc_id) DO UPDATE SET model = excluded.model,
               content_hash = excluded.content_hash, dims = excluded.dims,
               count = excluded.count, vecs = excluded.vecs",
            params![
                doc_id,
                model,
                content_hash,
                DIMS as i64,
                count as i64,
                packed
            ],
        )?;
        Ok(())
    }

    /// Documents with no vectors, vectors from another model or for different content, most
    /// recently accessed first: `(doc_id, url, content_hash)`.
    pub fn embed_backlog(
        &self,
        model: &str,
        limit: usize,
    ) -> Result<Vec<(i64, Url, String)>, StoreError> {
        let mut stmt = self.conn().prepare(
            "SELECT d.id, d.url, d.content_hash FROM documents d
             LEFT JOIN doc_vectors v ON v.doc_id = d.id
             WHERE v.doc_id IS NULL OR v.model != ?1 OR v.content_hash != d.content_hash
             ORDER BY d.last_accessed DESC, d.id DESC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![model, limit as i64], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get(2)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(id, url, hash)| Ok((id, Url::parse(&url)?, hash)))
            .collect()
    }

    /// Top `k` documents by best-passage cosine, best first. Streams rows and keeps a size-`k`
    /// min-heap, so memory stays O(k) however many vectors are stored.
    pub fn vector_search(
        &self,
        model: &str,
        query: &[f32],
        k: usize,
        skip_doc: Option<i64>,
    ) -> Result<Vec<(i64, f32)>, StoreError> {
        let Some(unit) = unit_query(query).filter(|_| k > 0) else {
            return Ok(Vec::new());
        };
        let mut stmt = self
            .conn()
            .prepare("SELECT doc_id, vecs FROM doc_vectors WHERE model = ?1")?;
        let mut rows = stmt.query([model])?;
        let mut heap: BinaryHeap<Reverse<Scored>> = BinaryHeap::with_capacity(k + 1);
        while let Some(row) = rows.next()? {
            let doc_id: i64 = row.get(0)?;
            if skip_doc == Some(doc_id) {
                continue;
            }
            let Some((_, score)) = row
                .get_ref(1)?
                .as_blob()
                .ok()
                .and_then(|b| best_of(b, &unit))
            else {
                continue;
            };
            let entry = Scored(score, doc_id);
            if heap.len() < k {
                heap.push(Reverse(entry));
            } else if heap.peek().is_some_and(|Reverse(worst)| entry > *worst) {
                heap.pop();
                heap.push(Reverse(entry));
            }
        }
        Ok(heap
            .into_sorted_vec()
            .into_iter()
            .map(|Reverse(Scored(score, id))| (id, score))
            .collect())
    }

    /// `(documents, bytes)` of vectors stored for `model`.
    pub fn vector_stats(&self, model: &str) -> Result<(u64, u64), StoreError> {
        let (docs, bytes): (i64, i64) = self
            .conn()
            .query_row(
                "SELECT count(*), coalesce(sum(length(vecs)), 0) FROM doc_vectors WHERE model = ?1",
                [model],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?
            .unwrap_or((0, 0));
        Ok((docs.unsigned_abs(), bytes.unsigned_abs()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::chunk::chunk;
    use crate::store::{DocSource, NewDocument};

    struct Lcg(u64);
    impl Lcg {
        fn next_f32(&mut self) -> f32 {
            self.0 = self
                .0
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((self.0 >> 40) as f32 / (1u64 << 24) as f32) * 2.0 - 1.0
        }
        fn unit(&mut self) -> Vec<f32> {
            let v: Vec<f32> = (0..DIMS).map(|_| self.next_f32()).collect();
            let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            v.iter().map(|x| x / n).collect()
        }
    }

    fn cos(a: &[f32], b: &[f32]) -> f32 {
        let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
        let na = a.iter().map(|x| x * x).sum::<f32>().sqrt();
        let nb = b.iter().map(|x| x * x).sum::<f32>().sqrt();
        dot / (na * nb)
    }

    fn doc(url: &str, text: &str) -> NewDocument {
        NewDocument {
            url: Url::parse(url).unwrap(),
            title: "t".to_owned(),
            markdown: text.to_owned(),
            text: text.to_owned(),
            passages: chunk(text),
            fetched_at: 1,
            source: DocSource::AgentFetch,
        }
    }

    fn store() -> Store {
        Store::open(std::path::Path::new(":memory:")).unwrap()
    }

    #[test]
    fn quantize_round_trip_error_small() {
        let mut rng = Lcg(7);
        for _ in 0..50 {
            let v = rng.unit();
            let (scale, q) = quantize(&v);
            let back: Vec<f32> = q.iter().map(|b| f32::from(*b) * scale).collect();
            assert!(cos(&v, &back) > 0.995);
        }
        assert_eq!(quantize(&[0.0; 4]), (0.0, vec![0; 4]));
    }

    #[test]
    fn score_packed_picks_best_passage() {
        let mut rng = Lcg(1);
        let vs: Vec<Vec<f32>> = (0..5).map(|_| rng.unit()).collect();
        let packed = pack(&vs);
        assert_eq!(packed.len(), 5 * BYTES_PER_VECTOR);
        for (i, v) in vs.iter().enumerate() {
            let (idx, score) = score_packed(&packed, v).unwrap();
            assert_eq!(idx, i);
            assert!(score > 0.99, "{score}");
        }
    }

    #[test]
    fn malformed_blob_is_none() {
        let q = vec![1.0; DIMS];
        let good = pack(std::slice::from_ref(&q));
        assert!(score_packed(&good[..good.len() - 1], &q).is_none());
        assert!(score_packed(&[], &q).is_none());
        assert!(score_packed(&good, &q[..DIMS - 1]).is_none());
        assert!(score_packed(&good, &vec![0.0; DIMS]).is_none());
        let mut nan = q.clone();
        nan[0] = f32::NAN;
        assert!(score_packed(&good, &nan).is_none());
    }

    #[test]
    fn put_refuses_bad_blobs() {
        let mut s = store();
        let id = s.upsert(&doc("https://a.test/", "alpha")).unwrap();
        let v = pack(&[vec![1.0; DIMS]]);
        assert!(s.put_doc_vectors(id, "m", "h", &v[..v.len() - 1]).is_err());
        let many = pack(&vec![vec![1.0; DIMS]; MAX_PASSAGES_PER_DOC + 1]);
        assert!(s.put_doc_vectors(id, "m", "h", &many).is_err());
        let max = pack(&vec![vec![1.0; DIMS]; MAX_PASSAGES_PER_DOC]);
        s.put_doc_vectors(id, "m", "h", &max).unwrap();
        assert_eq!(s.vector_stats("m").unwrap(), (1, max.len() as u64));
    }

    #[test]
    fn backlog_tracks_hash_and_model() {
        let mut s = store();
        let id = s.upsert(&doc("https://a.test/", "alpha text")).unwrap();
        let backlog = |s: &Store, m: &str| s.embed_backlog(m, 10).unwrap();
        let first = backlog(&s, "m");
        assert_eq!(first.len(), 1);
        assert_eq!((first[0].0, first[0].1.as_str()), (id, "https://a.test/"));
        let hash = first[0].2.clone();
        let v = pack(&[vec![1.0; DIMS]]);
        s.put_doc_vectors(id, "m", &hash, &v).unwrap();
        assert!(backlog(&s, "m").is_empty());
        assert_eq!(backlog(&s, "other").len(), 1);
        s.upsert(&doc("https://a.test/", "completely different text"))
            .unwrap();
        let changed = backlog(&s, "m");
        assert_eq!(changed.len(), 1);
        assert_ne!(changed[0].2, hash);
    }

    #[test]
    fn vector_search_top_k_and_skip() {
        let mut s = store();
        let mut rng = Lcg(3);
        let vs: Vec<Vec<f32>> = (0..6).map(|_| rng.unit()).collect();
        let mut ids = Vec::new();
        for (i, v) in vs.iter().enumerate() {
            let id = s
                .upsert(&doc(&format!("https://a.test/{i}"), &format!("doc {i}")))
                .unwrap();
            s.put_doc_vectors(id, "m", "h", &pack(std::slice::from_ref(v)))
                .unwrap();
            ids.push(id);
        }
        let other = s
            .upsert(&doc("https://a.test/x", "other model doc"))
            .unwrap();
        s.put_doc_vectors(other, "n", "h", &pack(&[vs[2].clone()]))
            .unwrap();
        let top = s.vector_search("m", &vs[2], 3, None).unwrap();
        assert_eq!(top.len(), 3);
        assert_eq!(top[0].0, ids[2]);
        assert!(top[0].1 > 0.99);
        assert!(top.windows(2).all(|w| w[0].1 >= w[1].1));
        let skipped = s.vector_search("m", &vs[2], 3, Some(ids[2])).unwrap();
        assert!(skipped.iter().all(|(id, _)| *id != ids[2]));
        assert_eq!(skipped.len(), 3);
        assert_eq!(s.vector_search("m", &vs[2], 100, None).unwrap().len(), 6);
        assert!(s.vector_search("m", &vs[2], 0, None).unwrap().is_empty());
        assert!(s.vector_search("m", &[1.0], 3, None).unwrap().is_empty());
    }
}
