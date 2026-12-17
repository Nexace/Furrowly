//! Pack reader: verifies a hostile `.fpack` while streaming it, in bounded memory.
//!
//! The tar is iterated in raw mode, so a GNU long-name or PAX header is an entry of
//! its own (and rejected) rather than buffered and applied to the entry after it.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek};
use std::path::Path;

use tar::EntryType;

use super::{
    DOCUMENTS_PATH, MANIFEST_PATH, MAX_LINE_BYTES, MAX_MANIFEST_BYTES, MAX_PACK_FILE_BYTES,
    PackDocument, PackError, PackManifest, ValidDocument, limit, malformed, pack_id,
    parse_manifest, validate_document,
};
use crate::archive::{ArchiveError, archive_error, zstd_decoder};
use crate::docs::PackageRef;

const ZSTD_MAGIC: [u8; 4] = [0x28, 0xB5, 0x2F, 0xFD];
/// Decode budget beyond the entry data: tar headers, padding and end-of-archive blocks.
const TAR_SLACK: u64 = 64 * 1024;

/// What `read_documents` verified.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyReport {
    pub documents: u64,
    pub uncompressed_bytes: u64,
}

pub fn check_file_size(len: u64) -> Result<(), PackError> {
    if len > MAX_PACK_FILE_BYTES {
        return Err(limit(format!("pack file over {MAX_PACK_FILE_BYTES} bytes")));
    }
    Ok(())
}

/// The manifest and the pack id (blake3 of its exact bytes). Reads only the first entry.
pub fn read_manifest(path: &Path) -> Result<(PackManifest, String), PackError> {
    let mut archive = open(path, MAX_MANIFEST_BYTES + TAR_SLACK)?;
    let mut entries = archive
        .entries()
        .map_err(|e| read_error(e, false))?
        .raw(true);
    let (m, bytes) = next_manifest(&mut entries)?;
    Ok((m, pack_id(&bytes)))
}

/// Stream every document through `validate_document` into `f`, then verify the count,
/// byte length and blake3 against `manifest`. `f` can see documents of a pack that
/// fails later, so callers make a first pass with a no-op `f`.
pub fn read_documents(
    path: &Path,
    manifest: &PackManifest,
    now: i64,
    f: &mut dyn FnMut(ValidDocument) -> Result<(), PackError>,
) -> Result<VerifyReport, PackError> {
    let declared = manifest
        .files
        .first()
        .ok_or_else(|| malformed("manifest lists no files"))?;
    let cap = (MAX_MANIFEST_BYTES + TAR_SLACK).saturating_add(declared.bytes);
    let mut archive = open(path, cap)?;
    let mut entries = archive
        .entries()
        .map_err(|e| read_error(e, false))?
        .raw(true);
    // The file may have changed since `read_manifest`.
    if next_manifest(&mut entries)?.0 != *manifest {
        return Err(integrity("manifest differs from the one read before"));
    }

    let entry = entries
        .next()
        .ok_or_else(|| malformed(format!("missing {DOCUMENTS_PATH}")))?
        .map_err(|e| read_error(e, true))?;
    check_entry(&entry, DOCUMENTS_PATH)?;
    if entry.size() != declared.bytes {
        return Err(integrity(format!(
            "{DOCUMENTS_PATH} is {} bytes but the manifest says {}",
            entry.size(),
            declared.bytes
        )));
    }

    let packages: HashSet<PackageRef> = manifest
        .packages
        .iter()
        .map(|p| PackageRef {
            ecosystem: p.ecosystem,
            name: p.name.clone(),
            version: p.version.clone(),
        })
        .collect();
    let mut reader = BufReader::with_capacity(64 * 1024, entry);
    let mut hasher = blake3::Hasher::new();
    let mut urls: HashSet<[u8; 32]> = HashSet::new();
    let (mut documents, mut bytes) = (0u64, 0u64);
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = reader
            .by_ref()
            .take(MAX_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .map_err(|e| read_error(e, true))?;
        if n == 0 {
            break;
        }
        if n > MAX_LINE_BYTES {
            return Err(limit(format!("document line over {MAX_LINE_BYTES} bytes")));
        }
        hasher.update(&line);
        bytes += n as u64;
        documents += 1;
        if documents > manifest.documents {
            return Err(integrity(format!(
                "more documents than the {} the manifest lists",
                manifest.documents
            )));
        }
        let doc: PackDocument = serde_json::from_slice(&line)
            .map_err(|e| malformed(format!("document {documents}: {e}")))?;
        let doc = validate_document(doc, now, &packages)?;
        if !urls.insert(*blake3::hash(doc.url.as_str().as_bytes()).as_bytes()) {
            return Err(malformed(format!("duplicate document URL {}", doc.url)));
        }
        f(doc)?;
    }
    drop(reader);

    if bytes != declared.bytes {
        return Err(integrity(format!(
            "{DOCUMENTS_PATH} ended after {bytes} of {} bytes",
            declared.bytes
        )));
    }
    if documents != manifest.documents {
        return Err(integrity(format!(
            "{documents} documents but the manifest lists {}",
            manifest.documents
        )));
    }
    if hasher.finalize().to_hex().as_str() != declared.blake3 {
        return Err(integrity(format!("{DOCUMENTS_PATH} blake3 mismatch")));
    }
    if let Some(next) = entries.next() {
        next.map_err(|e| read_error(e, true))?;
        return Err(malformed(format!(
            "unexpected entry after {DOCUMENTS_PATH}"
        )));
    }

    // Only zeros may follow the end-of-archive block. Reading to the end also applies the
    // decode cap to trailing data and checks the zstd frames.
    let mut rest = archive.into_inner();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = rest.read(&mut buf).map_err(|e| read_error(e, true))?;
        if n == 0 {
            break;
        }
        if buf[..n].iter().any(|&b| b != 0) {
            return Err(malformed("data after the end of the archive"));
        }
    }
    Ok(VerifyReport {
        documents,
        uncompressed_bytes: bytes,
    })
}

