//! Writes the two Office files `scripts/bench-phase7.sh` parses: `report-200p.docx` (200 pages
//! of 500 words) and `data-5mb.xlsx` (a 10,000 x 20 sheet, the parser's cell cap, padded with
//! an incompressible media part to 5 MB). Fixed-seed generator, so every run writes the same
//! bytes.
//!
//! `make_office_fixtures <out_dir>` prints one `<name> <bytes>` line per file.

use std::error::Error;
use std::io::Write;
use std::path::Path;

use zip::CompressionMethod;
use zip::write::SimpleFileOptions;

const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";
const XLSX_BYTES: usize = 5_000_000;

/// Fixed-seed LCG (no `rand` dependency).
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, bound: usize) -> usize {
        self.next() as usize % bound
    }

    /// A pronounceable word of two to four syllables.
    fn word(&mut self) -> String {
        const ONSETS: [&str; 10] = ["b", "d", "f", "g", "k", "l", "m", "n", "r", "s"];
        const NUCLEI: [&str; 5] = ["a", "e", "i", "o", "u"];
        (0..2 + self.below(3))
            .map(|_| format!("{}{}", ONSETS[self.below(10)], NUCLEI[self.below(5)]))
            .collect()
    }

    fn noise(&mut self, n: usize) -> Vec<u8> {
        (0..n).map(|_| self.next() as u8).collect()
    }
}

/// A zip whose content types name `main` (of `kind`) as the main part; the first entry.
fn package(
    main: &str,
    kind: &str,
    parts: &[(&str, &[u8], CompressionMethod)],
) -> Result<Vec<u8>, Box<dyn Error>> {
    let types = format!(
        r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/{main}" ContentType="{kind}.main+xml"/></Types>"#
    );
    let mut zip = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let all = std::iter::once((
        "[Content_Types].xml",
        types.as_bytes(),
        CompressionMethod::Stored,
    ))
    .chain(parts.iter().copied());
    for (name, data, method) in all {
        zip.start_file(
            name,
            SimpleFileOptions::default().compression_method(method),
        )?;
        zip.write_all(data)?;
    }
    Ok(zip.finish()?.into_inner())
}

fn docx(rng: &mut Lcg) -> Result<Vec<u8>, Box<dyn Error>> {
    let vocabulary: Vec<String> = (0..2_000).map(|_| rng.word()).collect();
    let mut body = String::new();
    // 200 pages: a heading and four paragraphs of 100 words each, 500 words a page.
    for page in 1..=200 {
        body.push_str(&format!(
            r#"<w:p><w:pPr><w:pStyle w:val="Heading1"/></w:pPr><w:r><w:t>Page {page}</w:t></w:r></w:p>"#
        ));
        for _ in 0..4 {
            let words: Vec<&str> = (0..100)
                .map(|_| vocabulary[rng.below(vocabulary.len())].as_str())
                .collect();
            body.push_str(&format!(
                "<w:p><w:r><w:t>{}</w:t></w:r></w:p>",
                words.join(" ")
            ));
        }
    }
    let xml = format!(r#"<w:document xmlns:w="urn:w"><w:body>{body}</w:body></w:document>"#);
    package(
        "word/document.xml",
        DOCX,
        &[(
            "word/document.xml",
            xml.as_bytes(),
            CompressionMethod::Deflated,
        )],
    )
}

fn xlsx(rng: &mut Lcg) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut rows = String::new();
    for _ in 0..10_000 {
        rows.push_str("<row>");
        for col in 0..20 {
            if col % 2 == 0 {
                rows.push_str(&format!("<c><v>{}</v></c>", rng.next()));
            } else {
                let token = format!("{}{}", rng.word(), rng.next() % 100_000);
                rows.push_str(&format!(r#"<c t="inlineStr"><is><t>{token}</t></is></c>"#));
            }
        }
        rows.push_str("</row>");
    }
    let parts = [
        (
            "xl/workbook.xml",
            format!(
                r#"<workbook xmlns="urn:x" xmlns:r="{REL}"><sheets><sheet name="Data" sheetId="1" r:id="rId1"/></sheets></workbook>"#
            ),
        ),
        (
            "xl/_rels/workbook.xml.rels",
            format!(
                r#"<Relationships xmlns="urn:r"><Relationship Id="rId1" Type="{REL}/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#
            ),
        ),
        (
            "xl/worksheets/sheet1.xml",
            format!(r#"<worksheet xmlns="urn:x"><sheetData>{rows}</sheetData></worksheet>"#),
        ),
    ];
    let build = |pad: &[u8]| {
        let mut entries: Vec<(&str, &[u8], CompressionMethod)> = parts
            .iter()
            .map(|(name, xml)| (*name, xml.as_bytes(), CompressionMethod::Deflated))
            .collect();
        entries.push(("xl/media/image1.bin", pad, CompressionMethod::Stored));
        package("xl/workbook.xml", XLSX, &entries)
    };
    // The sheet alone first, then a stored media part that lifts the file to 5 MB (embedded
    // pictures are what make real workbooks that big).
    let bare = build(&[])?;
    let pad = rng.noise(XLSX_BYTES.saturating_sub(bare.len()));
    build(&pad)
}

fn main() -> Result<(), Box<dyn Error>> {
    let out = std::env::args()
        .nth(1)
        .ok_or("usage: make_office_fixtures <out_dir>")?;
    let out = Path::new(&out);
    std::fs::create_dir_all(out)?;
    let mut rng = Lcg(0x00C0_FFEE_1234_5678);
    for (name, bytes) in [
        ("report-200p.docx", docx(&mut rng)?),
        ("data-5mb.xlsx", xlsx(&mut rng)?),
    ] {
        std::fs::write(out.join(name), &bytes)?;
        println!("{name} {}", bytes.len());
    }
    Ok(())
}
