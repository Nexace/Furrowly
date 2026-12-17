//! PPTX to Markdown: one `## Slide <n>: <title>` section per slide, in `sldIdLst` order.
//!
//! shortcut: bullets are guessed from the slide XML alone (placeholders and explicit bullet
//! characters; the layout and master are not read), and charts, SmartArt and images are
//! skipped. Upgrade when users ask.

use quick_xml::events::Event;

use super::package::{attr, attr_ns, next_event, push_text, relationships, xml_reader};
use super::{MAX_CELLS, OfficeError, OfficeText, Package, Sink, core_title, table_md};
use crate::pdf::MAX_PDF_TEXT_BYTES;

const MAX_SLIDES: usize = 500;

/// One paragraph: indent level, explicit bullet setting, text.
struct Para {
    lvl: usize,
    bullet: Option<bool>,
    text: String,
}

enum Item {
    /// A text shape; `ph` is its placeholder type ("" when the type is absent).
    Shape {
        ph: Option<String>,
        paras: Vec<Para>,
    },
    Table(String),
}

#[derive(Default)]
struct Slide {
    title: String,
    items: Vec<Item>,
    truncated: bool,
    /// The presentation's table cell cap was hit: no later slide is read.
    out_of_cells: bool,
}

fn push_table(slide: &mut Slide, rows: &[Vec<String>]) {
    let (table, cut) = table_md(rows);
    slide.truncated |= cut;
    if !table.is_empty() {
        slide.items.push(Item::Table(table));
    }
}

pub fn pptx_to_markdown(pkg: &mut Package) -> Result<OfficeText, OfficeError> {
    let title = core_title(pkg)?;
    let deck = pkg.read("ppt/presentation.xml")?;
    let ids = slide_ids(&deck)?;
    let rels = relationships(pkg, "ppt/presentation.xml")?;

    let mut sink = Sink::default();
    let (mut capped, mut cells) = (false, 0usize);
    for (i, rid) in ids.iter().enumerate() {
        if i >= MAX_SLIDES {
            capped = true;
            break;
        }
        let Some(rel) = rels
            .iter()
            .find(|r| r.id == *rid && r.kind.ends_with("/slide"))
        else {
            continue;
        };
        let Some(xml) = pkg.read_opt(&rel.target)? else {
            continue;
        };
        let slide = read_slide(&xml, &mut cells)?;
        let (notes, notes_truncated, notes_out_of_cells) =
            notes_of(pkg, &rel.target, &mut cells)?;
        capped |= slide.truncated || notes_truncated;

        let mut parts = vec![if slide.title.is_empty() {
            format!("## Slide {}", i + 1)
        } else {
            format!("## Slide {}: {}", i + 1, slide.title)
        }];
        for item in &slide.items {
            match item {
                Item::Shape { ph, paras } => parts.push(render_shape(ph.as_deref(), paras)),
                Item::Table(t) => parts.push(t.clone()),
            }
        }
        if !notes.is_empty() {
            parts.push(format!("Notes:\n{}", notes.join("\n")));
        }
        sink.block(&parts.join("\n\n"));
        if sink.truncated || slide.out_of_cells || notes_out_of_cells {
            break;
        }
    }
    let mut text = sink.finish(title);
    text.truncated |= capped;
    text.capped = capped;
    Ok(text)
}

/// Relationship ids of `p:sldId` entries in slide order, at most `MAX_SLIDES + 1`.
fn slide_ids(deck: &[u8]) -> Result<Vec<String>, OfficeError> {
    let mut r = xml_reader(deck)?;
    let mut out = Vec::new();
    loop {
        match next_event(&mut r)? {
            Event::Start(e) if e.local_name().as_ref() == "sldId" => {
                out.extend(attr_ns(&e, "id"));
            }
            Event::Eof => break,
            _ => {}
        }
        if out.len() > MAX_SLIDES {
            break;
        }
    }
    Ok(out)
}

