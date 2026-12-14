//! Int8 passage vectors: pack, score and the brute-force scan over `doc_vectors`.
//!
//! A packed blob holds one record per passage: the scale as `f32` little-endian, then `DIMS`
//! signed bytes. Cosine against a query is `dot(q, x) / (|q| |x|)`, so the scale cancels and
//! only the stored bytes and the query matter.

use std::cmp::{Ordering, Reverse};
use std::collections::BinaryHeap;

use rusqlite::{OptionalExtension, params};

use crate::chunk::CHUNKER_VERSION;
use crate::store::{Store, StoreError};
use crate::urlnorm::Url;

pub const DIMS: usize = 384;
pub const MAX_PASSAGES_PER_DOC: usize = 64;
pub const BYTES_PER_VECTOR: usize = 4 + DIMS;

/// The pinned revision of `model` (its `model.onnx` checksums in `models.toml`, all
/// architectures joined, taken from the compiled manifest and not the installed file); `""` for a name
/// that is not in the manifest. Stored with every vector, so a model file change makes the old
/// vectors stale.
pub fn model_version(model: &str) -> String {
    crate::models::manifest(model).map_or_else(String::new, |m| {
        m.files
            .iter()
            .filter(|f| f.path == "model.onnx")
            .map(|f| f.sha256.get(..12).unwrap_or(&f.sha256))
            .collect::<Vec<_>>()
            .join("+")
    })
}

/// The state of one document's vectors for a model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VectorState {
    /// Vectors made from the current content, model revision, chunker and dimensions.
    Ready,
    /// A row exists but belongs to other content or another generation; it never ranks.
    Stale,
    /// No row for the model.
    Missing,
}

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

