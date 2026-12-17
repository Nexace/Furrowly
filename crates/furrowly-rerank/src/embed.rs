//! ONNX sentence embedder (all-MiniLM-L6-v2): mean-pooled, L2-normalised token embeddings.

use std::path::Path;

use furrowly_core::rerank::proto::MAX_DOC_CHARS;
use ort::session::Session;
use ort::value::Tensor;
use tokenizers::{
    EncodeInput, PaddingParams, Tokenizer, TruncationDirection, TruncationParams,
    TruncationStrategy,
};

use crate::model::{SUB_BATCH, load_session};

/// Length of every vector all-MiniLM-L6-v2 produces.
pub const DIMS: usize = 384;
const OUTPUT: &str = "last_hidden_state";

pub struct Embedder {
    session: Session,
    tokenizer: Tokenizer,
    /// The token limit currently set on the tokenizer (0: none yet).
    max_len: usize,
}

impl Embedder {
    /// Loads the model in `dir`; fails if it is not a token-embedding model (a cross-encoder has
    /// no `last_hidden_state` output), so a wrong directory is caught at start-up.
    pub fn load(dir: &Path, threads: usize) -> Result<Embedder, String> {
        let (session, mut tokenizer) = load_session(dir, threads)?;
        if !session.outputs().iter().any(|o| o.name() == OUTPUT) {
            return Err(format!(
                "model has no `{OUTPUT}` output: not an embedding model"
            ));
        }
        tokenizer.with_padding(Some(PaddingParams::default())); // BatchLongest
        Ok(Embedder {
            session,
            tokenizer,
            max_len: 0,
        })
    }

    /// One unit vector per text, in order. Texts are cut to [`MAX_DOC_CHARS`] characters, then
    /// to `max_len` tokens.
    pub fn embed(&mut self, texts: &[String], max_len: usize) -> Result<Vec<Vec<f32>>, String> {
        self.set_max_len(max_len)?;
        let mut vectors = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(SUB_BATCH) {
            let cut = chunk
                .iter()
                .map(|t| t.chars().take(MAX_DOC_CHARS).collect::<String>());
            vectors.extend(self.run(cut.collect())?);
        }
        Ok(vectors)
    }

    /// Sets the token limit only when it changes; the worker uses one value for its lifetime.
    fn set_max_len(&mut self, max_len: usize) -> Result<(), String> {
        if self.max_len != max_len {
            let truncation = TruncationParams {
                max_length: max_len,
                strategy: TruncationStrategy::LongestFirst,
                stride: 0,
                direction: TruncationDirection::Right,
            };
            self.tokenizer
                .with_truncation(Some(truncation))
                .map_err(|e| format!("tokenizer: {e}"))?;
            self.max_len = max_len;
        }
        Ok(())
    }

    fn run(&mut self, texts: Vec<String>) -> Result<Vec<Vec<f32>>, String> {
        let tk = |e: tokenizers::Error| format!("tokenizer: {e}");
        let inputs: Vec<EncodeInput> = texts.into_iter().map(Into::into).collect();
        let encodings = self.tokenizer.encode_batch(inputs, true).map_err(tk)?;
        let (batch, len) = (encodings.len(), encodings.first().map_or(0, |e| e.len()));
        let mut ids = Vec::with_capacity(batch * len);
        let mut mask = Vec::with_capacity(batch * len);
        for e in &encodings {
            ids.extend(e.get_ids().iter().map(|&v| i64::from(v)));
            mask.extend(e.get_attention_mask().iter().map(|&v| i64::from(v)));
        }
        let tensor =
            |data: Vec<i64>| Tensor::from_array(([batch, len], data)).map_err(|e| e.to_string());
        let inputs = ort::inputs![
            "input_ids" => tensor(ids)?,
            "attention_mask" => tensor(mask.clone())?,
            // Single sentences only: every token is in segment 0.
            "token_type_ids" => tensor(vec![0; batch * len])?,
        ];
        let outputs = self
            .session
            .run(inputs)
            .map_err(|e| format!("inference: {e}"))?;
        let (shape, hidden) = outputs
            .get(OUTPUT)
            .ok_or_else(|| format!("model has no `{OUTPUT}` output"))?
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("inference output: {e}"))?;
        let dims = match shape[..] {
            [b, l, d] if b == batch as i64 && l == len as i64 && d == DIMS as i64 => DIMS,
            _ => return Err(format!("unexpected output shape {shape:?}")),
        };
        Ok(mean_pool(hidden, &mask, batch, len, dims))
    }
}

/// Mean of the token vectors where `mask` is 1, scaled to unit length.
/// `hidden` is `[batch, len, dims]` row-major; `mask` is `[batch, len]`.
fn mean_pool(hidden: &[f32], mask: &[i64], batch: usize, len: usize, dims: usize) -> Vec<Vec<f32>> {
    (0..batch)
        .map(|b| {
            let mut sum = vec![0f32; dims];
            let mut count = 0f32;
            for t in (0..len).filter(|&t| mask[b * len + t] != 0) {
                let row = &hidden[(b * len + t) * dims..][..dims];
                sum.iter_mut().zip(row).for_each(|(s, x)| *s += x);
                count += 1.0;
            }
            sum.iter_mut().for_each(|s| *s /= count.max(1e-9));
            let norm = sum.iter().map(|x| x * x).sum::<f32>().sqrt().max(1e-12);
            sum.iter_mut().for_each(|s| *s /= norm);
            sum
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pooling_ignores_masked_tokens_and_normalises() {
        // One text, three token slots, 2 dims; the last slot is padding and must not count.
        let hidden = [3.0, 0.0, 3.0, 4.0, 100.0, 100.0];
        let v = mean_pool(&hidden, &[1, 1, 0], 1, 3, 2);
        // mean = (3, 2) -> unit length.
        let norm = (9f32 + 4.0).sqrt();
        assert!((v[0][0] - 3.0 / norm).abs() < 1e-6 && (v[0][1] - 2.0 / norm).abs() < 1e-6);
        // An all-masked row stays finite (zero vector).
        let z = mean_pool(&[5.0, 5.0], &[0], 1, 1, 2);
        assert!(z[0].iter().all(|x| *x == 0.0));
    }
}
