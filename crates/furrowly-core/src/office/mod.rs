//! Office Open XML (`.docx`, `.xlsx`, `.pptx`) text extraction.
//!
//! Input is untrusted. [`package`] enforces the archive limits and the XML rules (no DTDs);
//! the readers on top of it must only parse parts through [`package::next_event`].

use serde::{Deserialize, Serialize};

pub mod package;

pub use package::Package;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OfficeKind {
    Docx,
    Xlsx,
    Pptx,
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
