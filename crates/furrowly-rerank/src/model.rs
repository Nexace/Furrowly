//! ONNX model files: checksum check, tokenizer and session, and the cross-encoder.

use std::fs::File;
use std::io::Read;
use std::path::{Component, Path};
use std::sync::OnceLock;

use furrowly_core::models::{ModelFile, manifest};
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
pub(crate) const SUB_BATCH: usize = 16;

/// The pinned files (`models.toml`) for the model directory `dir`, which is named after its
/// model, on this architecture.
pub fn pinned_files(dir: &Path) -> Result<Vec<&'static ModelFile>, String> {
    let name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
    let model = manifest(name).ok_or_else(|| format!("unknown model directory: {name}"))?;
    let files = model.files_for(std::env::consts::ARCH);
    if !files.iter().any(|f| f.path == "model.onnx") {
        return Err(format!(
            "{name} has no model file for {}",
            std::env::consts::ARCH
        ));
    }
    Ok(files)
}

/// True for a plain relative file name: one normal path component, no separators or drive
/// prefix (`C:x` on Windows is drive-relative).
fn is_plain_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    !name.contains([':', '/', '\\'])
        && matches!(
            (parts.next(), parts.next()),
            (Some(Component::Normal(_)), None)
        )
}

/// Checks the model directory against `pinned`: `manifest.sha256` (`<hex>  <name>` lines)
/// must list exactly the pinned file names, each with the pinned SHA-256, and every file must
/// have the pinned size and hash to that SHA-256. The on-disk manifest alone is not trusted:
/// whoever can replace the model files can rewrite it too.
pub fn verify_dir(dir: &Path, pinned: &[&ModelFile]) -> Result<(), String> {
    let manifest = std::fs::read_to_string(dir.join("manifest.sha256"))
        .map_err(|e| format!("cannot read manifest.sha256: {e}"))?;
    let mut listed: Vec<&str> = Vec::new();
    for line in manifest.lines().filter(|l| !l.trim().is_empty()) {
        let (want, name) = line
            .split_once(char::is_whitespace)
            .map(|(h, n)| (h, n.trim_start_matches([' ', '*'])))
            .ok_or_else(|| format!("bad manifest line: {line}"))?;
        if !is_plain_name(name) {
            return Err(format!("bad file name in manifest: {name}"));
        }
        let pin = pinned
            .iter()
            .find(|f| f.path == name)
            .ok_or_else(|| format!("unexpected file in manifest.sha256: {name}"))?;
        if listed.contains(&name) {
            return Err(format!("{name} is listed twice in manifest.sha256"));
        }
        if !want.eq_ignore_ascii_case(&pin.sha256) {
            return Err(format!(
                "manifest.sha256 does not match the pinned checksum for {name}"
            ));
        }
        let mut file =
            File::open(dir.join(name)).map_err(|e| format!("cannot open {name}: {e}"))?;
        let size = file
            .metadata()
            .map_err(|e| format!("cannot read {name}: {e}"))?
            .len();
        if size != pin.size {
            return Err(format!(
                "size mismatch for {name}: {size} bytes, pinned {}",
                pin.size
            ));
        }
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
        if !got.eq_ignore_ascii_case(&pin.sha256) {
            return Err(format!("checksum mismatch for {name}"));
        }
        listed.push(name);
    }
    for f in pinned {
        if !listed.contains(&f.path.as_str()) {
            return Err(format!("manifest.sha256 does not list {}", f.path));
        }
    }
    Ok(())
}

pub struct CrossEncoder {
    session: Session,
    tokenizer: Tokenizer,
}

/// The ONNX session and tokenizer in `dir`, shared by the cross-encoder and the embedder.
pub(crate) fn load_session(dir: &Path, threads: usize) -> Result<(Session, Tokenizer), String> {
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
    Ok((session, tokenizer))
}

