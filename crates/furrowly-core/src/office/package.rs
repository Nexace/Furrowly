//! Bounded reader for Office Open XML packages (a zip of XML parts).
//!
//! Sizes come from counting bytes while reading, never from archive headers. Entries are
//! only read into memory, never extracted, so entry names cannot reach the file system;
//! unsafe names are refused anyway. XML parts go through [`next_event`], which refuses any
//! `<!DOCTYPE` and never expands entities beyond the five predefined ones and char refs.

use std::io::{Cursor, ErrorKind, Read};

use quick_xml::XmlVersion;
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::attributes::Attribute;
use quick_xml::events::{BytesStart, Event};
use quick_xml::reader::Reader;
use zip::ZipArchive;
use zip::result::ZipError;

use super::{OfficeError, OfficeKind};

pub const MAX_ENTRIES: usize = 10_000;
pub const MAX_ENTRY_BYTES: u64 = 64 << 20;
pub const MAX_TOTAL_BYTES: u64 = 128 << 20;
pub const MAX_RATIO: u64 = 100;

/// Content types of the main part, which tell the document kind.
const MAIN_TYPES: [(&str, OfficeKind); 3] = [
    (
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
        OfficeKind::Docx,
    ),
    (
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
        OfficeKind::Xlsx,
    ),
    (
        "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml",
        OfficeKind::Pptx,
    ),
];

pub struct Package<'a> {
    zip: ZipArchive<Cursor<&'a [u8]>>,
    names: Vec<String>,
    kind: Option<OfficeKind>,
    input_len: u64,
    /// Decompressed bytes handed out so far.
    total: u64,
}

impl<'a> Package<'a> {
    /// Opens the archive and checks the entry count and every entry name. A zip without
    /// Office content types opens fine; [`Package::kind`] then says `NotOffice`.
    pub fn open(bytes: &'a [u8]) -> Result<Self, OfficeError> {
        // Central directory records start with `PK\x01\x02`; counting them first bounds the
        // work and memory of the zip parser. It can only over-count, which refuses early.
        if bytes
            .windows(4)
            .filter(|w| *w == b"PK\x01\x02")
            .nth(MAX_ENTRIES)
            .is_some()
        {
            return Err(OfficeError::TooLarge("entries"));
        }
        let zip = ZipArchive::new(Cursor::new(bytes)).map_err(zip_err)?;
        if zip.len() > MAX_ENTRIES {
            return Err(OfficeError::TooLarge("entries"));
        }
        let mut names = Vec::with_capacity(zip.len());
        for name in zip.file_names() {
            let name = name.map_err(zip_err)?;
            check_name(&name)?;
            names.push(name.into_owned());
        }
        let mut pkg = Package {
            zip,
            names,
            kind: None,
            input_len: bytes.len() as u64,
            total: 0,
        };
        pkg.kind = pkg.detect_kind()?;
        Ok(pkg)
    }

    pub fn kind(&self) -> Result<OfficeKind, OfficeError> {
        self.kind.ok_or(OfficeError::NotOffice)
    }

    #[allow(dead_code)] // Used by office package unit tests.
    pub fn names(&self) -> Vec<String> {
        self.names.clone()
    }

    /// A part that must exist: missing means the package is not a valid document.
    pub fn read(&mut self, name: &str) -> Result<Vec<u8>, OfficeError> {
        self.read_opt(name)?.ok_or(OfficeError::NotOffice)
    }

    /// Decompresses one part, stopping at the first limit that trips: 64 MiB for the part,
    /// 128 MiB for the package, `MAX_RATIO` x the input length for the package.
    pub fn read_opt(&mut self, name: &str) -> Result<Option<Vec<u8>>, OfficeError> {
        if !self.names.iter().any(|n| n == name) {
            return Ok(None);
        }
        let ratio = self.input_len.saturating_mul(MAX_RATIO);
        let (limit, label) = [
            (MAX_ENTRY_BYTES, "entry"),
            (MAX_TOTAL_BYTES.saturating_sub(self.total), "total"),
            (ratio.saturating_sub(self.total), "ratio"),
        ]
        .into_iter()
        .min_by_key(|&(limit, _)| limit)
        .unwrap_or((0, "entry"));
        let mut file = self.zip.by_name(name).map_err(zip_err)?;
        let out = read_capped(&mut file, limit, label)?;
        self.total += out.len() as u64;
        Ok(Some(out))
    }

