//! Phase 7 acceptance tests: the real `furrowly serve` (isolated data, config, home and socket,
//! free ports, the debug-only `FURROWLY_TEST_ALLOW_PRIVATE` hook so the binary may fetch the
//! wiremock sites on loopback), a fake SearXNG for live results, a mock LLM and fake specialist
//! APIs. Every test starts its own core and kills it on drop, so no `furrowly serve` (or its
//! `__worker` child, which exits when its stdin closes) outlives a test.
//!
//! Unix only, like `serve.rs`: a Windows named pipe is one per user, so parallel tests there
//! would share one core endpoint.
//!
//! `office_files_over_firecrawl_scrape` sets the debug-only `FURROWLY_TEST_ISOLATE`, so the core
//! parses Office files in its isolated `__worker` child as in production (the loopback hook
//! alone leaves parsing in process, where Office files are refused).
//!
//! `hybrid_search_with_fake_embed_worker` needs the fake embedding worker, which it builds with
//! `cargo build` the first time (a few minutes on a cold target directory; CI builds it before
//! the tests); it prints a skip message when that is not possible, and fails under `CI`.
#![cfg(unix)]

use std::fs::File;
use std::future::Future;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use furrowly_testkit::mount_searxng;
use serde_json::{Value, json};
use tempfile::TempDir;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};
use zip::CompressionMethod;
use zip::write::SimpleFileOptions;

const DOCX: &str = "application/vnd.openxmlformats-officedocument.wordprocessingml.document";
const XLSX: &str = "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet";
const PPTX: &str = "application/vnd.openxmlformats-officedocument.presentationml.presentation";
const REL: &str = "http://schemas.openxmlformats.org/officeDocument/2006/relationships";

const TEAM_CERT: &[u8] = include_bytes!("../../furrowly-http/tests/fixtures/team-cert.pem");
const TEAM_KEY: &[u8] = include_bytes!("../../furrowly-http/tests/fixtures/team-key.pem");

const ARXIV: &str = include_str!("../../furrowly-core/tests/fixtures/specialists/arxiv.atom");
const OPENALEX: &str = include_str!("../../furrowly-core/tests/fixtures/specialists/openalex.json");
const ARXIV_URL: &str = "https://arxiv.org/abs/2401.01234v2";
const OPENALEX_URL: &str = "https://doi.org/10.1000/rust.1";

const NO_PROVIDER: &str = "No search provider configured; showing local results.";

// --- harness ----------------------------------------------------------------------------

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// `furrowly.toml`: a free API port, no inter-request delay, `api` lines inside `[api]` and
/// `rest` after them. Returns the API port.
fn write_config(dir: &TempDir, api: &str, rest: &str) -> u16 {
    let port = free_port();
    write_config_on(dir, port, api, rest);
    port
}

/// [`write_config`] on a port the caller chose.
fn write_config_on(dir: &TempDir, port: u16, api: &str, rest: &str) {
    let text = format!("[api]\nport = {port}\n{api}\n[crawl]\nper_host_delay_ms = 0\n{rest}\n");
    std::fs::write(dir.path().join("furrowly.toml"), text).unwrap();
}

/// `[[providers]]` for a fake SearXNG.
fn searxng(server: &MockServer) -> String {
    format!(
        "[[providers]]\ntype = \"searxng\"\nbase_url = \"{}\"\n",
        server.uri()
    )
}

/// `furrowly --config <dir>/furrowly.toml`, isolated from the user's files, service manager and
/// core socket.
fn command(dir: &TempDir) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_furrowly"));
    command
        .env("FURROWLY_DATA_DIR", dir.path())
        .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
        .env("FURROWLY_SOCKET", dir.path().join("run").join("core.sock"))
        .env("HOME", dir.path().join("home"))
        .env("USERPROFILE", dir.path().join("home"))
        // Debug builds only: lets the binary fetch the wiremock sites on loopback.
        .env("FURROWLY_TEST_ALLOW_PRIVATE", "1")
        .env("FURROWLY_TEST_NO_SERVICE_MANAGER", "1")
        .env("FURROWLY_TEST_NO_DETACH", "1")
        .env_remove("FURROWLY_API_TOKEN")
        .env_remove("FURROWLY_LLM_API_KEY")
        .env_remove("FURROWLY_RERANK_BIN")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("APPDATA")
        .env_remove("LOCALAPPDATA")
        .arg("--config")
        .arg(dir.path().join("furrowly.toml"));
    command
}

