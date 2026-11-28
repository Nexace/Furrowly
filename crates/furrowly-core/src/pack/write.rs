//! Pack writer: a deterministic `.fpack` built from pushed documents.
//!
//! Documents stream to `{out}.docs.tmp` as they are pushed; `finish` tars the
//! manifest and that file through zstd into `{out}.tmp`, then renames it to `out`.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};

use crate::docs::PackageRef;

use super::{
    DOCUMENTS_PATH, FORMAT_VERSION, MANIFEST_PATH, MAX_DOCUMENTS, MAX_LINE_BYTES,
    MAX_PACK_FILE_BYTES, MAX_UNCOMPRESSED_BYTES, PACK_FORMAT, PackDocument, PackError, PackFile,
    PackManifest, PackPackage, ZSTD_LEVEL, pack_id, parse_manifest, validate_document,
};

/// Manifest fields the caller supplies; the rest are derived or fixed.
#[derive(Debug, Clone)]
pub struct PackMeta {
    pub name: String,
    pub title: String,
    pub description: String,
    pub pack_version: String,
    pub author: Option<String>,
    pub license: Option<String>,
    pub created_at: i64,
}

#[derive(Debug, Clone)]
pub struct WriteReport {
    pub path: PathBuf,
    pub pack_id: String,
    pub documents: u64,
    pub uncompressed_bytes: u64,
    pub file_bytes: u64,
}

/// Refuse a pack that would exceed the documented import limits.
pub fn check_push_limits(documents: u64, uncompressed_bytes: u64) -> Result<(), PackError> {
    if documents > MAX_DOCUMENTS {
        return Err(super::limit(format!("more than {MAX_DOCUMENTS} documents")));
    }
    if uncompressed_bytes > MAX_UNCOMPRESSED_BYTES {
        return Err(super::limit(format!(
            "uncompressed_bytes over {MAX_UNCOMPRESSED_BYTES}"
        )));
    }
    Ok(())
}

/// A pack being written; refuses to overwrite an existing file.
pub struct PackWriter {
    out: PathBuf,
    docs_tmp: PathBuf,
    pack_tmp: PathBuf,
    docs: Option<File>,
    hasher: blake3::Hasher,
    documents: u64,
    uncompressed_bytes: u64,
    packages: HashSet<PackageRef>,
    #[cfg(test)]
    fail_before_rename: bool,
}

impl PackWriter {
    pub fn create(out: &Path) -> Result<PackWriter, PackError> {
        if out.exists() {
            return Err(PackError::Exists(out.to_path_buf()));
        }
        let docs_tmp = temp_path(out, ".docs.tmp");
        let docs = create_new(&docs_tmp, true)?;
        Ok(PackWriter {
            out: out.to_path_buf(),
            docs_tmp,
            pack_tmp: temp_path(out, ".tmp"),
            docs: Some(docs),
            hasher: blake3::Hasher::new(),
            documents: 0,
            uncompressed_bytes: 0,
            packages: HashSet::new(),
            #[cfg(test)]
            fail_before_rename: false,
        })
    }

    pub fn push(&mut self, doc: &PackDocument) -> Result<(), PackError> {
        // The pack's manifest package list is not known yet, so accept the
        // packages of documents pushed so far plus this document's own.
        let mut packages = self.packages.clone();
        if let Some(p) = &doc.package {
            packages.insert(p.clone());
        }
        let valid = validate_document(doc.clone(), crate::store::now(), &packages)?;
        let line = serde_json::to_vec(&PackDocument {
            url: valid.url.to_string(),
            title: valid.title,
            markdown: valid.markdown,
            text: valid.text,
            fetched_at: valid.fetched_at,
            package: valid.package.clone(),
        })
        .map_err(|e| super::malformed(format!("document: {e}")))?;
        if line.len() + 1 > MAX_LINE_BYTES {
            return Err(super::limit(format!(
                "document line over {MAX_LINE_BYTES} bytes"
            )));
        }
        check_push_limits(
            self.documents + 1,
            self.uncompressed_bytes + line.len() as u64 + 1,
        )?;
        {
            let docs = self.docs.as_mut().ok_or_else(poisoned)?;
            let written = docs.write_all(&line).and_then(|()| docs.write_all(b"\n"));
            if let Err(e) = written {
                // A partial line would leave the manifest hash out of step with
                // the file, so refuse every later push and finish.
                self.docs = None;
                return Err(io_error(e));
            }
        }
        self.hasher.update(&line);
        self.hasher.update(b"\n");
        self.documents += 1;
        self.uncompressed_bytes += line.len() as u64 + 1;
        self.packages.extend(valid.package);
        Ok(())
    }