/// Pack vectors as `scale f32 LE` + `DIMS` i8 each. Embedders return exactly `DIMS` values (a
/// debug assertion checks it); in release a wrong-length vector is zero-padded or cut rather than
/// corrupting the record stride. Non-finite values quantize to 0 (an infinite maximum gives an
/// all-zero vector).
pub fn pack(vs: &[Vec<f32>]) -> Vec<u8> {
    let mut out = Vec::with_capacity(vs.len() * BYTES_PER_VECTOR);
    for v in vs {
        debug_assert_eq!(v.len(), DIMS);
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

/// The L2-normalised mean of `vectors` (each scaled to unit length first): the centroid a "more
/// like this" query searches with. Unusable vectors (wrong size, non-finite, all zero) are
/// skipped; `None` when none is left or the mean is the zero vector.
pub fn mean_unit(vectors: impl IntoIterator<Item = Vec<f32>>) -> Option<Vec<f32>> {
    let mut sum = vec![0.0_f32; DIMS];
    let mut count = 0;
    for v in vectors {
        let Some(unit) = unit_query(&v) else {
            continue;
        };
        sum.iter_mut().zip(unit).for_each(|(s, x)| *s += x);
        count += 1;
    }
    if count == 0 {
        return None;
    }
    unit_query(&sum)
}

/// [`mean_unit`] over the passage vectors in a packed blob (each decoded from int8, then scaled
/// to unit length, as the scan does); `None` for an empty or malformed blob.
pub fn mean_unit_packed(packed: &[u8]) -> Option<Vec<f32>> {
    vector_count(packed)?;
    mean_unit(
        packed
            .as_chunks::<BYTES_PER_VECTOR>()
            .0
            .iter()
            .map(|record| {
                record[4..]
                    .iter()
                    .map(|b| f32::from(*b as i8))
                    .collect::<Vec<_>>()
            }),
    )
}

/// Best cosine and its index over a packed blob, against an already normalized query.
fn best_of(packed: &[u8], unit: &[f32]) -> Option<(usize, f32)> {
    vector_count(packed)?;
    furrowly_vecdot::best_record(packed, 4, unit)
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

const MAX_SCAN_THREADS: usize = 4;
/// Below this many doc ids the scan stays on one thread.
const PARALLEL_MIN_ROWS: i64 = 20_000;
/// Most filter-passing document ids a filtered scan holds at once (8 bytes each, so 8 MiB) per
/// scan thread; a broader filter is resolved page by page instead (see [`scan_eligible`]), so a
/// search holds at most this many ids per thread (up to [`MAX_SCAN_THREADS`]).
const MAX_ELIGIBLE_IDS: usize = 1 << 20;

/// Heap capacity hint: `k` may be huge (`usize::MAX`), the heap grows only as entries arrive.
fn heap_for(k: usize) -> BinaryHeap<Reverse<Scored>> {
    BinaryHeap::with_capacity(k.min(4096) + 1)
}

/// Thread count, row threshold and reader file for [`Store::vector_search`]; tests override it.
struct ScanConfig {
    threads: usize,
    min_rows: i64,
    /// Database file for the reader threads; `None` uses the store's own file.
    reader_path: Option<std::path::PathBuf>,
    /// See [`MAX_ELIGIBLE_IDS`].
    max_eligible: usize,
}

/// A metadata filter in SQL form (see `local::LocalFilter::scan_filter`): predicates over
/// `documents` bound as `?3...`. Empty: every document is eligible.
#[derive(Debug, Clone, Default)]
pub struct DocFilter {
    pub(crate) conditions: Vec<String>,
    pub(crate) args: Vec<rusqlite::types::Value>,
}

/// Keep the best `k` entries in a min-heap.
fn offer(heap: &mut BinaryHeap<Reverse<Scored>>, k: usize, entry: Scored) {
    if heap.len() < k {
        heap.push(Reverse(entry));
    } else if heap.peek().is_some_and(|Reverse(worst)| entry > *worst) {
        heap.pop();
        heap.push(Reverse(entry));
    }
}

fn sorted(heap: BinaryHeap<Reverse<Scored>>) -> Vec<(i64, f32)> {
    heap.into_sorted_vec()
        .into_iter()
        .map(|Reverse(Scored(score, id))| (id, score))
        .collect()
}

/// The eligible-id query: ids passing `only`, ascending, at most `limit`; with `bound`, only
/// `from <= id <= to`.
fn eligible_sql(only: &DocFilter, bound: Option<(i64, i64)>, limit: usize) -> String {
    // `?1` and `?2` are pinned to NULL: the shared filter SQL binds its values from `?3`.
    let mut sql = String::from("SELECT id FROM documents WHERE ?1 IS NULL AND ?2 IS NULL");
    for condition in &only.conditions {
        sql.push_str(" AND ");
        sql.push_str(condition);
    }
    // No id bound on the first probe: an id range would steer SQLite to walk the documents
    // table by rowid instead of the filter's own index (O(documents) on every filtered
    // search). A page (only for a filter broader than the cap) keeps the range: it walks that
    // range once, as the vector scan of the range does anyway.
    if let Some((from, to)) = bound {
        sql.push_str(&format!(" AND id BETWEEN {from} AND {to}"));
    }
    let limit = i64::try_from(limit).unwrap_or(i64::MAX);
    sql.push_str(&format!(" ORDER BY id LIMIT {limit}"));
    sql
}

/// Up to `limit` ids of the documents that pass `only` (within `bound`, if given), ascending.
fn eligible_ids(
    conn: &rusqlite::Connection,
    only: &DocFilter,
    bound: Option<(i64, i64)>,
    limit: usize,
) -> Result<Vec<i64>, StoreError> {
    let head = [rusqlite::types::Value::Null, rusqlite::types::Value::Null];
    let mut stmt = conn.prepare(&eligible_sql(only, bound, limit))?;
    let ids = stmt
        .query_map(
            rusqlite::params_from_iter(head.iter().chain(&only.args)),
            |row| row.get::<_, i64>(0),
        )?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids)
}

/// Which documents a scan may rank, resolved once per search and shared by the scan threads,
/// so a filter costs one query, not one per thread or per row.
enum Eligible {
    /// No filter.
    All,
    /// The ids that pass the filter, ascending (at most the cap).
    Ids(Vec<i64>),
    /// More pass than the cap: each range resolves them in pages of at most the cap.
    Paged(usize),
}

impl Eligible {
    fn resolve(
        conn: &rusqlite::Connection,
        only: &DocFilter,
        cap: usize,
    ) -> Result<Self, StoreError> {
        if only.conditions.is_empty() {
            return Ok(Self::All);
        }
        let cap = cap.max(1);
        let ids = eligible_ids(conn, only, None, cap.saturating_add(1))?;
        Ok(if ids.len() > cap {
            Self::Paged(cap)
        } else {
            Self::Ids(ids)
        })
    }
}

/// [`scan_range`] over the documents `eligible` allows. Paged: the range is walked one page of
/// eligible ids at a time and the pages' top `k` merged, which equals one scan with every id.
fn scan_eligible(
    conn: &rusqlite::Connection,
    model: &str,
    unit: &[f32],
    k: usize,
    skip_doc: Option<i64>,
    (lo, hi): (i64, i64),
    (only, eligible): (&DocFilter, &Eligible),
) -> Result<BinaryHeap<Reverse<Scored>>, StoreError> {
    let cap = match eligible {
        Eligible::All => return scan_range(conn, model, unit, k, skip_doc, (lo, hi), None),
        Eligible::Ids(ids) => {
            return scan_range(conn, model, unit, k, skip_doc, (lo, hi), Some(ids));
        }
        Eligible::Paged(cap) => *cap,
    };
    let mut heap = heap_for(k);
    let mut from = lo;
    loop {
        let page = eligible_ids(conn, only, Some((from, hi)), cap)?;
        let (Some(&first), Some(&last)) = (page.first(), page.last()) else {
            break;
        };
        let part = scan_range(conn, model, unit, k, skip_doc, (first, last), Some(&page))?;
        for entry in part {
            offer(&mut heap, k, entry.0);
        }
        if page.len() < cap || last >= hi {
            break;
        }
        from = last + 1;
    }
    Ok(heap)
}

/// Stream `doc_vectors` rows with `lo <= doc_id <= hi` for `model` into a top-`k` heap. With
/// `eligible` (sorted ids), only those documents are read, by primary key: documents the filter
/// removed never take a top-`k` slot and their vectors are never read.
fn scan_range(
    conn: &rusqlite::Connection,
    model: &str,
    unit: &[f32],
    k: usize,
    skip_doc: Option<i64>,
    (lo, hi): (i64, i64),
    eligible: Option<&[i64]>,
) -> Result<BinaryHeap<Reverse<Scored>>, StoreError> {
    // Only vectors of this generation rank.
    let by_range = "SELECT doc_id, vecs FROM doc_vectors
         WHERE model = ?1 AND dims = ?2 AND model_version = ?3 AND chunker_version = ?4
           AND doc_id BETWEEN ?5 AND ?6";
    let by_id = "SELECT doc_id, vecs FROM doc_vectors
         WHERE model = ?1 AND dims = ?2 AND model_version = ?3 AND chunker_version = ?4
           AND doc_id = ?5";
    // A selective filter reads its few documents by key; a broad one streams the range and
    // tests membership (a key lookup per row would cost more than the scan it replaces).
    let ids = eligible.map(|ids| {
        let from = ids.partition_point(|id| *id < lo);
        &ids[from..ids.partition_point(|id| *id <= hi)]
    });
    let span = hi.saturating_sub(lo).saturating_add(1);
    let by_key = ids.filter(|ids| (ids.len() as i64).saturating_mul(16) < span);
    let mut stmt = conn.prepare(if by_key.is_some() { by_id } else { by_range })?;
    let version = model_version(model);
    let mut heap = heap_for(k);
    let mut score_row = |row: &rusqlite::Row<'_>| -> Result<(), StoreError> {
        let doc_id: i64 = row.get(0)?;
        if skip_doc == Some(doc_id) {
            return Ok(());
        }
        if let Some((_, score)) = row
            .get_ref(1)?
            .as_blob()
            .ok()
            .and_then(|b| best_of(b, unit))
        {
            offer(&mut heap, k, Scored(score, doc_id));
        }
        Ok(())
    };
    if let Some(ids) = by_key {
        for id in ids {
            let mut rows = stmt.query(params![model, DIMS as i64, version, CHUNKER_VERSION, id])?;
            if let Some(row) = rows.next()? {
                score_row(row)?;
            }
        }
    } else {
        let mut rows = stmt.query(params![
            model,
            DIMS as i64,
            version,
            CHUNKER_VERSION,
            lo,
            hi
        ])?;
        while let Some(row) = rows.next()? {
            if let Some(ids) = ids
                && ids.binary_search(&row.get::<_, i64>(0)?).is_err()
            {
                continue;
            }
            score_row(row)?;
        }
    }
    Ok(heap)
}

/// The top `k` of [`Store::vector_search`] over `conn`; `path` is the database file the reader
/// threads reopen (`None`: the single-thread scan only).
fn scan_top(
    conn: &rusqlite::Connection,
    path: Option<std::path::PathBuf>,
    model: &str,
    query: &[f32],
    k: usize,
    (skip_doc, only): (Option<i64>, &DocFilter),
    config: &ScanConfig,
) -> Result<Vec<(i64, f32)>, StoreError> {
    let Some(unit) = unit_query(query).filter(|_| k > 0) else {
        return Ok(Vec::new());
    };
    let bounds: Option<(i64, i64)> = conn
        .query_row(
            "SELECT min(doc_id), max(doc_id) FROM doc_vectors",
            [],
            |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, Option<i64>>(1)?)),
        )
        .map(|(lo, hi)| lo.zip(hi))?;
    let Some((lo, hi)) = bounds else {
        return Ok(Vec::new());
    };
    let eligible = Eligible::resolve(conn, only, config.max_eligible)?;
    let eligible = &eligible;
    // The id span bounds the row count from above; sparse ids only unbalance the chunks.
    let span = hi.saturating_sub(lo).saturating_add(1);
    let k = k.min(usize::try_from(span).unwrap_or(usize::MAX));
    let threads = config.threads;
    let path = config.reader_path.clone().or(path);
    if let (Some(path), true) = (path, threads > 1 && span >= config.min_rows) {
        let chunk = span / threads as i64 + 1;
        let parts = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..threads as i64)
                .map(|i| {
                    let a = lo.saturating_add(i.saturating_mul(chunk));
                    let b = lo.saturating_add((i + 1).saturating_mul(chunk) - 1);
                    let (path, unit) = (&path, &unit);
                    scope.spawn(move || {
                        let conn = open_reader(path)?;
                        let range = (a, b.min(hi));
                        scan_eligible(&conn, model, unit, k, skip_doc, range, (only, eligible))
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|h| {
                    h.join().unwrap_or_else(|_| {
                        Err(StoreError::Invalid("vector scan thread panicked".into()))
                    })
                })
                .collect::<Result<Vec<_>, _>>()
        });
        // Any reader failure (open, busy, panic) falls through to the single-thread scan.
        if let Ok(parts) = parts {
            let mut merged = heap_for(k);
            for entry in parts.into_iter().flatten() {
                offer(&mut merged, k, entry.0);
            }
            return Ok(sorted(merged));
        }
    }
    Ok(sorted(scan_eligible(
        conn,
        model,
        &unit,
        k,
        skip_doc,
        (lo, hi),
        (only, eligible),
    )?))
}

