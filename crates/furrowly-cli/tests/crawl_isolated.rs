//! Crawl path with `Isolation::Process`: a PDF that overflows the parser's stack kills only the
//! `furrowly __worker` child; the URL is marked failed and the crawl continues.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use furrowly_core::config::Config;
use furrowly_core::crawler::{CrawlDeps, Crawler, RunMode, worker_isolation};
use furrowly_core::fetch::{FetchLimits, Fetcher};
use furrowly_core::frontier::{Candidate, FrontierCaps};
use furrowly_core::governor::FixedPower;
use furrowly_core::robots::RobotsCache;
use furrowly_core::schedule::{ManualClock, priority};
use furrowly_core::store::{DocSource, Store};
use furrowly_core::worker::WorkerPool;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const NOW: i64 = 1_700_000_000;

fn stream(dict: &str, data: &str) -> String {
    format!(
        "<< {dict} /Length {} >>\nstream\n{data}\nendstream",
        data.len()
    )
}

/// One page drawing a Form XObject that draws itself (unbounded recursion in pdf-extract).
fn self_recursive_pdf() -> Vec<u8> {
    let objects = [
        "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
        "<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_string(),
        "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Contents 4 0 R \
         /Resources << /XObject << /X1 6 0 R >> >> >>"
            .to_string(),
        stream("", "/X1 Do"),
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_string(),
        stream(
            "/Type /XObject /Subtype /Form /BBox [0 0 612 792] /Resources << /XObject << /X1 6 0 R >> >>",
            "/X1 Do",
        ),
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
async fn hostile_pdf_crashes_only_the_worker() {
    let dir = tempfile::TempDir::new().unwrap();
    let config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    assert!(config.resources.isolate_workers);
    let isolation = worker_isolation(&config, PathBuf::from(env!("CARGO_BIN_EXE_furrowly")));
    let workers = Arc::new(WorkerPool::new(isolation));

    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/evil.pdf"))
        .respond_with(
            ResponseTemplate::new(200).set_body_raw(self_recursive_pdf(), "application/pdf"),
        )
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/good"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "<html><head><title>Good</title></head><body><article><h1>Good</h1><p>A healthy \
             page that the worker parses after its predecessor crashed on a hostile PDF.</p>\
             </article></body></html>",
            "text/html",
        ))
        .mount(&site)
        .await;

    let store = Store::open(&dir.path().join("index.sqlite")).unwrap();
    let prefs = store.load_prefs(false).unwrap();
    let store = Arc::new(Mutex::new(store));
    for (n, p) in ["/evil.pdf", "/good"].iter().enumerate() {
        let candidate = Candidate {
            url: Url::parse(&format!("{}{p}", site.uri())).unwrap(),
            // The PDF first, so the good page is parsed by a respawned worker.
            priority: priority::EXPLICIT - n as i32,
            source: DocSource::Explicit,
            depth: 0,
            not_before: NOW,
            title_hint: None,
        };
        store
            .lock()
            .unwrap()
            .enqueue(&candidate, &prefs, &FrontierCaps::default(), NOW)
            .unwrap();
    }
    let deps = CrawlDeps {
        store,
        fetcher: Arc::new(
            Fetcher::new(FetchLimits {
                allow_private: true,
                timeout: Duration::from_secs(5),
                ..FetchLimits::default()
            })
            .unwrap(),
        ),
        robots: Arc::new(RobotsCache::new()),
        workers: Arc::clone(&workers),
        power: Arc::new(FixedPower::default()),
        clock: Arc::new(ManualClock::new(NOW)),
        config: Arc::new(config),
        allow_in_process_pdf: false,
    };
    let report = Crawler::new(deps)
        .run(RunMode::Foreground {
            wait_for_due: false,
            max_pages: None,
        })
        .await
        .unwrap();
    assert_eq!((report.failed, report.indexed), (1, 1), "{report:?}");
    assert!(report.errors[0].contains("crashed"), "{:?}", report.errors);
    drop(workers);
}
