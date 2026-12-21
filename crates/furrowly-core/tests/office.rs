//! Word, Excel and PowerPoint files through `fetch_page`: fetch, type check, parse, index.
//! In-process workers; the isolated worker and the bomb fixtures are in
//! `furrowly-cli/tests/office_worker.rs` (they need the real `furrowly __worker` binary).

use std::io::Write;
use std::time::Duration;

use furrowly_core::config::Config;
use furrowly_core::engine::{
    Engine, EngineError, EngineOptions, IndexOutcome, Mode, SearchRequest,
};
use furrowly_core::fetch::{
    FetchError, FetchLimits, FetchOptions, FetchOutcome, Fetcher, PDF_MAX_BYTES,
};
use furrowly_core::store::ContentKind;
use furrowly_core::worker::Isolation;
use tempfile::TempDir;
use url::Url;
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
        let found = engine
            .search(SearchRequest::new(word, Mode::Local, 5))
            .await
            .unwrap();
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

/// Minimal PDF with one line of text.
fn pdf(text: &str) -> Vec<u8> {
    let content = format!("BT /F1 12 Tf 72 700 Td ({text}) Tj ET");
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
         /Resources << /Font << /F1 5 0 R >> >> >>"
            .to_string(),
        format!(
            "<< /Length {} >>\nstream\n{content}\nendstream",
            content.len()
        ),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
    ];
    let mut out = b"%PDF-1.4\n".to_vec();
    let mut offsets = Vec::new();
    for (i, body) in objects.iter().enumerate() {
        offsets.push(out.len());
        out.extend(format!("{} 0 obj\n{body}\nendobj\n", i + 1).bytes());
    }
    let xref = out.len();
    let size = objects.len() + 1;
    out.extend(format!("xref\n0 {size}\n0000000000 65535 f \n").bytes());
    for offset in offsets {
        out.extend(format!("{offset:010} 00000 n \n").bytes());
    }
    out.extend(
        format!("trailer\n<< /Size {size} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n").bytes(),
    );
    out
}

#[tokio::test]
async fn untyped_body_is_settled_by_its_signature_and_the_served_name() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir, true).await;
    let site = MockServer::start().await;
    // /dl has no extension but redirects to a .docx.
    Mock::given(method("GET"))
        .and(path("/dl"))
        .respond_with(ResponseTemplate::new(302).insert_header("location", "/x.docx"))
        .mount(&site)
        .await;
    serve(
        &site,
        "/x.docx",
        "application/octet-stream",
        docx("Redirected heron"),
    )
    .await;
    let out = engine
        .fetch_page(&format!("{}/dl", site.uri()), true)
        .await
        .unwrap();
    assert!(
        out.markdown.contains("Redirected heron"),
        "{}",
        out.markdown
    );
    let seen = engine.inspect(out.url.as_str()).await.unwrap().unwrap();
    assert_eq!(seen.doc.content_kind, ContentKind::Docx);

    // A PDF that is served under a .docx name is still a PDF.
    let url = serve(
        &site,
        "/pdf/x.docx",
        "application/octet-stream",
        pdf("Mislabelled pelican"),
    )
    .await;
    let out = engine.fetch_page(&url, true).await.unwrap();
    assert!(out.markdown.contains("pelican"), "{}", out.markdown);
    let seen = engine.inspect(&url).await.unwrap().unwrap();
    assert_eq!(seen.doc.content_kind, ContentKind::Pdf);
}

#[tokio::test]
async fn office_type_ignores_case_and_parameters() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir, true).await;
    let site = MockServer::start().await;
    let mime = XLSX.replacen("application", "APPLICATION", 1);
    Mock::given(method("GET"))
        .and(path("/sheet"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(xlsx("Cased heron"))
                .insert_header("Content-Type", format!("{mime}; charset=binary").as_str()),
        )
        .mount(&site)
        .await;
    let url = format!("{}/sheet", site.uri());
    let out = engine.fetch_page(&url, true).await.unwrap();
    assert!(out.markdown.contains("Cased heron"), "{}", out.markdown);
    let seen = engine.inspect(&url).await.unwrap().unwrap();
    assert_eq!(seen.doc.content_kind, ContentKind::Xlsx);
}

/// A server that answers one request with `head`, then `body` chunks from `next` until the
/// client hangs up. Returns its URL.
fn raw_server(head: String, mut next: impl FnMut() -> Option<Vec<u8>> + Send + 'static) -> Url {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = Url::parse(&format!("http://{}/file", listener.local_addr().unwrap())).unwrap();
    std::thread::spawn(move || {
        use std::io::{Read, Write};
        let Ok((mut sock, _)) = listener.accept() else {
            return;
        };
        let mut buf = [0u8; 2048];
        let _ = sock.read(&mut buf);
        if sock.write_all(head.as_bytes()).is_err() {
            return;
        }
        while let Some(chunk) = next() {
            if sock.write_all(&chunk).is_err() {
                return;
            }
        }
    });
    url
}

fn fetcher() -> Fetcher {
    Fetcher::new(FetchLimits {
        allow_private: true,
        timeout: Duration::from_secs(10),
        ..FetchLimits::default()
    })
    .unwrap()
}

#[tokio::test]
async fn office_size_cap_counts_the_bytes_that_arrive() {
    // Chunked, so no Content-Length to check up front: the cap stops the read.
    let mut first = true;
    let url = raw_server(
        format!("HTTP/1.1 200 OK\r\ncontent-type: {DOCX}\r\ntransfer-encoding: chunked\r\n\r\n"),
        move || {
            let mut data = vec![b'y'; 16 * 1024];
            if std::mem::take(&mut first) {
                data[..4].copy_from_slice(b"PK\x03\x04");
            }
            let mut chunk = format!("{:x}\r\n", data.len()).into_bytes();
            chunk.extend_from_slice(&data);
            chunk.extend_from_slice(b"\r\n");
            Some(chunk)
        },
    );
    let err = fetcher()
        .fetch_with(&url, &FetchOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(err, FetchError::TooLarge { .. }), "{err:?}");

    // A Content-Length over the cap is refused before the body is read.
    let site = MockServer::start().await;
    let big = vec![0u8; PDF_MAX_BYTES + (1 << 20)];
    let url = serve(&site, "/big.xlsx", XLSX, big).await;
    let err = fetcher()
        .fetch_with(&Url::parse(&url).unwrap(), &FetchOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(err, FetchError::TooLarge { .. }), "{err:?}");

    // A Content-Length of 1 KiB in front of 21 MiB: at most 1 KiB is taken.
    let mut sent = 0usize;
    let url = raw_server(
        format!("HTTP/1.1 200 OK\r\ncontent-type: {DOCX}\r\ncontent-length: 1024\r\n\r\n"),
        move || {
            if sent >= PDF_MAX_BYTES + (1 << 20) {
                return None;
            }
            let mut data = vec![b'z'; 64 * 1024];
            if sent == 0 {
                data[..4].copy_from_slice(b"PK\x03\x04");
            }
            sent += data.len();
            Some(data)
        },
    );
    match fetcher().fetch_with(&url, &FetchOptions::default()).await {
        Ok(FetchOutcome::Fetched(page)) => assert_eq!(page.bytes_read, 1024),
        other => panic!("{other:?}"),
    }
}