    pub fn finish(
        mut self,
        meta: &PackMeta,
        packages: Vec<PackPackage>,
    ) -> Result<WriteReport, PackError> {
        let mut docs = self.docs.take().ok_or_else(poisoned)?;
        docs.flush().map_err(io_error)?;
        docs.seek(io::SeekFrom::Start(0)).map_err(io_error)?;

        // A document package the manifest omits makes the pack fail import.
        for p in &self.packages {
            let listed = packages
                .iter()
                .any(|q| q.ecosystem == p.ecosystem && q.name == p.name && q.version == p.version);
            if !listed {
                return Err(super::malformed(format!(
                    "package {p} not listed in the manifest"
                )));
            }
        }

        let manifest = PackManifest {
            format: PACK_FORMAT.into(),
            format_version: FORMAT_VERSION,
            name: meta.name.clone(),
            title: meta.title.clone(),
            // CRLF would fail manifest validation (control characters) on import.
            description: meta.description.replace("\r\n", "\n"),
            pack_version: meta.pack_version.clone(),
            created_at: meta.created_at,
            created_by: concat!("furrowly ", env!("CARGO_PKG_VERSION")).into(),
            author: meta.author.clone(),
            license: meta.license.clone(),
            documents: self.documents,
            uncompressed_bytes: self.uncompressed_bytes,
            packages,
            files: vec![PackFile {
                path: DOCUMENTS_PATH.into(),
                bytes: self.uncompressed_bytes,
                blake3: self.hasher.finalize().to_hex().to_string(),
            }],
        };
        let manifest_bytes = serde_json::to_vec(&manifest)
            .map_err(|e| super::malformed(format!("manifest: {e}")))?;
        // Fail here rather than write a pack that cannot be imported.
        parse_manifest(&manifest_bytes)?;

        let file = create_new(&self.pack_tmp, false)?;
        let mut encoder = zstd::stream::write::Encoder::new(file, ZSTD_LEVEL).map_err(io_error)?;
        {
            let mut tar = tar::Builder::new(&mut encoder);
            append(
                &mut tar,
                MANIFEST_PATH,
                &manifest_bytes[..],
                manifest_bytes.len() as u64,
                meta.created_at,
            )?;
            append(
                &mut tar,
                DOCUMENTS_PATH,
                &mut docs,
                self.uncompressed_bytes,
                meta.created_at,
            )?;
            tar.finish().map_err(io_error)?;
        }
        drop(docs);
        drop(encoder.finish().map_err(io_error)?);

        let file_bytes = fs::metadata(&self.pack_tmp).map_err(io_error)?.len();
        if file_bytes > MAX_PACK_FILE_BYTES {
            return Err(super::limit(format!(
                "pack file over {MAX_PACK_FILE_BYTES} bytes"
            )));
        }
        #[cfg(test)]
        if self.fail_before_rename {
            return Err(PackError::Io("test: forced failure before rename".into()));
        }
        fs::rename(&self.pack_tmp, &self.out).map_err(io_error)?;
        let _ = fs::remove_file(&self.docs_tmp);

        Ok(WriteReport {
            path: self.out.clone(),
            pack_id: pack_id(&manifest_bytes),
            documents: self.documents,
            uncompressed_bytes: self.uncompressed_bytes,
            file_bytes,
        })
    }
}

