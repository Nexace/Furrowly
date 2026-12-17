//! The int8 x f32 cosine kernel behind the brute-force vector scan.
#![forbid(unsafe_code)]

const LANES: usize = 16;

/// Cosine between an int8 vector (two's-complement bytes) and a query that is already scaled to
/// unit length; 0 for an all-zero vector. Intended for equal lengths (the longer slice's extra
/// elements are ignored).
///
/// Fixed-size chunks with independent accumulators let the compiler vectorize this. The int8
/// values go through f32 once: squares stay exact for up to 1,000 dimensions
/// (127^2 * 1000 < 2^24).
pub fn cosine(q: &[u8], unit: &[f32]) -> f32 {
    let (qc, qt) = q.as_chunks::<LANES>();
    let (xc, xt) = unit.as_chunks::<LANES>();
    if !qt.is_empty() || !xt.is_empty() || qc.len() != xc.len() {
        return cosine_scalar(q, unit);
    }
    let mut dot = [0.0_f32; LANES];
    let mut sq = [0.0_f32; LANES];
    for (qc, xc) in qc.iter().zip(xc) {
        for i in 0..LANES {
            let v = f32::from(qc[i] as i8);
            dot[i] += v * xc[i];
            sq[i] += v * v;
        }
    }
    finish(dot.iter().sum(), sq.iter().sum())
}

/// Same result for lengths that are not a multiple of the lane count (never on the hot path).
fn cosine_scalar(q: &[u8], unit: &[f32]) -> f32 {
    let (mut dot, mut sq) = (0.0_f32, 0.0_f32);
    for (b, x) in q.iter().zip(unit) {
        let v = f32::from(*b as i8);
        dot += v * x;
        sq += v * v;
    }
    finish(dot, sq)
}

fn finish(dot: f32, norm: f32) -> f32 {
    if norm == 0.0 { 0.0 } else { dot / norm.sqrt() }
}

/// Index and cosine of the best record in `records`, each `header` bytes of metadata followed by
/// `unit.len()` int8 values. Keeps the whole scan loop in this crate. `None` for no records or a stride that does not divide the slice.
pub fn best_record(records: &[u8], header: usize, unit: &[f32]) -> Option<(usize, f32)> {
    if unit.iter().any(|x| !x.is_finite()) {
        return None;
    }
    let stride = header.checked_add(unit.len())?;
    if stride == 0 || records.is_empty() || !records.len().is_multiple_of(stride) {
        return None;
    }
    let mut best: Option<(usize, f32)> = None;
    for (i, rec) in records.chunks_exact(stride).enumerate() {
        let s = cosine(&rec[header..], unit);
        if s.is_finite() && best.is_none_or(|b| s > b.1) {
            best = Some((i, s));
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(q: &[u8], unit: &[f32]) -> f32 {
        let dot: f32 = q
            .iter()
            .zip(unit)
            .map(|(b, x)| f32::from(*b as i8) * x)
            .sum();
        let norm: f32 = q.iter().map(|b| f32::from(*b as i8).powi(2)).sum();
        if norm == 0.0 { 0.0 } else { dot / norm.sqrt() }
    }

    fn unit(len: usize) -> Vec<f32> {
        let v: Vec<f32> = (0..len).map(|i| ((i * 7 % 13) as f32) - 6.0).collect();
        let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        v.iter().map(|x| x / n).collect()
    }

    #[test]
    fn matches_scalar_reference() {
        for len in [0, 1, 15, 16, 17, 384] {
            let q: Vec<u8> = (0..len).map(|i| (i * 31 % 256) as u8).collect();
            let u = unit(len);
            let (got, want) = (cosine(&q, &u), reference(&q, &u));
            assert!((got - want).abs() < 1e-5, "len {len}: {got} vs {want}");
        }
    }

    #[test]
    fn best_record_picks_best_and_rejects_bad_stride() {
        let u = unit(32);
        let near: Vec<u8> = u
            .iter()
            .map(|x| ((x * 127.0 / 0.4).round() as i8) as u8)
            .collect();
        let far: Vec<u8> = near.iter().map(|b| (-(*b as i8)) as u8).collect();
        let mut blob = vec![9, 9];
        blob.extend(&far);
        blob.extend([9, 9]);
        blob.extend(&near);
        assert_eq!(best_record(&blob, 2, &u).map(|b| b.0), Some(1));
        assert!(best_record(&blob[1..], 2, &u).is_none());
        assert!(best_record(&[], 2, &u).is_none());
    }

    #[test]
    fn best_record_rejects_overflow_and_non_finite_query() {
        let u = unit(2);
        assert_eq!(best_record(&[0], usize::MAX, &u), None);
        let nan = [f32::NAN, 0.0];
        assert_eq!(best_record(&[1, 1, 0, 0], 0, &nan), None);
    }

    #[test]
    fn parallel_is_one_and_zero_vector_is_zero() {
        let u = unit(384);
        let q: Vec<u8> = u
            .iter()
            .map(|x| ((x * 127.0 / 0.4).round() as i8) as u8)
            .collect();
        assert!(cosine(&q, &u) > 0.99);
        assert_eq!(cosine(&[0; 384], &u), 0.0);
    }
}
