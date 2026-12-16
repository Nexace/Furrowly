//! Pinned list of downloadable models, parsed once from `models.toml`.

use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::Deserialize;
use sha2::{Digest, Sha256};

use crate::config::Config;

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

/// Where installed models live.
pub fn models_dir(cfg: &Config) -> PathBuf {
    cfg.data_dir.join("models")
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelState {
    NotInstalled,
    Installed { dir: PathBuf, bytes: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ModelError {
    #[error("unknown model: {0}")]
    UnknownModel(String),
    #[error("model has no build for this architecture ({0})")]
    UnsupportedArch(String),
    #[error("download failed: HTTP {0}")]
    Http(u16),
    #[error("download failed: {0}")]
    Network(String),
    #[error("{file}: expected {expected} bytes, got {got}")]
    SizeMismatch {
        file: String,
        expected: u64,
        got: u64,
    },
    #[error("{file}: checksum mismatch")]
    ChecksumMismatch { file: String },
    #[error("model {0} is already being installed")]
    AlreadyInstalling(String),
    #[error("filesystem error: {0}")]
    Io(String),
}

impl From<std::io::Error> for ModelError {
    fn from(e: std::io::Error) -> Self {
        ModelError::Io(e.to_string())
    }
}

const MANIFEST_SHA256: &str = "manifest.sha256";

/// A model name becomes a directory name, so it must not climb out of `models_dir`.
fn model_dir(models_dir: &Path, name: &str) -> Result<PathBuf, ModelError> {
    let plain = !name.is_empty() && !name.contains(['/', '\\']) && name != "." && name != "..";
    if plain {
        Ok(models_dir.join(name))
    } else {
        Err(ModelError::UnknownModel(name.to_string()))
    }
}

/// Installed iff `manifest.sha256` lists at least one file and every listed file exists.
/// Hashes are checked by the worker, not here.
pub fn model_state(models_dir: &Path, name: &str) -> ModelState {
    let Ok(dir) = model_dir(models_dir, name) else {
        return ModelState::NotInstalled;
    };
    let Ok(listing) = fs::read_to_string(dir.join(MANIFEST_SHA256)) else {
        return ModelState::NotInstalled;
    };
    let mut bytes = 0;
    let mut listed = 0;
    for line in listing.lines() {
        let Some((_, path)) = line.split_once("  ") else {
            return ModelState::NotInstalled;
        };
        match fs::metadata(dir.join(path)) {
            Ok(meta) if meta.is_file() => bytes += meta.len(),
            _ => return ModelState::NotInstalled,
        }
        listed += 1;
    }
    if listed == 0 {
        return ModelState::NotInstalled;
    }
    ModelState::Installed { dir, bytes }
}

fn dir_bytes(dir: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_bytes(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Directories left by a model replacement (`<name>.old-<pid>`).
fn old_dirs(models_dir: &Path, name: &str) -> Vec<PathBuf> {
    let exact = format!("{name}.old");
    let prefix = format!("{name}.old-");
    let Ok(entries) = fs::read_dir(models_dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == exact || n.starts_with(&prefix))
        })
        .collect()
}

/// Cleans directories left aside by a replacement that crashed, or puts one back when the live
/// directory is missing (a crash between moving the old model aside and moving the new one in).
fn recover_old_dirs(models_dir: &Path, name: &str, dir: &Path) {
    let old = old_dirs(models_dir, name);
    if !dir.exists()
        && let Some(first) = old.first()
        && fs::rename(first, dir).is_ok()
    {
        for rest in old.iter().skip(1) {
            let _ = fs::remove_dir_all(rest);
        }
        return;
    }
    for path in old {
        let _ = fs::remove_dir_all(path);
    }
}

/// Deletes the model and its leftovers; returns the bytes freed (0 if nothing was there).
pub fn remove_model(models_dir: &Path, name: &str) -> Result<u64, ModelError> {
    let dir = model_dir(models_dir, name)?;
    let partial = models_dir.join(format!("{name}.partial"));
    let old = old_dirs(models_dir, name);
    let mut freed = 0;
    for d in std::iter::once(dir)
        .chain(std::iter::once(partial))
        .chain(old)
    {
        if d.exists() {
            freed += dir_bytes(&d);
            fs::remove_dir_all(&d)?;
        }
    }
    Ok(freed)
}

fn network(e: reqwest::Error) -> ModelError {
    ModelError::Network(e.without_url().to_string())
}

/// Streams, size-limits and hashes each file into `partial`; returns the `manifest.sha256` text.
async fn download_files(
    partial: &Path,
    files: &[&ModelFile],
    client: &reqwest::Client,
    progress: &mut (dyn FnMut(u64, u64) + Send),
) -> Result<String, ModelError> {
    let total: u64 = files.iter().map(|f| f.size).sum();
    let mut done = 0;
    let mut listing = String::new();
    for f in files {
        let dest = partial.join(&f.path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut resp = client.get(&f.url).send().await.map_err(network)?;
        if !resp.status().is_success() {
            return Err(ModelError::Http(resp.status().as_u16()));
        }
        let mut out = BufWriter::new(File::create(&dest)?);
        let mut hasher = Sha256::new();
        let mut got = 0u64;
        while let Some(chunk) = resp.chunk().await.map_err(network)? {
            got += chunk.len() as u64;
            if got > f.size {
                return Err(ModelError::SizeMismatch {
                    file: f.path.clone(),
                    expected: f.size,
                    got,
                });
            }
            hasher.update(&chunk);
            out.write_all(&chunk)?;
            done += chunk.len() as u64;
            progress(done, total);
        }
        out.flush()?;
        if got != f.size {
            return Err(ModelError::SizeMismatch {
                file: f.path.clone(),
                expected: f.size,
                got,
            });
        }
        let digest: String = hasher
            .finalize()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        if digest != f.sha256 {
            return Err(ModelError::ChecksumMismatch {
                file: f.path.clone(),
            });
        }
        listing.push_str(&format!("{digest}  {}\n", f.path));
    }
    Ok(listing)
}

/// Moves `partial` into `dir`. An existing model is renamed to `old` first and moved back if
/// moving the new one in fails, so a failed replacement never leaves the model missing.
fn promote(
    partial: &Path,
    dir: &Path,
    old: &Path,
    rename: &mut dyn FnMut(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    if dir.exists() {
        rename(dir, old)?;
        if let Err(error) = rename(partial, dir) {
            let _ = rename(old, dir);
            return Err(error);
        }
        let _ = fs::remove_dir_all(old);
    } else {
        rename(partial, dir)?;
    }
    Ok(())
}

/// Downloads and verifies every file for `arch`, then swaps the result in as `<models_dir>/<name>`.
/// Nothing is installed unless every file passes; `progress` gets (bytes done, bytes total).
pub async fn install_model(
    models_dir: &Path,
    m: &ModelManifest,
    arch: &str,
    client: &reqwest::Client,
    progress: &mut (dyn FnMut(u64, u64) + Send),
) -> Result<PathBuf, ModelError> {
    let files = m.files_for(arch);
    // Architecture-specific files exist in the manifest but none match: no build for this CPU.
    if m.files.iter().any(|f| f.arch.is_some()) && files.iter().all(|f| f.arch.is_none()) {
        return Err(ModelError::UnsupportedArch(arch.to_string()));
    }
    let dir = model_dir(models_dir, &m.name)?;
    let partial = models_dir.join(format!("{}.partial", m.name));
    // An OS advisory lock: a crashed installer frees it, so there is no stale lock file to clean.
    fs::create_dir_all(models_dir)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(models_dir.join(format!("{}.lock", m.name)))?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => {
            return Err(ModelError::AlreadyInstalling(m.name.clone()));
        }
        Err(fs::TryLockError::Error(e)) => return Err(e.into()),
    }
    recover_old_dirs(models_dir, &m.name, &dir);
    let _ = fs::remove_dir_all(&partial);
    fs::create_dir_all(&partial)?;
    let old = models_dir.join(format!("{}.old-{}", m.name, std::process::id()));
    let result = async {
        let listing = download_files(&partial, &files, client, progress).await?;
        fs::write(partial.join(MANIFEST_SHA256), listing)?;
        promote(&partial, &dir, &old, &mut |from, to| fs::rename(from, to))?;
        Ok(dir)
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_dir_all(&partial);
    }
    drop(lock);
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use regex::Regex;

    #[test]
    fn promote_restores_the_old_model_when_the_new_one_cannot_move_in() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("m");
        let old = tmp.path().join("m.old-1");
        let partial = tmp.path().join("m.partial");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("f"), "old").unwrap();
        fs::create_dir_all(&partial).unwrap();
        fs::write(partial.join("f"), "new").unwrap();
        let error = promote(&partial, &dir, &old, &mut |from, to| {
            if from == partial {
                return Err(io::Error::other("injected rename failure"));
            }
            fs::rename(from, to)
        })
        .unwrap_err();
        assert_eq!(error.to_string(), "injected rename failure");
        assert_eq!(fs::read_to_string(dir.join("f")).unwrap(), "old");
        assert!(!old.exists());
        assert!(partial.join("f").exists());
        promote(&partial, &dir, &old, &mut |from, to| fs::rename(from, to)).unwrap();
        assert_eq!(fs::read_to_string(dir.join("f")).unwrap(), "new");
        assert!(!old.exists());
        assert!(!partial.exists());
    }

    #[test]
    fn stale_old_dirs_are_cleaned_and_a_missing_model_is_recovered() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("m");
        let old = tmp.path().join("m.old-123");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("f"), "live").unwrap();
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("f"), "old").unwrap();
        recover_old_dirs(tmp.path(), "m", &dir);
        assert!(!old.exists());
        assert_eq!(fs::read_to_string(dir.join("f")).unwrap(), "live");

        // A crash after moving the old model aside but before the new one moved in.
        fs::remove_dir_all(&dir).unwrap();
        fs::create_dir_all(&old).unwrap();
        fs::write(old.join("f"), "recovered").unwrap();
        recover_old_dirs(tmp.path(), "m", &dir);
        assert!(!old.exists());
        assert_eq!(fs::read_to_string(dir.join("f")).unwrap(), "recovered");

        let stale = tmp.path().join("m.old-456");
        fs::create_dir_all(&stale).unwrap();
        fs::write(stale.join("f"), "stale").unwrap();
        let plain = tmp.path().join("m.old");
        fs::create_dir_all(&plain).unwrap();
        fs::write(plain.join("f"), "stale").unwrap();
        remove_model(tmp.path(), "m").unwrap();
        assert!(!dir.exists() && !stale.exists() && !plain.exists());
    }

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
        for name in ["minilm-l6-int8", "minilm-l6-embed-int8"] {
            let m = manifest(name).unwrap();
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

    #[test]
    fn embed_manifest_is_one_pinned_revision() {
        let m = manifest("minilm-l6-embed-int8").unwrap();
        let revisions: std::collections::HashSet<_> = m
            .files
            .iter()
            .map(|f| {
                f.url
                    .split("/resolve/")
                    .nth(1)
                    .and_then(|r| r.split('/').next())
            })
            .collect();
        assert_eq!(revisions.len(), 1, "{revisions:?}");
        assert_eq!(m.download_size("aarch64"), 466_247 + 23_026_053);
        assert_eq!(m.download_size("x86_64"), 466_247 + 23_046_789);
    }
}