    fn detect_kind(&mut self) -> Result<Option<OfficeKind>, OfficeError> {
        let Some(xml) = self.read_opt("[Content_Types].xml")? else {
            return Ok(None);
        };
        let mut r = xml_reader(&xml)?;
        loop {
            match next_event(&mut r)? {
                Event::Start(e) if e.local_name().as_ref() == "Override" => {
                    let kind = attr(&e, "ContentType").and_then(|t| {
                        MAIN_TYPES
                            .iter()
                            .find(|(main, _)| main.eq_ignore_ascii_case(&t))
                            .map(|&(_, kind)| kind)
                    });
                    if kind.is_some() {
                        return Ok(kind);
                    }
                }
                Event::Eof => return Ok(None),
                _ => {}
            }
        }
    }
}

fn check_name(name: &str) -> Result<(), OfficeError> {
    let bytes = name.as_bytes();
    let drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
    if drive
        || name.starts_with('/')
        || name.contains('\\')
        || name.split('/').any(|seg| seg == "..")
    {
        return Err(OfficeError::BadPath(name.chars().take(64).collect()));
    }
    Ok(())
}

/// Reads to the end, failing as soon as more than `limit` bytes arrive. The buffer grows
/// geometrically but is never reserved past `limit`.
fn read_capped(r: &mut impl Read, limit: u64, label: &'static str) -> Result<Vec<u8>, OfficeError> {
    let limit = usize::try_from(limit).unwrap_or(usize::MAX);
    let mut out = Vec::new();
    let mut chunk = [0u8; 32 << 10];
    loop {
        let n = match r.read(&mut chunk) {
            Ok(0) => return Ok(out),
            Ok(n) => n,
            Err(e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => return Err(io_err(&e)),
        };
        if n > limit - out.len() {
            return Err(OfficeError::TooLarge(label));
        }
        if out.capacity() - out.len() < n {
            let want = (out.len() + n)
                .max(out.capacity().saturating_mul(2))
                .min(limit);
            out.reserve_exact(want - out.len());
        }
        out.extend_from_slice(&chunk[..n]);
    }
}

fn io_err(e: &std::io::Error) -> OfficeError {
    if e.kind() == ErrorKind::UnexpectedEof {
        OfficeError::Truncated
    } else {
        OfficeError::Zip(e.to_string())
    }
}

fn zip_err(e: ZipError) -> OfficeError {
    match e {
        ZipError::Io(e) => io_err(&e),
        e => OfficeError::Zip(e.to_string()),
    }
}

/// Deepest element nesting accepted. quick-xml keeps every open tag's name, so unbounded
/// depth costs several times the part's size.
const MAX_DEPTH: usize = 256;

/// A reader for one XML part; see [`next_event`]. Empty elements arrive as a start and an
/// end event.
pub struct XmlReader<'a> {
    reader: Reader<&'a [u8]>,
    depth: usize,
}

pub fn xml_reader(bytes: &[u8]) -> Result<XmlReader<'_>, OfficeError> {
    if bytes.starts_with(&[0xFF, 0xFE]) || bytes.starts_with(&[0xFE, 0xFF]) {
        return Err(OfficeError::Xml("UTF-16 is not supported".into()));
    }
    let mut reader = Reader::from_reader(bytes);
    reader.config_mut().expand_empty_elements = true;
    Ok(XmlReader { reader, depth: 0 })
}

/// The next event; `Doctype` for any DOCTYPE, `TooLarge("nesting")` past 256 open elements.
/// Errors carry the byte offset, not content.
pub fn next_event<'a>(r: &mut XmlReader<'a>) -> Result<Event<'a>, OfficeError> {
    match r.reader.read_event() {
        Ok(Event::DocType(_)) => Err(OfficeError::Doctype),
        Ok(ev) => {
            match ev {
                Event::Start(_) => r.depth += 1,
                Event::End(_) => r.depth = r.depth.saturating_sub(1),
                _ => {}
            }
            if r.depth > MAX_DEPTH {
                return Err(OfficeError::TooLarge("nesting"));
            }
            Ok(ev)
        }
        Err(_) => Err(OfficeError::Xml(format!(
            "at byte {}",
            r.reader.buffer_position()
        ))),
    }
}