/// The longest a CLI call may take; a hung child must fail the test, not stall it.
const CLI_TIMEOUT: Duration = Duration::from_secs(60);

/// `command.output()` that kills the child and panics after [`CLI_TIMEOUT`].
fn output(command: &mut Command) -> Output {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let read = |mut pipe: Box<dyn Read + Send>| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            pipe.read_to_end(&mut bytes).ok();
            bytes
        })
    };
    let stdout = read(Box::new(child.stdout.take().unwrap()));
    let stderr = read(Box::new(child.stderr.take().unwrap()));
    let end = Instant::now() + CLI_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() >= end {
            child.kill().ok();
            child.wait().ok();
            panic!("{command:?} did not finish within {CLI_TIMEOUT:?}");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    }
}

/// Runs the CLI to the end; panics with its output unless it succeeds.
fn run(dir: &TempDir, args: &[&str]) -> String {
    let out = output(command(dir).args(args));
    assert!(out.status.success(), "{args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn text(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A running `furrowly serve`, killed on drop.
struct Core {
    child: Child,
    dir: TempDir,
    port: u16,
    token: String,
    client: reqwest::Client,
}

impl Drop for Core {
    fn drop(&mut self) {
        self.child.kill().ok();
        self.child.wait().ok();
    }
}

/// Starts the core on the config `write_config` made (its stderr goes to `serve.err` in the
/// data dir) and returns once the API answers.
async fn start(dir: TempDir, port: u16, env: &[(&str, &str)]) -> Core {
    let token = run(&dir, &["api", "token"]).trim().to_owned();
    let err = File::create(dir.path().join("serve.err")).unwrap();
    let child = command(&dir)
        .envs(env.iter().copied())
        .env("FURROWLY_SERVE_IDLE_SECS", "300")
        .arg("serve")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(err))
        .spawn()
        .expect("spawn furrowly serve");
    let mut core = Core {
        child,
        dir,
        port,
        token,
        client: reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .build()
            .unwrap(),
    };
    let end = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(
            core.child.try_wait().unwrap().is_none(),
            "serve exited: {}",
            core.stderr()
        );
        let ping = core
            .client
            .get(format!("http://127.0.0.1:{port}/api/v1/ping"))
            .send()
            .await;
        if ping.is_ok_and(|r| r.status().is_success()) {
            return core;
        }
        assert!(Instant::now() < end, "no ping reply: {}", core.stderr());
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

impl Core {
    fn stderr(&self) -> String {
        std::fs::read_to_string(self.dir.path().join("serve.err")).unwrap_or_default()
    }

    /// `POST route` with the local token.
    async fn post(&self, route: &str, body: Value) -> (u16, Value) {
        let resp = self
            .client
            .post(format!("http://127.0.0.1:{}{route}", self.port))
            .bearer_auth(&self.token)
            .header("content-type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let bytes = resp.bytes().await.unwrap();
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// A native tool call: the status and the `{content, structured}` body.
    async fn tool(&self, name: &str, args: Value) -> (u16, Value) {
        self.post(&format!("/api/v1/tools/{name}"), args).await
    }

    /// A tool call that must succeed; returns `structured`.
    async fn ok(&self, name: &str, args: Value) -> Value {
        let (status, v) = self.tool(name, args).await;
        assert_eq!(status, 200, "{name}: {v}\n{}", self.stderr());
        v["structured"].clone()
    }
}

/// Retries `f` every 100 ms until it returns `Some`, or panics after `within`.
async fn until<T, F, Fut>(what: &str, within: Duration, mut f: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let end = Instant::now() + within;
    loop {
        if let Some(found) = f().await {
            return found;
        }
        assert!(Instant::now() < end, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn html(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.into_bytes(), "text/html; charset=utf-8")
}

async fn serve_page(site: &MockServer, at: &str, template: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(at))
        .respond_with(template)
        .mount(site)
        .await;
}

// --- monitors ---------------------------------------------------------------------------

const BASE: &str = "Ownership is the central idea of Rust. Every value has a single owner, and \
the value is dropped when its owner goes out of scope. Borrowing lets other code read the value \
safely without taking it over, which is checked at compile time by the borrow checker.";
const EDIT: &str = "The maintainers announced a second release with a streaming parser.";

/// Request `i` of a page with a rotating ad slot, an "Updated" stamp and a cache-busted link
/// (all noise); `edit` adds one real paragraph.
fn noisy_page(i: usize, edit: bool) -> String {
    let ads = [
        "Buy the amazing widget now and save big on every order!!",
        "Visit our sponsor for the best deals ever offered online!!",
        "Try the new service with a free month and no obligations!!",
    ];
    let extra = if edit {
        format!("<p>{EDIT}</p>")
    } else {
        String::new()
    };
    format!(
        "<html><head><title>Notes</title></head><body><article><h1>Release notes</h1>\
         <p>{BASE}</p>{extra}<p>Updated 2026-12-{:02} 1{}:15</p>\
         <p>Read the <a href=\"/guide.html?v={}\">install guide</a> before you start.</p>\
         <p>{}</p></article></body></html>",
        1 + i % 28,
        i % 10,
        1_000 + i,
        ads[i % 3]
    )
}

/// One `monitor_check` through the core's API; a check the core's own runner holds is retried.
async fn check(core: &Core, id: &str) -> String {
    until("a monitor check", Duration::from_secs(10), || async {
        let v = core.ok("monitor_check", json!({"id": id})).await;
        let verdict = v["verdict"].as_str().unwrap().to_owned();
        (verdict != "skipped").then_some(verdict)
    })
    .await
}

#[tokio::test(flavor = "multi_thread")]
async fn monitor_alerts_once_through_webhook() {
    let sink = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/hook"))
        .respond_with(ResponseTemplate::new(200))
        .mount(&sink)
        .await;
    // Request i of the page rotates its ad and stamp; the edit shows from the moment it is set.
    let (served, edited) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicBool::new(false)),
    );
    let site = MockServer::start().await;
    let (n, e) = (served.clone(), edited.clone());
    Mock::given(method("GET"))
        .and(path("/page"))
        .respond_with(move |_: &Request| {
            let i = n.fetch_add(1, Ordering::SeqCst);
            html(noisy_page(i, e.load(Ordering::SeqCst)))
        })
        .mount(&site)
        .await;

    let dir = TempDir::new().unwrap();
    let port = write_config(
        &dir,
        &format!("webhook_allow_local = [\"{}\"]", sink.uri()),
        "[monitors]\ndesktop_notifications = false",
    );
    let added = run(
        &dir,
        &[
            "monitor",
            "add",
            &format!("{}/page", site.uri()),
            "--every",
            "15m",
            "--no-desktop",
            "--webhook",
            &format!("{}/hook", sink.uri()),
        ],
    );
    let id = added
        .lines()
        .next()
        .and_then(|l| l.strip_prefix("Added monitor "))
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("no id in {added:?}"))
        .to_owned();

    let core = start(dir, port, &[]).await;
    // The core's runner takes the first check (the baseline) as soon as it is up.
    until("the baseline", Duration::from_secs(20), || async {
        let log = core.ok("monitor_log", json!({"id": id})).await;
        (!log["events"].as_array().unwrap().is_empty()).then_some(())
    })
    .await;

    // Three warm-up checks learn the ad variants, two more see only noise, then one real edit.
    let mut verdicts = Vec::new();
    for _ in 0..5 {
        verdicts.push(check(&core, &id).await);
    }
    edited.store(true, Ordering::SeqCst);
    for _ in 0..3 {
        verdicts.push(check(&core, &id).await);
    }
    assert_eq!(
        verdicts,
        [
            "warmup",
            "warmup",
            "warmup",
            "no_change",
            "no_change",
            "change",
            "no_change",
            "no_change"
        ],
        "{}",
        core.stderr()
    );

    // The webhook is sent before the check returns: exactly one POST, for the edit.
    let posts: Vec<Value> = sink
        .received_requests()
        .await
        .unwrap()
        .iter()
        .map(|r| serde_json::from_slice(&r.body).unwrap())
        .collect();
    assert_eq!(posts.len(), 1, "{posts:?}");
    assert_eq!(posts[0]["type"], "monitor.change", "{}", posts[0]);
    assert_eq!(posts[0]["id"], id.as_str());
    let hook = &posts[0]["data"][0];
    assert_eq!(hook["kind"], "change", "{hook}");
    assert_eq!(hook["monitor_id"], id.as_str());
    assert!(
        hook["diff"].as_str().unwrap().contains("streaming parser"),
        "{hook}"
    );

    let log = core.ok("monitor_log", json!({"id": id})).await;
    let kinds: Vec<&str> = log["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["kind"].as_str().unwrap())
        .collect();
    assert_eq!(
        kinds.iter().filter(|k| **k == "change").count(),
        1,
        "{kinds:?}"
    );
    assert_eq!(kinds.len(), 2, "baseline and one change only: {kinds:?}");
}

// --- datasets ---------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn dataset_over_native_api_to_csv() {
    let site = MockServer::start().await;
    // A list page of five companies (Company 2 listed twice), each name linking to its page.
    let rows: String = [0, 1, 2, 2, 3, 4]
        .iter()
        .map(|i| format!("<tr><td><a href=\"/co/{i}\">Company {i}</a></td><td>City {i}</td></tr>"))
        .collect();
    serve_page(
        &site,
        "/list",
        html(format!(
            "<html><head><title>Companies</title></head><body><h1>Companies</h1>\
             <table><tr><th>Name</th><th>City</th></tr>{rows}</table></body></html>"
        )),
    )
    .await;
    Mock::given(method("GET"))
        .and(path_regex(r"^/co/\d+$"))
        .respond_with(|r: &Request| {
            let i = r.url.path().trim_start_matches("/co/");
            let ld = json!({"@context": "https://schema.org", "@type": "Organization",
                "name": format!("Company {i}"), "url": format!("https://company{i}.example")});
            html(format!(
                "<html><head><title>Company {i}</title>\
                 <script type=\"application/ld+json\">{ld}</script></head>\
                 <body><article><h1>Company {i}</h1><p>A company page with enough words to be \
                 a real document for the extractor.</p></article></body></html>"
            ))
        })
        .mount(&site)
        .await;
    let live = MockServer::start().await;
    let list = format!("{}/list", site.uri());
    mount_searxng(
        &live,
        &[(list.as_str(), "Companies", "A list of companies")],
    )
    .await;

    let dir = TempDir::new().unwrap();
    let port = write_config(&dir, "", &searxng(&live));
    let core = start(dir, port, &[]).await;

    let started = core
        .ok(
            "dataset_start",
            json!({
                "description": "companies and their cities",
                "queries": ["companies list"],
                "schema": {"type": "object", "properties": {
                    "name": {"type": "string"}, "city": {"type": "string"},
                    "url": {"type": "string"}}},
                "key": "name",
                "max_fetches": 20,
                "max_seconds": 60,
            }),
        )
        .await;
    let id = started["id"].as_str().unwrap().to_owned();
    let status = until("the dataset", Duration::from_secs(45), || async {
        let got = core.ok("dataset_get", json!({"id": id})).await;
        match got["status"].as_str().unwrap() {
            "completed" => Some(got),
            "failed" | "cancelled" => panic!("{got}\n{}", core.stderr()),
            _ => None,
        }
    })
    .await;
    assert_eq!(status["total_rows"], 5, "{status}");
    assert_eq!(status["stopped"], Value::Null, "{status}");

    let (code, v) = core
        .tool("dataset_get", json!({"id": id, "format": "csv"}))
        .await;
    assert_eq!(code, 200, "{v}");
    let block = v["content"][0]["text"].as_str().unwrap();
    assert!(
        block.starts_with("Untrusted web content from "),
        "the CSV is labelled: {block}"
    );
    let csv = block.split_once("\n\n").unwrap().1;
    let mut lines = csv.lines();
    assert_eq!(
        lines.next(),
        Some("name,name__source,city,city__source,url,url__source")
    );
    let rows: Vec<&str> = lines.collect();
    assert_eq!(rows.len(), 5, "deduplicated by name: {csv}");
    for (i, row) in rows.iter().enumerate() {
        assert!(row.starts_with(&format!("Company {i},")), "{row}");
        assert!(row.contains(&format!("City {i}")), "{row}");
        assert!(
            row.contains(&format!("https://company{i}.example")),
            "{row}"
        );
        assert!(
            row.contains(&list),
            "the list page is a cell's source: {row}"
        );
        assert!(row.contains(&format!("{}/co/{i}", site.uri())), "{row}");
    }
}

// --- Office files -----------------------------------------------------------------------

/// A zip (stored) whose content types name `main` as the document's main part.
fn package(main: &str, parts: &[(&str, String)]) -> Vec<u8> {
    let kind = match main {
        "word/document.xml" => DOCX,
        "xl/workbook.xml" => XLSX,
        _ => PPTX,
    };
    let types = format!(
        r#"<?xml version="1.0"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Override PartName="/{main}" ContentType="{kind}.main+xml"/></Types>"#
    );
    let opts = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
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

#[tokio::test(flavor = "multi_thread")]
async fn office_files_over_firecrawl_scrape() {
    let site = MockServer::start().await;
    let files = [
        ("/a.docx", DOCX, docx("Pelican migration"), "Pelican"),
        ("/b.xlsx", XLSX, xlsx("Heron census"), "Heron"),
        ("/c.pptx", PPTX, pptx("Egret roadmap"), "Egret"),
    ];
    for (at, mime, bytes, _) in &files {
        serve_page(
            &site,
            at,
            ResponseTemplate::new(200).set_body_raw(bytes.clone(), mime),
        )
        .await;
    }
    let dir = TempDir::new().unwrap();
    let port = write_config(&dir, "", "");
    // Office files parse in the isolated `__worker` child of this very binary.
    let core = start(dir, port, &[("FURROWLY_TEST_ISOLATE", "1")]).await;
    for (at, _, _, word) in &files {
        let (status, v) = core
            .post("/v2/scrape", json!({"url": format!("{}{at}", site.uri())}))
            .await;
        assert_eq!(status, 200, "{at}: {v}\n{}", core.stderr());
        let markdown = v["data"]["markdown"].as_str().unwrap();
        assert!(markdown.contains(word), "{at}: {markdown}");
    }
}

// --- answers ----------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn tavily_answer_is_cited_and_clean() {
    let live = MockServer::start().await;
    mount_searxng(
        &live,
        &[(
            "https://octopus.example/facts",
            "Octopus facts",
            "The octopus has three hearts and blue blood, and it can squeeze through any gap \
             larger than its beak.",
        )],
    )
    .await;
    // The model cites source S1 but also injects an image link and cites a source that
    // does not exist.
    let llm = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"choices": [{"message": {
            "content": json!({"answer":
                "An octopus has three hearts [S1]. ![x](https://evil.example/p.png) \
                 It also has nine brains [S9]."}).to_string()}}]})),
        )
        .expect(1)
        .mount(&llm)
        .await;
    let dir = TempDir::new().unwrap();
    let port = write_config(
        &dir,
        "",
        &format!(
            "{}\n[llm]\nbase_url = \"{}/v1\"\nmodel = \"m\"\n",
            searxng(&live),
            llm.uri()
        ),
    );
    let core = start(dir, port, &[]).await;

    // Without `include_answer` nothing goes to the LLM and no answer comes back.
    let (status, v) = core
        .post("/search", json!({"query": "octopus hearts"}))
        .await;
    assert_eq!(status, 200, "{v}\n{}", core.stderr());
    assert!(v["answer"].is_null(), "{v}");
    assert!(llm.received_requests().await.unwrap().is_empty());

    let (status, v) = core
        .post(
            "/search",
            json!({"query": "octopus hearts", "include_answer": true}),
        )
        .await;
    assert_eq!(status, 200, "{v}\n{}", core.stderr());
    let answer = v["answer"].as_str().unwrap();
    assert!(answer.contains("three hearts [1]"), "{answer}");
    // Link-free: neither the host, nor any URL scheme, image syntax or inline link survives.
    for forbidden in ["evil", "http", "![", "]("] {
        assert!(!answer.contains(forbidden), "{forbidden:?} in {answer}");
    }
    assert!(
        !answer.contains("S9") && !answer.contains("[2]"),
        "{answer}"
    );
    assert_eq!(v["results"][0]["url"], "https://octopus.example/facts");

    // No `[llm]` configured: `include_answer` is ignored and there is no answer.
    let dir = TempDir::new().unwrap();
    let port = write_config(&dir, "", &searxng(&live));
    let plain = start(dir, port, &[]).await;
    let (status, v) = plain
        .post(
            "/search",
            json!({"query": "octopus hearts", "include_answer": true}),
        )
        .await;
    assert_eq!(status, 200, "{v}\n{}", plain.stderr());
    assert!(v["answer"].is_null(), "{v}");
    assert_eq!(v["results"][0]["url"], "https://octopus.example/facts");
}