fn default_scan() -> ScanConfig {
    ScanConfig {
        threads: std::thread::available_parallelism().map_or(1, |n| n.get().min(MAX_SCAN_THREADS)),
        min_rows: PARALLEL_MIN_ROWS,
        reader_path: None,
        max_eligible: MAX_ELIGIBLE_IDS,
    }
}

fn open_reader(path: &std::path::Path) -> Result<rusqlite::Connection, rusqlite::Error> {
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(conn)
}

impl Store {
    /// Store (replace) a document's packed vectors, if the document still exists with
    /// `content_hash`: one statement, so a document deleted or edited since its text was read (its
    /// id may even belong to another page by now) gets nothing. Returns whether a row was
    /// written. Refuses a blob that is not whole records or holds more than
    /// `MAX_PASSAGES_PER_DOC`; the dimension is fixed at `DIMS` by the record size.
    /// Bump the `model` name whenever the codec or its scaling changes: scans match on it, so old
    /// vectors are then re-embedded through [`Store::embed_backlog`].
    pub fn put_doc_vectors(
        &mut self,
        doc_id: i64,
        model: &str,
        content_hash: &str,
        packed: &[u8],
    ) -> Result<bool, StoreError> {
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
        let written = self.conn().execute(
            "INSERT INTO doc_vectors (doc_id, model, content_hash, dims, count, vecs,
                                      model_version, chunker_version)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8
             WHERE EXISTS (SELECT 1 FROM documents WHERE id = ?1 AND content_hash = ?3)
             ON CONFLICT (doc_id) DO UPDATE SET model = excluded.model,
               content_hash = excluded.content_hash, dims = excluded.dims,
               count = excluded.count, vecs = excluded.vecs,
               model_version = excluded.model_version,
               chunker_version = excluded.chunker_version",
            params![
                doc_id,
                model,
                content_hash,
                DIMS as i64,
                count as i64,
                packed,
                model_version(model),
                CHUNKER_VERSION
            ],
        )?;
        Ok(written > 0)
    }

    /// The stored content hash of a document (tests: vectors need the real one).
    #[cfg(test)]
    pub(crate) fn test_hash(&self, doc_id: i64) -> String {
        self.conn()
            .query_row(
                "SELECT content_hash FROM documents WHERE id = ?1",
                [doc_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// A document's packed vectors for `model`, only while they belong to its current content.
    pub fn fresh_doc_vectors(
        &self,
        doc_id: i64,
        model: &str,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self
            .conn()
            .query_row(
                "SELECT v.vecs FROM doc_vectors v JOIN documents d ON d.id = v.doc_id
                 WHERE v.doc_id = ?1 AND v.model = ?2 AND v.dims = ?3
                   AND v.model_version = ?4 AND v.chunker_version = ?5
                   AND v.content_hash = d.content_hash",
                params![
                    doc_id,
                    model,
                    DIMS as i64,
                    model_version(model),
                    CHUNKER_VERSION
                ],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// How `doc_id`'s vectors stand for `model`; `None` when the document does not exist.
    pub fn vector_state(
        &self,
        doc_id: i64,
        model: &str,
    ) -> Result<Option<VectorState>, StoreError> {
        let row: Option<(String, i64, String, i64, String)> = self
            .conn()
            .query_row(
                "SELECT d.content_hash, d.id, coalesce(v.model, ''), coalesce(v.dims, 0),
                        coalesce(v.content_hash || '|' || v.model_version || '|' || v.chunker_version, '')
                 FROM documents d LEFT JOIN doc_vectors v ON v.doc_id = d.id WHERE d.id = ?1",
                [doc_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        Ok(row.map(|(hash, _, have_model, dims, generation)| {
            if generation.is_empty() {
                VectorState::Missing
            } else if have_model == model
                && dims == DIMS as i64
                && generation == format!("{hash}|{}|{CHUNKER_VERSION}", model_version(model))
            {
                VectorState::Ready
            } else {
                VectorState::Stale
            }
        }))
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
             WHERE v.doc_id IS NULL OR v.model != ?1 OR v.dims != ?3
                OR v.content_hash != d.content_hash
                OR v.model_version != ?4 OR v.chunker_version != ?5
             ORDER BY d.last_accessed DESC, d.id DESC LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(
                params![
                    model,
                    i64::try_from(limit).unwrap_or(i64::MAX),
                    DIMS as i64,
                    model_version(model),
                    CHUNKER_VERSION
                ],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?, row.get(2)?)),
            )?
            .collect::<Result<Vec<_>, _>>()?;
        rows.into_iter()
            .map(|(id, url, hash)| Ok((id, Url::parse(&url)?, hash)))
            .collect()
    }

    /// How many documents [`Store::embed_backlog`] would list without a limit.
    pub fn embed_backlog_count(&self, model: &str) -> Result<u64, StoreError> {
        let n: i64 = self.conn().query_row(
            "SELECT count(*) FROM documents d
             LEFT JOIN doc_vectors v ON v.doc_id = d.id
             WHERE v.doc_id IS NULL OR v.model != ?1 OR v.dims != ?2
                OR v.content_hash != d.content_hash
                OR v.model_version != ?3 OR v.chunker_version != ?4",
            params![model, DIMS as i64, model_version(model), CHUNKER_VERSION],
            |row| row.get(0),
        )?;
        Ok(n.unsigned_abs())
    }

    /// Of `failed` (`(doc_id, content_hash)` when its embedding failed), the ids that no longer
    /// stand that way: the document is gone, its text changed, or its vectors for `model` are
    /// ready.
    pub fn failures_resolved(
        &self,
        model: &str,
        failed: &[(i64, String)],
    ) -> Result<Vec<i64>, StoreError> {
        let mut stmt = self
            .conn()
            .prepare_cached("SELECT content_hash FROM documents WHERE id = ?1")?;
        let mut gone = Vec::new();
        for (id, hash) in failed {
            let now: Option<String> = stmt.query_row([id], |r| r.get(0)).optional()?;
            if now.as_ref() != Some(hash)
                || self.vector_state(*id, model)? == Some(VectorState::Ready)
            {
                gone.push(*id);
            }
        }
        Ok(gone)
    }

    /// Top `k` documents by best-passage cosine, best first; ties go to the lower doc id. Streams
    /// rows and keeps a size-`k` min-heap, so memory stays O(k) however many vectors are stored.
    /// A large table on a file-backed store is scanned by up to four threads, each with its own
    /// read-only connection over a contiguous range of doc ids; the result is the same as the
    /// single-thread scan, which is also the fallback if a reader thread cannot open or run.
    /// Only vectors of the current generation (model revision, chunker version, `DIMS`) rank. A
    /// content update deletes its vectors in the same transaction, and `local::hits_for_docs`
    /// re-checks the content hash when it serves a match.
    ///
    /// Blocking and CPU-heavy (tens to hundreds of milliseconds at 300,000 vectors): async callers
    /// must run it under `spawn_blocking`.
    pub fn vector_search(
        &self,
        model: &str,
        query: &[f32],
        k: usize,
        skip_doc: Option<i64>,
    ) -> Result<Vec<(i64, f32)>, StoreError> {
        self.vector_search_with(model, query, k, skip_doc, &default_scan())
    }

    fn vector_search_with(
        &self,
        model: &str,
        query: &[f32],
        k: usize,
        skip_doc: Option<i64>,
        config: &ScanConfig,
    ) -> Result<Vec<(i64, f32)>, StoreError> {
        scan_top(
            self.conn(),
            self.db_path(),
            model,
            query,
            k,
            (skip_doc, &DocFilter::default()),
            config,
        )
    }

    /// The database file, `None` for an in-memory store.
    pub fn db_path(&self) -> Option<std::path::PathBuf> {
        self.conn()
            .path()
            .filter(|p| !p.is_empty())
            .map(std::path::PathBuf::from)
    }

    /// [`Store::vector_search`] over the database file at `path` through its own read-only
    /// connections, so a caller that shares one [`Store`] behind a lock can scan without holding
    /// it. Blocking, like [`Store::vector_search`].
    pub fn vector_search_at(
        path: &std::path::Path,
        model: &str,
        query: &[f32],
        k: usize,
        skip_doc: Option<i64>,
    ) -> Result<Vec<(i64, f32)>, StoreError> {
        let conn = open_reader(path)?;
        scan_top(
            &conn,
            Some(path.to_path_buf()),
            model,
            query,
            k,
            (skip_doc, &DocFilter::default()),
            &default_scan(),
        )
    }

    /// [`Store::vector_search_at`] over the documents that pass `only`: the filter is applied
    /// before ranking, so the result is the top `k` of the eligible documents, not the eligible
    /// part of the top `k`.
    pub fn vector_search_filtered_at(
        path: &std::path::Path,
        model: &str,
        query: &[f32],
        k: usize,
        only: &DocFilter,
    ) -> Result<Vec<(i64, f32)>, StoreError> {
        let conn = open_reader(path)?;
        scan_top(
            &conn,
            Some(path.to_path_buf()),
            model,
            query,
            k,
            (None, only),
            &default_scan(),
        )
    }

    /// [`Store::vector_search_filtered_at`] over this store's own connection (in-memory stores).
    pub fn vector_search_filtered(
        &self,
        model: &str,
        query: &[f32],
        k: usize,
        only: &DocFilter,
    ) -> Result<Vec<(i64, f32)>, StoreError> {
        self.vector_search_in(model, query, k, None, only)
    }

    /// [`Store::vector_search_filtered`] that also leaves out `skip_doc` (the page a similar
    /// search starts from).
    pub fn vector_search_in(
        &self,
        model: &str,
        query: &[f32],
        k: usize,
        skip_doc: Option<i64>,
        only: &DocFilter,
    ) -> Result<Vec<(i64, f32)>, StoreError> {
        scan_top(
            self.conn(),
            self.db_path(),
            model,
            query,
            k,
            (skip_doc, only),
            &default_scan(),
        )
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

    /// Deletes the vectors stored for `model` (other models' stay); returns how many documents
    /// had them. Those documents go back into the embedding backlog.
    pub fn clear_vectors(&self, model: &str) -> Result<u64, StoreError> {
        let n = self
            .conn()
            .execute("DELETE FROM doc_vectors WHERE model = ?1", [model])?;
        Ok(n as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::chunk::chunk;
    use crate::store::{ClearScope, DocSource, NewDocument};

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

    fn cfg(threads: usize) -> ScanConfig {
        ScanConfig {
            threads,
            min_rows: 0,
            reader_path: None,
            max_eligible: MAX_ELIGIBLE_IDS,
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
        assert!(
            s.put_doc_vectors(id, "m", &s.test_hash(id), &v[..v.len() - 1])
                .is_err()
        );
        let many = pack(&vec![vec![1.0; DIMS]; MAX_PASSAGES_PER_DOC + 1]);
        assert!(s.put_doc_vectors(id, "m", &s.test_hash(id), &many).is_err());
        let max = pack(&vec![vec![1.0; DIMS]; MAX_PASSAGES_PER_DOC]);
        s.put_doc_vectors(id, "m", &s.test_hash(id), &max).unwrap();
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
        assert_eq!(s.embed_backlog_count("m").unwrap(), 0);
        assert_eq!(s.embed_backlog_count("other").unwrap(), 1);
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
            s.put_doc_vectors(id, "m", &s.test_hash(id), &pack(std::slice::from_ref(v)))
                .unwrap();
            ids.push(id);
        }
        let other = s
            .upsert(&doc("https://a.test/x", "other model doc"))
            .unwrap();
        s.put_doc_vectors(other, "n", &s.test_hash(other), &pack(&[vs[2].clone()]))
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

    #[test]
    fn parallel_scan_matches_single_thread() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::open(&dir.path().join("store.db")).unwrap();
        let mut rng = Lcg(11);
        let shared = rng.unit();
        for i in 0..400 {
            let id = s
                .upsert(&doc(&format!("https://a.test/{i}"), &format!("d {i}")))
                .unwrap();
            // Every 7th document repeats one vector so equal scores must tie-break by id.
            let vs: Vec<Vec<f32>> = if i % 7 == 0 {
                vec![shared.clone()]
            } else {
                vec![rng.unit(), rng.unit()]
            };
            s.put_doc_vectors(id, "m", &s.test_hash(id), &pack(&vs))
                .unwrap();
        }
        let q = rng.unit();
        for (k, skip) in [(1, None), (10, None), (50, Some(3)), (1000, None)] {
            let one = s.vector_search_with("m", &q, k, skip, &cfg(1)).unwrap();
            for threads in [2, 4, 7] {
                let many = s
                    .vector_search_with("m", &q, k, skip, &cfg(threads))
                    .unwrap();
                assert_eq!(one, many, "k {k} threads {threads}");
            }
            assert_eq!(one, s.vector_search("m", &q, k, skip).unwrap());
        }
        let tied = s
            .vector_search_with("m", &shared, 9, None, &cfg(4))
            .unwrap();
        let ids: Vec<i64> = tied.iter().map(|t| t.0).collect();
        assert!(
            ids.windows(2).all(|w| w[0] < w[1]),
            "ties by doc id: {ids:?}"
        );
        // An in-memory store has no file to reopen: same answer on the single-thread path.
        let mut mem = store();
        let id = mem.upsert(&doc("https://m.test/", "m")).unwrap();
        mem.put_doc_vectors(
            id,
            "m",
            &mem.test_hash(id),
            &pack(std::slice::from_ref(&shared)),
        )
        .unwrap();
        assert_eq!(
            mem.vector_search_with("m", &shared, 5, None, &cfg(4))
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn vector_search_at_scans_the_file_without_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let mut s = Store::open(&path).unwrap();
        assert_eq!(s.db_path().unwrap().file_name(), path.file_name());
        assert_eq!(store().db_path(), None);
        let mut rng = Lcg(5);
        let vs: Vec<Vec<f32>> = (0..30).map(|_| rng.unit()).collect();
        for (i, v) in vs.iter().enumerate() {
            let id = s
                .upsert(&doc(&format!("https://a.test/{i}"), &format!("d {i}")))
                .unwrap();
            s.put_doc_vectors(id, "m", &s.test_hash(id), &pack(std::slice::from_ref(v)))
                .unwrap();
        }
        for (k, skip) in [(1, None), (5, None), (5, Some(3)), (100, None)] {
            let at = Store::vector_search_at(&path, "m", &vs[7], k, skip).unwrap();
            assert_eq!(at, s.vector_search("m", &vs[7], k, skip).unwrap());
        }
        assert!(
            Store::vector_search_at(&dir.path().join("none.db"), "m", &vs[0], 3, None).is_err()
        );
    }

    #[test]
    fn huge_k_does_not_allocate_or_panic() {
        let mut s = store();
        let id = s.upsert(&doc("https://a.test/", "alpha")).unwrap();
        s.put_doc_vectors(id, "m", &s.test_hash(id), &pack(&[vec![1.0; DIMS]]))
            .unwrap();
        let top = s
            .vector_search("m", &vec![1.0; DIMS], usize::MAX, None)
            .unwrap();
        assert_eq!(top.len(), 1);
        assert!(s.embed_backlog("m", usize::MAX).unwrap().is_empty());
    }

    #[test]
    fn put_writes_only_for_the_document_it_was_computed_from() {
        let mut s = store();
        let v = pack(&[vec![1.0; DIMS]]);
        let id = s.upsert(&doc("https://a.test/", "alpha text")).unwrap();
        let old = s.test_hash(id);
        // Right document, right hash.
        assert!(s.put_doc_vectors(id, "m", &old, &v).unwrap());
        // Edited since: the update dropped the row, and the old hash writes nothing.
        s.upsert(&doc("https://a.test/", "completely different"))
            .unwrap();
        assert_eq!(s.vector_stats("m").unwrap().0, 0);
        assert!(!s.put_doc_vectors(id, "n", &old, &v).unwrap());
        assert_eq!(s.vector_stats("n").unwrap().0, 0);
        assert!(s.put_doc_vectors(id, "m", &s.test_hash(id), &v).unwrap());
        // Deleted: nothing to attach to (and no foreign-key error).
        let gone = s.upsert(&doc("https://b.test/", "beta text")).unwrap();
        let gone_hash = s.test_hash(gone);
        s.delete_documents(&ClearScope::Domain("b.test".into()))
            .unwrap();
        assert!(!s.put_doc_vectors(gone, "m", &gone_hash, &v).unwrap());
        // The freed id now belongs to another page: the old text's vectors do not follow it.
        let reused = s.upsert(&doc("https://c.test/", "gamma text")).unwrap();
        assert_eq!(reused, gone);
        assert!(!s.put_doc_vectors(reused, "m", &gone_hash, &v).unwrap());
        assert_eq!(s.vector_stats("m").unwrap().0, 1);
    }

    /// Above the eligible-id cap the filter is resolved in pages of at most `cap` ids, so memory
    /// stays bounded; the result is the same as with every id in hand, at, below and above the
    /// cap, single-threaded and over reader threads, with and without a skipped document.
    #[test]
    fn a_capped_eligible_set_gives_the_same_result() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        let mut s = Store::open(&path).unwrap();
        let mut rng = Lcg(11);
        let mut eligible = Vec::new();
        for i in 0..60 {
            let host = if i % 3 == 0 {
                "docs.example"
            } else {
                "other.example"
            };
            let id = s
                .upsert(&doc(&format!("https://{host}/p{i}"), &format!("page {i}")))
                .unwrap();
            s.put_doc_vectors(id, "m", &s.test_hash(id), &pack(&[rng.unit()]))
                .unwrap();
            if host == "docs.example" {
                eligible.push(id);
            }
        }
        assert_eq!(eligible.len(), 20);
        let only = crate::local::LocalFilter {
            include_domains: vec!["docs.example".into()],
            ..Default::default()
        }
        .scan_filter();
        // The cap is applied: 20 eligible ids are held up to a cap of 20 and paged below it.
        for cap in [1, 2, 6, 19, 20, 21, 100] {
            match Eligible::resolve(s.conn(), &only, cap).unwrap() {
                Eligible::Ids(ids) => assert!(cap >= 20 && ids == eligible, "cap {cap}"),
                Eligible::Paged(page) => assert!(cap < 20 && page == cap, "cap {cap}"),
                Eligible::All => panic!("cap {cap}: a filter is not All"),
            }
        }
        let q = rng.unit();
        let run = |threads: usize, cap: usize, skip: Option<i64>| {
            let config = ScanConfig {
                reader_path: Some(path.clone()),
                max_eligible: cap,
                ..cfg(threads)
            };
            scan_top(s.conn(), None, "m", &q, 7, (skip, &only), &config).unwrap()
        };
        for skip in [None, Some(eligible[4])] {
            let want = run(1, MAX_ELIGIBLE_IDS, skip);
            assert_eq!(want.len(), 7);
            assert!(
                want.iter()
                    .all(|(id, _)| eligible.contains(id) && Some(*id) != skip)
            );
            for threads in [1, 3] {
                for cap in [1, 2, 6, 19, 20, 21, 100] {
                    assert_eq!(run(threads, cap, skip), want, "threads {threads} cap {cap}");
                }
            }
        }
        // Too many eligible ids for the cap is not an error for a filter nothing passes either.
        let none = crate::local::LocalFilter {
            include_domains: vec!["nowhere.example".into()],
            ..Default::default()
        }
        .scan_filter();
        let config = ScanConfig {
            max_eligible: 1,
            ..cfg(1)
        };
        assert!(
            scan_top(s.conn(), None, "m", &q, 7, (None, &none), &config)
                .unwrap()
                .is_empty()
        );
    }

    /// SQLite's plan for the first eligible-id probe (every filtered search runs it): a
    /// selective indexed filter (a published-date range) reads its matches through
    /// `documents_published`, not by walking every document by rowid.
    #[test]
    fn the_eligible_id_query_keeps_the_filter_index() {
        let s = store();
        let only = crate::local::LocalFilter {
            published_from: Some(1),
            published_to: Some(2),
            ..Default::default()
        }
        .scan_filter();
        let plan = |bound: Option<(i64, i64)>| {
            let sql = format!("EXPLAIN QUERY PLAN {}", eligible_sql(&only, bound, 11));
            let head = [rusqlite::types::Value::Null, rusqlite::types::Value::Null];
            let mut stmt = s.conn().prepare(&sql).unwrap();
            stmt.query_map(
                rusqlite::params_from_iter(head.iter().chain(&only.args)),
                |row| row.get::<_, String>(3),
            )
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
            .join("; ")
        };
        let plan = plan(None);
        assert!(plan.contains("documents_published"), "{plan}");
        assert!(!plan.contains("INTEGER PRIMARY KEY"), "{plan}");
    }

    #[test]
    fn failing_reader_threads_fall_back_to_single_thread() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::open(&dir.path().join("store.db")).unwrap();
        let mut rng = Lcg(5);
        for i in 0..50 {
            let id = s
                .upsert(&doc(&format!("https://a.test/{i}"), &format!("d {i}")))
                .unwrap();
            s.put_doc_vectors(id, "m", &s.test_hash(id), &pack(&[rng.unit()]))
                .unwrap();
        }
        let q = rng.unit();
        let want = s.vector_search_with("m", &q, 10, None, &cfg(1)).unwrap();
        let broken = ScanConfig {
            reader_path: Some(dir.path().join("missing").join("nope.db")),
            ..cfg(4)
        };
        assert_eq!(
            s.vector_search_with("m", &q, 10, None, &broken).unwrap(),
            want
        );
    }

    #[test]
    fn other_dims_are_ignored_by_scan_and_backlog() {
        let mut s = store();
        let id = s.upsert(&doc("https://a.test/", "alpha")).unwrap();
        let hash = s.embed_backlog("m", 1).unwrap()[0].2.clone();
        s.put_doc_vectors(id, "m", &hash, &pack(&[vec![1.0; DIMS]]))
            .unwrap();
        s.conn()
            .execute("UPDATE doc_vectors SET dims = 256", [])
            .unwrap();
        assert!(
            s.vector_search("m", &vec![1.0; DIMS], 5, None)
                .unwrap()
                .is_empty()
        );
        assert_eq!(s.embed_backlog("m", 5).unwrap().len(), 1);
    }

    #[test]
    fn empty_blob_doc_leaves_the_backlog() {
        let mut s = store();
        let id = s.upsert(&doc("https://a.test/", "alpha")).unwrap();
        let hash = s.embed_backlog("m", 1).unwrap()[0].2.clone();
        s.put_doc_vectors(id, "m", &hash, &[]).unwrap();
        assert!(s.embed_backlog("m", 5).unwrap().is_empty());
        assert!(
            s.vector_search("m", &vec![1.0; DIMS], 5, None)
                .unwrap()
                .is_empty()
        );
        assert_eq!(s.vector_stats("m").unwrap(), (1, 0));
    }

    #[test]
    fn mean_is_unit_length_and_decodes_packed_blobs() {
        let mut rng = Lcg(7);
        let (a, b) = (rng.unit(), rng.unit());
        let mean = mean_unit([a.clone(), b.clone()]).unwrap();
        let norm = mean.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-4, "{norm}");
        // The packed mean is the same direction (int8 rounding only).
        let packed = mean_unit_packed(&pack(&[a.clone(), b])).unwrap();
        let dot: f32 = mean.iter().zip(&packed).map(|(x, y)| x * y).sum();
        assert!(dot > 0.999, "{dot}");
        // Opposite vectors cancel; unusable ones are skipped; nothing usable is None.
        let opposite: Vec<f32> = a.iter().map(|x| -x).collect();
        assert!(mean_unit([a.clone(), opposite]).is_none());
        assert_eq!(mean_unit([vec![1.0; 3], a.clone()]).unwrap().len(), DIMS);
        assert!(mean_unit([vec![0.0; DIMS]]).is_none());
        assert!(mean_unit_packed(&[]).is_none());
        assert!(mean_unit_packed(&[0; 5]).is_none());
    }

    #[test]
    fn non_finite_and_zero_vectors_are_safe() {
        let (scale, q) = quantize(&[f32::INFINITY, 1.0, -1.0]);
        assert_eq!((scale, q), (0.0, vec![0, 0, 0]));
        let (scale, q) = quantize(&[f32::NAN, 1.0, -1.0]);
        assert!(scale.is_finite());
        assert_eq!(q[0], 0);
        let mut bad = vec![0.5; DIMS];
        bad[3] = f32::NAN;
        bad[4] = f32::NEG_INFINITY;
        assert_eq!(pack(&[bad]).len(), BYTES_PER_VECTOR);

        let mut s = store();
        let id = s.upsert(&doc("https://a.test/", "alpha")).unwrap();
        let zero = pack(&[vec![0.0; DIMS]]);
        s.put_doc_vectors(id, "m", &s.test_hash(id), &zero).unwrap();
        assert_eq!(score_packed(&zero, &vec![1.0; DIMS]), Some((0, 0.0)));
        let top = s.vector_search("m", &vec![1.0; DIMS], 5, None).unwrap();
        assert_eq!(top, vec![(id, 0.0)]);
    }

    fn vector_rows(s: &Store) -> i64 {
        s.conn()
            .query_row("SELECT count(*) FROM doc_vectors", [], |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn a_content_update_drops_the_vectors_in_the_same_transaction() {
        let mut s = store();
        let id = s
            .upsert(&doc("https://a.test/", "api v1 returns xml"))
            .unwrap();
        s.put_doc_vectors(id, "m", &s.test_hash(id), &pack(&[Lcg(1).unit()]))
            .unwrap();
        assert_eq!(s.vector_state(id, "m").unwrap(), Some(VectorState::Ready));
        // Same text again: nothing changed, the vectors stay.
        s.upsert(&doc("https://a.test/", "api v1 returns xml"))
            .unwrap();
        assert_eq!(vector_rows(&s), 1);
        s.upsert(&doc("https://a.test/", "api v2 returns json"))
            .unwrap();
        assert_eq!(vector_rows(&s), 0);
        assert_eq!(s.vector_state(id, "m").unwrap(), Some(VectorState::Missing));
        assert_eq!(s.embed_backlog("m", 10).unwrap().len(), 1);
        assert_eq!(s.vector_state(id + 99, "m").unwrap(), None);
    }

    #[test]
    fn vectors_of_another_generation_never_rank_and_are_pending() {
        let mut s = store();
        let id = s.upsert(&doc("https://a.test/", "alpha")).unwrap();
        let v = Lcg(2).unit();
        s.put_doc_vectors(id, "m", &s.test_hash(id), &pack(std::slice::from_ref(&v)))
            .unwrap();
        assert_eq!(s.vector_search("m", &v, 5, None).unwrap().len(), 1);
        let current = s
            .conn()
            .query_row(
                "SELECT model_version, chunker_version FROM doc_vectors",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .unwrap();
        assert_eq!(current, (model_version("m"), CHUNKER_VERSION));
        for sql in [
            "UPDATE doc_vectors SET chunker_version = 0",
            "UPDATE doc_vectors SET chunker_version = 1, model_version = 'old'",
        ] {
            s.conn().execute(sql, []).unwrap();
            assert!(
                s.vector_search("m", &v, 5, None).unwrap().is_empty(),
                "{sql}"
            );
            assert_eq!(s.vector_state(id, "m").unwrap(), Some(VectorState::Stale));
            assert_eq!(s.embed_backlog_count("m").unwrap(), 1, "{sql}");
            assert!(s.fresh_doc_vectors(id, "m").unwrap().is_none());
            // Storing again from the current text makes it current.
            s.put_doc_vectors(id, "m", &s.test_hash(id), &pack(std::slice::from_ref(&v)))
                .unwrap();
            assert_eq!(s.vector_state(id, "m").unwrap(), Some(VectorState::Ready));
        }
        // A row for other content (a race the write path already closes) is stale too; the scan
        // leaves that check to the serving step (`local::hits_for_docs`).
        s.conn()
            .execute("UPDATE doc_vectors SET content_hash = 'other'", [])
            .unwrap();
        assert_eq!(s.vector_state(id, "m").unwrap(), Some(VectorState::Stale));
        assert_eq!(s.embed_backlog_count("m").unwrap(), 1);
    }

    /// The filter is applied before ranking: 3 matching documents among 60 all come back for a
    /// small `k`, and the result equals a brute-force scan over the eligible documents only.
    #[test]
    fn a_filtered_scan_equals_brute_force_over_the_eligible_documents() {
        let mut s = store();
        let mut rng = Lcg(5);
        let mut all = Vec::new();
        for i in 0..60 {
            let host = if i % 20 == 3 {
                "docs.example"
            } else {
                "other.example"
            };
            let id = s
                .upsert(&doc(&format!("https://{host}/p{i}"), &format!("page {i}")))
                .unwrap();
            let v = rng.unit();
            s.put_doc_vectors(id, "m", &s.test_hash(id), &pack(std::slice::from_ref(&v)))
                .unwrap();
            all.push((id, host, v));
        }
        let q = rng.unit();
        let filter = crate::local::LocalFilter {
            include_domains: vec!["docs.example".into()],
            ..Default::default()
        };
        let only = filter.scan_filter();
        let mut brute: Vec<(i64, f32)> = all
            .iter()
            .filter(|(_, host, _)| *host == "docs.example")
            .map(|(id, _, v)| (*id, cos(&q, v)))
            .collect();
        brute.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
        assert_eq!(brute.len(), 3);
        let got = s.vector_search_filtered("m", &q, 5, &only).unwrap();
        assert_eq!(
            got.iter().map(|g| g.0).collect::<Vec<_>>(),
            brute.iter().map(|b| b.0).collect::<Vec<_>>()
        );
        for (g, b) in got.iter().zip(&brute) {
            assert!((g.1 - b.1).abs() < 0.02, "{g:?} {b:?}");
        }
        // Post-filtering the unfiltered top 5 would find at most a few of the three.
        let unfiltered = s.vector_search("m", &q, 5, None).unwrap();
        let post = unfiltered
            .iter()
            .filter(|(id, _)| all.iter().any(|(i, h, _)| i == id && *h == "docs.example"))
            .count();
        assert!(
            post < 3,
            "the corpus must make post-filtering lossy: {post}"
        );
        // A filter nothing passes gives nothing; the empty filter is the plain scan.
        let none = crate::local::LocalFilter {
            include_domains: vec!["nowhere.example".into()],
            ..Default::default()
        };
        assert!(
            s.vector_search_filtered("m", &q, 5, &none.scan_filter())
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            s.vector_search_filtered("m", &q, 5, &DocFilter::default())
                .unwrap(),
            unfiltered
        );
    }

    /// `find_similar` filters before ranking too: the page itself is skipped, and eligible pages
    /// outside the unfiltered top `k` still come back.
    #[test]
    fn a_filtered_scan_can_skip_one_document() {
        let mut s = store();
        let mut rng = Lcg(9);
        let mut ids = Vec::new();
        for i in 0..30 {
            let host = if i < 3 {
                "docs.example"
            } else {
                "other.example"
            };
            let id = s
                .upsert(&doc(&format!("https://{host}/p{i}"), &format!("page {i}")))
                .unwrap();
            s.put_doc_vectors(id, "m", &s.test_hash(id), &pack(&[rng.unit()]))
                .unwrap();
            ids.push(id);
        }
        let filter = crate::local::LocalFilter {
            include_domains: vec!["docs.example".into()],
            ..Default::default()
        };
        let q = rng.unit();
        let got = s
            .vector_search_in("m", &q, 2, Some(ids[0]), &filter.scan_filter())
            .unwrap();
        let mut got: Vec<i64> = got.into_iter().map(|g| g.0).collect();
        got.sort();
        assert_eq!(got, [ids[1], ids[2]]);
    }
}
