//! Reproducible Natural Questions subset built from the BEIR `nq.zip` archive.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};
use rand_chacha::ChaCha8Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zip::ZipArchive;

use crate::metrics::{EvalError, Qrels};

pub const NQ_ZIP_URL: &str =
    "https://public.ukp.informatik.tu-darmstadt.de/thakur/BEIR/datasets/nq.zip";
/// Pinned from the first download (trust on first use) of 498,307,926 bytes; empty disables verification.
pub const NQ_ZIP_SHA256: &str = "2553bf7bfbab47b1436ca00a34bce57320e18e611fd00999a2a3a1b4714be752";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Doc {
    pub id: String,
    pub title: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Query {
    pub id: String,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct Dataset {
    pub name: String,
    pub corpus: Vec<Doc>,
    pub queries: Vec<Query>,
    pub qrels: Qrels,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DatasetManifest {
    pub source_url: String,
    pub source_sha256: String,
    pub seed: u64,
    pub size: usize,
    pub queries: usize,
    pub files: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct RawDoc {
    #[serde(rename = "_id")]
    id: String,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    text: String,
}

impl RawDoc {
    fn into_doc(self) -> Doc {
        Doc {
            id: self.id,
            title: self.title.unwrap_or_default(),
            text: self.text,
        }
    }
}

#[derive(Deserialize)]
struct RawQuery {
    #[serde(rename = "_id")]
    id: String,
    #[serde(default)]
    text: String,
}

/// Untrusted-archive limits. `nq.zip` comes off the network, so every read is capped.
#[derive(Debug, Clone, Copy)]
struct Caps {
    /// A single qrels or queries entry, uncompressed.
    entry: u64,
    /// The whole corpus entry, uncompressed.
    corpus: u64,
    /// One corpus JSONL line, including its newline.
    line: u64,
}

impl Default for Caps {
    fn default() -> Self {
        Self {
            entry: 64 * 1024 * 1024,
            corpus: 8 * 1024 * 1024 * 1024,
            line: 1024 * 1024,
        }
    }
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(Sha256::digest(bytes))
}

pub fn sha256_file(path: &Path) -> Result<String, EvalError> {
    let mut hasher = Sha256::new();
    let mut file = File::open(path)?;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex(hasher.finalize()))
}

fn hex(digest: impl AsRef<[u8]>) -> String {
    let mut out = String::with_capacity(64);
    for byte in digest.as_ref() {
        write!(out, "{byte:02x}").expect("writing to String");
    }
    out
}

fn zip_err(err: zip::result::ZipError) -> EvalError {
    EvalError::Parse(format!("zip: {err}"))
}

fn json_err(err: serde_json::Error) -> EvalError {
    EvalError::Parse(format!("json: {err}"))
}

fn too_large(name: &str, size: u64, cap: u64) -> EvalError {
    EvalError::Parse(format!(
        "{name}: {size} bytes uncompressed exceeds the {cap} byte cap"
    ))
}

/// Read a whole zip entry, refusing anything larger than `cap` even if the
/// archive's declared size lies.
fn read_capped_entry(
    archive: &mut ZipArchive<File>,
    name: &str,
    cap: u64,
) -> Result<String, EvalError> {
    let entry = archive.by_name(name).map_err(zip_err)?;
    if entry.size() > cap {
        return Err(too_large(name, entry.size(), cap));
    }
    let mut text = String::new();
    entry.take(cap + 1).read_to_string(&mut text)?;
    if text.len() as u64 > cap {
        return Err(too_large(name, text.len() as u64, cap));
    }
    Ok(text)
}

fn for_each_corpus_doc(
    archive: &mut ZipArchive<File>,
    caps: Caps,
    mut visit: impl FnMut(RawDoc) -> Result<(), EvalError>,
) -> Result<(), EvalError> {
    let entry = archive.by_name("nq/corpus.jsonl").map_err(zip_err)?;
    if entry.size() > caps.corpus {
        return Err(too_large("nq/corpus.jsonl", entry.size(), caps.corpus));
    }
    let mut reader = BufReader::new(entry);
    let mut line = String::new();
    let mut total = 0u64;
    loop {
        line.clear();
        // Bounded read: a line longer than the cap stops at cap+1 bytes.
        let n = reader.by_ref().take(caps.line + 1).read_line(&mut line)?;
        if n == 0 {
            return Ok(());
        }
        total += n as u64;
        if total > caps.corpus {
            return Err(too_large("nq/corpus.jsonl", total, caps.corpus));
        }
        if n as u64 > caps.line {
            return Err(EvalError::Parse(format!(
                "nq/corpus.jsonl: a line exceeds the {} byte cap",
                caps.line
            )));
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        visit(serde_json::from_str(line).map_err(json_err)?)?;
    }
}

fn read_zip_qrels(archive: &mut ZipArchive<File>, caps: Caps) -> Result<Qrels, EvalError> {
    let text = read_capped_entry(archive, "nq/qrels/test.tsv", caps.entry)?;
    let mut qrels = Qrels::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim_end();
        if line.is_empty() || (i == 0 && line.starts_with("query-id")) {
            continue;
        }
        let mut fields = line.split('\t');
        let (Some(qid), Some(docid), Some(grade)) = (fields.next(), fields.next(), fields.next())
        else {
            return Err(EvalError::Parse(format!(
                "qrels line {}: expected 3 tab-separated fields",
                i + 1
            )));
        };
        let grade: u8 = grade
            .parse()
            .map_err(|_| EvalError::Parse(format!("qrels line {}: bad relevance", i + 1)))?;
        qrels
            .entry(qid.to_string())
            .or_default()
            .insert(docid.to_string(), grade);
    }
    Ok(qrels)
}

fn read_zip_queries(
    archive: &mut ZipArchive<File>,
    caps: Caps,
) -> Result<BTreeMap<String, String>, EvalError> {
    let text = read_capped_entry(archive, "nq/queries.jsonl", caps.entry)?;
    let mut queries = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let raw: RawQuery = serde_json::from_str(line).map_err(json_err)?;
        queries.insert(raw.id, raw.text);
    }
    Ok(queries)
}

pub fn build_nq_subset(zip: &Path, size: usize, seed: u64) -> Result<Dataset, EvalError> {
    build_nq_subset_with_caps(zip, size, seed, Caps::default())
}

fn build_nq_subset_with_caps(
    zip: &Path,
    size: usize,
    seed: u64,
    caps: Caps,
) -> Result<Dataset, EvalError> {
    let file = File::open(zip)?;
    let mut archive = ZipArchive::new(file).map_err(zip_err)?;
    let qrels_all = read_zip_qrels(&mut archive, caps)?;
    let queries_all = read_zip_queries(&mut archive, caps)?;
    let judged_ids: BTreeSet<String> = qrels_all
        .values()
        .flat_map(|rels| rels.keys().cloned())
        .collect();

    let mut rng = ChaCha8Rng::seed_from_u64(seed);

    // Pass 1: bodies of judged docs; they are always selected when their query is.
    let mut judged_docs: BTreeMap<String, Doc> = BTreeMap::new();
    for_each_corpus_doc(&mut archive, caps, |raw| {
        if judged_ids.contains(&raw.id) {
            judged_docs.insert(raw.id.clone(), raw.into_doc());
        }
        Ok(())
    })?;
    let judged_titles: BTreeSet<String> =
        judged_docs.values().map(|doc| doc.title.clone()).collect();

    // Pass 2: first three unjudged corpus docs per judged title (corpus order).
    let mut sib_candidates: BTreeMap<String, Vec<Doc>> = BTreeMap::new();
    let mut sib_by_id: BTreeMap<String, Doc> = BTreeMap::new();
    for_each_corpus_doc(&mut archive, caps, |raw| {
        let doc = raw.into_doc();
        if judged_ids.contains(&doc.id) || !judged_titles.contains(&doc.title) {
            return Ok(());
        }
        let entry = sib_candidates.entry(doc.title.clone()).or_default();
        if entry.len() < 3 {
            sib_by_id.insert(doc.id.clone(), doc.clone());
            entry.push(doc);
        }
        Ok(())
    })?;

    let mut qids: Vec<String> = qrels_all
        .keys()
        .filter(|qid| queries_all.contains_key(*qid))
        .cloned()
        .collect();
    qids.shuffle(&mut rng);

    let judged_cap = size * 40 / 100;
    let query_cap = if size == 1000 { 100 } else { 1000 };
    let mut selected: BTreeSet<String> = BTreeSet::new();
    let mut selected_qids: Vec<String> = Vec::new();
    let mut dataset_qrels = Qrels::new();

    for qid in qids.iter().take(query_cap) {
        let rels = &qrels_all[qid];
        let mut new_ids: BTreeSet<String> = rels
            .iter()
            .filter(|(docid, grade)| **grade > 0 && judged_docs.contains_key(*docid))
            .map(|(docid, _)| docid.clone())
            .collect();

        let mut titles: Vec<&String> = new_ids
            .iter()
            .filter_map(|docid| judged_docs.get(docid))
            .map(|doc| &doc.title)
            .collect();
        titles.sort();
        titles.dedup();
        let mut siblings: Vec<&Doc> = Vec::new();
        'titles: for title in titles {
            let Some(candidates) = sib_candidates.get(title) else {
                continue;
            };
            for candidate in candidates {
                if siblings.len() == 3 {
                    break 'titles;
                }
                let taken = selected.contains(&candidate.id)
                    || new_ids.contains(&candidate.id)
                    || siblings.iter().any(|doc| doc.id == candidate.id);
                if !taken {
                    siblings.push(candidate);
                }
            }
        }
        for sibling in &siblings {
            new_ids.insert(sibling.id.clone());
        }

        if selected.union(&new_ids).count() > judged_cap {
            break;
        }
        selected.extend(new_ids);
        selected_qids.push(qid.clone());
        dataset_qrels.insert(
            qid.clone(),
            rels.iter()
                .filter(|(docid, _)| judged_docs.contains_key(*docid))
                .map(|(docid, grade)| (docid.clone(), *grade))
                .collect(),
        );
    }

    let need = size
        .checked_sub(selected.len())
        .ok_or_else(|| EvalError::Parse(format!("size {size} smaller than the judged cap")))?;
    let fill = reservoir_sample(&mut archive, &selected, need, &mut rng, caps)?;

    let mut corpus: Vec<Doc> = Vec::with_capacity(size);
    for docid in &selected {
        if let Some(doc) = judged_docs.get(docid).or_else(|| sib_by_id.get(docid)) {
            corpus.push(doc.clone());
        }
    }
    corpus.extend(fill);
    corpus.sort_by(|a, b| a.id.cmp(&b.id));
    if corpus.len() != size {
        return Err(EvalError::Parse(format!(
            "built {} docs, expected {size}",
            corpus.len()
        )));
    }

    let queries = selected_qids
        .into_iter()
        .map(|id| Query {
            text: queries_all[&id].clone(),
            id,
        })
        .collect();
    let name = if size >= 1000 && size.is_multiple_of(1000) {
        format!("nq-{}k", size / 1000)
    } else {
        format!("nq-{size}")
    };

    Ok(Dataset {
        name,
        corpus,
        queries,
        qrels: dataset_qrels,
    })
}

/// Reservoir-sample up to `k` docs, skipping `selected`, using the same rng stream.
fn reservoir_sample(
    archive: &mut ZipArchive<File>,
    selected: &BTreeSet<String>,
    k: usize,
    rng: &mut ChaCha8Rng,
    caps: Caps,
) -> Result<Vec<Doc>, EvalError> {
    let mut chosen: Vec<Doc> = Vec::with_capacity(k);
    let mut seen = 0usize;
    for_each_corpus_doc(archive, caps, |raw| {
        if selected.contains(&raw.id) {
            return Ok(());
        }
        let doc = raw.into_doc();
        if chosen.len() < k {
            chosen.push(doc);
        } else {
            let slot = rng.random_range(0..=seen);
            if slot < k {
                chosen[slot] = doc;
            }
        }
        seen += 1;
        Ok(())
    })?;
    if seen < k {
        return Err(EvalError::Parse(format!(
            "corpus has {seen} unselected docs, need {k}"
        )));
    }
    Ok(chosen)
}

pub fn write_dataset(ds: &Dataset, dir: &Path) -> Result<DatasetManifest, EvalError> {
    fs::create_dir_all(dir)?;

    let mut corpus = String::new();
    for doc in &ds.corpus {
        corpus.push_str(&serde_json::to_string(doc).map_err(json_err)?);
        corpus.push('\n');
    }
    let mut queries = String::new();
    for query in &ds.queries {
        queries.push_str(&serde_json::to_string(query).map_err(json_err)?);
        queries.push('\n');
    }
    let mut qrels = String::new();
    for (qid, rels) in &ds.qrels {
        for (docid, grade) in rels {
            writeln!(qrels, "{qid}\t{docid}\t{grade}").expect("writing to String");
        }
    }

    let mut files = BTreeMap::new();
    for (name, body) in [
        ("corpus.jsonl", &corpus),
        ("queries.jsonl", &queries),
        ("qrels.tsv", &qrels),
    ] {
        fs::write(dir.join(name), body)?;
        files.insert(name.to_string(), sha256_hex(body.as_bytes()));
    }

    let manifest = DatasetManifest {
        source_url: NQ_ZIP_URL.to_string(),
        // The CLI patches source_sha256 and seed from the download it verified.
        source_sha256: String::new(),
        seed: 0,
        size: ds.corpus.len(),
        queries: ds.queries.len(),
        files,
    };
    fs::write(
        dir.join("manifest.json"),
        serde_json::to_string_pretty(&manifest).map_err(json_err)?,
    )?;
    Ok(manifest)
}

pub fn load_dataset(dir: &Path) -> Result<Dataset, EvalError> {
    let corpus = read_jsonl(&dir.join("corpus.jsonl"))?;
    let queries = read_jsonl(&dir.join("queries.jsonl"))?;
    let qrels = read_tsv_qrels(&dir.join("qrels.tsv"))?;
    let name = dir.file_name().map_or_else(
        || "dataset".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    Ok(Dataset {
        name,
        corpus,
        queries,
        qrels,
    })
}

fn read_jsonl<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Vec<T>, EvalError> {
    let text = fs::read_to_string(path)?;
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).map_err(json_err))
        .collect()
}

