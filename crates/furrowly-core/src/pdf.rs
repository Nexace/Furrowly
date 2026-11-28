//! PDF text extraction.
//!
//! Input is untrusted. Work is capped before text extraction (page count) and on
//! output (bytes), and parser panics are caught and reported as malformed input.

use std::panic::{AssertUnwindSafe, catch_unwind};

use lopdf::Document;
use pdf_extract::PlainTextOutput;
use url::Url;

use crate::extract::Extracted;

/// Most pages read from one PDF.
pub const MAX_PDF_PAGES: u32 = 300;
/// Most text bytes kept from one PDF.
pub const MAX_PDF_TEXT_BYTES: usize = 2 * 1024 * 1024;
/// Longest title taken from the first text line.
const MAX_TITLE_CHARS: usize = 200;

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
pub fn extract_pdf(bytes: &[u8], url: &Url) -> Result<Extracted, PdfError> {
    guarded(|| extract_inner(bytes, url))
}

/// Run `f`, mapping a panic to `Malformed`: in-process parsing has no worker to contain it.
fn guarded<T>(f: impl FnOnce() -> Result<T, PdfError>) -> Result<T, PdfError> {
    catch_unwind(AssertUnwindSafe(f))
        .unwrap_or_else(|_| Err(PdfError::Malformed("parser panicked".into())))
}

fn extract_inner(bytes: &[u8], url: &Url) -> Result<Extracted, PdfError> {
    let doc = Document::load_mem(bytes).map_err(|e| match e {
        lopdf::Error::Decryption(_) => PdfError::Encrypted,
        e => PdfError::Malformed(e.to_string()),
    })?;
    if doc.is_encrypted() || doc.was_encrypted() {
        return Err(PdfError::Encrypted);
    }
    // Reject on the declared count first: it costs nothing, the page walk does.
    if let Some(n) = declared_page_count(&doc).filter(|n| *n > i64::from(MAX_PDF_PAGES)) {
        return Err(PdfError::TooManyPages(u32::try_from(n).unwrap_or(u32::MAX)));
    }
    let pages = u32::try_from(doc.get_pages().len()).unwrap_or(u32::MAX);
    if pages > MAX_PDF_PAGES {
        return Err(PdfError::TooManyPages(pages));
    }

    let mut out: Vec<String> = Vec::new();
    let mut total = 0;
    for n in 1..=pages {
        let mut page = String::new();
        let mut sink = PlainTextOutput::new(&mut page);
        // A page that fails to render is skipped; the rest still index.
        if pdf_extract::output_doc_page(&doc, &mut sink, n).is_err() {
            continue;
        }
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
    let title = title.trim();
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

    #[test]
    fn page_missing_mediabox_does_not_panic() {
        let bytes = build(&[text_page("hi")], None, false, |_, _| {});
        assert!(matches!(
            extract_pdf(&bytes, &u()),
            Err(PdfError::Malformed(_))
        ));
    }

    #[test]
    fn panic_maps_to_malformed() {
        let r: Result<(), PdfError> = guarded(|| panic!("boom"));
        assert!(matches!(r, Err(PdfError::Malformed(m)) if m == "parser panicked"));
    }
}
