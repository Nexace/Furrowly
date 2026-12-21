//! Office Open XML (`.docx`, `.xlsx`, `.pptx`) text extraction.
//!
//! Input is untrusted. [`package`] enforces the archive limits and the XML rules (no DTDs);
//! the readers on top of it must only parse parts through [`package::next_event`].

use serde::{Deserialize, Serialize};

use quick_xml::events::Event;
use url::Url;

use crate::extract::Extracted;
use crate::fetch::PDF_MAX_BYTES;
use crate::pdf::MAX_PDF_TEXT_BYTES;

pub mod docx;
pub mod package;
pub mod pptx;
pub mod xlsx;

pub use package::Package;
use package::{next_event, push_text, xml_reader};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OfficeKind {
    Docx,
    Xlsx,
    Pptx,
}

impl OfficeKind {
    /// The media type of the file itself (not of its main part).
    pub fn mime(self) -> &'static str {
        match self {
            OfficeKind::Docx => {
                "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
            }
            OfficeKind::Xlsx => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            OfficeKind::Pptx => {
                "application/vnd.openxmlformats-officedocument.presentationml.presentation"
            }
        }
    }

    /// How the store records documents of this kind.
    pub fn content_kind(self) -> crate::store::ContentKind {
        use crate::store::ContentKind;
        match self {
            OfficeKind::Docx => ContentKind::Docx,
            OfficeKind::Xlsx => ContentKind::Xlsx,
            OfficeKind::Pptx => ContentKind::Pptx,
        }
    }

    pub fn from_mime(mime: &str) -> Option<Self> {
        [Self::Docx, Self::Xlsx, Self::Pptx]
            .into_iter()
            .find(|k| k.mime() == mime)
    }

    /// The kind a URL path names by its file extension (`.docx`, `.xlsx`, `.pptx`, any case).
    pub fn from_path(path: &str) -> Option<Self> {
        let (_, ext) = path.rsplit_once('.')?;
        match ext.to_ascii_lowercase().as_str() {
            "docx" => Some(Self::Docx),
            "xlsx" => Some(Self::Xlsx),
            "pptx" => Some(Self::Pptx),
            _ => None,
        }
    }
}

/// Messages never contain file contents (entry names are cut to 64 chars).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OfficeError {
    #[error("not an Office Open XML document")]
    NotOffice,
    #[error("Office document too large: {0}")]
    TooLarge(&'static str),
    #[error("unsafe entry name in Office document")]
    BadPath(String),
    #[error("XML DOCTYPE is not allowed in Office documents")]
    Doctype,
    #[error("malformed XML in Office document: {0}")]
    Xml(String),
    #[error("malformed Office archive: {0}")]
    Zip(String),
    #[error("Office document is truncated")]
    Truncated,
}

/// The text of one document.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OfficeText {
    pub markdown: String,
    pub title: Option<String>,
    /// Output hit `MAX_PDF_TEXT_BYTES` or a reader cap (rows, cells, slides, sheets).
    pub truncated: bool,
    /// A reader cap (rows, cells, columns, slides, sheets) was hit; `truncated` is set too.
    pub capped: bool,
}

/// Text of an Office document, plus notices for anything cut. `url` supplies the title when
/// the document has none. Input over `PDF_MAX_BYTES` is refused before it is opened.
#[allow(dead_code)] // Used by office unit tests.
pub fn extract_office(bytes: &[u8], url: &Url) -> Result<(Extracted, Vec<String>), OfficeError> {
    extract_office_kind(bytes, url).map(|(extracted, notices, _)| (extracted, notices))
}

