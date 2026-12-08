//! XLSX to Markdown: one `## <sheet>` heading and table per sheet, in workbook order.
//!
//! Rows are streamed and sized by what the cells say, never by the declared `<dimension>`.
//!
//! shortcut: dates stay serial numbers (no `styles.xml` number formats), rows are emitted
//! in file order without gaps for missing row numbers, merged cells are not expanded.
//! Upgrade when users ask.

use quick_xml::events::Event;

use super::package::{attr, attr_ns, next_event, push_text, relationships, xml_reader};
use super::{OfficeError, OfficeText, Package, Sink, core_title, table_md};
use crate::pdf::MAX_PDF_TEXT_BYTES;

const MAX_SHARED_STRINGS: usize = 200_000;
const MAX_SHARED_BYTES: usize = 16 << 20;
const MAX_SHEETS: usize = 50;
const MAX_ROWS: usize = 10_000;
const MAX_COLS: usize = 200;
const MAX_CELLS: usize = 200_000;
const MAX_NAME_CHARS: usize = 100;

#[derive(Default)]
struct Sheet {
    rows: Vec<Vec<String>>,
    truncated: bool,
    /// The workbook cell cap was hit: no later sheet is read.
    out_of_cells: bool,
}

pub fn xlsx_to_markdown(pkg: &mut Package) -> Result<OfficeText, OfficeError> {
    let title = core_title(pkg)?;
    let book = pkg.read("xl/workbook.xml")?;
    let sheets = sheet_list(&book)?;
    let rels = relationships(pkg, "xl/workbook.xml")?;
    let shared_part = rels
        .iter()
        .find(|r| r.kind.ends_with("/sharedStrings"))
        .map_or("xl/sharedStrings.xml", |r| r.target.as_str());
    let shared = shared_strings(pkg, shared_part)?;

    let mut sink = Sink::default();
    let (mut capped, mut cells) = (false, 0usize);
    for (i, (name, rid)) in sheets.iter().enumerate() {
        if i >= MAX_SHEETS {
            capped = true;
            break;
        }
        let Some(rel) = rels
            .iter()
            .find(|r| r.id == *rid && r.kind.ends_with("/worksheet"))
        else {
            continue;
        };
        let Some(xml) = pkg.read_opt(&rel.target)? else {
            continue;
        };
        let sheet = read_sheet(&xml, &shared, &mut cells)?;
        let table = table_md(&sheet.rows);
        sink.block(&if table.is_empty() {
            format!("## {name}")
        } else {
            format!("## {name}\n\n{table}")
        });
        capped |= sheet.truncated;
        if sink.truncated || sheet.out_of_cells {
            break;
        }
    }
    let mut text = sink.finish(title);
    text.truncated |= capped;
    Ok(text)
}

/// `(name, relationship id)` of every sheet in workbook order, at most `MAX_SHEETS + 1`.
fn sheet_list(book: &[u8]) -> Result<Vec<(String, String)>, OfficeError> {
    let mut r = xml_reader(book)?;
    let mut out = Vec::new();
    loop {
        match next_event(&mut r)? {
            Event::Start(e) if e.local_name().as_ref() == "sheet" => {
                if let Some(rid) = attr_ns(&e, "id") {
                    let name = attr(&e, "name").unwrap_or_default();
                    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
                    out.push((name.chars().take(MAX_NAME_CHARS).collect(), rid));
                }
            }
            Event::Eof => break,
            _ => {}
        }
        if out.len() > MAX_SHEETS {
            break;
        }
    }
    Ok(out)
}

/// Text of every `<si>` (rich-text runs joined, phonetic runs dropped), in index order.
fn shared_strings(pkg: &mut Package, part: &str) -> Result<Vec<String>, OfficeError> {
    let Some(xml) = pkg.read_opt(part)? else {
        return Ok(Vec::new());
    };
    let too_big = OfficeError::TooLarge("shared strings");
    let mut r = xml_reader(&xml)?;
    let (mut out, mut bytes) = (Vec::new(), 0usize);
    let (mut cur, mut in_si, mut in_t, mut phonetic) = (String::new(), false, false, 0usize);
    loop {
        match next_event(&mut r)? {
            Event::Start(e) => match e.local_name().as_ref() {
                "si" => {
                    if out.len() >= MAX_SHARED_STRINGS {
                        return Err(too_big);
                    }
                    (in_si, cur) = (true, String::new());
                }
                "rPh" => phonetic += 1,
                "t" if in_si && phonetic == 0 => in_t = true,
                _ => {}
            },
            Event::End(e) => match e.local_name().as_ref() {
                "si" => {
                    in_si = false;
                    bytes += cur.len();
                    out.push(std::mem::take(&mut cur));
                }
                "rPh" => phonetic = phonetic.saturating_sub(1),
                "t" => in_t = false,
                _ => {}
            },
            Event::Eof => break,
            ev => {
                if in_t {
                    push_text(&ev, &mut cur);
                    if bytes + cur.len() > MAX_SHARED_BYTES {
                        return Err(too_big);
                    }
                }
            }
        }
    }
    Ok(out)
}

