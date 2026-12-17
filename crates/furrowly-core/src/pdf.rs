//! PDF text extraction.
//!
//! Input is untrusted. Work is capped before text extraction (page count) and on
//! output (bytes), and parser panics are caught and reported as malformed input.

use std::collections::HashSet;
use std::panic::{AssertUnwindSafe, catch_unwind};

use lopdf::{Dictionary, Document, LoadOptions, Object};
use pdf_extract::{ColorSpace, MediaBox, OutputDev, OutputError, Path, PlainTextOutput, Transform};
use url::Url;

use crate::extract::Extracted;

/// Most pages read from one PDF.
pub const MAX_PDF_PAGES: u32 = 300;
/// Most text bytes kept from one PDF.
pub const MAX_PDF_TEXT_BYTES: usize = 2 * 1024 * 1024;
/// Largest PDF accepted.
pub const MAX_PDF_INPUT_BYTES: usize = 20 * 1024 * 1024;
/// Most output bytes taken from one page before the page is cut off.
const MAX_PAGE_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
/// Most extractor callbacks (characters, words, lines, paths) allowed per page.
const MAX_PAGE_CALLBACKS: usize = 2_000_000;
/// Longest /Parent chain followed from a page.
const MAX_PARENT_HOPS: usize = 256;
/// Longest title taken from the first text line.
const MAX_TITLE_CHARS: usize = 200;
/// Most decompressed bytes accepted from one stream.
const MAX_STREAM_DECOMPRESSED_BYTES: usize = MAX_PDF_INPUT_BYTES;

#[derive(Debug, thiserror::Error)]
pub enum PdfError {
    #[error("PDF is encrypted")]
    Encrypted,
    #[error("malformed PDF: {0}")]
    Malformed(String),
    #[error("PDF has no extractable text")]
    NoText,
    #[error("PDF has too many pages ({0})")]
    TooManyPages(u32),
}

/// Extract the text of a PDF; `url` supplies the filename title fallback.
///
/// Parser panics are caught (per page), and page count, parent chains, per-page
/// output and total text are bounded. Stack overflow is NOT containable.
///
/// shortcut: pdf-extract's `Do` operator recurses into Form XObjects without a
/// depth limit, so a form that invokes itself overflows the stack. That aborts
/// the process; it is not a panic and cannot be pre-checked cheaply. Call this
/// only inside the isolated worker process, never on the crawl/engine in-process
/// path, and have the worker treat child death as a failed URL. Upgrade: a
/// patched pdf-extract with a depth limit.
pub fn extract_pdf(bytes: &[u8], url: &Url) -> Result<Extracted, PdfError> {
    if bytes.len() > MAX_PDF_INPUT_BYTES {
        return Err(PdfError::Malformed("too large".into()));
    }
    guarded(|| extract_inner(bytes, url))
}

/// Run `f`, mapping a panic to `Malformed`: in-process parsing has no worker to contain it.
fn guarded<T>(f: impl FnOnce() -> Result<T, PdfError>) -> Result<T, PdfError> {
    catch_unwind(AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err(PdfError::Malformed("parser panicked".into())))
}

/// Per-page work budget.
#[derive(Clone, Copy)]
struct Limits {
    bytes: usize,
    calls: usize,
}

/// `OutputDev` that forwards to plain-text output and errors once over budget.
struct Counting<'a> {
    inner: PlainTextOutput<&'a mut String>,
    left: Limits,
    over: bool,
}

impl Counting<'_> {
    fn charge(&mut self, bytes: usize) -> Result<(), OutputError> {
        match (
            self.left.calls.checked_sub(1),
            self.left.bytes.checked_sub(bytes),
        ) {
            (Some(calls), Some(b)) => {
                self.left = Limits { bytes: b, calls };
                Ok(())
            }
            _ => {
                self.over = true;
                Err(OutputError::IoError(std::io::Error::other(
                    "page budget exceeded",
                )))
            }
        }
    }
}