impl CrossEncoder {
    pub fn load(dir: &Path, threads: usize) -> Result<CrossEncoder, String> {
        let (session, tokenizer) = load_session(dir, threads)?;
        if !session.outputs().iter().any(|o| o.name() == "logits") {
            return Err("model has no `logits` output: not a cross-encoder".into());
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn sha(bytes: &[u8]) -> String {
        Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    fn pin(path: &str, bytes: &[u8]) -> ModelFile {
        ModelFile {
            path: path.into(),
            url: String::new(),
            sha256: sha(bytes),
            size: bytes.len() as u64,
            arch: None,
        }
    }

    const TOK: &[u8] = b"{}";
    const MODEL: &[u8] = b"model bytes";

    /// A model directory with `files` on disk and `manifest` as its manifest.sha256.
    fn model_dir(files: &[(&str, &[u8])], manifest: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, bytes) in files {
            std::fs::write(dir.path().join(name), bytes).unwrap();
        }
        std::fs::write(dir.path().join("manifest.sha256"), manifest).unwrap();
        dir
    }

    fn good_manifest() -> String {
        format!("{}  tokenizer.json\n{}  model.onnx\n", sha(TOK), sha(MODEL))
    }

    fn check(files: &[(&str, &[u8])], manifest: &str) -> Result<(), String> {
        let pins = [pin("tokenizer.json", TOK), pin("model.onnx", MODEL)];
        let pinned: Vec<&ModelFile> = pins.iter().collect();
        verify_dir(model_dir(files, manifest).path(), &pinned)
    }

    const GOOD: &[(&str, &[u8])] = &[("tokenizer.json", TOK), ("model.onnx", MODEL)];

    #[test]
    fn matching_pinned_manifest_passes() {
        assert_eq!(check(GOOD, &good_manifest()), Ok(()));
    }

    #[test]
    fn replaced_file_with_rewritten_manifest_fails() {
        let evil: &[u8] = b"evil model!";
        let files: &[(&str, &[u8])] = &[("tokenizer.json", TOK), ("model.onnx", evil)];
        // The manifest was rewritten to the replaced file's hash: still refused.
        let manifest = format!("{}  tokenizer.json\n{}  model.onnx\n", sha(TOK), sha(evil));
        let err = check(files, &manifest).unwrap_err();
        assert!(err.contains("pinned checksum for model.onnx"), "{err}");
        // The manifest left alone: the file itself fails (same size, other bytes).
        let err = check(files, &good_manifest()).unwrap_err();
        assert_eq!(err, "checksum mismatch for model.onnx");
        // A different size is caught before hashing.
        let files: &[(&str, &[u8])] = &[("tokenizer.json", TOK), ("model.onnx", b"short")];
        let err = check(files, &good_manifest()).unwrap_err();
        assert!(err.starts_with("size mismatch for model.onnx"), "{err}");
    }

    #[test]
    fn extra_missing_and_duplicate_files_fail() {
        let extra = format!("{}{}  extra.bin\n", good_manifest(), sha(b"x"));
        let files: &[(&str, &[u8])] = &[
            ("tokenizer.json", TOK),
            ("model.onnx", MODEL),
            ("extra.bin", b"x"),
        ];
        assert_eq!(
            check(files, &extra).unwrap_err(),
            "unexpected file in manifest.sha256: extra.bin"
        );
        let only_tok = format!("{}  tokenizer.json\n", sha(TOK));
        assert_eq!(
            check(GOOD, &only_tok).unwrap_err(),
            "manifest.sha256 does not list model.onnx"
        );
        let twice = format!("{}{}  model.onnx\n", good_manifest(), sha(MODEL));
        assert!(check(GOOD, &twice).unwrap_err().contains("listed twice"));
    }

    #[test]
    fn names_must_be_plain_relative_file_names() {
        for name in [
            "../model.onnx",
            "sub/model.onnx",
            "sub\\model.onnx",
            "C:model.onnx",
            "/model.onnx",
            ".",
            "..",
        ] {
            let manifest = format!("{}  {name}\n", sha(MODEL));
            let err = check(GOOD, &manifest).unwrap_err();
            assert!(
                err.starts_with("bad file name in manifest"),
                "{name}: {err}"
            );
        }
        assert!(is_plain_name("model.onnx") && is_plain_name("tokenizer.json"));
    }

    #[test]
    fn pinned_files_follow_the_directory_name() {
        let err = pinned_files(Path::new("/tmp/some-model")).unwrap_err();
        assert_eq!(err, "unknown model directory: some-model");
        if matches!(std::env::consts::ARCH, "aarch64" | "x86_64") {
            let files = pinned_files(Path::new("/x/models/minilm-l6-int8")).unwrap();
            let mut names: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
            names.sort_unstable();
            assert_eq!(names, ["model.onnx", "tokenizer.json"]);
            let files = pinned_files(Path::new("/x/models/minilm-l6-embed-int8")).unwrap();
            let mut names: Vec<_> = files.iter().map(|f| f.path.as_str()).collect();
            names.sort_unstable();
            assert_eq!(names, ["model.onnx", "tokenizer.json"]);
        }
    }

    #[test]
    fn real_model_matches_the_pinned_manifest() {
        let Some(dir) = std::env::var_os("FURROWLY_TEST_MODEL_DIR").map(std::path::PathBuf::from)
        else {
            println!("skipped: no model");
            return;
        };
        let pinned = pinned_files(&dir).unwrap();
        assert_eq!(verify_dir(&dir, &pinned), Ok(()));
    }

    #[test]
    fn real_embed_model_matches_the_pinned_manifest() {
        let Some(dir) =
            std::env::var_os("FURROWLY_TEST_EMBED_MODEL_DIR").map(std::path::PathBuf::from)
        else {
            println!("skipped: no embed model");
            return;
        };
        let pinned = pinned_files(&dir).unwrap();
        assert_eq!(verify_dir(&dir, &pinned), Ok(()));
    }
}