fn read_tsv_qrels(path: &Path) -> Result<Qrels, EvalError> {
    let text = fs::read_to_string(path)?;
    let mut qrels = Qrels::new();
    for (i, line) in text.lines().enumerate() {
        if line.trim().is_empty() {
            continue;
        }
        let mut fields = line.split('\t');
        let (Some(qid), Some(docid), Some(grade)) = (fields.next(), fields.next(), fields.next())
        else {
            return Err(EvalError::Parse(format!(
                "qrels line {}: expected 3 tab-separated fields",
                i + 1
            )));
        };
        let grade: u8 = grade
            .parse()
            .map_err(|_| EvalError::Parse(format!("qrels line {}: bad relevance", i + 1)))?;
        qrels
            .entry(qid.to_string())
            .or_default()
            .insert(docid.to_string(), grade);
    }
    Ok(qrels)
}

/// Fail when a committed manifest exists and differs from the freshly built one.
pub fn check_manifest(path: &Path, manifest: &DatasetManifest) -> Result<(), EvalError> {
    if !path.exists() {
        return Ok(());
    }
    let committed: DatasetManifest =
        serde_json::from_str(&fs::read_to_string(path)?).map_err(json_err)?;
    if &committed != manifest {
        return Err(EvalError::Checksum(format!(
            "{} differs from the build",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn nq_zip_sha256_is_pinned_lowercase_hex() {
        // Both committed manifests record the archive this constant pins.
        for manifest in [
            include_str!("../../../eval/datasets/nq-1k.manifest.json"),
            include_str!("../../../eval/datasets/nq-10k.manifest.json"),
        ] {
            assert!(
                manifest.contains(super::NQ_ZIP_SHA256),
                "manifest source_sha256 differs"
            );
        }
        assert_eq!(super::NQ_ZIP_SHA256.len(), 64);
        assert!(
            super::NQ_ZIP_SHA256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
    }

    use std::io::Write;

    use tempfile::TempDir;
    use zip::write::SimpleFileOptions;

    use super::*;

    /// 300 docs over 10 titles, 20 queries with 2 relevant docs each, BEIR-style layout.
    fn fixture(dir: &TempDir) -> std::path::PathBuf {
        let mut corpus = String::new();
        for i in 0..300 {
            writeln!(
                corpus,
                r#"{{"_id":"d{i:03}","title":"Title {}","text":"passage {i}"}}"#,
                i % 10
            )
            .unwrap();
        }
        let mut queries = String::new();
        for i in 0..20 {
            writeln!(queries, r#"{{"_id":"q{i:02}","text":"question {i}"}}"#).unwrap();
        }
        let mut qrels = String::from("query-id\tcorpus-id\tscore\n");
        for i in 0..20 {
            writeln!(qrels, "q{i:02}\td{:03}\t2", i * 2).unwrap();
            writeln!(qrels, "q{i:02}\td{:03}\t1", i * 2 + 1).unwrap();
        }
        write_zip(
            dir.path().join("nq.zip"),
            [
                ("nq/corpus.jsonl", &corpus),
                ("nq/queries.jsonl", &queries),
                ("nq/qrels/test.tsv", &qrels),
            ],
        )
    }

    fn write_zip(path: std::path::PathBuf, entries: [(&str, &str); 3]) -> std::path::PathBuf {
        let file = File::create(&path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        for (name, body) in entries {
            writer
                .start_file(name, SimpleFileOptions::default())
                .unwrap();
            writer.write_all(body.as_bytes()).unwrap();
        }
        writer.finish().unwrap();
        path
    }

    fn build(dir: &TempDir, seed: u64) -> Dataset {
        build_nq_subset(&fixture(dir), 200, seed).unwrap()
    }

    #[test]
    fn same_seed_same_output() {
        let tmp = TempDir::new().unwrap();
        let zip = fixture(&tmp);
        let a = build_nq_subset(&zip, 200, 7).unwrap();
        let b = build_nq_subset(&zip, 200, 7).unwrap();
        let ma = write_dataset(&a, &tmp.path().join("a")).unwrap();
        let mb = write_dataset(&b, &tmp.path().join("b")).unwrap();
        assert_eq!(ma, mb);
        assert_eq!(
            fs::read(tmp.path().join("a/corpus.jsonl")).unwrap(),
            fs::read(tmp.path().join("b/corpus.jsonl")).unwrap()
        );
    }

    #[test]
    fn different_seed_differs() {
        let tmp = TempDir::new().unwrap();
        let zip = fixture(&tmp);
        let a = write_dataset(
            &build_nq_subset(&zip, 200, 7).unwrap(),
            &tmp.path().join("a"),
        )
        .unwrap();
        let b = write_dataset(
            &build_nq_subset(&zip, 200, 8).unwrap(),
            &tmp.path().join("b"),
        )
        .unwrap();
        assert_ne!(a.files, b.files);
    }

    #[test]
    fn size_is_exact() {
        let tmp = TempDir::new().unwrap();
        let ds = build(&tmp, 7);
        assert_eq!(ds.corpus.len(), 200);
        let ids: BTreeSet<&String> = ds.corpus.iter().map(|d| &d.id).collect();
        assert_eq!(ids.len(), 200);
    }

    #[test]
    fn all_relevant_docs_of_selected_queries_included() {
        let tmp = TempDir::new().unwrap();
        let ds = build(&tmp, 7);
        let ids: BTreeSet<&String> = ds.corpus.iter().map(|d| &d.id).collect();
        assert_eq!(ds.queries.len(), 20);
        for q in &ds.queries {
            let rels = ds.qrels.get(&q.id).expect("qrels for every selected query");
            assert!(rels.values().all(|&g| g > 0));
            for docid in rels.keys() {
                assert!(ids.contains(docid), "doc {docid} missing from corpus");
            }
        }
    }

    #[test]
    fn siblings_share_title_and_are_unjudged() {
        let tmp = TempDir::new().unwrap();
        let ds = build(&tmp, 7);
        let judged: BTreeSet<&String> = ds.qrels.values().flat_map(|rels| rels.keys()).collect();
        let rel_titles: BTreeSet<&String> = ds
            .corpus
            .iter()
            .filter(|d| judged.contains(&d.id))
            .map(|d| &d.title)
            .collect();
        let siblings: Vec<&Doc> = ds
            .corpus
            .iter()
            .filter(|d| rel_titles.contains(&d.title) && !judged.contains(&d.id))
            .collect();
        assert!(
            siblings.len() >= 30,
            "expected at least 3 unjudged siblings per title, got {}",
            siblings.len()
        );
        for doc in siblings {
            assert!(rel_titles.contains(&doc.title));
            assert!(!judged.contains(&doc.id));
        }
    }

    #[test]
    fn judged_share_at_most_40_percent() {
        let tmp = TempDir::new().unwrap();
        let ds = build(&tmp, 7);
        let judged: BTreeSet<&String> = ds.qrels.values().flat_map(|rels| rels.keys()).collect();
        assert!(judged.len() * 100 <= ds.corpus.len() * 40);
    }

    #[test]
    fn manifest_mismatch_fails() {
        let tmp = TempDir::new().unwrap();
        let ds = build(&tmp, 7);
        let dir = tmp.path().join("ds");
        let manifest = write_dataset(&ds, &dir).unwrap();
        let path = dir.join("manifest.json");
        check_manifest(&path, &manifest).unwrap();

        let mut tampered = manifest.clone();
        let hash = tampered.files.get_mut("qrels.tsv").unwrap();
        hash.replace_range(..1, if hash.starts_with('0') { "1" } else { "0" });
        let tampered_path = tmp.path().join("committed.json");
        fs::write(&tampered_path, serde_json::to_string(&tampered).unwrap()).unwrap();
        assert!(check_manifest(&tampered_path, &manifest).is_err());
    }

    #[test]
    fn write_then_load_roundtrips() {
        let tmp = TempDir::new().unwrap();
        let ds = build(&tmp, 7);
        let dir = tmp.path().join("ds");
        write_dataset(&ds, &dir).unwrap();
        let loaded = load_dataset(&dir).unwrap();
        assert_eq!(loaded.corpus, ds.corpus);
        assert_eq!(loaded.queries, ds.queries);
        assert_eq!(loaded.qrels, ds.qrels);
        assert_eq!(loaded.name, "ds");
    }

    #[test]
    fn oversized_entry_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let queries = "x".repeat(1000);
        let zip = write_zip(
            tmp.path().join("big.zip"),
            [
                ("nq/corpus.jsonl", ""),
                ("nq/queries.jsonl", &queries),
                ("nq/qrels/test.tsv", ""),
            ],
        );
        let caps = Caps {
            entry: 64,
            corpus: 4096,
            line: 64,
        };
        let err = build_nq_subset_with_caps(&zip, 1, 7, caps).unwrap_err();
        let EvalError::Parse(msg) = err else {
            panic!("expected a parse error, got {err}");
        };
        assert!(
            msg.contains("queries.jsonl") && msg.contains("cap"),
            "{msg}"
        );
    }

    #[test]
    fn oversized_corpus_line_is_rejected() {
        let tmp = TempDir::new().unwrap();
        let long = format!(r#"{{"_id":"d1","title":"t","text":"{}"}}"#, "x".repeat(200));
        let zip = write_zip(
            tmp.path().join("long-line.zip"),
            [
                ("nq/corpus.jsonl", &long),
                ("nq/queries.jsonl", ""),
                ("nq/qrels/test.tsv", ""),
            ],
        );
        let caps = Caps {
            entry: 4096,
            corpus: 4096,
            line: 64,
        };
        let err = build_nq_subset_with_caps(&zip, 1, 7, caps).unwrap_err();
        let EvalError::Parse(msg) = err else {
            panic!("expected a parse error, got {err}");
        };
        assert!(
            msg.contains("corpus.jsonl") && msg.contains("line"),
            "{msg}"
        );
    }
}