/// An internal relationship of a part; `target` is the resolved part name.
pub struct Relationship {
    pub id: String,
    pub kind: String,
    pub target: String,
}

/// Internal relationships of `part`, read from `<dir>/_rels/<file>.rels` (none if the
/// part has no rels). External targets and targets that leave the package are dropped.
pub fn relationships(pkg: &mut Package, part: &str) -> Result<Vec<Relationship>, OfficeError> {
    let (dir, file) = part.rsplit_once('/').unwrap_or(("", part));
    let rels = if dir.is_empty() {
        format!("_rels/{file}.rels")
    } else {
        format!("{dir}/_rels/{file}.rels")
    };
    let Some(xml) = pkg.read_opt(&rels)? else {
        return Ok(Vec::new());
    };
    let mut r = xml_reader(&xml)?;
    let mut out = Vec::new();
    loop {
        match next_event(&mut r)? {
            Event::Start(e) if e.local_name().as_ref() == "Relationship" => {
                let external =
                    attr(&e, "TargetMode").is_some_and(|m| m.eq_ignore_ascii_case("External"));
                if let (false, Some(id), Some(target)) =
                    (external, attr(&e, "Id"), attr(&e, "Target"))
                    && let Some(target) = resolve(dir, &target)
                {
                    let kind = attr(&e, "Type").unwrap_or_default();
                    out.push(Relationship { id, kind, target });
                }
            }
            Event::Eof => break,
            _ => {}
        }
        if out.len() >= MAX_ENTRIES {
            break;
        }
    }
    Ok(out)
}

/// Part name for a relationship `target` of a part in `base_dir`; `None` if it would leave
/// the package.
pub fn resolve(base_dir: &str, target: &str) -> Option<String> {
    if target.is_empty() || target.contains('\\') {
        return None;
    }
    let mut parts: Vec<&str> = if target.starts_with('/') {
        Vec::new()
    } else {
        base_dir.split('/').filter(|s| !s.is_empty()).collect()
    };
    for seg in target.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            seg => parts.push(seg),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Attributes scanned per element. Real Office elements carry a handful; the cap bounds the
/// work a hostile start tag can cause.
const MAX_ATTRS: usize = 64;

/// The first `MAX_ATTRS` attributes of `e`, malformed ones dropped. quick-xml's duplicate
/// check is quadratic in the number of attributes, so it is off.
fn attrs<'a>(e: &'a BytesStart) -> impl Iterator<Item = Attribute<'a>> {
    let mut it = e.attributes();
    it.with_checks(false);
    it.take(MAX_ATTRS).flatten()
}

fn value(a: &Attribute) -> Option<String> {
    a.normalized_value_with(XmlVersion::Implicit1_0, 1, resolve_predefined_entity)
        .ok()
        .map(|v| v.into_owned())
}

/// Value of the attribute whose local name is `local` (prefix ignored), among the first 64.
/// Only the five predefined entities and char refs resolve; anything else makes the
/// attribute absent.
pub fn attr(e: &BytesStart, local: &str) -> Option<String> {
    value(&attrs(e).find(|a| a.key.local_name().as_ref() == local)?)
}

/// Like [`attr`], but only for a namespaced attribute such as `r:id`, so it is not
/// confused with a plain `id` on the same element (`p:sldId` has both).
pub fn attr_ns(e: &BytesStart, local: &str) -> Option<String> {
    value(&attrs(e).find(|a| a.key.local_name().as_ref() == local && a.key.prefix().is_some())?)
}

/// Appends the text of a text, CDATA or entity-reference event; false for other events.
/// Entities other than the five predefined ones and char refs are dropped, never expanded.
pub fn push_text(ev: &Event, out: &mut String) -> bool {
    match ev {
        Event::Text(t) => out.push_str(&t.xml10_content()),
        Event::CData(t) => out.push_str(&t.xml10_content()),
        Event::GeneralRef(r) => {
            if let Ok(Some(c)) = r.resolve_char_ref() {
                out.push(c);
            } else if let Some(s) = resolve_predefined_entity(r) {
                out.push_str(s);
            }
        }
        _ => return false,
    }
    true
}