/// [`extract_office`] and the kind the package declares (the worker reports it).
pub fn extract_office_kind(
    bytes: &[u8],
    url: &Url,
) -> Result<(Extracted, Vec<String>, OfficeKind), OfficeError> {
    if bytes.len() > PDF_MAX_BYTES {
        return Err(OfficeError::TooLarge("input"));
    }
    let mut pkg = Package::open(bytes)?;
    let kind = pkg.kind()?;
    let text = match kind {
        OfficeKind::Docx => docx::docx_to_markdown(&mut pkg),
        OfficeKind::Xlsx => xlsx::xlsx_to_markdown(&mut pkg),
        OfficeKind::Pptx => pptx::pptx_to_markdown(&mut pkg),
    }?;
    let title = text.title.unwrap_or_else(|| {
        url.path_segments()
            .and_then(|mut s| s.next_back())
            .filter(|s| !s.is_empty())
            .or(url.host_str())
            .unwrap_or("document")
            .chars()
            .take(200)
            .collect()
    });
    let notices = match (text.capped, text.truncated) {
        (true, _) => vec!["document truncated (row or cell limit)".to_owned()],
        (false, true) => vec!["document text truncated at 2 MiB".to_owned()],
        (false, false) => Vec::new(),
    };
    let extracted = Extracted {
        title,
        text: text.markdown.clone(),
        markdown: text.markdown,
    };
    Ok((extracted, notices, kind))
}

/// Output blocks joined by a blank line, cut at `MAX_PDF_TEXT_BYTES` on a char boundary.
#[derive(Default)]
pub(crate) struct Sink {
    text: String,
    pub(crate) truncated: bool,
}

impl Sink {
    pub(crate) fn block(&mut self, block: &str) {
        if self.truncated || block.is_empty() {
            return;
        }
        let sep = if self.text.is_empty() { "" } else { "\n\n" };
        let room = MAX_PDF_TEXT_BYTES.saturating_sub(self.text.len() + sep.len());
        if room == 0 {
            self.truncated = true;
            return;
        }
        self.text.push_str(sep);
        let mut end = block.len().min(room);
        while !block.is_char_boundary(end) {
            end -= 1;
        }
        self.text.push_str(&block[..end]);
        self.truncated = end < block.len();
    }

    pub(crate) fn finish(self, title: Option<String>) -> OfficeText {
        OfficeText {
            markdown: self.text,
            title,
            truncated: self.truncated,
            capped: false,
        }
    }
}

/// Most columns kept per table, and most cells (plus rows, for docx and pptx tables) read
/// per document.
pub(crate) const MAX_COLS: usize = 200;
pub(crate) const MAX_CELLS: usize = 200_000;

/// A Markdown table: the first row is the header, short rows are padded, `\` and `|` are
/// escaped and line breaks inside a cell become spaces. Columns beyond `MAX_COLS` are
/// dropped and rows stop once the output passes `MAX_PDF_TEXT_BYTES`; the flag says
/// whether either cut happened.
pub(crate) fn table_md(rows: &[Vec<String>]) -> (String, bool) {
    let Some((head, rest)) = rows.split_first() else {
        return (String::new(), false);
    };
    let widest = rows.iter().map(Vec::len).max().unwrap_or(0);
    if widest == 0 {
        return (String::new(), false);
    }
    let cols = widest.min(MAX_COLS);
    let line = |row: &[String]| {
        let cells: Vec<String> = (0..cols)
            .map(|i| {
                let cell = row.get(i).map_or("", |c| c.trim());
                cell.replace(['\r', '\n'], " ")
                    .replace('\\', "\\\\")
                    .replace('|', "\\|")
            })
            .collect();
        format!("| {} |", cells.join(" | "))
    };
    let mut out = line(head);
    out.push_str("\n|");
    out.push_str(&" --- |".repeat(cols));
    let mut cut = widest > cols;
    for row in rest {
        if out.len() > MAX_PDF_TEXT_BYTES {
            cut = true;
            break;
        }
        out.push('\n');
        out.push_str(&line(row));
    }
    (out, cut)
}

