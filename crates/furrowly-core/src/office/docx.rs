//! DOCX to Markdown: headings, bullets, paragraphs and tables of `word/document.xml`.
//!
//! shortcut: no Markdown escaping of page text, list nesting levels are flattened, and
//! footnotes, comments, headers and footers are not read. Upgrade when users ask.

use quick_xml::events::Event;

use super::package::{attr, next_event, push_text, xml_reader};
use super::{MAX_CELLS, OfficeError, OfficeText, Package, Sink, core_title, table_md};
use crate::pdf::MAX_PDF_TEXT_BYTES;

#[derive(Default)]
struct Para {
    text: String,
    style: Option<String>,
    list: bool,
}

#[derive(Default)]
struct Docx {
    sink: Sink,
    para: Para,
    /// Depth of `w:tbl`; only the outermost table is rendered, inner text joins its cell.
    tbl_depth: usize,
    rows: Vec<Vec<String>>,
    table_bytes: usize,
    /// Every `w:tr` and `w:tc` seen, at any depth, counted against `MAX_CELLS`.
    cells: usize,
    /// A table or document cap cut the output.
    capped: bool,
}

impl Docx {
    fn end_paragraph(&mut self) {
        let para = std::mem::take(&mut self.para);
        let text = para.text.trim();
        if text.is_empty() {
            return;
        }
        if self.tbl_depth > 0 {
            if let Some(cell) = self.rows.last_mut().and_then(|r| r.last_mut()) {
                if !cell.is_empty() {
                    cell.push(' ');
                }
                cell.push_str(text);
                self.table_bytes += text.len() + 1;
            }
            return;
        }
        let one_line = || text.replace('\n', " ");
        let block = match heading_level(para.style.as_deref()) {
            Some(n) => format!("{} {}", "#".repeat(n), one_line()),
            None if para.list => format!("- {}", one_line()),
            None => text.to_string(),
        };
        self.sink.block(&block);
    }

    fn end_table(&mut self) {
        let (table, cut) = table_md(&self.rows);
        self.capped |= cut;
        self.sink.block(&table);
        self.rows.clear();
        self.table_bytes = 0;
    }
}

fn heading_level(style: Option<&str>) -> Option<usize> {
    let style = style?.to_ascii_lowercase().replace(' ', "");
    if style == "title" {
        return Some(1);
    }
    let level = style.strip_prefix("heading")?.parse::<usize>().ok()?;
    (1..=6).contains(&level).then_some(level)
}