#[cfg(test)]
mod tests {
    use std::io::{Cursor, Read, Write};

    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    use super::*;
    use crate::office::test_package;

    fn build(entries: &[(&str, &[u8])], method: CompressionMethod) -> Vec<u8> {
        let opts = SimpleFileOptions::default().compression_method(method);
        let mut w = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in entries {
            w.start_file(*name, opts).expect("start_file");
            w.write_all(data).expect("write");
        }
        w.finish().expect("finish").into_inner()
    }

    /// Incompressible-looking filler so the input is long enough for the ratio cap.
    fn noise(n: usize) -> Vec<u8> {
        let mut x = 0x9E37_79B9_u32;
        (0..n)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 17;
                x ^= x << 5;
                x as u8
            })
            .collect()
    }

    fn xml_err(xml: &str) -> Option<OfficeError> {
        let mut r = xml_reader(xml.as_bytes()).ok()?;
        loop {
            match next_event(&mut r) {
                Ok(quick_xml::events::Event::Eof) => return None,
                Ok(_) => {}
                Err(e) => return Some(e),
            }
        }
    }

    #[test]
    fn opens_minimal_docx_and_detects_kind() {
        let bytes = test_package(OfficeKind::Docx, &[("word/document.xml", "<w:document/>")]);
        let mut pkg = Package::open(&bytes).expect("open");
        assert_eq!(pkg.kind(), Ok(OfficeKind::Docx));
        assert_eq!(
            pkg.read("word/document.xml").expect("read"),
            b"<w:document/>"
        );
        assert!(pkg.names().contains(&"word/document.xml".to_string()));
        for (kind, part) in [
            (OfficeKind::Xlsx, "xl/workbook.xml"),
            (OfficeKind::Pptx, "ppt/presentation.xml"),
        ] {
            let bytes = test_package(kind, &[(part, "<x/>")]);
            assert_eq!(Package::open(&bytes).expect("open").kind(), Ok(kind));
        }
    }

    #[test]
    fn lying_size_header_stops_at_cap() {
        // Honest header: only our byte counter can stop it, at the 64 MiB entry cap. The
        // filler lifts the ratio cap (100 x input) above the entry cap.
        let zeros = vec![0u8; (MAX_ENTRY_BYTES + (1 << 20)) as usize];
        let bytes = build(
            &[("pad.bin", &noise(800 << 10)), ("bomb.xml", &zeros)],
            CompressionMethod::Deflated,
        );
        let mut pkg = Package::open(&bytes).expect("open");
        assert_eq!(pkg.read("bomb.xml"), Err(OfficeError::TooLarge("entry")));

        // Lying header: declares 10 bytes. Whichever layer notices, nothing is returned.
        let mut lie = build(&[("bomb.xml", &zeros)], CompressionMethod::Deflated);
        for i in 0..lie.len().saturating_sub(30) {
            let (local, central) = (
                &lie[i..i + 4] == b"PK\x03\x04",
                &lie[i..i + 4] == b"PK\x01\x02",
            );
            let at = if local {
                i + 22
            } else if central {
                i + 24
            } else {
                continue;
            };
            lie[at..at + 4].copy_from_slice(&10u32.to_le_bytes());
        }
        let mut pkg = Package::open(&lie).expect("open");
        assert!(matches!(
            pkg.read("bomb.xml"),
            Err(OfficeError::Zip(_) | OfficeError::TooLarge("entry"))
        ));
    }

    #[test]
    fn read_capped_never_reserves_past_the_limit() {
        let v = read_capped(&mut std::io::repeat(7).take(1000), 1000, "entry").expect("fits");
        assert_eq!((v.len(), v.capacity() <= 1000), (1000, true));
        let r = read_capped(&mut std::io::repeat(7).take(1001), 1000, "entry");
        assert_eq!(r, Err(OfficeError::TooLarge("entry")));
    }

    #[test]
    fn ratio_cap() {
        // ~200 KiB in, 30 MiB out, over several entries: total > 100 x input.
        let zeros = vec![0u8; 10 << 20];
        let bytes = build(
            &[
                ("pad.bin", &noise(170 << 10)),
                ("a.xml", &zeros),
                ("b.xml", &zeros),
                ("c.xml", &zeros),
            ],
            CompressionMethod::Deflated,
        );
        let mut pkg = Package::open(&bytes).expect("open");
        let mut read = 0;
        let err = ["a.xml", "b.xml", "c.xml"]
            .iter()
            .find_map(|n| match pkg.read(n) {
                Ok(v) => {
                    read += v.len();
                    None
                }
                Err(e) => Some(e),
            });
        assert_eq!(err, Some(OfficeError::TooLarge("ratio")));
        assert!((10 << 20..30 << 20).contains(&read));
    }

    #[test]
    fn too_many_entries() {
        let names: Vec<String> = (0..=MAX_ENTRIES).map(|i| format!("e{i}")).collect();
        let entries: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b""[..])).collect();
        let bytes = build(&entries, CompressionMethod::Stored);
        assert!(matches!(
            Package::open(&bytes),
            Err(OfficeError::TooLarge("entries"))
        ));
    }

    #[test]
    fn traversal_names_refused() {
        for name in ["../x.xml", "a/../../x.xml", "/etc/x", "a\\b.xml", "C:/x"] {
            let bytes = build(&[(name, b"x")], CompressionMethod::Stored);
            assert!(
                matches!(Package::open(&bytes), Err(OfficeError::BadPath(_))),
                "{name}"
            );
        }
        let ok = build(&[("a/b..c/x.xml", b"x")], CompressionMethod::Stored);
        assert!(Package::open(&ok).is_ok());
    }

    #[test]
    fn doctype_refused() {
        let xxe = r#"<?xml version="1.0"?><!DOCTYPE x [<!ENTITY e SYSTEM "file:///etc/passwd">]><x>&e;</x>"#;
        assert_eq!(xml_err(xxe), Some(OfficeError::Doctype));
        assert_eq!(xml_err("<!doctype x><x/>"), Some(OfficeError::Doctype));
    }

    #[test]
    fn billion_laughs_refused() {
        let laughs = r#"<!DOCTYPE lolz [<!ENTITY lol "lol"><!ENTITY lol2 "&lol;&lol;&lol;&lol;"><!ENTITY lol3 "&lol2;&lol2;&lol2;&lol2;">]><lolz>&lol3;</lolz>"#;
        assert_eq!(xml_err(laughs), Some(OfficeError::Doctype));
    }

    #[test]
    fn entities_never_expand_past_the_predefined_five() {
        let mut r = xml_reader(b"<a>&amp;&#65;&e;</a>").expect("reader");
        let mut text = String::new();
        loop {
            let ev = next_event(&mut r).expect("event");
            if matches!(ev, quick_xml::events::Event::Eof) {
                break;
            }
            push_text(&ev, &mut text);
        }
        assert_eq!(text, "&A");
    }

    #[test]
    fn deep_nesting_refused() {
        let deep = "<a>".repeat(350_000);
        assert!(deep.len() > 1 << 20);
        assert_eq!(xml_err(&deep), Some(OfficeError::TooLarge("nesting")));
        let nest = |n: usize| format!("{}{}", "<a>".repeat(n), "</a>".repeat(n));
        assert_eq!(xml_err(&nest(256)), None);
        assert_eq!(xml_err(&nest(257)), Some(OfficeError::TooLarge("nesting")));
    }

    #[test]
    fn central_directory_flood_refused_before_parsing() {
        let sig = b"PK\x01\x02";
        let flood = sig.repeat(MAX_ENTRIES + 1);
        assert!(matches!(
            Package::open(&flood),
            Err(OfficeError::TooLarge("entries"))
        ));
        // At the limit the bytes reach the zip parser, which rejects them as garbage.
        assert!(matches!(
            Package::open(&sig.repeat(MAX_ENTRIES)),
            Err(OfficeError::Zip(_))
        ));
    }

    #[test]
    fn attribute_flood_is_bounded() {
        // 2,000 distinct attributes, then 20,000 duplicates of the last one: quick-xml's
        // duplicate check alone is quadratic in that shape.
        let distinct: String = (0..2_000).map(|i| format!(r#" a{i}="1""#)).collect();
        let dups = r#" a1999="x""#.repeat(20_000);
        let xml = format!(r#"<w:x xmlns:w="urn:w" w:val="v"{distinct}{dups}/>"#);
        let started = std::time::Instant::now();
        let mut r = xml_reader(xml.as_bytes()).expect("reader");
        let Event::Start(e) = next_event(&mut r).expect("start") else {
            panic!("not a start tag");
        };
        assert_eq!(attr(&e, "val").as_deref(), Some("v"));
        assert_eq!(attr_ns(&e, "val").as_deref(), Some("v"));
        assert_eq!(attr(&e, "missing"), None);
        // Only the first 64 attributes are scanned: a61 is the 64th, a62 the 65th.
        assert_eq!(attr(&e, "a61").as_deref(), Some("1"));
        assert_eq!(attr(&e, "a62"), None);
        let took = started.elapsed();
        eprintln!("attribute flood took {took:?}");
        assert!(took < std::time::Duration::from_secs(5), "{took:?}");
    }

    #[test]
    fn nested_zip_is_just_bytes() {
        let inner = build(&[("x.xml", b"<x/>")], CompressionMethod::Stored);
        let bytes = build(
            &[("[Content_Types].xml", b"<Types/>"), ("inner.zip", &inner)],
            CompressionMethod::Stored,
        );
        let mut pkg = Package::open(&bytes).expect("open");
        assert_eq!(pkg.read("inner.zip").expect("read"), inner);
        assert_eq!(pkg.names().len(), 2);
    }

    #[test]
    fn targets_resolve_inside_the_package_only() {
        assert_eq!(
            resolve("xl", "worksheets/s1.xml").as_deref(),
            Some("xl/worksheets/s1.xml")
        );
        assert_eq!(
            resolve("ppt/slides", "../notesSlides/n.xml").as_deref(),
            Some("ppt/notesSlides/n.xml")
        );
        assert_eq!(
            resolve("xl", "/xl/sharedStrings.xml").as_deref(),
            Some("xl/sharedStrings.xml")
        );
        assert_eq!(resolve("xl", "./a//b.xml").as_deref(), Some("xl/a/b.xml"));
        for bad in ["../../x", "/../x", "a\\b", "", ".."] {
            assert_eq!(resolve("xl", bad), None, "{bad}");
        }
    }

    #[test]
    fn relationships_skip_external_and_escaping_targets() {
        let rels = r#"<Relationships xmlns="urn:r">
            <Relationship Id="a" Type="t/sheet" Target="worksheets/s.xml"/>
            <Relationship Id="b" Type="t/link" Target="http://x" TargetMode="External"/>
            <Relationship Id="c" Type="t/up" Target="../../../etc/passwd"/>
            <Relationship Id="d" Type="t/abs" Target="/docProps/x.xml"/></Relationships>"#;
        let bytes = test_package(OfficeKind::Xlsx, &[("xl/_rels/workbook.xml.rels", rels)]);
        let mut pkg = Package::open(&bytes).expect("open");
        let got: Vec<_> = relationships(&mut pkg, "xl/workbook.xml")
            .expect("rels")
            .into_iter()
            .map(|r| (r.id, r.kind, r.target))
            .collect();
        assert_eq!(
            got,
            [
                (
                    "a".to_string(),
                    "t/sheet".to_string(),
                    "xl/worksheets/s.xml".to_string()
                ),
                (
                    "d".to_string(),
                    "t/abs".to_string(),
                    "docProps/x.xml".to_string()
                )
            ]
        );
        assert!(
            relationships(&mut pkg, "nothing.xml")
                .expect("none")
                .is_empty()
        );
    }

    #[test]
    fn plain_zip_is_not_office() {
        let bytes = build(&[("a.txt", b"hi")], CompressionMethod::Stored);
        assert_eq!(
            Package::open(&bytes).and_then(|p| p.kind()),
            Err(OfficeError::NotOffice)
        );
        assert!(matches!(
            Package::open(b"not a zip"),
            Err(OfficeError::Zip(_))
        ));
    }
}