fn integrity(msg: impl Into<String>) -> PackError {
    PackError::Integrity(msg.into())
}

fn io_error(e: io::Error) -> PackError {
    PackError::Io(e.to_string())
}

/// `path` as a tar inside a zstd stream that decodes to at most `max_out` bytes.
fn open(path: &Path, max_out: u64) -> Result<tar::Archive<impl Read>, PackError> {
    let mut file = File::open(path).map_err(io_error)?;
    check_file_size(file.metadata().map_err(io_error)?.len())?;
    let mut magic = [0u8; 4];
    file.read_exact(&mut magic).map_err(|e| match e.kind() {
        io::ErrorKind::UnexpectedEof => PackError::NotAPack,
        _ => io_error(e),
    })?;
    if magic != ZSTD_MAGIC {
        return Err(PackError::NotAPack);
    }
    file.rewind().map_err(io_error)?;
    let decoder =
        zstd_decoder(BufReader::new(file), max_out).map_err(|e| PackError::Io(e.to_string()))?;
    Ok(tar::Archive::new(decoder))
}

/// Over the decode cap is `Limit`; any other failure before the manifest is read means
/// the file is not a pack.
fn read_error(e: io::Error, after_manifest: bool) -> PackError {
    match archive_error(&e) {
        Some(ArchiveError::TooLarge { limit: n }) => {
            limit(format!("pack decompresses to more than {n} bytes"))
        }
        _ if after_manifest => malformed(format!("corrupt pack: {e}")),
        _ => PackError::NotAPack,
    }
}

/// The first entry: `manifest.json`, parsed and validated, with its exact bytes.
fn next_manifest<R: Read>(
    entries: &mut tar::Entries<'_, R>,
) -> Result<(PackManifest, Vec<u8>), PackError> {
    let mut entry = entries
        .next()
        .ok_or(PackError::NotAPack)?
        .map_err(|e| read_error(e, false))?;
    check_entry(&entry, MANIFEST_PATH)?;
    if entry.size() > MAX_MANIFEST_BYTES {
        return Err(limit(format!("manifest over {MAX_MANIFEST_BYTES} bytes")));
    }
    let mut bytes = Vec::new();
    entry
        .read_to_end(&mut bytes)
        .map_err(|e| read_error(e, false))?;
    Ok((parse_manifest(&bytes)?, bytes))
}

