//! Pinned list of downloadable models, parsed once from `models.toml`.

use std::sync::OnceLock;

use serde::Deserialize;

/// One installable model and the files it needs on each architecture.
#[derive(Debug, Deserialize)]
pub struct ModelManifest {
    pub name: String,
    pub display_name: String,
    pub license: String,
    pub homepage: String,
    pub files: Vec<ModelFile>,
}

/// One downloadable file, pinned by URL revision, size and SHA-256.
#[derive(Debug, Deserialize)]
pub struct ModelFile {
    pub path: String,
    pub url: String,
    pub sha256: String,
    pub size: u64,
    #[serde(default)]
    pub arch: Option<String>,
}

#[derive(Deserialize)]
struct ManifestFile {
    model: Vec<ModelManifest>,
}

pub fn manifests() -> &'static [ModelManifest] {
    static MANIFESTS: OnceLock<Vec<ModelManifest>> = OnceLock::new();
    MANIFESTS.get_or_init(|| {
        toml::from_str::<ManifestFile>(include_str!("models.toml"))
            .expect("models.toml must be valid")
            .model
    })
}

pub fn manifest(name: &str) -> Option<&'static ModelManifest> {
    manifests().iter().find(|m| m.name == name)
}

impl ModelManifest {
    /// Files that apply to `arch`, including architecture-independent ones.
    pub fn files_for(&self, arch: &str) -> Vec<&ModelFile> {
        self.files
            .iter()
            .filter(|f| f.arch.as_deref().is_none_or(|a| a == arch))
            .collect()
    }

    pub fn download_size(&self, arch: &str) -> u64 {
        self.files_for(arch).iter().map(|f| f.size).sum()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;

    #[test]
    fn manifest_is_pinned() {
        let revision = Regex::new(r"/resolve/[0-9a-f]{40}/").unwrap();
        for m in manifests() {
            for f in &m.files {
                assert!(f.url.starts_with("https://huggingface.co/"), "{}", f.url);
                assert!(revision.is_match(&f.url), "{}", f.url);
                assert_eq!(f.sha256.len(), 64, "{}", f.sha256);
                assert!(
                    f.sha256
                        .chars()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()),
                    "{}",
                    f.sha256
                );
                assert!(f.size > 0);
            }
        }
    }

    #[test]
    fn each_supported_arch_gets_one_model_and_tokenizer() {
        let m = manifest("minilm-l6-int8").unwrap();
        for arch in ["aarch64", "x86_64"] {
            let paths: Vec<_> = m.files_for(arch).iter().map(|f| f.path.as_str()).collect();
            assert_eq!(paths.iter().filter(|p| **p == "model.onnx").count(), 1);
            assert_eq!(paths.iter().filter(|p| **p == "tokenizer.json").count(), 1);
        }
        assert!(
            m.files_for("riscv64")
                .iter()
                .all(|f| f.path != "model.onnx")
        );
        assert_eq!(m.license, "Apache-2.0");
    }
}