impl OutputDev for Counting<'_> {
    fn begin_page(
        &mut self,
        n: u32,
        mb: &MediaBox,
        ab: Option<(f64, f64, f64, f64)>,
    ) -> Result<(), OutputError> {
        self.charge(0)?;
        self.inner.begin_page(n, mb, ab)
    }
    fn end_page(&mut self) -> Result<(), OutputError> {
        self.charge(0)?;
        self.inner.end_page()
    }
    fn output_character(
        &mut self,
        trm: &Transform,
        width: f64,
        spacing: f64,
        font_size: f64,
        ch: &str,
    ) -> Result<(), OutputError> {
        self.charge(ch.len())?;
        self.inner
            .output_character(trm, width, spacing, font_size, ch)
    }
    fn begin_word(&mut self) -> Result<(), OutputError> {
        self.charge(0)?;
        self.inner.begin_word()
    }
    fn end_word(&mut self) -> Result<(), OutputError> {
        self.charge(0)?;
        self.inner.end_word()
    }
    fn end_line(&mut self) -> Result<(), OutputError> {
        self.charge(1)?;
        self.inner.end_line()
    }
    fn stroke(
        &mut self,
        _: &Transform,
        _: &ColorSpace,
        _: &[f64],
        _: &Path,
    ) -> Result<(), OutputError> {
        self.charge(0)
    }
    fn fill(
        &mut self,
        _: &Transform,
        _: &ColorSpace,
        _: &[f64],
        _: &Path,
    ) -> Result<(), OutputError> {
        self.charge(0)
    }
}

/// Text of page `n`. A panic or error is an `Err` (the caller skips the page);
/// going over `limits` keeps the text produced so far.
fn render_page(doc: &Document, n: u32, limits: Limits) -> Result<String, PdfError> {
    guarded(|| {
        let mut page = String::new();
        let mut sink = Counting {
            inner: PlainTextOutput::new(&mut page),
            left: limits,
            over: false,
        };
        let r = pdf_extract::output_doc_page(doc, &mut sink, n);
        let over = sink.over;
        match r {
            Err(e) if !over => Err(PdfError::Malformed(e.to_string())),
            _ => Ok(page),
        }
    })
}

/// Reject page /Parent chains that cycle or run too deep: pdf-extract follows
/// them for inherited attributes with no bound of its own.
fn check_parent_chains(doc: &Document) -> Result<(), PdfError> {
    let bad = || PdfError::Malformed("page tree parent chain too deep or cyclic".into());
    for page in doc.page_iter() {
        let mut seen = HashSet::from([page]);
        let mut cur = page;
        while let Some(parent) = doc
            .get_dictionary(cur)
            .ok()
            .and_then(|d| d.get(b"Parent").ok())
            .and_then(|p| p.as_reference().ok())
        {
            if !seen.insert(parent) || seen.len() > MAX_PARENT_HOPS {
                return Err(bad());
            }
            cur = parent;
        }
    }
    Ok(())
}

/// Decodes one zlib/deflate stream with a hard output cap, matching lopdf's zlib fallback.
fn decompress_flate_bounded(input: &[u8]) -> Result<Vec<u8>, PdfError> {
    use std::io::Read;
    let too_large = || PdfError::Malformed("compressed stream expands beyond the size limit".into());
    let read = |decoder: &mut dyn Read| -> Result<Vec<u8>, PdfError> {
        let mut out = Vec::new();
        let mut limited = decoder.take(MAX_STREAM_DECOMPRESSED_BYTES as u64 + 1);
        let err = limited.read_to_end(&mut out).err();
        if out.len() > MAX_STREAM_DECOMPRESSED_BYTES {
            return Err(too_large());
        }
        if let Some(e) = err {
            if out.is_empty() && input.len() > 2 {
                let mut raw = flate2::read::DeflateDecoder::new(&input[2..]).take(
                    MAX_STREAM_DECOMPRESSED_BYTES as u64 + 1,
                );
                let mut out = Vec::new();
                let _ = raw.read_to_end(&mut out);
                if out.len() > MAX_STREAM_DECOMPRESSED_BYTES {
                    return Err(too_large());
                }
                return Ok(out);
            }
            return Err(PdfError::Malformed(format!("invalid compressed stream: {e}")));
        }
        Ok(out)
    };
    let mut decoder = flate2::read::ZlibDecoder::new(input);
    read(&mut decoder)
}

