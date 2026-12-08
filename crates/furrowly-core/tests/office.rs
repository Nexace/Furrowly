//! Word, Excel and PowerPoint files through `fetch_page`: fetch, type check, parse, index.
//! In-process workers; the isolated worker and the bomb fixtures are in
//! `furrowly-cli/tests/office_worker.rs` (they need the real `furrowly __worker` binary).

use std::io::Write;
use std::time::Duration;

use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineError, EngineOptions, IndexOutcome, Mode};
use furrowly_core::fetch::{FetchError, FetchLimits};
use furrowly_core::store::ContentKind;
use furrowly_core::worker::Isolation;
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
const PPTX: &str = "application/vnd.openxmlformats-officedocument.presentationml.presentation";
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

/// A zip (stored) with the content types naming `main` as the document's main part.
fn package(main: &str, parts: &[(&str, String)]) -> Vec<u8> {
    let types = format!(
        r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/{main}" ContentType="{}.main+xml"/></Types>"#,
        match main {
            "word/document.xml" => DOCX,
            "xl/workbook.xml" => XLSX,
            _ => PPTX,
        }
    );
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    for (name, body) in std::iter::once(&("[Content_Types].xml", types)).chain(parts) {
        w.start_file(*name, opts).unwrap();
        w.write_all(body.as_bytes()).unwrap();
    }
    w.finish().unwrap().into_inner()
}

fn docx(text: &str) -> Vec<u8> {
    package(
        "word/document.xml",
        &[(
            "word/document.xml",
            format!(
                r#"<w:document xmlns:w="urn:w"><w:body><w:p><w:r><w:t>{text}</w:t></w:r></w:p></w:body></w:document>"#
            ),
        )],
    )
}

fn xlsx(text: &str) -> Vec<u8> {
    package(
        "xl/workbook.xml",
        &[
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
                format!(
                    r#"<worksheet xmlns="urn:x"><sheetData><row><c t="inlineStr"><is><t>{text}</t></is></c></row></sheetData></worksheet>"#
                ),
            ),
        ],
    )
}

fn pptx(text: &str) -> Vec<u8> {
    let ns = r#"xmlns:p="urn:p" xmlns:a="urn:a" xmlns:r="urn:r""#;
    package(
        "ppt/presentation.xml",
        &[
            (
                "ppt/presentation.xml",
                format!(
                    r#"<p:presentation {ns}><p:sldIdLst><p:sldId id="256" r:id="rId1"/></p:sldIdLst></p:presentation>"#
                ),
            ),
            (
                "ppt/_rels/presentation.xml.rels",
                format!(
                    r#"<Relationships xmlns="urn:r"><Relationship Id="rId1" Type="{REL}/slide" Target="slides/slide1.xml"/></Relationships>"#
                ),
            ),
            (
                "ppt/slides/slide1.xml",
                format!(
                    r#"<p:sld {ns}><p:cSld><p:spTree><p:sp><p:nvSpPr><p:cNvPr id="2" name="s"/><p:cNvSpPr/><p:nvPr><p:ph type="title"/></p:nvPr></p:nvSpPr><p:txBody><a:bodyPr/><a:p><a:r><a:t>{text}</a:t></a:r></a:p></p:txBody></p:sp></p:spTree></p:cSld></p:sld>"#
                ),
            ),
        ],
    )
}

/// Tests parse in this process: `allow_in_process` stands in for the isolated worker that the
/// production engine requires for PDF and Office files.
async fn engine(dir: &TempDir, allow_in_process: bool) -> Engine {
    Engine::open_with_options(
        Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        },
        EngineOptions {
            limits: FetchLimits {
                allow_private: true,
                timeout: Duration::from_secs(5),
                ..FetchLimits::default()
            },
            isolation: Isolation::InProcess,
            allow_in_process_pdf: allow_in_process,
            ..EngineOptions::default()
        },
    )
    .await
    .unwrap()
}