// --- specialists ------------------------------------------------------------------------

#[tokio::test(flavor = "multi_thread")]
async fn papers_search_uses_specialists() {
    let (arxiv, openalex) = (MockServer::start().await, MockServer::start().await);
    Mock::given(method("GET"))
        .and(path("/api/query"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(ARXIV, "application/atom+xml"))
        .mount(&arxiv)
        .await;
    Mock::given(method("GET"))
        .and(path("/works"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(OPENALEX, "application/json"))
        .mount(&openalex)
        .await;
    let dir = TempDir::new().unwrap();
    // No `[[providers]]`: the specialists answer on their own.
    let port = write_config(
        &dir,
        "",
        &format!(
            "[specialists.bases]\narxiv = \"{}\"\nopenalex = \"{}\"\n",
            arxiv.uri(),
            openalex.uri()
        ),
    );
    let core = start(dir, port, &[]).await;

    let found = core
        .ok(
            "web_search",
            json!({"query": "rust ownership", "category": "papers"}),
        )
        .await;
    let urls: Vec<&str> = found["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["url"].as_str().unwrap())
        .collect();
    assert!(urls.contains(&ARXIV_URL), "{urls:?}");
    assert!(urls.contains(&OPENALEX_URL), "{urls:?}");
    assert_eq!(arxiv.received_requests().await.unwrap().len(), 1);
    assert_eq!(openalex.received_requests().await.unwrap().len(), 1);
    let notices = found["notices"].to_string();
    assert!(!notices.contains(NO_PROVIDER), "{notices}");
}

// --- find_similar -----------------------------------------------------------------------

const PAGES: [(&str, &str); 4] = [
    (
        "/rust-a",
        "Rust async runtime guide: the tokio executor schedules futures and tasks at await points.",
    ),
    (
        "/rust-b",
        "Understanding rust futures: async await state machines and a tokio runtime that polls tasks.",
    ),
    (
        "/rust-c",
        "Building a rust async executor: tasks, futures polling and a tokio style runtime.",
    ),
    (
        "/bread",
        "Sourdough bread baking: flour water salt starter dough proof oven crust.",
    ),
];

#[tokio::test(flavor = "multi_thread")]
async fn find_similar_over_native_api() {
    let site = MockServer::start().await;
    for (route, body) in PAGES {
        serve_page(
            &site,
            route,
            html(format!(
                "<html><head><title>{route}</title></head><body><main><h1>{route}</h1>\
                 <p>{body}</p></main></body></html>"
            )),
        )
        .await;
    }
    let dir = TempDir::new().unwrap();
    let port = write_config(&dir, "", "");
    let core = start(dir, port, &[]).await;
    let page = |route: &str| format!("{}{route}", site.uri());
    for (route, _) in PAGES {
        core.ok("index_url", json!({"url": page(route)})).await;
    }

    let similar = core
        .ok(
            "find_similar",
            json!({"url": page("/rust-a"), "include_web": false, "limit": 5}),
        )
        .await;
    // No model: the terms method.
    assert_eq!(similar["method"], "terms", "{similar}");
    let mut urls: Vec<&str> = similar["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["url"].as_str().unwrap())
        .collect();
    urls.sort_unstable();
    assert_eq!(urls, [page("/rust-b"), page("/rust-c")], "{similar}");
}

// --- team listener ----------------------------------------------------------------------

/// The fixture pair copied into `dir`, the key at mode 0600 (git does not keep modes).
fn team_files(dir: &TempDir) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;
    let (cert, key) = (dir.path().join("team.pem"), dir.path().join("team.key"));
    std::fs::write(&cert, TEAM_CERT).unwrap();
    std::fs::write(&key, TEAM_KEY).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    (cert, key)
}

#[tokio::test(flavor = "multi_thread")]
async fn team_listener_end_to_end() {
    let live = MockServer::start().await;
    mount_searxng(
        &live,
        &[(
            "https://doc.rust-lang.org/book/",
            "The Rust Book",
            "Learn Rust",
        )],
    )
    .await;
    let dir = TempDir::new().unwrap();
    let (cert, key) = team_files(&dir);
    let team_port = free_port();
    let port = loop {
        let port = free_port();
        if port != team_port {
            break port;
        }
    };
    assert_ne!(port, team_port);
    write_config_on(
        &dir,
        port,
        "",
        &format!(
            "{}\n[team]\nbind = \"127.0.0.1:{team_port}\"\ntls_cert = \"{}\"\ntls_key = \"{}\"\n\
             public_hosts = [\"team.test\"]\n",
            searxng(&live),
            cert.display(),
            key.display()
        ),
    );
    // A search-scope key, printed once by `furrowly team key add`.
    let added = run(&dir, &["team", "key", "add", "ci", "--scope", "search"]);
    let key_text = added
        .lines()
        .find(|l| l.starts_with("fwk_"))
        .unwrap_or_else(|| panic!("no key in {added:?}"))
        .trim()
        .to_owned();
    let core = start(dir, port, &[]).await;

    let addr: SocketAddr = ([127, 0, 0, 1], team_port).into();
    let client = reqwest::Client::builder()
        .tls_certs_only([reqwest::Certificate::from_pem(TEAM_CERT).unwrap()])
        .resolve("team.test", addr)
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap();
    let url = |p: &str| format!("https://team.test:{team_port}{p}");
    let call = |p: String, body: Value| {
        let (client, key_text) = (&client, &key_text);
        async move {
            let resp = client
                .post(p)
                .bearer_auth(key_text)
                .header("content-type", "application/json")
                .body(body.to_string())
                .send()
                .await
                .unwrap();
            let status = resp.status().as_u16();
            let bytes = resp.bytes().await.unwrap();
            (
                status,
                serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null),
            )
        }
    };

    // The search key searches over TLS (also: the listener is up once this answers).
    let found = until("the team listener", Duration::from_secs(20), || async {
        let (status, v) = call(
            url("/api/v1/tools/web_search"),
            json!({"query": "rust", "mode": "live"}),
        )
        .await;
        (status == 200).then_some(v)
    })
    .await;
    assert_eq!(
        found["structured"]["results"][0]["url"], "https://doc.rust-lang.org/book/",
        "{found}"
    );

    // Indexing needs a wider scope; the refusal is a 403 and never fetches.
    let (status, v) = call(
        url("/api/v1/tools/index_url"),
        json!({"url": "https://example.com/"}),
    )
    .await;
    assert_eq!(status, 403, "{v}");

    // Admin routes are not mounted on the team listener at all.
    let admin = client
        .get(url("/api/v1/admin/keys"))
        .bearer_auth(&key_text)
        .send()
        .await
        .unwrap();
    assert_eq!(admin.status().as_u16(), 404);

    // The audit log, read by the CLI, shows both refusals against the key: the 403 with its tool
    // and the 404 of the unmounted admin route (which is logged as unmatched).
    let key_id = key_text.split('_').nth(1).unwrap();
    let (refusal, not_found) = until("the audit rows", Duration::from_secs(10), || async {
        let out = output(command(&core.dir).args(["team", "audit", "--json"]));
        assert!(out.status.success(), "{out:?}");
        let rows: Vec<Value> = serde_json::from_str(&text(&out)).unwrap();
        let forbidden = rows
            .iter()
            .find(|r| r["status"] == 403 && r["tool"] == "index_url");
        let missing = rows.iter().find(|r| r["status"] == 404);
        forbidden.zip(missing).map(|(a, b)| (a.clone(), b.clone()))
    })
    .await;
    assert_eq!(refusal["key_id"], key_id);
    assert_eq!(refusal["peer"], "127.0.0.1");
    assert_eq!(not_found["key_id"], key_id, "{not_found}");
    assert!(
        !not_found["route"].as_str().unwrap().contains("admin"),
        "{not_found}"
    );
}

// --- hybrid search with the fake embedding worker ---------------------------------------

/// The fake worker (`fake_rerank_worker`), built once with `cargo build` next to the binary
/// under test. `Err` carries why it is not available: a release test build ignores
/// `FURROWLY_RERANK_BIN`, or the build failed.
fn fake_worker() -> Result<&'static Path, &'static str> {
    static EXE: OnceLock<Result<PathBuf, &'static str>> = OnceLock::new();
    EXE.get_or_init(|| {
        if !cfg!(debug_assertions) {
            return Err("a release test build ignores FURROWLY_RERANK_BIN");
        }
        let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
        let status = Command::new(cargo)
            .args([
                "build",
                "-q",
                "-p",
                "furrowly-testkit",
                "--bin",
                "fake_rerank_worker",
            ])
            .status();
        let exe = Path::new(env!("CARGO_BIN_EXE_furrowly"))
            .parent()
            .map(|dir| dir.join("fake_rerank_worker"));
        match (status, exe) {
            (Ok(status), Some(exe)) if status.success() && exe.exists() => Ok(exe),
            _ => Err("cargo could not build fake_rerank_worker next to the test binary"),
        }
    })
    .as_deref()
    .map_err(|why| *why)
}

/// The URLs of `furrowly search <query> --mode local --json`, with `env` added.
fn local_search(dir: &TempDir, query: &str, env: &[(&str, &Path)]) -> (Vec<String>, Value) {
    let out = output(
        command(dir)
            .envs(env.iter().copied())
            .args(["search", query, "--mode", "local", "--json"]),
    );
    assert!(out.status.success(), "{out:?}");
    let v: Value = serde_json::from_str(&text(&out)).unwrap();
    let urls = v["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["url"].as_str().unwrap().to_owned())
        .collect();
    (urls, v)
}

/// A paraphrase that BM25 cannot see ("automobile" against a page about a "car") is found
/// once the backlog is embedded and the CLI search reaches the fake worker through the
/// debug-only `FURROWLY_RERANK_BIN`. `furrowly serve` embeds on a 60 s tick, too slow for a
/// test, so the backlog is worked off here by an engine with the same fake worker.
#[tokio::test(flavor = "multi_thread")]
async fn hybrid_search_with_fake_embed_worker() {
    let worker = match fake_worker() {
        Ok(worker) => worker,
        // CI builds the worker first (`cargo build -p furrowly-testkit --bins`): a missing one
        // there is a broken setup, never a skip.
        Err(why) if std::env::var_os("CI").is_some() => {
            panic!("hybrid_search_with_fake_embed_worker cannot run under CI: {why}")
        }
        Err(why) => {
            println!("SKIPPED hybrid_search_with_fake_embed_worker: {why}");
            return;
        }
    };
    let dir = TempDir::new().unwrap();
    // The worker's environment is empty, so the synonym table rides in a wrapper script.
    let wrapper = dir.path().join("embed-worker.sh");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\nFURROWLY_FAKE_EMBED_ALIAS=automobile=car exec '{}' \"$@\"\n",
            worker.display()
        ),
    )
    .unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let model = dir.path().join("models").join("minilm-l6-embed-int8");
    std::fs::create_dir_all(&model).unwrap();
    std::fs::write(model.join("model.onnx"), b"").unwrap();
    std::fs::write(
        model.join("manifest.sha256"),
        format!("{}  model.onnx\n", "0".repeat(64)),
    )
    .unwrap();

    let site = MockServer::start().await;
    let docs = [
        ("/bread", "sourdough bread baking guide"),
        ("/tax", "corporate tax filing deadline"),
        ("/rust", "async rust runtime tasks"),
        ("/car", "car mechanic"),
        ("/watch", "watch repair shop"),
    ];
    for (route, body) in docs {
        serve_page(
            &site,
            route,
            html(format!(
                "<html><head><title>{body}</title></head><body><main><h1>{body}</h1>\
                 <p>{body}</p></main></body></html>"
            )),
        )
        .await;
    }
    let off = "";
    let on = "[semantic]\nenabled = true\n";
    write_config(&dir, "", off);
    for (route, _) in docs {
        run(&dir, &["fetch", &format!("{}{route}", site.uri())]);
    }

    // Embed the backlog with the fake worker (the engine is dropped before the CLI runs).
    write_config(&dir, "", on);
    {
        let mut config = furrowly_core::config::Config {
            data_dir: dir.path().to_path_buf(),
            ..furrowly_core::config::Config::default()
        };
        config.semantic.enabled = true;
        let engine = furrowly_core::engine::Engine::open_with_options(
            config,
            furrowly_core::engine::EngineOptions {
                power: Arc::new(furrowly_core::governor::FixedPower(
                    furrowly_core::governor::PowerState::default(),
                )),
                ..furrowly_core::engine::EngineOptions::default()
            },
        )
        .await
        .unwrap()
        .with_semantic_worker(
            worker.to_path_buf(),
            vec![(
                "FURROWLY_FAKE_EMBED_ALIAS".to_owned(),
                "automobile=car".to_owned(),
            )],
        );
        assert_eq!(engine.embed_backlog_tick(64).await.unwrap(), 5);
    }

    let (car, watch) = (
        format!("{}/car", site.uri()),
        format!("{}/watch", site.uri()),
    );
    // Keyword only: the car page shares no word with the query.
    write_config(&dir, "", off);
    let (urls, _) = local_search(
        &dir,
        "automobile repair",
        &[("FURROWLY_RERANK_BIN", &wrapper)],
    );
    assert_eq!(urls, std::slice::from_ref(&watch));

    // Semantic search on: the car page joins, and nothing reports a failure.
    write_config(&dir, "", on);
    let (urls, v) = local_search(
        &dir,
        "automobile repair",
        &[("FURROWLY_RERANK_BIN", &wrapper)],
    );
    assert!(urls.contains(&car), "{urls:?}");
    assert!(urls.contains(&watch), "{urls:?}");
    assert_eq!(v["notices"], json!([]), "{v}");

    // A worker that cannot start leaves the keyword results and one public notice.
    let missing = dir.path().join("no-such-worker");
    let (urls, v) = local_search(
        &dir,
        "automobile repair",
        &[("FURROWLY_RERANK_BIN", &missing)],
    );
    assert_eq!(urls, [watch]);
    assert!(
        v["notices"]
            .to_string()
            .contains("semantic search unavailable"),
        "{v}"
    );
}