/// Rejects stream filter chains that could amplify decompression past the limits.
fn check_stream_filters(stream: &lopdf::Stream) -> Result<(), PdfError> {
    let Ok(filters) = stream.filters() else {
        return Ok(());
    };
    if filters.is_empty() {
        return Ok(());
    }
    if filters.len() > 1 {
        return Err(PdfError::Malformed(
            "chained stream filters are not supported".into(),
        ));
    }
    match filters[0] {
        b"FlateDecode" => {
            let _ = decompress_flate_bounded(&stream.content)?;
            Ok(())
        }
        b"LZWDecode" => Err(PdfError::Malformed(
            "LZWDecode streams are not supported".into(),
        )),
        // ASCII85 output is at most 1.25x its input; unsupported filters fail closed later.
        _ => Ok(()),
    }
}

/// Most Form XObject `Do` calls one PDF may expand across all pages.
const MAX_FORM_EXPANSION: usize = 100_000;
/// Longest Form XObject nesting accepted.
const MAX_FORM_DEPTH: usize = 64;

fn inherited_resources<'a>(doc: &'a Document, dict: &'a Dictionary) -> Option<&'a Dictionary> {
    let mut current = dict;
    for _ in 0..=MAX_PARENT_HOPS {
        if let Ok(object) = current.get(b"Resources")
            && let Ok((_, resolved)) = doc.dereference(object)
            && let Ok(found) = resolved.as_dict()
        {
            return Some(found);
        }
        let parent = current.get(b"Parent").and_then(Object::as_reference).ok()?;
        current = doc.get_dictionary(parent).ok()?;
    }
    None
}

fn walk_form_content(
    doc: &Document,
    content: &[u8],
    resources: &Dictionary,
    stack: &mut Vec<lopdf::ObjectId>,
    depth: usize,
    budget: &mut usize,
) -> Result<(), PdfError> {
    if depth > MAX_FORM_DEPTH {
        return Err(PdfError::Malformed(
            "Form XObject nesting is too deep".into(),
        ));
    }
    let Ok(parsed) = lopdf::content::Content::decode(content) else {
        return Ok(());
    };
    for op in parsed.operations {
        if op.operator != "Do" {
            continue;
        }
        let Some(name) = op.operands.first().and_then(|o| o.as_name().ok()) else {
            continue;
        };
        let Some(expanded) = budget.checked_sub(1) else {
            return Err(PdfError::Malformed(
                "Form XObject expansion limit exceeded".into(),
            ));
        };
        *budget = expanded;
        let Some(xobjects) = resources
            .get(b"XObject")
            .ok()
            .and_then(|o| doc.dereference(o).ok())
            .and_then(|(_, o)| o.as_dict().ok())
        else {
            continue;
        };
        let Some(target) = xobjects.get(name).ok() else {
            continue;
        };
        let Ok((id, resolved)) = doc.dereference(target) else {
            continue;
        };
        let Ok(stream) = resolved.as_stream() else {
            continue;
        };
        if let Some(id) = id
            && stack.contains(&id)
        {
            return Err(PdfError::Malformed("cyclic Form XObject".into()));
        }
        if let Some(id) = id {
            stack.push(id);
        }
        let own = stream
            .dict
            .get(b"Resources")
            .ok()
            .and_then(|o| doc.dereference(o).ok())
            .and_then(|(_, o)| o.as_dict().ok())
            .unwrap_or(resources);
        let contents = match stream.filters() {
            Ok(filters) if !filters.is_empty() => stream
                .decompressed_content()
                .unwrap_or_else(|_| stream.content.clone()),
            _ => stream.content.clone(),
        };
        let res = walk_form_content(doc, &contents, own, stack, depth + 1, budget);
        if id.is_some() {
            stack.pop();
        }
        res?;
    }
    Ok(())
}

