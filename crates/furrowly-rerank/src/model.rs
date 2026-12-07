//! ONNX cross-encoder: checksum check, tokenizer and session.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::OnceLock;

use furrowly_core::rerank::proto::{MAX_DOC_CHARS, MAX_QUERY_CHARS};
use ort::environment::Environment;
use ort::session::Session;
use ort::session::builder::GraphOptimizationLevel;
use ort::value::Tensor;
use sha2::{Digest, Sha256};
use tokenizers::{
    EncodeInput, PaddingParams, Tokenizer, TruncationDirection, TruncationParams,
    TruncationStrategy,
};

/// Documents per ONNX run: bounds attention-buffer memory for a 64-document request.
const SUB_BATCH: usize = 16;

/// Recompute the SHA-256 of every file listed in `manifest.sha256` (`<hex>  <name>` lines).
///
/// `tokenizer.json` and `model.onnx` must both be listed, and names may not leave `dir`.
pub fn verify_dir(dir: &Path) -> Result<(), String> {
    let manifest = std::fs::read_to_string(dir.join("manifest.sha256"))
        .map_err(|e| format!("cannot read manifest.sha256: {e}"))?;
    let mut listed = Vec::new();
    for line in manifest.lines().filter(|l| !l.trim().is_empty()) {
        let (want, name) = line
            .split_once(char::is_whitespace)
            .map(|(h, n)| (h, n.trim_start_matches([' ', '*'])))
            .ok_or_else(|| format!("bad manifest line: {line}"))?;
        if name.is_empty() || name.contains(['/', '\\']) || name == ".." {
            return Err(format!("bad file name in manifest: {name}"));
        }
        let mut file =
            File::open(dir.join(name)).map_err(|e| format!("cannot open {name}: {e}"))?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 16];
        loop {
            let n = file
                .read(&mut buf)
                .map_err(|e| format!("cannot read {name}: {e}"))?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let got: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if !got.eq_ignore_ascii_case(want) {
            return Err(format!("checksum mismatch for {name}"));
        }
        listed.push(name.to_owned());
    }
    for required in ["tokenizer.json", "model.onnx"] {
        if !listed.iter().any(|n| n == required) {
            return Err(format!("manifest.sha256 does not list {required}"));
        }
    }
    Ok(())
}

pub struct CrossEncoder {
    session: Session,
    tokenizer: Tokenizer,
}

impl CrossEncoder {
    pub fn load(dir: &Path, threads: usize) -> Result<CrossEncoder, String> {
        let tokenizer = Tokenizer::from_file(dir.join("tokenizer.json"))
            .map_err(|e| format!("cannot load tokenizer: {e}"))?;
        let err = |e: ort::Error| format!("cannot load model: {e}");
        // ort allows one environment per process, ever, so keep it for the process lifetime.
        static ENV: OnceLock<Result<Environment, String>> = OnceLock::new();
        let env = ENV
            .get_or_init(|| ort::init().build().map_err(|e| e.to_string()))
            .as_ref()
            .map_err(|e| format!("cannot load model: {e}"))?;
        let mut builder = Session::builder(env).map_err(err)?;
        builder = builder
            .with_optimization_level(GraphOptimizationLevel::Level3)
            .map_err(|e| format!("cannot load model: {e}"))?
            .with_intra_threads(threads.max(1))
            .map_err(|e| format!("cannot load model: {e}"))?;
        let session = builder
            .commit_from_file(dir.join("model.onnx"))
            .map_err(err)?;
        Ok(CrossEncoder { session, tokenizer })
    }

    /// One relevance score per document, in order. Higher is more relevant.
    ///
    /// Scores are comparable only within one request: the int8 model's scores shift
    /// slightly with the other documents in the same batch.
    pub fn score(
        &mut self,
        query: &str,
        docs: &[String],
        max_len: usize,
    ) -> Result<Vec<f32>, String> {
        let query: String = query.chars().take(MAX_QUERY_CHARS).collect();
        let mut scores = Vec::with_capacity(docs.len());
        for chunk in docs.chunks(SUB_BATCH) {
            let pairs = chunk
                .iter()
                .map(|d| (query.clone(), d.chars().take(MAX_DOC_CHARS).collect()))
                .collect();
            scores.extend(self.run(pairs, max_len)?);
        }
        Ok(scores)
    }

    fn run(&mut self, pairs: Vec<(String, String)>, max_len: usize) -> Result<Vec<f32>, String> {
        // LongestFirst never fails on a long query, and one strategy keeps every
        // sub-batch of a request on the same truncation rule.
        let truncation = TruncationParams {
            max_length: max_len,
            strategy: TruncationStrategy::LongestFirst,
            stride: 0,
            direction: TruncationDirection::Right,
        };
        let tk = |e: tokenizers::Error| format!("tokenizer: {e}");
        self.tokenizer
            .with_truncation(Some(truncation))
            .map_err(tk)?;
        self.tokenizer.with_padding(Some(PaddingParams::default())); // BatchLongest
        let inputs: Vec<EncodeInput> = pairs.into_iter().map(Into::into).collect();
        let encodings = self.tokenizer.encode_batch(inputs, true).map_err(tk)?;
        let (batch, len) = (encodings.len(), encodings.first().map_or(0, |e| e.len()));
        let mut ids = Vec::with_capacity(batch * len);
        let mut mask = Vec::with_capacity(batch * len);
        let mut types = Vec::with_capacity(batch * len);
        for e in &encodings {
            ids.extend(e.get_ids().iter().map(|&v| i64::from(v)));
            mask.extend(e.get_attention_mask().iter().map(|&v| i64::from(v)));
            types.extend(e.get_type_ids().iter().map(|&v| i64::from(v)));
        }
        let tensor =
            |data: Vec<i64>| Tensor::from_array(([batch, len], data)).map_err(|e| e.to_string());
        let inputs = ort::inputs![
            "input_ids" => tensor(ids)?,
            "attention_mask" => tensor(mask)?,
            "token_type_ids" => tensor(types)?,
        ];
        let outputs = self
            .session
            .run(inputs)
            .map_err(|e| format!("inference: {e}"))?;
        let (_, logits) = outputs
            .get("logits")
            .ok_or("model has no `logits` output")?
            .try_extract_tensor::<f32>()
            .map_err(|e| format!("inference output: {e}"))?;
        if logits.len() != batch {
            return Err(format!(
                "model returned {} scores for {batch} pairs",
                logits.len()
            ));
        }
        Ok(logits.to_vec())
    }
}
