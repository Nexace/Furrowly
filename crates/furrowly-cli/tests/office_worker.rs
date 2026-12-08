//! Office files in the isolated worker: the real `furrowly __worker` child with `memory_mb: 512`.
//! Only Linux enforces that limit (`RLIMIT_AS`, so CI there is the proof); Windows runs the
//! child in a Job Object, and macOS only samples the child's RSS every 500 ms and does not
//! enforce it. Every hostile file must end in a clean error or a capped result with a notice,
//! with the same child still answering the next job (the pool's 30 s limit bounds each run).

use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use furrowly_core::config::Config;
use furrowly_core::engine::{Engine, EngineError, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::store::ContentKind;
use furrowly_core::worker::{Isolation, Job, JobOutput, WorkerError, WorkerPool};
use tempfile::TempDir;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};
use zip::CompressionMethod;
use zip::write::SimpleFileOptions;

const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
const TEXT_LIMIT: usize = 2 * 1024 * 1024;

fn isolation() -> Isolation {
    Isolation::Process {
        program: PathBuf::from(env!("CARGO_BIN_EXE_furrowly")),
        args: vec!["__worker".into()],
        memory_mb: 512,
        env: Vec::new(),
    }
}

fn base() -> Url {
    Url::parse("https://example.com/files/report.docx").unwrap()
}

/// A zip of `(name, bytes, method)` entries; the first is `[Content_Types].xml`, which names
/// `word/document.xml` as the main part.
fn zip_of(entries: &[(&str, &[u8], CompressionMethod)]) -> Vec<u8> {
    let types = format!(
        r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/word/document.xml" ContentType="{DOCX}.main+xml"/></Types>"#
    );
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let all = std::iter::once((
        "[Content_Types].xml",
        types.as_bytes(),
        CompressionMethod::Stored,
    ))
    .chain(entries.iter().copied());
    for (name, data, method) in all {
        w.start_file(
            name,
            SimpleFileOptions::default().compression_method(method),
        )
        .unwrap();
        w.write_all(data).unwrap();
    }
    w.finish().unwrap().into_inner()
}

