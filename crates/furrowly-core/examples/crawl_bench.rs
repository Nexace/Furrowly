//! Phase 2 crawl benchmark: imports 500 generated HTML pages (5-50 KB) and 20 PDFs spread over
//! 10 path prefixes and 4 local hosts, crawls them in the foreground with isolated workers, and
//! prints pages indexed and elapsed time. `scripts/bench-phase2.sh` samples this process's memory.
//!
//! `crawl_bench [DATA_DIR]` keeps the index in `DATA_DIR` (the script then runs the CLI on it);
//! without it a temporary directory is used.
//!
//! Example-only: the fetcher may reach loopback (`allow_private`); the shipped binary has no
//! switch for that. The workers are this binary re-run as `crawl_bench __worker`.
//! The pages are generated per request, so the in-process wiremock servers add little memory
//! of their own.

use std::error::Error;
use std::time::{Duration, Instant};

use furrowly_core::config::Config;
use furrowly_core::crawler::{RunMode, worker_isolation};
use furrowly_core::engine::{Engine, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::imports::{ImportItem, ImportKind};
use wiremock::matchers::{method, path_regex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const PREFIXES: usize = 10;
const PAGES_PER_PREFIX: usize = 50;
const PDFS_PER_PREFIX: usize = 2;
const HOSTS: usize = 4;

/// A deterministic pseudo-random sequence (no `rand` dependency).
fn next(state: &mut u64) -> u64 {
    *state ^= *state << 13;
    *state ^= *state >> 7;
    *state ^= *state << 17;
    *state
}

const WORDS: [&str; 16] = [
    "garden", "river", "mountain", "library", "engine", "harvest", "compass", "lantern", "meadow",
    "orchard", "harbor", "bridge", "kitchen", "journal", "workshop", "festival",
];

fn sentence(state: &mut u64) -> String {
    let mut out = String::new();
    for _ in 0..12 {
        out.push_str(WORDS[(next(state) % 16) as usize]);
        out.push(' ');
    }
    out.push_str("and more. ");
    out
}

/// An HTML article of `5..50` KB for page `n` under prefix `p`.
fn html_page(p: usize, n: usize) -> Vec<u8> {
    let mut state = (p * 1000 + n) as u64 + 0x9E37_79B9_7F4A_7C15;
    let target = 5_000 + (next(&mut state) as usize % 45_000);
    let mut body = format!(
        "<html><head><title>Section {p} page {n}</title></head><body><article>\
         <h1>Section {p} page {n}</h1>"
    );
    while body.len() < target {
        body.push_str("<p>");
        for _ in 0..4 {
            body.push_str(&sentence(&mut state));
        }
        body.push_str("</p>");
    }
    body.push_str("</article></body></html>");
    body.into_bytes()
}

/// A minimal valid one-page PDF whose text is a few kilobytes of generated lines.
fn pdf_doc(p: usize, n: usize) -> Vec<u8> {
    let mut state = (p * 77 + n) as u64 + 0x1234_5678_9ABC_DEF1;
    let mut content = String::from("BT /F1 10 Tf 72 740 Td 12 TL\n");
    for line in 0..60 {
        let text = sentence(&mut state);
        content.push_str(&format!("({} {text}) Tj T*\n", line + 1));
    }
    content.push_str("ET");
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

/// Serves `/s{p}/page{n}.html` and `/s{p}/doc{n}.pdf`.
struct Site;

impl Respond for Site {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let path = request.url.path();
        let numbers: Vec<usize> = path
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|s| s.parse().ok())
            .collect();
        let [p, n] = numbers[..] else {
            return ResponseTemplate::new(404);
        };
        if path.ends_with(".pdf") {
            ResponseTemplate::new(200).set_body_raw(pdf_doc(p, n), "application/pdf")
        } else {
            ResponseTemplate::new(200).set_body_raw(html_page(p, n), "text/html; charset=utf-8")
        }
    }
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    // The worker role comes first: nothing else may touch stdout.
    if std::env::args().nth(1).as_deref() == Some("__worker") {
        furrowly_core::worker::serve_stdio()?;
        return Ok(());
    }

    let temp;
    let data_dir = match std::env::args().nth(1) {
        Some(dir) => std::path::PathBuf::from(dir),
        None => {
            temp = tempfile::tempdir()?;
            temp.path().to_path_buf()
        }
    };

    let mut servers = Vec::new();
    for _ in 0..HOSTS {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/s\d+/(page|doc)\d+\.(html|pdf)$"))
            .respond_with(Site)
            .mount(&server)
            .await;
        servers.push(server);
    }
    let mut items = Vec::new();
    for p in 0..PREFIXES {
        let urls = (0..PAGES_PER_PREFIX)
            .map(|n| format!("s{p}/page{n}.html"))
            .chain((0..PDFS_PER_PREFIX).map(|n| format!("s{p}/doc{n}.pdf")));
        for (i, rel) in urls.enumerate() {
            let base = servers[(p + i) % HOSTS].uri();
            items.push(ImportItem {
                url: format!("{base}/{rel}"),
                title: None,
                tags: Vec::new(),
                added_at: None,
                kind: ImportKind::Bookmark,
            });
        }
    }

    // Fast but polite enough for a local run: the point is the pipeline, not the delays.
    let mut config = Config {
        data_dir,
        ..Config::default()
    };
    config.crawl.per_host_delay_ms = 5;
    config.resources.bandwidth_bytes_per_sec = 1_000_000_000;
    let isolation = worker_isolation(&config, std::env::current_exe()?);
    let engine = Engine::open_with_options(
        config,
        EngineOptions {
            limits: FetchLimits {
                allow_private: true,
                timeout: Duration::from_secs(30),
                ..FetchLimits::default()
            },
            isolation,
            ..EngineOptions::default()
        },
    )
    .await?;

    let imported = engine.import(items).await?;
    let started = Instant::now();
    let report = engine
        .crawl(RunMode::Foreground {
            wait_for_due: false,
            max_pages: None,
        })
        .await?;
    let elapsed = started.elapsed();
    let status = engine.status().await?;
    println!(
        "imported {} urls; pages indexed {} (documents {}), failed {}, db {} bytes",
        imported.enqueued, report.indexed, status.documents, report.failed, status.db_bytes
    );
    println!("elapsed {:.2} s", elapsed.as_secs_f64());
    for error in report.errors.iter().take(5) {
        eprintln!("error: {error}");
    }
    Ok(())
}