/// Paragraphs of the notes page body placeholder of `slide_part`, if it has one.
fn notes_of(
    pkg: &mut Package,
    slide_part: &str,
    cells: &mut usize,
) -> Result<(Vec<String>, bool, bool), OfficeError> {
    let rels = relationships(pkg, slide_part)?;
    let Some(rel) = rels.iter().find(|r| r.kind.ends_with("/notesSlide")) else {
        return Ok((Vec::new(), false, false));
    };
    let Some(xml) = pkg.read_opt(&rel.target)? else {
        return Ok((Vec::new(), false, false));
    };
    let notes = read_slide(&xml, cells)?;
    let lines = notes
        .items
        .into_iter()
        .filter_map(|item| match item {
            Item::Shape { ph, paras } if ph.as_deref() == Some("body") => Some(paras),
            _ => None,
        })
        .flatten()
        .map(|p| p.text)
        .collect();
    Ok((lines, notes.truncated, notes.out_of_cells))
}

/// Bullets for body-like placeholders and explicit bullet characters; titles, footers,
/// dates and slide numbers are not text content. Other shapes are plain paragraphs.
fn render_shape(ph: Option<&str>, paras: &[Para]) -> String {
    let body_like = matches!(ph, Some("" | "body" | "obj"));
    let lines: Vec<String> = paras
        .iter()
        .map(|p| {
            if p.bullet.unwrap_or(body_like) {
                format!("{}- {}", "  ".repeat(p.lvl.min(8)), p.text)
            } else {
                p.text.clone()
            }
        })
        .collect();
    lines.join("\n")
}

/// Appends an in-progress text shape, whether its closing tag was seen or the byte cap cut it.
fn flush_shape(slide: &mut Slide, shape: &mut Option<(Option<String>, Vec<Para>)>) {
    if let Some((ph, paras)) = shape.take() {
        let skip = matches!(
            ph.as_deref(),
            Some("dt" | "ftr" | "sldNum" | "hdr" | "sldImg")
        );
        if matches!(ph.as_deref(), Some("title" | "ctrTitle")) {
            if slide.title.is_empty() {
                let words: Vec<&str> = paras.iter().map(|p| p.text.as_str()).collect();
                slide.title = words.join(" ");
            }
        } else if !paras.is_empty() && !skip {
            slide.items.push(Item::Shape { ph, paras });
        }
    }
}