impl Drop for PackWriter {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.docs_tmp);
        let _ = fs::remove_file(&self.pack_tmp);
    }
}

fn temp_path(out: &Path, suffix: &str) -> PathBuf {
    let mut name = out.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Create a brand-new file; `create_new` neither follows a planted symlink nor
/// truncates another writer's file.
fn create_new(path: &Path, read: bool) -> Result<File, PackError> {
    OpenOptions::new()
        .read(read)
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                PackError::Exists(path.to_path_buf())
            } else {
                io_error(e)
            }
        })
}

fn poisoned() -> PackError {
    PackError::Io("pack writer is closed after a failed write".into())
}

fn io_error(e: io::Error) -> PackError {
    PackError::Io(e.to_string())
}

/// Append one regular file with fixed metadata so the output is deterministic.
fn append<W: Write, R: Read>(
    tar: &mut tar::Builder<W>,
    path: &str,
    data: R,
    size: u64,
    mtime: i64,
) -> Result<(), PackError> {
    let mut header = tar::Header::new_ustar();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(size);
    header.set_mode(0o644);
    header.set_mtime(u64::try_from(mtime).unwrap_or(0));
    header.set_uid(0);
    header.set_gid(0);
    header.set_username("").map_err(io_error)?;
    header.set_groupname("").map_err(io_error)?;
    tar.append_data(&mut header, path, data).map_err(io_error)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Read;
    use std::path::Path;

    use super::*;
    use crate::docs::{Ecosystem, PackageRef};
    use crate::pack::{
        DOCUMENTS_PATH, MANIFEST_PATH, MAX_DOCUMENTS, MAX_FIELD_BYTES, MAX_TITLE_CHARS,
        MAX_UNCOMPRESSED_BYTES, PackDocument, PackError, PackPackage, pack_id, parse_manifest,
    };

    fn meta() -> PackMeta {
        PackMeta {
            name: "rust-ecosystem".into(),
            title: "Rust ecosystem".into(),
            description: "line one\r\nline two".into(),
            pack_version: "1.0.0".into(),
            author: Some("Ada".into()),
            license: Some("MIT OR Apache-2.0".into()),
            created_at: 1_764_288_000,
        }
    }

    fn package() -> PackPackage {
        PackPackage {
            ecosystem: Ecosystem::Crates,
            name: "serde".into(),
            version: "1.0.210".into(),
            source: "docs.rs rustdoc-json".into(),
        }
    }

    fn pkg() -> PackageRef {
        PackageRef {
            ecosystem: Ecosystem::Crates,
            name: "serde".into(),
            version: "1.0.210".into(),
        }
    }

    fn doc() -> PackDocument {
        PackDocument {
            url: "HTTPS://Docs.RS/serde/latest/serde/?utm_source=x#frag".into(),
            title: "serde".into(),
            markdown: "# serde".into(),
            text: "serde".into(),
            fetched_at: 1_764_288_000,
            package: Some(pkg()),
        }
    }

    fn doc2() -> PackDocument {
        PackDocument {
            url: "https://docs.rs/serde/1.0.210/serde/".into(),
            title: "serde 1.0.210".into(),
            markdown: "# serde 1.0.210".into(),
            text: "serde 1.0.210".into(),
            fetched_at: 1_764_288_100,
            package: None,
        }
    }

    fn write_pack(out: &Path) -> WriteReport {
        let mut w = PackWriter::create(out).unwrap();
        w.push(&doc()).unwrap();
        w.push(&doc2()).unwrap();
        w.finish(&meta(), vec![package()]).unwrap()
    }

    fn tar_of(out: &Path) -> Vec<u8> {
        zstd::decode_all(fs::read(out).unwrap().as_slice()).unwrap()
    }

    fn entries(tar: &[u8]) -> Vec<(String, Vec<u8>)> {
        let mut archive = tar::Archive::new(tar);
        archive
            .entries()
            .unwrap()
            .map(|entry| {
                let mut entry = entry.unwrap();
                let name = entry.path().unwrap().to_string_lossy().into_owned();
                let mut data = Vec::new();
                entry.read_to_end(&mut data).unwrap();
                (name, data)
            })
            .collect()
    }

    fn dir_is_empty(dir: &Path) -> bool {
        fs::read_dir(dir).unwrap().next().is_none()
    }

    #[test]
    fn written_pack_has_manifest_then_documents() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("pack.fpack");
        let report = write_pack(&out);
        assert_eq!(report.path, out);
        assert_eq!(report.documents, 2);
        assert_eq!(report.file_bytes, fs::metadata(&out).unwrap().len());

        let tar = tar_of(&out);
        let got = entries(&tar);
        let names: Vec<&str> = got.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, [MANIFEST_PATH, DOCUMENTS_PATH]);

        let manifest_bytes = &got[0].1;
        let manifest = parse_manifest(manifest_bytes).unwrap();
        assert_eq!(
            manifest.description, "line one\nline two",
            "CRLF normalised"
        );
        assert_eq!(manifest.documents, 2);
        assert_eq!(manifest.uncompressed_bytes, got[1].1.len() as u64);
        assert_eq!(
            manifest.files[0].blake3,
            blake3::hash(&got[1].1).to_hex().to_string()
        );
        assert_eq!(
            manifest.created_by,
            concat!("furrowly ", env!("CARGO_PKG_VERSION"))
        );
        assert_eq!(report.uncompressed_bytes, got[1].1.len() as u64);
        assert_eq!(report.pack_id, pack_id(manifest_bytes));

        let docs = String::from_utf8(got[1].1.clone()).unwrap();
        let lines: Vec<&str> = docs.split('\n').collect();
        assert_eq!(lines.len(), 3, "two lines and a trailing newline");
        assert_eq!(lines[2], "");
        let first: PackDocument = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(first.url, "https://docs.rs/serde/latest/serde/");
        assert_eq!(first.package, Some(pkg()));

        let mut archive = tar::Archive::new(tar.as_slice());
        let mut it = archive.entries().unwrap();
        let entry = it.next().unwrap().unwrap();
        assert_eq!(entry.header().mode().unwrap(), 0o644);
        assert_eq!(entry.header().mtime().unwrap(), meta().created_at as u64);
        assert_eq!(entry.header().uid().unwrap(), 0);
        assert_eq!(entry.header().gid().unwrap(), 0);
    }

    #[test]
    fn refuses_existing_output() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("pack.fpack");
        fs::write(&out, b"mine").unwrap();
        match PackWriter::create(&out) {
            Err(PackError::Exists(p)) => assert_eq!(p, out),
            Err(e) => panic!("expected Exists, got {e:?}"),
            Ok(_) => panic!("created writer over an existing file"),
        }
        assert_eq!(fs::read(&out).unwrap(), b"mine");
    }

    #[test]
    fn rejects_invalid_document_on_push() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("pack.fpack");
        let mut w = PackWriter::create(&out).unwrap();
        let mut bad = doc();
        bad.url = "file:///etc/passwd".into();
        assert!(matches!(w.push(&bad), Err(PackError::Malformed(_))));
        drop(w);
        assert!(!out.exists());
        assert!(dir_is_empty(dir.path()));
    }

    #[test]
    fn push_rejects_over_limit_documents() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("pack.fpack");
        let mut w = PackWriter::create(&out).unwrap();

        let mut d = doc();
        d.title = "t".repeat(MAX_TITLE_CHARS + 1);
        assert!(matches!(w.push(&d), Err(PackError::Limit(_))), "title");

        let mut d = doc();
        d.markdown = "m".repeat(MAX_FIELD_BYTES + 1);
        assert!(matches!(w.push(&d), Err(PackError::Limit(_))), "markdown");

        let mut d = doc();
        d.text = "t".repeat(MAX_FIELD_BYTES + 1);
        assert!(matches!(w.push(&d), Err(PackError::Limit(_))), "text");

        // Within the field limit, but JSON control-character escapes push the
        // serialized line past MAX_LINE_BYTES.
        let mut d = doc();
        d.markdown = "\u{1}".repeat(MAX_FIELD_BYTES);
        assert!(matches!(w.push(&d), Err(PackError::Limit(_))), "line");

        // Rejected pushes leave the writer usable.
        w.push(&doc()).unwrap();
        w.finish(&meta(), vec![package()]).unwrap();
    }

    #[test]
    fn temp_files_removed_on_drop_and_error() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("pack.fpack");
        {
            let mut w = PackWriter::create(&out).unwrap();
            w.push(&doc()).unwrap();
        }
        assert!(!out.exists());
        assert!(dir_is_empty(dir.path()));

        // finish fails validation after the documents temp file exists.
        let mut w = PackWriter::create(&out).unwrap();
        w.push(&doc()).unwrap();
        let mut bad = meta();
        bad.description = "a\rb".into();
        assert!(matches!(
            w.finish(&bad, vec![package()]),
            Err(PackError::Malformed(_))
        ));
        assert!(!out.exists());
        assert!(dir_is_empty(dir.path()));
    }

    #[test]
    fn failed_write_poisons_the_writer() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("pack.fpack");
        let mut w = PackWriter::create(&out).unwrap();
        // A read-only handle makes the line write fail deterministically.
        w.docs = Some(File::open(&w.docs_tmp).unwrap());
        assert!(matches!(w.push(&doc()), Err(PackError::Io(_))));
        assert!(matches!(w.push(&doc()), Err(PackError::Io(_))), "poisoned");
        assert!(matches!(
            w.finish(&meta(), vec![package()]),
            Err(PackError::Io(_))
        ));
        assert!(!out.exists());
        assert!(dir_is_empty(dir.path()));
    }

    #[test]
    fn temp_files_removed_when_finish_fails_after_pack_temp_exists() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("pack.fpack");
        let mut w = PackWriter::create(&out).unwrap();
        w.push(&doc()).unwrap();
        w.fail_before_rename = true;
        assert!(matches!(
            w.finish(&meta(), vec![package()]),
            Err(PackError::Io(_))
        ));
        assert!(!out.exists());
        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert!(leftovers.is_empty(), "leftovers: {leftovers:?}");
    }

    #[test]
    fn tar_headers_are_ustar() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("pack.fpack");
        write_pack(&out);
        let tar = tar_of(&out);
        let mut archive = tar::Archive::new(tar.as_slice());
        let mut headers = 0;
        for entry in archive.entries().unwrap() {
            let entry = entry.unwrap();
            assert_eq!(&entry.header().as_bytes()[257..263], b"ustar\0");
            headers += 1;
        }
        assert_eq!(headers, 2, "manifest and documents");
    }

    #[test]
    fn deterministic_for_same_input() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.fpack");
        let b = dir.path().join("b.fpack");
        let ra = write_pack(&a);
        let rb = write_pack(&b);
        assert_eq!(ra.pack_id, rb.pack_id);
        assert_eq!(ra.file_bytes, rb.file_bytes);
        assert_eq!(fs::read(&a).unwrap(), fs::read(&b).unwrap());
    }

    #[test]
    fn enforces_document_and_size_limits() {
        assert!(check_push_limits(0, 0).is_ok());
        assert!(check_push_limits(MAX_DOCUMENTS, MAX_UNCOMPRESSED_BYTES).is_ok());
        assert!(matches!(
            check_push_limits(MAX_DOCUMENTS + 1, 0),
            Err(PackError::Limit(_))
        ));
        assert!(matches!(
            check_push_limits(0, MAX_UNCOMPRESSED_BYTES + 1),
            Err(PackError::Limit(_))
        ));
    }
}