/// A regular file whose header name is exactly `name`.
fn check_entry<R: Read>(entry: &tar::Entry<'_, R>, name: &str) -> Result<(), PackError> {
    let kind = entry.header().entry_type();
    let path = entry.path_bytes();
    if kind != EntryType::Regular || path.as_ref() != name.as_bytes() {
        return Err(malformed(format!(
            "expected regular file {name}, found {kind:?} {:?}",
            String::from_utf8_lossy(&path)
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::io::Write;
    use std::time::{Duration, Instant};

    use tar::{EntryType, Header};

    use super::*;
    use crate::docs::{Ecosystem, PackageRef};
    use crate::pack::{
        DOCUMENTS_PATH, FORMAT_VERSION, MANIFEST_PATH, MAX_LINE_BYTES, MAX_MANIFEST_BYTES,
        MAX_PACK_FILE_BYTES, PACK_FORMAT, PackDocument, PackFile, PackPackage, pack_id,
    };

    const NOW: i64 = 1_800_000_000;
    const MIB: usize = 1024 * 1024;

    type Entry<'a> = (&'a [u8], EntryType, &'a [u8]);

    /// A tar whose header names are written verbatim (`set_path` refuses `..`).
    fn raw_tar(entries: &[Entry]) -> Vec<u8> {
        let mut b = tar::Builder::new(Vec::new());
        for (name, kind, data) in entries {
            let mut h = Header::new_gnu();
            h.set_entry_type(*kind);
            h.set_size(data.len() as u64);
            h.set_mode(0o644);
            h.as_old_mut().name[..name.len()].copy_from_slice(name);
            h.set_cksum();
            b.append(&h, *data).expect("append");
        }
        b.into_inner().expect("tar")
    }

    fn compress(bytes: &[u8]) -> Vec<u8> {
        zstd::encode_all(bytes, 1).expect("zstd")
    }

    /// Arbitrary tar entries through zstd, independent of `PackWriter`.
    fn raw_pack(entries: &[Entry]) -> Vec<u8> {
        compress(&raw_tar(entries))
    }

    fn pkg() -> PackageRef {
        PackageRef {
            ecosystem: Ecosystem::Crates,
            name: "serde".into(),
            version: "1.0.210".into(),
        }
    }

    /// A valid manifest describing `docs`.
    fn manifest(docs: &[u8], count: u64) -> PackManifest {
        PackManifest {
            format: PACK_FORMAT.into(),
            format_version: FORMAT_VERSION,
            name: "test-pack".into(),
            title: "Test".into(),
            description: String::new(),
            pack_version: "1.0.0".into(),
            created_at: 1_764_288_000,
            created_by: "furrowly test".into(),
            author: None,
            license: None,
            documents: count,
            uncompressed_bytes: docs.len() as u64,
            packages: vec![PackPackage {
                ecosystem: Ecosystem::Crates,
                name: "serde".into(),
                version: "1.0.210".into(),
                source: "docs.rs".into(),
            }],
            files: vec![PackFile {
                path: DOCUMENTS_PATH.into(),
                bytes: docs.len() as u64,
                blake3: blake3::hash(docs).to_hex().to_string(),
            }],
        }
    }

    fn doc(url: &str) -> PackDocument {
        PackDocument {
            url: url.into(),
            title: "Title".into(),
            markdown: "# Body".into(),
            text: "Body".into(),
            fetched_at: 1_764_288_000,
            package: Some(pkg()),
        }
    }

    fn docs(urls: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        for u in urls {
            out.extend(serde_json::to_vec(&doc(u)).expect("json"));
            out.push(b'\n');
        }
        out
    }

    fn manifest_bytes(m: &PackManifest) -> Vec<u8> {
        serde_json::to_vec(m).expect("json")
    }

    /// A well-formed pack: `m` then `docs`.
    fn pack(m: &PackManifest, docs: &[u8]) -> Vec<u8> {
        raw_pack(&[
            (
                MANIFEST_PATH.as_bytes(),
                EntryType::Regular,
                &manifest_bytes(m),
            ),
            (DOCUMENTS_PATH.as_bytes(), EntryType::Regular, docs),
        ])
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        path: std::path::PathBuf,
    }

    fn file(bytes: &[u8]) -> Fixture {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.fpack");
        fs::write(&path, bytes).expect("write");
        Fixture { _dir: dir, path }
    }

    /// `read_documents` on `bytes`, with the URLs the callback saw.
    fn read(bytes: &[u8], m: &PackManifest) -> (Result<VerifyReport, PackError>, Vec<String>) {
        let f = file(bytes);
        let mut seen = Vec::new();
        let r = read_documents(&f.path, m, NOW, &mut |d| {
            seen.push(d.url.to_string());
            Ok(())
        });
        (r, seen)
    }

    fn manifest_of(bytes: &[u8]) -> Result<(PackManifest, String), PackError> {
        read_manifest(&file(bytes).path)
    }

    fn canonical(u: &str) -> String {
        crate::urlnorm::canonicalize(u).expect("url").to_string()
    }

    const A: &str = "https://example.com/a";
    const B: &str = "https://example.com/b";
    const C: &str = "https://example.com/c";

    #[test]
    fn reads_valid_pack() {
        let d = docs(&[A, B]);
        let m = manifest(&d, 2);
        let bytes = pack(&m, &d);

        let (got, id) = manifest_of(&bytes).expect("manifest");
        assert_eq!(got, m);
        assert_eq!(id, pack_id(&manifest_bytes(&m)));

        // Two passes over the same file see the same documents.
        for _ in 0..2 {
            let (r, seen) = read(&bytes, &m);
            let r = r.expect("documents");
            assert_eq!(
                r,
                VerifyReport {
                    documents: 2,
                    uncompressed_bytes: d.len() as u64
                }
            );
            assert_eq!(seen, [canonical(A), canonical(B)]);
        }

        // An empty documents file is a valid pack.
        let m0 = manifest(b"", 0);
        let (r, seen) = read(&pack(&m0, b""), &m0);
        assert_eq!(r.expect("empty").documents, 0);
        assert!(seen.is_empty());

        // PackWriter output reads back.
        let dir = tempfile::tempdir().expect("tempdir");
        let out = dir.path().join("w.fpack");
        let mut w = crate::pack::write::PackWriter::create(&out).expect("create");
        w.push(&doc(A)).expect("push");
        w.push(&doc(B)).expect("push");
        let report = w
            .finish(
                &crate::pack::write::PackMeta {
                    name: "written".into(),
                    title: "Written".into(),
                    description: String::new(),
                    pack_version: "1.0.0".into(),
                    author: None,
                    license: None,
                    created_at: 1_764_288_000,
                },
                manifest(b"", 0).packages,
            )
            .expect("finish");
        let (wm, wid) = read_manifest(&out).expect("written manifest");
        assert_eq!(wid, report.pack_id);
        let mut n = 0;
        let r = read_documents(&out, &wm, NOW, &mut |_| {
            n += 1;
            Ok(())
        })
        .expect("written documents");
        assert_eq!((r.documents, n), (2, 2));
    }

    #[test]
    fn not_zstd_is_not_a_pack() {
        let d = docs(&[A]);
        let m = manifest(&d, 1);
        let mb = manifest_bytes(&m);
        let plain_tar = raw_tar(&[
            (MANIFEST_PATH.as_bytes(), EntryType::Regular, &mb),
            (DOCUMENTS_PATH.as_bytes(), EntryType::Regular, &d),
        ]);
        let cases: [(&str, Vec<u8>); 7] = [
            (
                "random bytes",
                b"definitely not a furrowly pack file".to_vec(),
            ),
            ("plain tar", plain_tar),
            (
                "zip",
                b"PK\x03\x04\x14\0\0\0\x08\0rest of a zip file".to_vec(),
            ),
            ("empty file", Vec::new()),
            ("short magic", vec![0x28, 0xB5, 0x2F]),
            (
                "zstd magic then garbage",
                [&[0x28, 0xB5, 0x2F, 0xFD][..], &[0xFF; 64]].concat(),
            ),
            ("zstd but not a tar", compress(&[b'x'; 2048])),
        ];
        for (what, bytes) in cases {
            let r = manifest_of(&bytes);
            assert!(matches!(r, Err(PackError::NotAPack)), "{what}: {r:?}");
            let (r, seen) = read(&bytes, &m);
            assert!(matches!(r, Err(PackError::NotAPack)), "{what}: {r:?}");
            assert!(seen.is_empty(), "{what}");
        }
    }

    #[test]
    fn oversize_file_rejected() {
        assert!(matches!(
            check_file_size(MAX_PACK_FILE_BYTES + 1),
            Err(PackError::Limit(_))
        ));
        assert!(check_file_size(MAX_PACK_FILE_BYTES).is_ok());
    }

    #[test]
    fn entry_rules() {
        let d = docs(&[A]);
        let m = manifest(&d, 1);
        let mb = manifest_bytes(&m);
        let (mp, dp) = (MANIFEST_PATH.as_bytes(), DOCUMENTS_PATH.as_bytes());
        let reg = EntryType::Regular;
        let manifest_entry: Entry = (mp, reg, &mb);
        let docs_entry: Entry = (dp, reg, &d);
        let long_name = EntryType::GNULongName;
        let pax = EntryType::XHeader;
        let pax_path: &[u8] = b"22 path=manifest.json\n";
        let pax_size: &[u8] = b"11 size=10\n";

        let empty: &[u8] = b"";
        let extra: Entry = (b"extra.txt", reg, b"x");

        // A bad first entry: `read_manifest` fails too.
        let bad_manifest: Vec<(&str, Vec<Entry>)> = vec![
            (
                "symlink manifest",
                vec![(mp, EntryType::Symlink, empty), docs_entry],
            ),
            (
                "directory manifest",
                vec![(mp, EntryType::Directory, empty), docs_entry],
            ),
            (
                "./manifest.json",
                vec![(b"./manifest.json", reg, &mb), docs_entry],
            ),
            (
                "../manifest.json",
                vec![(b"../manifest.json", reg, &mb), docs_entry],
            ),
            ("documents first", vec![docs_entry, manifest_entry]),
            (
                "GNU long name smuggles manifest.json",
                vec![
                    (b"././@LongLink", long_name, b"manifest.json\0"),
                    (b"x", reg, &mb),
                    docs_entry,
                ],
            ),
            (
                "PAX path smuggles manifest.json",
                vec![(b"pax", pax, pax_path), (b"x", reg, &mb), docs_entry],
            ),
            (
                "PAX header before manifest",
                vec![(b"pax", pax, pax_size), manifest_entry, docs_entry],
            ),
        ];
        // A bad second entry: caught before any document is read.
        let bad_documents: Vec<(&str, Vec<Entry>)> = vec![
            ("missing documents", vec![manifest_entry]),
            (
                "symlink documents",
                vec![manifest_entry, (dp, EntryType::Symlink, empty)],
            ),
            (
                "directory documents",
                vec![manifest_entry, (dp, EntryType::Directory, empty)],
            ),
            (
                "./documents.jsonl",
                vec![manifest_entry, (b"./documents.jsonl", reg, &d)],
            ),
            (
                "GNU long name before documents",
                vec![
                    manifest_entry,
                    (b"././@LongLink", long_name, b"documents.jsonl\0"),
                    (b"y", reg, &d),
                ],
            ),
            (
                "PAX size before documents",
                vec![manifest_entry, (b"pax", pax, pax_size), docs_entry],
            ),
        ];
        for (what, entries) in bad_manifest.iter().chain(&bad_documents) {
            let bytes = raw_pack(entries);
            let (r, seen) = read(&bytes, &m);
            assert!(matches!(r, Err(PackError::Malformed(_))), "{what}: {r:?}");
            assert!(seen.is_empty(), "{what}: callback ran");
            let r = manifest_of(&bytes);
            if bad_manifest.iter().any(|(w, _)| w == what) {
                assert!(matches!(r, Err(PackError::Malformed(_))), "{what}: {r:?}");
            } else {
                assert!(r.is_ok(), "{what}: {r:?}");
            }
        }

        // Anything after the documents only shows once they have streamed, so the
        // callback saw the (validated) documents; a no-op first pass catches these.
        let hidden =
            compress(&[raw_tar(&[manifest_entry, docs_entry]), raw_tar(&[extra])].concat());
        let after: Vec<(&str, Vec<u8>)> = vec![
            (
                "third entry",
                raw_pack(&[manifest_entry, docs_entry, extra]),
            ),
            (
                "documents twice",
                raw_pack(&[manifest_entry, docs_entry, docs_entry]),
            ),
            (
                "PAX header after documents",
                raw_pack(&[manifest_entry, docs_entry, (b"pax", pax, pax_size)]),
            ),
            ("entry hidden after the end-of-archive block", hidden),
        ];
        for (what, bytes) in &after {
            let (r, seen) = read(bytes, &m);
            assert!(matches!(r, Err(PackError::Malformed(_))), "{what}: {r:?}");
            assert_eq!(seen, [canonical(A)], "{what}");
        }
    }

    #[test]
    fn manifest_over_1_mib_rejected() {
        let d = docs(&[A]);
        let m = manifest(&d, 1);
        // JSON allows trailing whitespace, so pad the manifest to an exact size.
        let padded = |len: usize| {
            let mut b = manifest_bytes(&m);
            b.resize(len, b' ');
            raw_pack(&[
                (MANIFEST_PATH.as_bytes(), EntryType::Regular, &b),
                (DOCUMENTS_PATH.as_bytes(), EntryType::Regular, &d),
            ])
        };
        let max = MAX_MANIFEST_BYTES as usize;

        let over = padded(max + 1);
        let r = manifest_of(&over);
        assert!(matches!(r, Err(PackError::Limit(_))), "{r:?}");
        let (r, seen) = read(&over, &m);
        assert!(matches!(r, Err(PackError::Limit(_))), "{r:?}");
        assert!(seen.is_empty());

        let at = padded(max);
        assert_eq!(manifest_of(&at).expect("at limit").0, m);
        let (r, _) = read(&at, &m);
        assert_eq!(r.expect("at limit").documents, 1);
    }

    #[test]
    fn lying_size_is_rejected() {
        let d = docs(&[A]);
        let mut m = manifest(&d, 1);
        for declared in [10, d.len() as u64 + 1] {
            m.files[0].bytes = declared;
            m.uncompressed_bytes = declared;
            let (r, seen) = read(&pack(&m, &d), &m);
            assert!(
                matches!(r, Err(PackError::Integrity(_))),
                "{declared}: {r:?}"
            );
            assert!(seen.is_empty(), "{declared}: callback ran");
        }
    }

    #[test]
    fn hash_mismatch_detected() {
        let d = docs(&[A, B]);
        let mut m = manifest(&d, 2);
        m.files[0].blake3 = "0".repeat(64);
        let (r, _) = read(&pack(&m, &d), &m);
        assert!(matches!(r, Err(PackError::Integrity(_))), "{r:?}");
    }

    #[test]
    fn document_count_mismatch_detected() {
        let d = docs(&[A, B]);
        for declared in [1, 3] {
            let m = manifest(&d, declared);
            let (r, seen) = read(&pack(&m, &d), &m);
            assert!(
                matches!(r, Err(PackError::Integrity(_))),
                "{declared}: {r:?}"
            );
            assert!(seen.len() as u64 <= declared, "{declared}: {seen:?}");
        }
    }

    #[test]
    fn overlong_line_rejected() {
        let long = vec![b'a'; MAX_LINE_BYTES + 1];
        let m = manifest(&long, 1);
        let (r, seen) = read(&pack(&m, &long), &m);
        assert!(matches!(r, Err(PackError::Limit(_))), "{r:?}");
        assert!(seen.is_empty());

        // A line of exactly MAX_LINE_BYTES, newline included, is accepted.
        let mut line = serde_json::to_vec(&doc(A)).expect("json");
        line.resize(MAX_LINE_BYTES - 1, b' ');
        line.push(b'\n');
        let m = manifest(&line, 1);
        let (r, seen) = read(&pack(&m, &line), &m);
        assert_eq!(r.expect("at limit").documents, 1);
        assert_eq!(seen, [canonical(A)]);
    }

    #[test]
    fn zstd_bomb_capped() {
        // About 1 KiB of real documents, then 64 MiB of zeros after the tar.
        let urls: Vec<String> = (0..6).map(|i| format!("https://example.com/{i}")).collect();
        let d = docs(&urls.iter().map(String::as_str).collect::<Vec<_>>());
        assert!((900..1200).contains(&d.len()), "{}", d.len());
        let m = manifest(&d, urls.len() as u64);
        let mut enc = zstd::stream::write::Encoder::new(Vec::new(), 1).expect("encoder");
        enc.write_all(&raw_tar(&[
            (
                MANIFEST_PATH.as_bytes(),
                EntryType::Regular,
                &manifest_bytes(&m),
            ),
            (DOCUMENTS_PATH.as_bytes(), EntryType::Regular, &d),
        ]))
        .expect("tar");
        let zeros = vec![0u8; MIB];
        for _ in 0..64 {
            enc.write_all(&zeros).expect("zeros");
        }
        let bomb = enc.finish().expect("finish");
        assert!(bomb.len() < 64 * 1024, "{}", bomb.len());

        let start = Instant::now();
        let (r, _) = read(&bomb, &m);
        assert!(matches!(r, Err(PackError::Limit(_))), "{r:?}");
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "{:?}",
            start.elapsed()
        );
    }

    #[test]
    fn duplicate_urls_rejected() {
        let d = docs(&[A, "https://EXAMPLE.com/a"]);
        let m = manifest(&d, 2);
        let (r, seen) = read(&pack(&m, &d), &m);
        assert!(matches!(r, Err(PackError::Malformed(_))), "{r:?}");
        assert_eq!(seen, [canonical(A)]);
    }

    #[test]
    fn invalid_document_fails_whole_pack() {
        let d = docs(&[A, B, "file:///etc/passwd", C]);
        let m = manifest(&d, 4);
        let (r, seen) = read(&pack(&m, &d), &m);
        assert!(r.is_err(), "{r:?}");
        assert!(seen.len() <= 2, "{seen:?}");
        assert!(!seen.contains(&canonical(C)));
    }
}