/// Shapes and tables of one slide or notes page, in document order. Table rows and cells
/// count against `MAX_CELLS` through `cells`.
fn read_slide(xml: &[u8], cells: &mut usize) -> Result<Slide, OfficeError> {
    let mut r = xml_reader(xml)?;
    let mut slide = Slide::default();
    let mut shape: Option<(Option<String>, Vec<Para>)> = None;
    let (mut para, mut in_para, mut in_t) = (None::<Para>, false, false);
    let (mut in_tbl, mut rows) = (false, Vec::<Vec<String>>::new());
    let (mut fallback, mut bytes) = (0usize, 0usize);
    loop {
        match next_event(&mut r)? {
            Event::Start(e) => match e.local_name().as_ref() {
                "sp" => shape = Some((None, Vec::new())),
                "ph" => {
                    if let Some((ph, _)) = shape.as_mut() {
                        *ph = Some(attr(&e, "type").unwrap_or_default());
                    }
                }
                "tbl" => (in_tbl, rows) = (true, Vec::new()),
                "tr" if in_tbl => {
                    *cells += 1;
                    rows.push(Vec::new());
                }
                "tc" if in_tbl => {
                    *cells += 1;
                    if let Some(row) = rows.last_mut() {
                        row.push(String::new());
                    }
                }
                "p" => {
                    in_para = true;
                    para = Some(Para {
                        lvl: 0,
                        bullet: None,
                        text: String::new(),
                    });
                }
                "pPr" => {
                    if let Some(p) = para.as_mut() {
                        p.lvl = attr(&e, "lvl").and_then(|l| l.parse().ok()).unwrap_or(0);
                    }
                }
                "buNone" => {
                    if let Some(p) = para.as_mut() {
                        p.bullet = Some(false);
                    }
                }
                "buChar" | "buAutoNum" => {
                    if let Some(p) = para.as_mut() {
                        p.bullet = Some(true);
                    }
                }
                "t" if in_para => in_t = true,
                "br" => {
                    if let Some(p) = para.as_mut() {
                        p.text.push(' ');
                    }
                }
                "Fallback" => fallback += 1,
                _ => {}
            },
            Event::End(e) => match e.local_name().as_ref() {
                "t" => in_t = false,
                "p" => {
                    in_para = false;
                    let Some(mut p) = para.take() else { continue };
                    p.text = p.text.split_whitespace().collect::<Vec<_>>().join(" ");
                    if p.text.is_empty() || fallback > 0 {
                        continue;
                    }
                    bytes += p.text.len();
                    if in_tbl {
                        if let Some(cell) = rows.last_mut().and_then(|r| r.last_mut()) {
                            if !cell.is_empty() {
                                cell.push(' ');
                            }
                            cell.push_str(&p.text);
                        }
                    } else if let Some((_, paras)) = shape.as_mut() {
                        paras.push(p);
                    }
                }
                "sp" => flush_shape(&mut slide, &mut shape),
                "tbl" => {
                    in_tbl = false;
                    push_table(&mut slide, &std::mem::take(&mut rows));
                }
                "Fallback" => fallback = fallback.saturating_sub(1),
                _ => {}
            },
            Event::Eof => break,
            ev => {
                if in_t
                    && fallback == 0
                    && let Some(p) = para.as_mut()
                {
                    push_text(&ev, &mut p.text);
                }
            }
        }
        if *cells > MAX_CELLS {
            (slide.truncated, slide.out_of_cells) = (true, true);
            break;
        }
        if bytes > MAX_PDF_TEXT_BYTES {
            slide.truncated = true;
            break;
        }
    }
    if in_tbl {
        push_table(&mut slide, &rows);
    }
    flush_shape(&mut slide, &mut shape);
    Ok(slide)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::office::{OfficeKind, test_package};

    const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
    const NS: &str = r#"xmlns:p="urn:p" xmlns:a="urn:a" xmlns:r="urn:r""#;

    fn shape(ph: &str, paras: &str) -> String {
        format!(
            r#"<p:sp><p:nvSpPr><p:cNvPr id="2" name="s"/><p:cNvSpPr/><p:nvPr>{ph}</p:nvPr></p:nvSpPr><p:txBody><a:bodyPr/>{paras}</p:txBody></p:sp>"#
        )
    }

    fn para(text: &str) -> String {
        format!("<a:p><a:r><a:t>{text}</a:t></a:r></a:p>")
    }

    fn slide(shapes: &str) -> String {
        format!(r#"<p:sld {NS}><p:cSld><p:spTree>{shapes}</p:spTree></p:cSld></p:sld>"#)
    }

    /// A deck of `(slide xml, notes paragraphs)` in presentation order. The rels are listed
    /// in reverse and slide files are numbered backwards, so order must come from `sldIdLst`.
    fn deck(slides: &[(String, Option<&str>)]) -> Vec<u8> {
        let n = slides.len();
        let mut parts: Vec<(String, String)> = Vec::new();
        let (mut ids, mut rels) = (String::new(), String::new());
        for (i, (xml, notes)) in slides.iter().enumerate() {
            let file = n - i;
            ids += &format!(r#"<p:sldId id="{}" r:id="rId{i}"/>"#, 256 + i);
            rels = format!(
                r#"<Relationship Id="rId{i}" Type="{REL}/slide" Target="slides/slide{file}.xml"/>{rels}"#
            );
            parts.push((format!("ppt/slides/slide{file}.xml"), xml.clone()));
            if let Some(notes) = notes {
                parts.push((
                    format!("ppt/slides/_rels/slide{file}.xml.rels"),
                    format!(
                        r#"<Relationships xmlns="urn:r"><Relationship Id="rId1" Type="{REL}/slideLayout" Target="../slideLayouts/l.xml"/><Relationship Id="rId2" Type="{REL}/notesSlide" Target="../notesSlides/notesSlide{file}.xml"/></Relationships>"#
                    ),
                ));
                let body = shape(r#"<p:ph type="body" idx="1"/>"#, notes);
                let img = shape(r#"<p:ph type="sldImg"/>"#, "");
                let num = shape(r#"<p:ph type="sldNum"/>"#, &para("7"));
                parts.push((
                    format!("ppt/notesSlides/notesSlide{file}.xml"),
                    slide(&format!("{img}{body}{num}")),
                ));
            }
        }
        parts.push((
            "ppt/presentation.xml".into(),
            format!(r#"<p:presentation {NS}><p:sldIdLst>{ids}</p:sldIdLst></p:presentation>"#),
        ));
        parts.push((
            "ppt/_rels/presentation.xml.rels".into(),
            format!(r#"<Relationships xmlns="urn:r">{rels}</Relationships>"#),
        ));
        let refs: Vec<(&str, &str)> = parts
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        test_package(OfficeKind::Pptx, &refs)
    }

    fn convert(bytes: &[u8]) -> Result<OfficeText, OfficeError> {
        pptx_to_markdown(&mut Package::open(bytes)?)
    }

    fn md(slides: &[(String, Option<&str>)]) -> String {
        convert(&deck(slides)).expect("converts").markdown
    }

    #[test]
    fn slides_in_presentation_order() {
        let first = slide(&shape(r#"<p:ph type="title"/>"#, &para("First")));
        let second = slide(&shape(r#"<p:ph type="title"/>"#, &para("Second")));
        assert_eq!(
            md(&[(first, None), (second, None)]),
            "## Slide 1: First\n\n## Slide 2: Second"
        );
    }

    #[test]
    fn title_and_bullet_levels() {
        let body = shape(
            r#"<p:ph idx="1"/>"#,
            &format!(
                r#"{}<a:p><a:pPr lvl="1"/><a:r><a:t>two</a:t></a:r><a:br/><a:r><a:t>b</a:t></a:r></a:p><a:p><a:pPr lvl="2"/><a:r><a:t>three</a:t></a:r></a:p><a:p><a:pPr><a:buNone/></a:pPr><a:r><a:t>plain</a:t></a:r></a:p>"#,
                para("one")
            ),
        );
        let title = shape(
            r#"<p:ph type="ctrTitle"/>"#,
            &format!("{}{}", para("Big"), para("Idea")),
        );
        let subtitle = shape(r#"<p:ph type="subTitle" idx="1"/>"#, &para("by me"));
        let textbox = shape("", &para("a loose note"));
        let footer = shape(r#"<p:ph type="ftr"/>"#, &para("Confidential"));
        let number = shape(r#"<p:ph type="sldNum"/>"#, &para("3"));
        let out = md(&[(
            slide(&format!("{title}{subtitle}{body}{textbox}{footer}{number}")),
            None,
        )]);
        assert_eq!(
            out,
            "## Slide 1: Big Idea\n\nby me\n\n- one\n  - two b\n    - three\nplain\n\na loose note"
        );
    }

    #[test]
    fn untitled_slide_and_group_shapes() {
        let inner = shape(r#"<p:ph idx="1"/>"#, &para("grouped"));
        let out = md(&[(slide(&format!("<p:grpSp>{inner}</p:grpSp>")), None)]);
        assert_eq!(out, "## Slide 1\n\n- grouped");
    }

    #[test]
    fn tables_become_markdown_tables() {
        let cell = |t: &str| format!("<a:tc><a:txBody>{}</a:txBody></a:tc>", para(t));
        let tbl = format!(
            "<p:graphicFrame><a:graphic><a:graphicData><a:tbl><a:tr>{}{}</a:tr><a:tr>{}{}</a:tr></a:tbl></a:graphicData></a:graphic></p:graphicFrame>",
            cell("H1"),
            cell("H|2"),
            cell("a"),
            cell("b")
        );
        let out = md(&[(slide(&tbl), None)]);
        assert_eq!(
            out,
            "## Slide 1\n\n| H1 | H\\|2 |\n| --- | --- |\n| a | b |"
        );
    }

    #[test]
    fn notes_included() {
        let s = slide(&shape(r#"<p:ph type="title"/>"#, &para("T")));
        let notes = format!("{}{}", para("say hi"), para("then leave"));
        assert_eq!(
            md(&[(s, Some(notes.as_str()))]),
            "## Slide 1: T\n\nNotes:\nsay hi\nthen leave"
        );
    }

    #[test]
    fn slide_cap() {
        let slides: Vec<(String, Option<&str>)> = (0..501)
            .map(|i| {
                (
                    slide(&shape(r#"<p:ph type="title"/>"#, &para(&format!("S{i}")))),
                    None,
                )
            })
            .collect();
        let t = convert(&deck(&slides)).expect("converts");
        assert!(t.truncated);
        assert_eq!(t.markdown.matches("## Slide ").count(), 500);
        assert!(t.markdown.contains("S499") && !t.markdown.contains("S500"));
    }

    #[test]
    fn output_capped() {
        let big = para(&"x".repeat(100_000));
        let s = slide(&shape(r#"<p:ph idx="1"/>"#, &big.repeat(30)));
        let t = convert(&deck(&[(s, None)])).expect("converts");
        assert!(t.truncated);
        assert!(t.markdown.len() <= crate::pdf::MAX_PDF_TEXT_BYTES);
        assert!(
            t.markdown.len() > 1000,
            "an in-progress capped shape must be kept, got {} bytes",
            t.markdown.len()
        );
    }

    #[test]
    fn huge_empty_table_is_capped() {
        // One row of 100,000 empty cells, then many empty rows: padding every row to the
        // widest would build gigabytes.
        let rows = 20_000;
        let tbl = |inner: String| {
            format!(
                "<p:graphicFrame><a:graphic><a:graphicData><a:tbl>{inner}</a:tbl></a:graphicData></a:graphic></p:graphicFrame>"
            )
        };
        let wide = tbl(format!(
            "<a:tr>{}</a:tr>{}",
            "<a:tc/>".repeat(100_000),
            "<a:tr/>".repeat(rows)
        ));
        let t = convert(&deck(&[(slide(&wide), None)])).expect("converts");
        assert!(t.truncated);
        assert!(t.markdown.len() <= crate::pdf::MAX_PDF_TEXT_BYTES);
        let header = t.markdown.lines().nth(2).map(|l| l.matches('|').count());
        assert_eq!(header, Some(201));
        // Millions of cells: the cell cap stops the parse, and no later slide is read.
        let many = tbl(format!("<a:tr>{}</a:tr>", "<a:tc/>".repeat(4_000_000)));
        let after = slide(&shape(r#"<p:ph type="title"/>"#, &para("After")));
        let t = convert(&deck(&[(slide(&many), None), (after, None)])).expect("converts");
        assert!(t.truncated);
        assert!(t.markdown.len() < 4096, "{}", t.markdown.len());
        assert!(!t.markdown.contains("After"));
    }

    #[test]
    fn doctype_and_missing_parts() {
        let evil = format!(
            r#"<!DOCTYPE x [<!ENTITY e SYSTEM "file:///etc/passwd">]><p:sld {NS}><p:cSld><p:spTree/></p:cSld></p:sld>"#
        );
        assert_eq!(convert(&deck(&[(evil, None)])), Err(OfficeError::Doctype));
        assert_eq!(
            convert(&test_package(OfficeKind::Pptx, &[])),
            Err(OfficeError::NotOffice)
        );
    }
}