/// `dc:title` of `docProps/core.xml`, if the part exists and is well formed. A DOCTYPE or
/// a size limit is still an error.
pub(crate) fn core_title(pkg: &mut Package) -> Result<Option<String>, OfficeError> {
    let Some(xml) = pkg.read_opt("docProps/core.xml")? else {
        return Ok(None);
    };
    let mut r = xml_reader(&xml)?;
    let (mut in_title, mut title) = (false, String::new());
    loop {
        match next_event(&mut r) {
            Ok(Event::Start(e)) if e.local_name().as_ref() == "title" => in_title = true,
            Ok(Event::End(e)) if e.local_name().as_ref() == "title" => break,
            Ok(Event::Eof) | Err(OfficeError::Xml(_)) => break,
            Ok(ev) if in_title => {
                push_text(&ev, &mut title);
            }
            Ok(_) => {}
            Err(e) => return Err(e),
        }
    }
    let title: String = title.split_whitespace().collect::<Vec<_>>().join(" ");
    Ok((!title.is_empty()).then(|| title.chars().take(200).collect()))
}

/// A zip with the given parts (stored, so the ratio cap never trips) and a
/// `[Content_Types].xml` naming `kind`'s main part.
#[cfg(test)]
pub(crate) fn test_package(kind: OfficeKind, parts: &[(&str, &str)]) -> Vec<u8> {
    use std::io::Write;
    let (main, content_type) = match kind {
        OfficeKind::Docx => (
            "/word/document.xml",
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document.main+xml",
        ),
        OfficeKind::Xlsx => (
            "/xl/workbook.xml",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml",
        ),
        OfficeKind::Pptx => (
            "/ppt/presentation.xml",
            "application/vnd.openxmlformats-officedocument.presentationml.presentation.main+xml",
        ),
    };
    let types = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="xml" ContentType="application/xml"/><Override PartName="{main}" ContentType="{content_type}"/></Types>"#
    );
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, body) in std::iter::once(&("[Content_Types].xml", types.as_str())).chain(parts) {
        w.start_file(*name, opts).expect("start_file");
        w.write_all(body.as_bytes()).expect("write");
    }
    w.finish().expect("finish").into_inner()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn docx(body: &str) -> Vec<u8> {
        let xml = format!(r#"<w:document xmlns:w="urn:w"><w:body>{body}</w:body></w:document>"#);
        test_package(OfficeKind::Docx, &[("word/document.xml", &xml)])
    }

    #[test]
    fn notices_tell_which_cap_was_hit() {
        let url = Url::parse("https://example.com/files/memo.docx").unwrap();
        let run = |body: &str| extract_office(&docx(body), &url).unwrap();

        let (extracted, notices) = run("<w:p><w:r><w:t>hi</w:t></w:r></w:p>");
        assert_eq!((extracted.title.as_str(), notices.len()), ("memo.docx", 0));

        // Only the 2 MiB output cap: about 2.9 MB of text.
        let long =
            "<w:p><w:r><w:t>Heron census of the northern marsh</w:t></w:r></w:p>".repeat(80_000);
        assert_eq!(run(&long).1, ["document text truncated at 2 MiB"]);

        // Only the cell cap: 250,000 empty cells, no text.
        let cells = format!("<w:tbl><w:tr>{}</w:tr></w:tbl>", "<w:tc/>".repeat(250_000));
        assert_eq!(run(&cells).1, ["document truncated (row or cell limit)"]);
    }

    #[test]
    fn kind_from_mime_and_extension() {
        for kind in [OfficeKind::Docx, OfficeKind::Xlsx, OfficeKind::Pptx] {
            assert_eq!(OfficeKind::from_mime(kind.mime()), Some(kind));
        }
        assert_eq!(OfficeKind::from_path("/a/B.XlsX"), Some(OfficeKind::Xlsx));
        assert_eq!(OfficeKind::from_path("/dir.docx/file"), None);
        assert_eq!(OfficeKind::from_path("/a.doc"), None);
    }
}