async fn serve(site: &MockServer, at: &str, content_type: &str, body: Vec<u8>) -> String {
    Mock::given(method("GET"))
        .and(path(at))
        .respond_with(ResponseTemplate::new(200).set_body_raw(body, content_type))
        .mount(site)
        .await;
    format!("{}{at}", site.uri())
}

#[tokio::test]
async fn fetch_page_reads_docx_xlsx_pptx() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir, true).await;
    let site = MockServer::start().await;
    let cases = [
        (
            "/a.docx",
            DOCX,
            docx("Pelican migration"),
            ContentKind::Docx,
        ),
        ("/b.xlsx", XLSX, xlsx("Heron census"), ContentKind::Xlsx),
        ("/c.pptx", PPTX, pptx("Egret roadmap"), ContentKind::Pptx),
    ];
    for (at, mime, bytes, kind) in cases {
        let url = serve(&site, at, mime, bytes).await;
        let out = engine.fetch_page(&url, true).await.unwrap();
        let word = match kind {
            ContentKind::Docx => "Pelican",
            ContentKind::Xlsx => "Heron",
            _ => "Egret",
        };
        assert!(out.markdown.contains(word), "{}", out.markdown);
        assert_eq!(out.indexed, IndexOutcome::Indexed);
        let found = engine.search(word, Mode::Local, 5).await.unwrap();
        assert_eq!(found.results.len(), 1, "{word}");
        let seen = engine.inspect(&url).await.unwrap().unwrap();
        assert_eq!(seen.doc.content_kind, kind);
    }
    // The three types are announced in the Accept header of the page request.
    let requests = site.received_requests().await.unwrap();
    let page = requests.iter().find(|r| r.url.path() == "/a.docx").unwrap();
    let accept = page.headers.get("accept").unwrap().to_str().unwrap();
    for mime in [DOCX, XLSX, PPTX] {
        assert!(accept.contains(mime), "{accept}");
    }
}

#[tokio::test]
async fn octet_stream_with_docx_extension_is_sniffed() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir, true).await;
    let site = MockServer::start().await;
    let bytes = docx("Sniffed pelican");
    for (i, (at, mime)) in [
        ("/one.docx", "application/octet-stream"),
        ("/Two.DOCX", "application/zip"),
    ]
    .into_iter()
    .enumerate()
    {
        let url = serve(&site, at, mime, bytes.clone()).await;
        let out = engine.fetch_page(&url, true).await.unwrap();
        assert!(out.markdown.contains("Sniffed pelican"), "{i}");
        let seen = engine.inspect(&url).await.unwrap().unwrap();
        assert_eq!(seen.doc.content_kind, ContentKind::Docx);
    }

    // Without the extension, or with an extension but no zip signature, it stays refused.
    let plain = serve(
        &site,
        "/download",
        "application/octet-stream",
        bytes.clone(),
    )
    .await;
    let zipped = serve(&site, "/files/a.zip", "application/zip", bytes.clone()).await;
    let fake = serve(
        &site,
        "/fake.docx",
        "application/octet-stream",
        b"hello".to_vec(),
    )
    .await;
    let text_pk = serve(
        &site,
        "/pk.xlsx",
        "application/zip",
        b"PK\x05\x06rest".to_vec(),
    )
    .await;
    for url in [plain, zipped, fake, text_pk] {
        let err = engine.fetch_page(&url, false).await.unwrap_err();
        assert!(
            matches!(err, EngineError::Fetch(FetchError::UnsupportedType(_))),
            "{url}: {err}"
        );
    }
}

#[tokio::test]
async fn office_refused_without_isolation() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir, false).await;
    let site = MockServer::start().await;
    let url = serve(&site, "/a.docx", DOCX, docx("secret pelican")).await;
    let err = engine.fetch_page(&url, true).await.unwrap_err();
    assert!(matches!(err, EngineError::Unsupported(_)), "{err}");
    assert!(engine.inspect(&url).await.unwrap().is_none());
}