/// Rejects Form XObject graphs that would expand exponentially (or cycle) when rendered.
fn check_form_fanout(doc: &Document) -> Result<(), PdfError> {
    let mut budget = MAX_FORM_EXPANSION;
    for page_id in doc.get_pages().values().copied() {
        let Ok(page) = doc.get_dictionary(page_id) else {
            continue;
        };
        let Some(resources) = inherited_resources(doc, page) else {
            continue;
        };
        let Ok(content) = doc.get_page_content(page_id) else {
            continue;
        };
        let mut stack = Vec::new();
        walk_form_content(doc, &content, resources, &mut stack, 0, &mut budget)?;
    }
    Ok(())
}

/// Load-time object filter: bounds `/ObjStm` decompression before lopdf expands it.
fn preflight_load_object(
    id: (u32, u16),
    object: &mut Object,
) -> Option<((u32, u16), Object)> {
    if let Ok(stream) = object.as_stream_mut()
        && stream.dict.has_type(b"ObjStm")
        && let Ok(filters) = stream.filters()
        && !filters.is_empty()
    {
        if filters.len() != 1
            || filters[0] != b"FlateDecode"
            || stream.dict.get(b"DecodeParms").is_ok()
        {
            return None;
        }
        match decompress_flate_bounded(&stream.content) {
            Ok(decoded) => stream.set_plain_content(decoded),
            Err(_) => return None,
        }
    }
    Some((id, Object::Null))
}

fn extract_inner(bytes: &[u8], url: &Url) -> Result<Extracted, PdfError> {
    let options = LoadOptions {
        filter: Some(preflight_load_object),
        ..LoadOptions::default()
    };
    let doc = Document::load_mem_with_options(bytes, options).map_err(|e| match e {
        lopdf::Error::Decryption(_) => PdfError::Encrypted,
        e => PdfError::Malformed(e.to_string()),
    })?;
    if doc.is_encrypted() || doc.was_encrypted() || doc.trailer.get(b"Encrypt").is_ok() {
        return Err(PdfError::Encrypted);
    }
    for object in doc.objects.values() {
        if let Ok(stream) = object.as_stream() {
            check_stream_filters(stream)?;
        }
    }
    check_form_fanout(&doc)?;
    // Reject on the declared count first: it costs nothing, the page walk does.
    if let Some(n) = declared_page_count(&doc).filter(|n| *n > i64::from(MAX_PDF_PAGES)) {
        return Err(PdfError::TooManyPages(u32::try_from(n).unwrap_or(u32::MAX)));
    }
    let pages = u32::try_from(doc.get_pages().len()).unwrap_or(u32::MAX);
    if pages > MAX_PDF_PAGES {
        return Err(PdfError::TooManyPages(pages));
    }
    check_parent_chains(&doc)?;

    let limits = Limits {
        bytes: MAX_PAGE_OUTPUT_BYTES,
        calls: MAX_PAGE_CALLBACKS,
    };
    let mut out: Vec<String> = Vec::new();
    let mut total = 0;
    for n in 1..=pages {
        // A page that fails or panics is skipped; the rest still index.
        let Ok(page) = render_page(&doc, n, limits) else {
            continue;
        };
        let page = page.trim();
        if !page.is_empty() {
            total += page.len();
            out.push(page.to_owned());
        }
        if total >= MAX_PDF_TEXT_BYTES {
            break;
        }
    }
    let mut markdown = out.join("\n\n");
    cap_utf8(&mut markdown, MAX_PDF_TEXT_BYTES);
    if markdown.trim().is_empty() {
        return Err(PdfError::NoText);
    }

    let title = info_title(&doc).unwrap_or_else(|| title_of(&markdown, url));
    Ok(Extracted {
        title,
        text: markdown.clone(),
        markdown,
    })
}