#[derive(Default)]
struct Cell {
    col: Option<usize>,
    kind: String,
    v: String,
    inline: String,
}

/// Zero-based column of a reference like `AB12`.
fn col_of(r: &str) -> Option<usize> {
    let letters = r.bytes().take_while(|b| b.is_ascii_alphabetic());
    let n = letters.fold(0usize, |n, b| {
        n.saturating_mul(26)
            .saturating_add(usize::from(b.to_ascii_uppercase() - b'A') + 1)
    });
    n.checked_sub(1)
}

fn read_sheet(xml: &[u8], shared: &[String], cells: &mut usize) -> Result<Sheet, OfficeError> {
    let mut r = xml_reader(xml)?;
    let mut sh = Sheet::default();
    let (mut row, mut cell): (Vec<String>, Option<Cell>) = (Vec::new(), None);
    let (mut in_row, mut next_col, mut pending_empty, mut bytes) = (false, 0usize, 0usize, 0usize);
    let (mut in_v, mut in_t, mut phonetic) = (false, false, 0usize);
    'parse: loop {
        match next_event(&mut r)? {
            Event::Start(e) => match e.local_name().as_ref() {
                "row" => (in_row, next_col) = (true, 0),
                "c" if in_row => {
                    cell = Some(Cell {
                        col: attr(&e, "r").as_deref().and_then(col_of),
                        kind: attr(&e, "t").unwrap_or_default(),
                        ..Cell::default()
                    });
                }
                "v" if cell.is_some() => in_v = true,
                "rPh" => phonetic += 1,
                "t" if cell.is_some() && phonetic == 0 => in_t = true,
                _ => {}
            },
            Event::End(e) => match e.local_name().as_ref() {
                "v" => in_v = false,
                "t" => in_t = false,
                "rPh" => phonetic = phonetic.saturating_sub(1),
                "c" => {
                    let Some(c) = cell.take() else { continue };
                    let col = c.col.unwrap_or(next_col);
                    next_col = col.saturating_add(1);
                    let text = match c.kind.as_str() {
                        "s" => {
                            c.v.trim()
                                .parse::<usize>()
                                .ok()
                                .and_then(|i| shared.get(i))
                                .map_or("", String::as_str)
                        }
                        "inlineStr" => c.inline.as_str(),
                        "b" => match c.v.trim() {
                            "1" => "TRUE",
                            "0" => "FALSE",
                            other => other,
                        },
                        _ => c.v.trim(),
                    };
                    if text.trim().is_empty() {
                        continue;
                    }
                    if col >= MAX_COLS {
                        sh.truncated = true;
                        continue;
                    }
                    bytes += text.len();
                    if *cells >= MAX_CELLS || bytes > MAX_PDF_TEXT_BYTES {
                        (sh.truncated, sh.out_of_cells) = (true, *cells >= MAX_CELLS);
                        break 'parse;
                    }
                    *cells += 1;
                    if row.len() <= col {
                        row.resize(col + 1, String::new());
                    }
                    if let Some(slot) = row.get_mut(col) {
                        *slot = text.to_string();
                    }
                }
                "row" => {
                    in_row = false;
                    while row.last().is_some_and(String::is_empty) {
                        row.pop();
                    }
                    if row.is_empty() {
                        pending_empty += 1;
                        continue;
                    }
                    // Blank rows count only once data follows them; leading ones are dropped.
                    let blanks = if sh.rows.is_empty() { 0 } else { pending_empty };
                    pending_empty = 0;
                    if sh.rows.len() + blanks + 1 > MAX_ROWS {
                        sh.truncated = true;
                        break 'parse;
                    }
                    sh.rows.extend(std::iter::repeat_n(Vec::new(), blanks));
                    sh.rows.push(std::mem::take(&mut row));
                }
                "sheetData" => break,
                _ => {}
            },
            Event::Eof => break,
            ev => {
                if let Some(c) = cell.as_mut() {
                    if in_v {
                        push_text(&ev, &mut c.v);
                    } else if in_t {
                        push_text(&ev, &mut c.inline);
                    }
                }
            }
        }
    }
    Ok(sh)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::{OfficeKind, test_package};

    const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

    /// A workbook with the given sheets (name, sheet XML) and optional shared strings.
    fn book(sheets: &[(&str, String)], shared: Option<&str>) -> Vec<u8> {
        let mut parts: Vec<(String, String)> = Vec::new();
        let (mut wb, mut rels) = (String::new(), String::new());
        for (i, (name, xml)) in sheets.iter().enumerate() {
            wb += &format!(r#"<sheet name="{name}" sheetId="{i}" r:id="rId{i}"/>"#);
            // Rels listed in reverse: the order must come from workbook.xml.
            rels = format!(
                r#"<Relationship Id="rId{i}" Type="{REL}/worksheet" Target="worksheets/sheet{i}.xml"/>{rels}"#
            );
            parts.push((format!("xl/worksheets/sheet{i}.xml"), xml.clone()));
        }
        parts.push((
            "xl/workbook.xml".into(),
            format!(r#"<workbook xmlns="urn:x" xmlns:r="{REL}"><sheets>{wb}</sheets></workbook>"#),
        ));
        if let Some(ss) = shared {
            rels += &format!(
                r#"<Relationship Id="rIdS" Type="{REL}/sharedStrings" Target="sharedStrings.xml"/>"#
            );
            parts.push(("xl/sharedStrings.xml".into(), ss.to_string()));
        }
        parts.push((
            "xl/_rels/workbook.xml.rels".into(),
            format!(r#"<Relationships xmlns="urn:r">{rels}</Relationships>"#),
        ));
        let refs: Vec<(&str, &str)> = parts
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        test_package(OfficeKind::Xlsx, &refs)
    }

    fn sheet(rows: &str) -> String {
        format!(r#"<worksheet xmlns="urn:x"><sheetData>{rows}</sheetData></worksheet>"#)
    }

    fn convert(bytes: &[u8]) -> Result<OfficeText, OfficeError> {
        xlsx_to_markdown(&mut Package::open(bytes)?)
    }

    fn md(sheets: &[(&str, String)], shared: Option<&str>) -> String {
        convert(&book(sheets, shared)).expect("converts").markdown
    }

    #[test]
    fn two_sheets_with_shared_and_inline_strings() {
        let shared = r#"<sst xmlns="urn:x"><si><t>Name</t></si><si><r><t>Ap</t></r><r><rPr/><t>ple</t></r><rPh sb="0"><t>ignored</t></rPh></si><si><t>Qty</t></si></sst>"#;
        let s1 = sheet(
            r#"<row r="1"><c r="A1" t="s"><v>0</v></c><c r="B1" t="s"><v>2</v></c></row>
            <row r="2"><c r="A2" t="s"><v>1</v></c><c r="B2"><v>3</v></c></row>"#,
        );
        let s2 = sheet(
            r#"<row r="1"><c r="A1" t="inlineStr"><is><t>note</t></is></c><c r="B1" t="b"><v>1</v></c><c r="C1" t="b"><v>0</v></c><c r="D1" t="e"><v>#DIV/0!</v></c></row>"#,
        );
        let out = md(&[("Fruit", s1), ("Misc", s2)], Some(shared));
        assert_eq!(
            out,
            "## Fruit\n\n| Name | Qty |\n| --- | --- |\n| Apple | 3 |\n\n## Misc\n\n| note | TRUE | FALSE | #DIV/0! |\n| --- | --- | --- | --- |"
        );
    }

    #[test]
    fn sheet_order_follows_workbook_xml() {
        let a = sheet(r#"<row><c><v>1</v></c></row>"#);
        let b = sheet(r#"<row><c><v>2</v></c></row>"#);
        let out = md(&[("Z", a), ("A", b)], None);
        assert!(
            out.find("## Z").expect("Z") < out.find("## A").expect("A"),
            "{out}"
        );
    }

    #[test]
    fn sparse_cells_by_reference() {
        let s = sheet(
            r#"<row r="1"><c r="A1" t="inlineStr"><is><t>a</t></is></c><c r="C1" t="inlineStr"><is><t>c</t></is></c></row>
            <row r="2"><c t="inlineStr"><is><t>x</t></is></c><c t="inlineStr"><is><t>y</t></is></c></row>
            <row r="3"/><row r="4"><c r="B4"><v>7|8</v></c></row><row r="5"/>"#,
        );
        assert_eq!(
            md(&[("S", s)], None),
            "## S\n\n| a |  | c |\n| --- | --- | --- |\n| x | y |  |\n|  |  |  |\n|  | 7\\|8 |  |"
        );
    }

    #[test]
    fn formula_uses_cached_value() {
        let s = sheet(
            r#"<row><c r="A1"><v>2</v></c><c r="B1"><f>A1*2</f><v>4</v></c><c r="C1" t="str"><f>"x"&amp;"y"</f><v>xy</v></c><c r="D1"><f>NOW()</f></c></row>"#,
        );
        assert_eq!(
            md(&[("S", s)], None),
            "## S\n\n| 2 | 4 | xy |\n| --- | --- | --- |"
        );
    }

    #[test]
    fn shared_strings_cap() {
        let sis = "<si><t>x</t></si>".repeat(200_001);
        let ss = format!(r#"<sst xmlns="urn:x">{sis}</sst>"#);
        let bytes = book(&[("S", sheet(""))], Some(&ss));
        assert_eq!(
            convert(&bytes),
            Err(OfficeError::TooLarge("shared strings"))
        );
        let ok = format!(
            r#"<sst xmlns="urn:x">{}</sst>"#,
            "<si><t>x</t></si>".repeat(200_000)
        );
        assert!(convert(&book(&[("S", sheet(""))], Some(&ok))).is_ok());
        let big = format!("<si><t>{}</t></si>", "x".repeat(9 << 20));
        let ss = format!(r#"<sst xmlns="urn:x">{big}{big}</sst>"#);
        let bytes = book(&[("S", sheet(""))], Some(&ss));
        assert_eq!(
            convert(&bytes),
            Err(OfficeError::TooLarge("shared strings"))
        );
    }

    #[test]
    fn declared_dimension_ignored() {
        let s = r#"<worksheet xmlns="urn:x"><dimension ref="A1:XFD1048576"/><sheetData><row r="1"><c r="A1"><v>1</v></c></row></sheetData></worksheet>"#.to_string();
        assert_eq!(md(&[("S", s)], None), "## S\n\n| 1 |\n| --- |");
        let far = sheet(r#"<row r="1048576"><c r="XFD1048576"><v>1</v></c></row>"#);
        let t = convert(&book(&[("S", far)], None)).expect("converts");
        assert_eq!(t.markdown, "## S");
        assert!(t.truncated, "column 16384 is over the 200 column cap");
    }

    #[test]
    fn row_and_cell_caps() {
        let rows: String = (1..=10_500)
            .map(|i| format!(r#"<row><c><v>{i}</v></c></row>"#))
            .collect();
        let t = convert(&book(&[("S", sheet(&rows))], None)).expect("converts");
        assert!(t.truncated);
        let lines = t
            .markdown
            .lines()
            .filter(|l| l.starts_with("| ") && !l.starts_with("| ---"))
            .count();
        assert_eq!(lines, 10_000);

        // 210,000 cells over 10,000 rows: the workbook stops at 200,000.
        let row = format!("<row>{}</row>", "<c><v>1</v></c>".repeat(21));
        let t = convert(&book(
            &[("S", sheet(&row.repeat(10_000))), ("T", sheet(&row))],
            None,
        ))
        .expect("converts");
        assert!(t.truncated);
        assert!(!t.markdown.contains("## T"), "no sheet after the cell cap");
        let rows = t.markdown.lines().filter(|l| l.starts_with("| 1 ")).count();
        assert_eq!(rows, 200_000 / 21);

        let wide = sheet(r#"<row><c r="A1"><v>1</v></c><c r="GU1"><v>2</v></c></row>"#);
        let t = convert(&book(&[("S", wide)], None)).expect("converts");
        assert_eq!(t.markdown, "## S\n\n| 1 |\n| --- |");
        assert!(t.truncated);
    }

    #[test]
    fn sheet_cap() {
        let sheets: Vec<(String, String)> = (0..51)
            .map(|i| (format!("S{i}"), sheet(r#"<row><c><v>1</v></c></row>"#)))
            .collect();
        let refs: Vec<(&str, String)> = sheets
            .iter()
            .map(|(n, x)| (n.as_str(), x.clone()))
            .collect();
        let t = convert(&book(&refs, None)).expect("converts");
        assert!(t.truncated);
        assert_eq!(t.markdown.matches("## S").count(), 50);
    }

    #[test]
    fn doctype_in_any_part_refused() {
        let evil = r#"<!DOCTYPE x [<!ENTITY e SYSTEM "file:///etc/passwd">]><sst xmlns="urn:x"><si><t>&e;</t></si></sst>"#;
        assert_eq!(
            convert(&book(&[("S", sheet(""))], Some(evil))),
            Err(OfficeError::Doctype)
        );
        let s = r#"<!DOCTYPE x><worksheet xmlns="urn:x"><sheetData/></worksheet>"#.to_string();
        assert_eq!(convert(&book(&[("S", s)], None)), Err(OfficeError::Doctype));
    }

    #[test]
    fn missing_workbook_is_not_office() {
        assert_eq!(
            convert(&test_package(OfficeKind::Xlsx, &[])),
            Err(OfficeError::NotOffice)
        );
    }
}