pub fn docx_to_markdown(pkg: &mut Package) -> Result<OfficeText, OfficeError> {
    let title = core_title(pkg)?;
    let xml = pkg.read("word/document.xml")?;
    let mut r = xml_reader(&xml)?;
    let mut d = Docx::default();
    // Open `w:t`, `w:pPr`, `w:pPrChange` and `mc:Fallback` elements.
    let (mut in_t, mut in_ppr, mut in_change, mut fallback) = (false, false, 0usize, 0usize);
    loop {
        match next_event(&mut r)? {
            Event::Start(e) => match e.local_name().as_ref() {
                "p" => {
                    d.end_paragraph();
                    in_ppr = false;
                }
                "pPr" => in_ppr = true,
                "pPrChange" => in_change += 1,
                "pStyle" if in_ppr && in_change == 0 => d.para.style = attr(&e, "val"),
                "numPr" if in_ppr && in_change == 0 => d.para.list = true,
                "numId" if in_ppr && in_change == 0 => {
                    if attr(&e, "val").as_deref() == Some("0") {
                        d.para.list = false;
                    }
                }
                "t" => in_t = true,
                "br" | "cr" if !in_ppr => d.para.text.push('\n'),
                "tab" if !in_ppr => d.para.text.push(' '),
                "tbl" => d.tbl_depth += 1,
                "tr" if d.tbl_depth == 1 => {
                    d.cells += 1;
                    d.rows.push(Vec::new());
                }
                "tc" if d.tbl_depth == 1 => {
                    d.cells += 1;
                    if let Some(row) = d.rows.last_mut() {
                        row.push(String::new());
                    }
                }
                "tr" | "tc" => d.cells += 1,
                "Fallback" => fallback += 1,
                _ => {}
            },
            Event::End(e) => match e.local_name().as_ref() {
                "p" => d.end_paragraph(),
                "pPr" => in_ppr = false,
                "pPrChange" => in_change = in_change.saturating_sub(1),
                "t" => in_t = false,
                "tbl" => {
                    d.tbl_depth = d.tbl_depth.saturating_sub(1);
                    if d.tbl_depth == 0 {
                        d.end_table();
                    }
                }
                "Fallback" => fallback = fallback.saturating_sub(1),
                _ => {}
            },
            Event::Eof => break,
            ev => {
                if in_t && fallback == 0 {
                    push_text(&ev, &mut d.para.text);
                }
            }
        }
        if d.cells > MAX_CELLS || d.table_bytes > MAX_PDF_TEXT_BYTES {
            d.capped = true;
            break;
        }
        if d.sink.truncated {
            break;
        }
    }
    d.end_paragraph();
    if d.tbl_depth > 0 {
        d.end_table();
    }
    let mut text = d.sink.finish(title);
    text.truncated |= d.capped;
    text.capped = d.capped;
    Ok(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::{OfficeKind, test_package};
    use crate::pdf::MAX_PDF_TEXT_BYTES;

    const NS: &str = r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main""#;

    fn convert(parts: &[(&str, &str)]) -> Result<OfficeText, OfficeError> {
        let bytes = test_package(OfficeKind::Docx, parts);
        let mut pkg = Package::open(&bytes)?;
        docx_to_markdown(&mut pkg)
    }

    fn body(inner: &str) -> String {
        format!(r#"<?xml version="1.0"?><w:document {NS}><w:body>{inner}</w:body></w:document>"#)
    }

    fn md(inner: &str) -> String {
        convert(&[("word/document.xml", &body(inner))])
            .expect("converts")
            .markdown
    }

    #[test]
    fn headings_lists_and_paragraphs() {
        let out = md(r#"
            <w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Intro</w:t></w:r></w:p>
            <w:p><w:pPr><w:numPr><w:ilvl w:val="0"/><w:numId w:val="1"/></w:numPr></w:pPr><w:r><w:t>a</w:t></w:r></w:p>
            <w:p><w:r><w:t>b</w:t></w:r></w:p>"#);
        assert_eq!(out, "# Intro\n\n- a\n\nb");
        let out = md(
            r#"<w:p><w:pPr><w:pStyle w:val="Heading3"/></w:pPr><w:r><w:t>Deep</w:t></w:r></w:p>
            <w:p><w:pPr><w:pStyle w:val="Title"/></w:pPr><w:r><w:t>T</w:t></w:r></w:p>
            <w:p><w:pPr><w:numPr><w:numId w:val="0"/></w:numPr></w:pPr><w:r><w:t>not a bullet</w:t></w:r></w:p>"#,
        );
        assert_eq!(out, "### Deep\n\n# T\n\nnot a bullet");
    }

    #[test]
    fn runs_links_breaks_and_tabs() {
        let out = md(
            r#"<w:p><w:pPr><w:tabs><w:tab w:val="left" w:pos="720"/></w:tabs></w:pPr>
            <w:r><w:t xml:space="preserve">see </w:t></w:r>
            <w:hyperlink r:id="rId1" xmlns:r="urn:r"><w:r><w:t>the site</w:t></w:r></w:hyperlink>
            <w:r><w:tab/><w:t>x</w:t><w:br/><w:t>y</w:t></w:r>
            <w:del><w:r><w:delText>gone</w:delText></w:r></w:del>
            <w:r><w:instrText>HYPERLINK</w:instrText></w:r></w:p>"#,
        );
        assert_eq!(out, "see the site x\ny");
    }

    #[test]
    fn text_box_fallback_is_not_duplicated() {
        let out = md(r#"<w:p><w:r><w:t>before</w:t></w:r></w:p>
            <mc:AlternateContent xmlns:mc="urn:mc"><mc:Choice><w:p><w:r><w:t>boxed</w:t></w:r></w:p></mc:Choice>
            <mc:Fallback><w:p><w:r><w:t>boxed</w:t></w:r></w:p></mc:Fallback></mc:AlternateContent>"#);
        assert_eq!(out, "before\n\nboxed");
    }

    #[test]
    fn table_becomes_markdown_table() {
        let out = md(r#"<w:p><w:r><w:t>Before</w:t></w:r></w:p>
            <w:tbl>
              <w:tr><w:tc><w:p><w:r><w:t>Name</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>Qty</w:t></w:r></w:p></w:tc></w:tr>
              <w:tr><w:tc><w:p><w:r><w:t>Apple</w:t></w:r></w:p></w:tc><w:tc><w:p><w:r><w:t>3</w:t></w:r></w:p><w:p><w:r><w:t>more</w:t></w:r></w:p></w:tc></w:tr>
              <w:tr><w:tc><w:p><w:r><w:t>Short</w:t></w:r></w:p></w:tc></w:tr>
            </w:tbl>
            <w:p><w:r><w:t>After</w:t></w:r></w:p>"#);
        assert_eq!(
            out,
            "Before\n\n| Name | Qty |\n| --- | --- |\n| Apple | 3 more |\n| Short |  |\n\nAfter"
        );
    }

    #[test]
    fn nested_table_text_joins_the_outer_cell() {
        let out = md(r#"<w:tbl><w:tr><w:tc><w:p><w:r><w:t>outer</w:t></w:r></w:p>
            <w:tbl><w:tr><w:tc><w:p><w:r><w:t>inner</w:t></w:r></w:p></w:tc></w:tr></w:tbl></w:tc></w:tr></w:tbl>"#);
        assert_eq!(out, "| outer inner |\n| --- |");
    }

    #[test]
    fn title_from_core_props() {
        let core = r#"<cp:coreProperties xmlns:cp="urn:cp" xmlns:dc="http://purl.org/dc/elements/1.1/"><dc:title> Quarterly
            report </dc:title><dc:creator>Someone</dc:creator></cp:coreProperties>"#;
        let t = convert(&[
            (
                "word/document.xml",
                &body("<w:p><w:r><w:t>x</w:t></w:r></w:p>"),
            ),
            ("docProps/core.xml", core),
        ])
        .expect("converts");
        assert_eq!(t.title.as_deref(), Some("Quarterly report"));
        assert_eq!(md("<w:p><w:r><w:t>x</w:t></w:r></w:p>"), "x");
        let none = convert(&[("word/document.xml", &body(""))]).expect("converts");
        assert_eq!(
            (none.title, none.markdown.as_str(), none.truncated),
            (None, "", false)
        );
    }

    #[test]
    fn pipes_escaped_in_cells() {
        let out =
            md(r#"<w:tbl><w:tr><w:tc><w:p><w:r><w:t>a|b</w:t></w:r></w:p></w:tc></w:tr></w:tbl>"#);
        assert_eq!(out, "| a\\|b |\n| --- |");
    }

    #[test]
    fn backslash_before_pipe_is_escaped() {
        let out =
            md(r#"<w:tbl><w:tr><w:tc><w:p><w:r><w:t>a\|b</w:t></w:r></w:p></w:tc></w:tr></w:tbl>"#);
        assert_eq!(out, "| a\\\\\\|b |\n| --- |");
    }

    #[test]
    fn huge_empty_table_is_capped() {
        // One row of 100,000 empty cells, then 20,000 empty rows: padding every row to the
        // widest would build gigabytes.
        let rows = 20_000;
        let doc = body(&format!(
            "<w:tbl><w:tr>{}</w:tr>{}</w:tbl>",
            "<w:tc/>".repeat(100_000),
            "<w:tr/>".repeat(rows)
        ));
        let t = convert(&[("word/document.xml", &doc)]).expect("converts");
        assert!(t.truncated);
        assert!(t.markdown.len() <= MAX_PDF_TEXT_BYTES);
        assert_eq!(
            t.markdown.lines().next().map(|l| l.matches('|').count()),
            Some(201)
        );
        // Millions of cells in one row: the cell cap stops the parse long before the end.
        let doc = body(&format!(
            "<w:tbl><w:tr>{}</w:tr></w:tbl>",
            "<w:tc/>".repeat(4_000_000)
        ));
        let t = convert(&[("word/document.xml", &doc)]).expect("converts");
        assert!(t.truncated);
        assert!(t.markdown.len() < 4096, "{}", t.markdown.len());
    }

    #[test]
    fn entities_and_doctype() {
        assert_eq!(
            md("<w:p><w:r><w:t>a &amp; b &lt;c&gt; &#65;&bogus;</w:t></w:r></w:p>"),
            "a & b <c> A"
        );
        let xxe = format!(
            r#"<!DOCTYPE d [<!ENTITY e SYSTEM "file:///etc/passwd">]><w:document {NS}><w:body><w:p><w:r><w:t>&e;</w:t></w:r></w:p></w:body></w:document>"#
        );
        assert_eq!(
            convert(&[("word/document.xml", &xxe)]),
            Err(OfficeError::Doctype)
        );
        let core = r#"<!DOCTYPE d [<!ENTITY e "x">]><cp:coreProperties xmlns:cp="urn:cp"/>"#;
        let r = convert(&[
            ("word/document.xml", &body("")),
            ("docProps/core.xml", core),
        ]);
        assert_eq!(r, Err(OfficeError::Doctype));
    }

    #[test]
    fn missing_main_part_is_not_office() {
        assert_eq!(convert(&[]), Err(OfficeError::NotOffice));
    }

    #[test]
    fn output_capped() {
        let para = format!("<w:p><w:r><w:t>{}é</w:t></w:r></w:p>", "x".repeat(99));
        let doc = body(&para.repeat(31_000));
        assert!(doc.len() > 3 << 20);
        let t = convert(&[("word/document.xml", &doc)]).expect("converts");
        assert!(t.truncated);
        assert!(t.markdown.len() <= MAX_PDF_TEXT_BYTES);
        assert!(t.markdown.len() > MAX_PDF_TEXT_BYTES - 200);
    }
}