fn declared_page_count(doc: &Document) -> Option<i64> {
    let pages = doc
        .catalog()
        .ok()?
        .get_deref(b"Pages", doc)
        .ok()?
        .as_dict()
        .ok()?;
    pages.get(b"Count").ok()?.as_i64().ok()
}

fn info_title(doc: &Document) -> Option<String> {
    let info = doc.trailer.get_deref(b"Info", doc).ok()?.as_dict().ok()?;
    let title = lopdf::decode_text_string(info.get(b"Title").ok()?).ok()?;
    let title: String = title
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    (!title.is_empty()).then(|| title.chars().take(MAX_TITLE_CHARS).collect())
}

/// Title from the first non-empty text line, else the URL's filename.
fn title_of(text: &str, url: &Url) -> String {
    if let Some(line) = text.lines().map(str::trim).find(|l| !l.is_empty()) {
        return line.chars().take(MAX_TITLE_CHARS).collect();
    }
    url.path_segments()
        .and_then(|mut s| s.next_back())
        .filter(|s| !s.is_empty())
        .or(url.host_str())
        .unwrap_or("document.pdf")
        .to_owned()
}

/// Truncate to at most `max` bytes, on a char boundary.
fn cap_utf8(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lopdf::{Object, Stream, dictionary};

    fn u() -> Url {
        Url::parse("https://example.com/docs/report.pdf").unwrap()
    }

    /// Build a PDF: one page per content stream (with /MediaBox unless `media_box` is false).
    fn build(
        contents: &[String],
        title: Option<&str>,
        media_box: bool,
        edit: impl FnOnce(&mut Document, lopdf::ObjectId),
    ) -> Vec<u8> {
        let mut doc = Document::with_version("1.5");
        let pages_id = doc.new_object_id();
        let font = doc.add_object(dictionary! {
            "Type" => "Font", "Subtype" => "Type1", "BaseFont" => "Helvetica",
        });
        let mut kids = Vec::new();
        for c in contents {
            let content = doc.add_object(Stream::new(dictionary! {}, c.clone().into_bytes()));
            let mut page = dictionary! {
                "Type" => "Page",
                "Parent" => pages_id,
                "Contents" => content,
                "Resources" => dictionary! { "Font" => dictionary! { "F1" => font } },
            };
            if media_box {
                page.set("MediaBox", vec![0.into(), 0.into(), 612.into(), 792.into()]);
            }
            kids.push(Object::Reference(doc.add_object(page)));
        }
        let count = kids.len() as i64;
        doc.objects.insert(
            pages_id,
            Object::Dictionary(dictionary! {
                "Type" => "Pages", "Kids" => kids, "Count" => count,
            }),
        );
        let catalog = doc.add_object(dictionary! { "Type" => "Catalog", "Pages" => pages_id });
        doc.trailer.set("Root", catalog);
        if let Some(t) = title {
            let info = doc.add_object(dictionary! { "Title" => Object::string_literal(t) });
            doc.trailer.set("Info", info);
        }
        edit(&mut doc, pages_id);
        let mut out = Vec::new();
        doc.save_to(&mut out).unwrap();
        out
    }

    fn text_page(line: &str) -> String {
        format!("BT /F1 12 Tf 72 700 Td ({line}) Tj ET")
    }

    fn simple(pages: &[&str], title: Option<&str>) -> Vec<u8> {
        let c: Vec<String> = pages.iter().map(|p| text_page(p)).collect();
        build(&c, title, true, |_, _| {})
    }

    #[test]
    fn extracts_text_and_info_title() {
        let e = extract_pdf(&simple(&["alpha words", "bravo words"], Some("Spec")), &u()).unwrap();
        assert_eq!(e.title, "Spec");
        assert!(
            e.text.contains("alpha") && e.text.contains("bravo"),
            "{:?}",
            e.text
        );
        assert!(e.markdown.contains("alpha") && e.markdown.contains("bravo"));
        assert!(
            e.markdown.contains("\n\n"),
            "pages separated by a blank line"
        );
    }

    #[test]
    fn title_falls_back_to_first_line_then_filename() {
        let e = extract_pdf(&simple(&["First line here"], None), &u()).unwrap();
        assert_eq!(e.title, "First line here");
        let long = "x".repeat(300);
        let e = extract_pdf(&simple(&[&long], None), &u()).unwrap();
        assert_eq!(e.title.chars().count(), 200);
        assert_eq!(title_of("", &u()), "report.pdf");
    }

    #[test]
    fn encrypted_is_rejected() {
        let bytes = build(&[text_page("secret")], None, true, |doc, _| {
            let enc = doc.add_object(dictionary! {
                "Filter" => "Standard", "V" => 1, "R" => 2, "P" => -4,
                "O" => Object::string_literal("0123456789abcdef0123456789abcdef"),
                "U" => Object::string_literal("0123456789abcdef0123456789abcdef"),
            });
            doc.trailer.set("Encrypt", enc);
        });
        assert!(matches!(
            extract_pdf(&bytes, &u()),
            Err(PdfError::Encrypted)
        ));
    }

    #[test]
    fn garbage_is_malformed_not_panic() {
        assert!(matches!(
            extract_pdf(b"%PDF-1.7 garbage", &u()),
            Err(PdfError::Malformed(_))
        ));
    }

    #[test]
    fn truncated_pdf_is_an_error_not_a_panic() {
        let bytes = simple(&["alpha", "bravo"], None);
        for cut in [bytes.len() / 4, bytes.len() / 2, bytes.len() - 10] {
            assert!(extract_pdf(&bytes[..cut], &u()).is_err(), "cut {cut}");
        }
    }

    #[test]
    fn too_many_pages() {
        let c: Vec<String> = (0..301).map(|_| String::new()).collect();
        let bytes = build(&c, None, true, |_, _| {});
        assert!(matches!(
            extract_pdf(&bytes, &u()),
            Err(PdfError::TooManyPages(301))
        ));
    }

    #[test]
    fn huge_declared_page_count_is_rejected_cheaply() {
        let bytes = build(&[text_page("hi")], None, true, |doc, pages| {
            if let Ok(Object::Dictionary(d)) = doc.get_object_mut(pages) {
                d.set("Count", 4_000_000_000i64);
            }
        });
        assert!(matches!(
            extract_pdf(&bytes, &u()),
            Err(PdfError::TooManyPages(4_000_000_000))
        ));
    }

    #[test]
    fn cyclic_page_tree_terminates() {
        let bytes = build(&[text_page("hi")], None, true, |doc, pages| {
            if let Ok(Object::Dictionary(d)) = doc.get_object_mut(pages) {
                d.set("Kids", vec![Object::Reference(pages)]);
            }
        });
        assert!(extract_pdf(&bytes, &u()).is_err());
    }

    #[test]
    fn image_only_is_no_text() {
        let bytes = build(&["0 0 10 10 re f".to_string()], None, true, |_, _| {});
        assert!(matches!(extract_pdf(&bytes, &u()), Err(PdfError::NoText)));
    }

    #[test]
    fn text_is_capped() {
        let line = "a".repeat(1000);
        let page: String = (0..3000)
            .map(|i| format!("BT /F1 12 Tf 72 {} Td ({line}) Tj ET\n", i % 700 + 10))
            .collect();
        let e = extract_pdf(&build(&[page], None, true, |_, _| {}), &u()).unwrap();
        assert!(e.text.len() <= MAX_PDF_TEXT_BYTES && e.markdown.len() <= MAX_PDF_TEXT_BYTES);
        assert!(
            e.text.len() > MAX_PDF_TEXT_BYTES / 2,
            "cap should bite, got {}",
            e.text.len()
        );
    }

    #[test]
    fn cap_cuts_on_a_char_boundary() {
        let mut s = "é".repeat(10); // 2 bytes each
        cap_utf8(&mut s, 5);
        assert_eq!(s, "éé");
    }

    fn page_ids(doc: &Document) -> Vec<lopdf::ObjectId> {
        doc.get_pages().values().copied().collect()
    }

    fn page_dict(doc: &mut Document, id: lopdf::ObjectId) -> &mut lopdf::Dictionary {
        match doc.get_object_mut(id) {
            Ok(Object::Dictionary(d)) => d,
            _ => panic!("page is not a dictionary"),
        }
    }

    #[test]
    fn a_panicking_page_is_skipped_and_earlier_text_kept() {
        let c = [text_page("goodpage"), text_page("badpage")];
        let bytes = build(&c, None, true, |doc, _| {
            let bad = page_ids(doc)[1];
            page_dict(doc, bad).remove(b"MediaBox"); // pdf-extract expect()s it
        });
        let e = extract_pdf(&bytes, &u()).unwrap();
        assert!(
            e.text.contains("goodpage") && !e.text.contains("badpage"),
            "{:?}",
            e.text
        );
    }

    #[test]
    fn all_pages_panicking_is_no_text() {
        let bytes = build(&[text_page("hi")], None, false, |_, _| {});
        assert!(matches!(extract_pdf(&bytes, &u()), Err(PdfError::NoText)));
    }

    #[test]
    fn self_parent_page_is_malformed() {
        let bytes = build(&[text_page("hi")], None, true, |doc, _| {
            let p = page_ids(doc)[0];
            let d = page_dict(doc, p);
            d.remove(b"Resources");
            d.set("Parent", p);
        });
        assert!(matches!(
            extract_pdf(&bytes, &u()),
            Err(PdfError::Malformed(_))
        ));
    }

    #[test]
    fn parent_cycle_is_malformed() {
        let bytes = build(&[text_page("hi")], None, true, |doc, _| {
            let p = page_ids(doc)[0];
            let other = doc.add_object(dictionary! { "Type" => "Pages", "Parent" => p });
            let d = page_dict(doc, p);
            d.remove(b"Resources");
            d.set("Parent", other);
        });
        assert!(matches!(
            extract_pdf(&bytes, &u()),
            Err(PdfError::Malformed(_))
        ));
    }

    #[test]
    fn over_deep_parent_chain_is_malformed() {
        let bytes = build(&[text_page("hi")], None, true, |doc, _| {
            let p = page_ids(doc)[0];
            let mut parent = doc
                .get_dictionary(p)
                .unwrap()
                .get(b"Parent")
                .unwrap()
                .clone();
            for _ in 0..300 {
                let id = doc.add_object(dictionary! { "Type" => "Pages", "Parent" => parent });
                parent = Object::Reference(id);
            }
            page_dict(doc, p).set("Parent", parent);
        });
        assert!(matches!(
            extract_pdf(&bytes, &u()),
            Err(PdfError::Malformed(_))
        ));
    }

    #[test]
    fn chained_and_lzw_streams_are_rejected() {
        let bytes = build(&[text_page("safe")], None, true, |doc, _| {
            doc.add_object(Stream::new(
                dictionary! {
                    "Filter" => vec!["FlateDecode".into(), "FlateDecode".into()],
                },
                vec![1, 2, 3],
            ));
        });
        assert!(matches!(extract_pdf(&bytes, &u()), Err(PdfError::Malformed(_))));
        let bytes = build(&[text_page("safe")], None, true, |doc, _| {
            doc.add_object(Stream::new(
                dictionary! { "Filter" => "LZWDecode" },
                vec![1, 2, 3],
            ));
        });
        assert!(matches!(extract_pdf(&bytes, &u()), Err(PdfError::Malformed(_))));
    }

    #[test]
    fn exponential_form_xobject_graph_is_rejected() {
        let bytes = build(&[text_page("safe")], None, true, |doc, _| {
            let mut prev = doc.add_object(Stream::new(dictionary! {}, b"".to_vec()));
            for _ in 0..12 {
                let body = "/C Do ".repeat(10);
                let child_dict = dictionary! { "XObject" => dictionary! { "C" => prev } };
                prev = doc.add_object(Stream::new(
                    dictionary! {
                        "Type" => "XObject",
                        "Subtype" => "Form",
                        "Resources" => child_dict,
                    },
                    body.into_bytes(),
                ));
            }
            let page_content = doc.add_object(Stream::new(dictionary! {}, b"/C Do".to_vec()));
            let first = page_ids(doc)[0];
            page_dict(doc, first)
                .set("Resources", dictionary! { "XObject" => dictionary! { "C" => prev } });
            page_dict(doc, first).set("Contents", page_content);
        });
        assert!(matches!(
            extract_pdf(&bytes, &u()),
            Err(PdfError::Malformed(m)) if m.contains("Form XObject")
        ));
    }

    #[test]
    fn oversized_input_is_rejected() {
        let big = vec![b'a'; MAX_PDF_INPUT_BYTES + 1];
        assert!(matches!(extract_pdf(&big, &u()), Err(PdfError::Malformed(m)) if m == "too large"));
    }

    #[test]
    fn direct_dictionary_encrypt_is_rejected() {
        let bytes = build(&[text_page("secret")], None, true, |doc, _| {
            doc.trailer
                .set("Encrypt", dictionary! { "Filter" => "Standard", "V" => 1 });
        });
        assert!(matches!(
            extract_pdf(&bytes, &u()),
            Err(PdfError::Encrypted)
        ));
    }

    #[test]
    fn info_title_is_cleaned() {
        let e = extract_pdf(&simple(&["body"], Some("A\u{1} B \n\t  C")), &u()).unwrap();
        assert_eq!(e.title, "A B C");
    }

    #[test]
    fn one_huge_page_is_bounded_but_keeps_its_prefix() {
        // ~5.5 MB of output on one page: over the per-page byte budget.
        let line = "a".repeat(1000);
        let page: String = (0..5500)
            .map(|i| format!("BT /F1 12 Tf 72 {} Td ({line}) Tj ET\n", i % 700 + 10))
            .collect();
        let e = extract_pdf(&build(&[page], None, true, |_, _| {}), &u()).unwrap();
        assert!(e.text.len() > 1024 * 1024 && e.text.len() <= MAX_PDF_TEXT_BYTES);
    }

    #[test]
    fn page_budget_trips_on_callbacks_and_bytes() {
        let bytes = simple(&["abcdefghij"], None);
        let doc = Document::load_mem(&bytes).unwrap();
        let tight = Limits {
            bytes: 3,
            calls: usize::MAX,
        };
        let t = render_page(&doc, 1, tight).unwrap();
        assert!(t.trim().len() <= 3, "{t:?}");
        let few = Limits {
            bytes: usize::MAX,
            calls: 2,
        };
        assert!(render_page(&doc, 1, few).unwrap().len() < 10);
        let ok = Limits {
            bytes: usize::MAX,
            calls: usize::MAX,
        };
        assert!(render_page(&doc, 1, ok).unwrap().contains("abcdefghij"));
    }

    #[test]
    fn panic_maps_to_malformed() {
        let r: Result<(), PdfError> = guarded(|| panic!("boom"));
        assert!(matches!(r, Err(PdfError::Malformed(m)) if m == "parser panicked"));
    }
}