/// Incompressible filler: it lifts the ratio cap (100 x input) above what a bomb inflates to.
fn noise(n: usize) -> Vec<u8> {
    let mut x = 0x9E37_79B9_u32;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

fn docx(text: &str) -> Vec<u8> {
    let xml = format!(
        r#"<w:document xmlns:w="urn:w"><w:body><w:p><w:r><w:t>{text}</w:t></w:r></w:p></w:body></w:document>"#
    );
    zip_of(&[(
        "word/document.xml",
        xml.as_bytes(),
        CompressionMethod::Stored,
    )])
}

/// A deflated `word/document.xml` of `xml`, with `pad` bytes of noise stored beside it.
fn docx_xml(xml: &[u8], pad: usize) -> Vec<u8> {
    zip_of(&[
        ("word/pad.bin", &noise(pad), CompressionMethod::Stored),
        ("word/document.xml", xml, CompressionMethod::Deflated),
    ])
}

fn table(row: &str, rows: usize) -> Vec<u8> {
    format!(
        r#"<w:document xmlns:w="urn:w"><w:body><w:tbl><w:tr>{row}</w:tr>{}</w:tbl></w:body></w:document>"#,
        "<w:tr/>".repeat(rows)
    )
    .into_bytes()
}

/// Well-formed `document.xml` of about `n` bytes: far more text than the 2 MiB output cap.
fn paragraphs(n: usize) -> Vec<u8> {
    let p = "<w:p><w:r><w:t>Heron census of the northern marsh</w:t></w:r></w:p>";
    format!(
        r#"<w:document xmlns:w="urn:w"><w:body>{}</w:body></w:document>"#,
        p.repeat(n / p.len())
    )
    .into_bytes()
}

/// Zeros that inflate to `n` bytes, from about `n / 1000` bytes of input.
fn zeros(n: usize) -> Vec<u8> {
    vec![0; n]
}

/// Declares 10 bytes in every local and central header, whatever the entry really holds.
fn lie_about_sizes(mut zip: Vec<u8>) -> Vec<u8> {
    for i in 0..zip.len().saturating_sub(30) {
        let at = match &zip[i..i + 4] {
            b"PK\x03\x04" => i + 22,
            b"PK\x01\x02" => i + 24,
            _ => continue,
        };
        zip[at..at + 4].copy_from_slice(&10u32.to_le_bytes());
    }
    zip
}

/// 380,000 central-directory records (about 19.8 MB, just under the 20 MiB input cap) and an
/// end record that claims 65,535 of them.
fn central_directory_bomb() -> Vec<u8> {
    let mut out = Vec::with_capacity(380_000 * 52 + 22);
    for i in 0..380_000u32 {
        let mut record = [0u8; 46];
        record[..4].copy_from_slice(b"PK\x01\x02");
        record[28..30].copy_from_slice(&6u16.to_le_bytes());
        out.extend_from_slice(&record);
        out.extend_from_slice(format!("{i:06}").as_bytes());
    }
    let size = u32::try_from(out.len()).unwrap();
    out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
    out.extend_from_slice(&u16::MAX.to_le_bytes());
    out.extend_from_slice(&u16::MAX.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
    out.extend_from_slice(&[0; 6]);
    out
}

/// What a clean answer to a hostile file looks like.
enum Expect {
    /// The job fails with a message containing this.
    Error(&'static str),
    /// The job succeeds with capped output and a notice containing this.
    Capped(&'static str),
}
use Expect::{Capped, Error};

struct Bomb {
    name: &'static str,
    bytes: Vec<u8>,
    expect: Expect,
}

/// The archive and XML limits are exact-cap unit tests in `office::package` and the readers;
/// here the files that reach the readers (the three tables and the paragraphs) double as memory
/// smoke tests at the worker's limit, and the rest check that the worker reports instead of
/// dying.
fn bombs() -> Vec<Bomb> {
    let wide = "<w:tc/>".repeat(100_000);
    let tc_4m = "<w:tc/>".repeat(4_000_000);
    let deep = format!(
        r#"<w:document xmlns:w="urn:w"><w:body>{}"#,
        "<a>".repeat(350_000)
    );
    let xxe = r#"<?xml version="1.0"?><!DOCTYPE d [<!ENTITY e SYSTEM "file:///etc/passwd">]><w:document xmlns:w="urn:w"><w:body><w:p><w:r><w:t>&e;</w:t></w:r></w:p></w:body></w:document>"#;
    let laughs = r#"<!DOCTYPE l [<!ENTITY a "aaaaaaaaaa"><!ENTITY b "&a;&a;&a;&a;&a;&a;&a;&a;&a;&a;"><!ENTITY c "&b;&b;&b;&b;&b;&b;&b;&b;&b;&b;">]><w:document xmlns:w="urn:w"><w:body>&c;</w:body></w:document>"#;
    vec![
        Bomb {
            name: "huge ratio: 48 MiB from a few KB",
            bytes: docx_xml(&zeros(48 << 20), 0),
            expect: Error("too large"),
        },
        Bomb {
            name: "entry cap: 65 MiB behind filler that lifts the ratio cap",
            bytes: docx_xml(&zeros(65 << 20), 800 << 10),
            expect: Error("too large"),
        },
        Bomb {
            name: "lying size header",
            bytes: lie_about_sizes(docx_xml(&zeros(65 << 20), 0)),
            expect: Error("malformed Office archive"),
        },
        Bomb {
            name: "table: one row of 100,000 cells, then 20,000 rows",
            bytes: docx_xml(&table(&wide, 20_000), 300 << 10),
            expect: Capped("row or cell limit"),
        },
        Bomb {
            name: "table: one row of 4,000,000 cells",
            bytes: docx_xml(&table(&tc_4m, 0), 400 << 10),
            expect: Capped("row or cell limit"),
        },
        Bomb {
            name: "350,000 nested elements",
            bytes: docx_xml(deep.as_bytes(), 300 << 10),
            expect: Error("too large"),
        },
        Bomb {
            name: "380,000 central directory records",
            bytes: central_directory_bomb(),
            expect: Error("too large"),
        },
        Bomb {
            name: "60 MiB of paragraphs",
            bytes: docx_xml(&paragraphs(60 << 20), 700 << 10),
            expect: Capped("truncated at 2 MiB"),
        },
        Bomb {
            name: "DOCTYPE with an external entity",
            bytes: docx_xml(xxe.as_bytes(), 0),
            expect: Error("DOCTYPE"),
        },
        Bomb {
            name: "billion laughs",
            bytes: docx_xml(laughs.as_bytes(), 0),
            expect: Error("DOCTYPE"),
        },
    ]
}

fn good_job() -> Job {
    Job::ExtractOffice {
        bytes: docx("Heron census"),
        base: base(),
    }
}

#[tokio::test]
async fn hostile_office_files_end_cleanly_and_the_worker_lives() {
    let pool = WorkerPool::new(isolation());
    let JobOutput::Office {
        extracted, kind, ..
    } = pool.run(good_job()).await.unwrap()
    else {
        panic!("not an Office result");
    };
    assert_eq!(kind, furrowly_core::office::OfficeKind::Docx);
    assert!(extracted.markdown.contains("Heron census"));
    let pid = pool.child_pid().expect("child running");

    for bomb in bombs() {
        let result = pool
            .run(Job::ExtractOffice {
                bytes: bomb.bytes,
                base: base(),
            })
            .await;
        match (result, bomb.expect) {
            (Err(WorkerError::Failed(message)), Error(needle)) => {
                assert!(message.contains(needle), "{}: {message}", bomb.name)
            }
            (
                Ok(JobOutput::Office {
                    extracted, notices, ..
                }),
                Capped(needle),
            ) => {
                assert!(
                    notices.iter().any(|n| n.contains(needle)),
                    "{}: {notices:?}",
                    bomb.name
                );
                assert!(extracted.markdown.len() <= TEXT_LIMIT, "{}", bomb.name);
            }
            (other, _) => panic!("{}: {other:?}", bomb.name),
        }
        // The same child answers the next job: it did not hit the memory limit or crash.
        assert_eq!(
            pool.child_pid(),
            Some(pid),
            "{}: child was replaced",
            bomb.name
        );
        let next = pool.run(good_job()).await.unwrap_or_else(|e| {
            panic!("{}: next job failed: {e}", bomb.name);
        });
        assert!(matches!(next, JobOutput::Office { .. }), "{}", bomb.name);
    }
}

async fn engine(dir: &TempDir) -> Engine {
    Engine::open_with_options(
        Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        },
        EngineOptions {
            limits: FetchLimits {
                allow_private: true,
                timeout: Duration::from_secs(10),
                ..FetchLimits::default()
            },
            isolation: isolation(),
            ..EngineOptions::default()
        },
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn office_bomb_in_worker_errors_cleanly() {
    let dir = TempDir::new().unwrap();
    let engine = engine(&dir).await;
    let site = MockServer::start().await;
    for (at, bytes) in [
        ("/bomb.docx", docx_xml(&zeros(48 << 20), 0)),
        ("/good.docx", docx("Egret roadmap")),
    ] {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_raw(bytes, DOCX))
            .mount(&site)
            .await;
    }
    let err = engine
        .fetch_page(&format!("{}/bomb.docx", site.uri()), true)
        .await
        .unwrap_err();
    assert!(
        matches!(err, EngineError::Worker(WorkerError::Failed(_))),
        "{err}"
    );
    assert!(err.to_string().contains("too large"), "{err}");

    // The worker still answers, and an Office file is parsed and stored in the isolated pool.
    let url = format!("{}/good.docx", site.uri());
    let out = engine.fetch_page(&url, true).await.unwrap();
    assert!(out.markdown.contains("Egret roadmap"), "{}", out.markdown);
    let seen = engine.inspect(&url).await.unwrap().unwrap();
    assert_eq!(seen.doc.content_kind, ContentKind::Docx);
}
