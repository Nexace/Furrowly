//! Engine operations: imports, domains, crawl, pin, forget, export and inspect.
//! Wiremock sites (one server per host), in-process workers and a `ManualClock`.

use std::sync::Arc;
use std::time::Duration;

use furrowly_core::config::Config;
use furrowly_core::crawler::RunMode;
use furrowly_core::engine::{
    Changes, Engine, EngineError, EngineOptions, ForgetTarget, ImportReport, IndexOutcome, Mode,
};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::imports::netscape::parse_netscape_html;
use furrowly_core::imports::{ImportItem, ImportKind};
use furrowly_core::prefs::{RuleAction, Topic};
use furrowly_core::schedule::{ManualClock, priority};
use furrowly_core::store::DocSource;
use furrowly_core::worker::Isolation;
use tempfile::TempDir;
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

// 2023-11-16 22:13:20 UTC.
const NOW: i64 = 1_700_000_000 + 2 * 86_400;

struct Env {
    engine: Engine,
    dir: TempDir,
    clock: Arc<ManualClock>,
}

impl Env {
    async fn new() -> Env {
        Env::with(|_| {}).await
    }

    async fn with(tweak: impl FnOnce(&mut Config)) -> Env {
        Env::custom(tweak, true, true).await
    }

    /// `allow_pdf`: parse PDFs in this process; `allow_private`: the fetcher may reach loopback.
    async fn custom(tweak: impl FnOnce(&mut Config), allow_pdf: bool, allow_private: bool) -> Env {
        let dir = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        tweak(&mut config);
        let clock = Arc::new(ManualClock::new(NOW));
        let engine = Engine::open_with_options(
            config,
            EngineOptions {
                limits: FetchLimits {
                    allow_private,
                    timeout: Duration::from_secs(5),
                    ..FetchLimits::default()
                },
                isolation: Isolation::InProcess,
                allow_in_process_pdf: allow_pdf,
                clock: clock.clone(),
                ..EngineOptions::default()
            },
        )
        .await
        .unwrap();
        Env { engine, dir, clock }
    }

    fn db(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.dir.path().join("furrowly.db")).unwrap()
    }

    fn count(&self, sql: &str) -> i64 {
        self.db().query_row(sql, [], |r| r.get(0)).unwrap()
    }

    async fn crawl(&self) -> furrowly_core::crawler::CrawlReport {
        self.engine
            .crawl(RunMode::Foreground {
                wait_for_due: false,
                max_pages: None,
            })
            .await
            .unwrap()
    }
}

fn page(title: &str, text: &str) -> String {
    format!(
        "<html><head><title>{title}</title></head><body><article><h1>{title}</h1>\
         <p>{text} This paragraph explains the topic in enough words for extraction to keep \
         it as the main content of the page, with a second sentence for good measure.</p>\
         </article></body></html>"
    )
}

fn html(body: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/html; charset=utf-8")
}

async fn serve(server: &MockServer, at: &str, body: &str) {
    Mock::given(method("GET"))
        .and(path(at))
        .respond_with(html(body))
        .mount(server)
        .await;
}

/// One server hosting `at` with `body`; returns it with the page URL.
async fn site(at: &str, body: &str) -> (MockServer, String) {
    let server = MockServer::start().await;
    serve(&server, at, body).await;
    let url = format!("{}{at}", server.uri());
    (server, url)
}

fn item(url: &str, kind: ImportKind) -> ImportItem {
    ImportItem {
        url: url.to_owned(),
        title: None,
        tags: Vec::new(),
        added_at: None,
        kind,
    }
}

fn bookmark(url: &str) -> ImportItem {
    item(url, ImportKind::Bookmark)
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
async fn import_enqueues_and_crawl_makes_searchable() {
    let env = Env::new().await;
    let site = MockServer::start().await;
    for (at, word) in [("/a", "zebrafish"), ("/b", "quokka"), ("/c", "narwhal")] {
        serve(
            &site,
            at,
            &page(&format!("Page {word}"), &format!("All about the {word}.")),
        )
        .await;
    }
    // A bookmarks export generated from the mock server's base URL.
    let base = site.uri();
    let export = format!(
        "<!DOCTYPE NETSCAPE-Bookmark-file-1><DL><p>\
         <DT><A HREF=\"{base}/a\">A</A><DT><A HREF=\"{base}/b\">B</A>\
         <DT><A HREF=\"{base}/c\">C</A>\
         <DT><A HREF=\"{base}/d?access_token=abc123\">D</A></DL>"
    );
    let report = env
        .engine
        .import(parse_netscape_html(&export))
        .await
        .unwrap();
    assert_eq!(
        report,
        ImportReport {
            seen: 4,
            enqueued: 3,
            skipped_credentials: 1,
            ..ImportReport::default()
        }
    );
    // Nothing is fetched by the import itself.
    assert!(site.received_requests().await.unwrap().is_empty());
    let queue = env.engine.crawl_queue(10).await.unwrap();
    assert_eq!(queue.len(), 3);
    assert!(queue.iter().all(|q| q.priority == priority::IMPORT));
    assert!(queue.iter().all(|q| q.source == DocSource::Bookmark));

    let crawled = env.crawl().await;
    assert_eq!(crawled.indexed, 3, "{crawled:?}");
    for word in ["zebrafish", "quokka", "narwhal"] {
        let found = env.engine.search(word, Mode::Local, 5).await.unwrap();
        assert_eq!(found.results.len(), 1, "{word}");
        assert!(found.results[0].title.contains(word));
    }
    assert!(env.engine.crawl_queue(10).await.unwrap().is_empty());
}

#[tokio::test]
async fn import_skips_credential_urls() {
    let env = Env::new().await;
    let (site, ok) = site("/ok", &page("Fine", "A harmless page about otters.")).await;
    let base = site.uri();
    let userinfo = base.replace("http://", "http://user:pw@");
    let report = env
        .engine
        .import(vec![
            bookmark(&ok),
            bookmark(&format!("{base}/x?access_token=secret1")),
            bookmark(&format!("{base}/y#access_token=secret2")),
            bookmark(&format!("{userinfo}/z")),
            bookmark(&format!("{base}/w?api_key=secret3")),
            item(&format!("{base}/feed?token=secret4"), ImportKind::Feed),
        ])
        .await
        .unwrap();
    assert_eq!(report.enqueued, 1);
    assert_eq!(report.skipped_credentials, 5);
    assert_eq!(report.feeds_added, 0);

    env.crawl().await;
    for table in ["frontier", "documents", "feeds"] {
        let hits = env.count(&format!(
            "SELECT count(*) FROM {table} WHERE url LIKE '%access_token%' \
             OR url LIKE '%api_key%' OR url LIKE '%secret%' OR url LIKE '%user:pw%'"
        ));
        assert_eq!(hits, 0, "{table}");
    }
    let mut export = Vec::new();
    env.engine.export(&mut export).await.unwrap();
    let export = String::from_utf8(export).unwrap();
    assert!(export.contains("otters") && !export.contains("access_token"));
}

#[tokio::test]
async fn history_import_refused_when_disabled() {
    let env = Env::new().await;
    let err = env
        .engine
        .import(vec![
            bookmark("https://example.org/fine"),
            item(
                "https://example.org/seen",
                ImportKind::History { visits: 3 },
            ),
        ])
        .await
        .unwrap_err();
    assert!(matches!(err, EngineError::HistoryDisabled), "{err}");
    // Refused before anything was written, the bookmark included.
    assert!(env.engine.crawl_queue(10).await.unwrap().is_empty());

    let env = Env::with(|c| c.imports.allow_history = true).await;
    let report = env
        .engine
        .import(vec![item(
            "https://example.org/seen",
            ImportKind::History { visits: 3 },
        )])
        .await
        .unwrap();
    assert_eq!(report.enqueued, 1);
    let queue = env.engine.crawl_queue(10).await.unwrap();
    assert_eq!(queue[0].source, DocSource::History);
}

#[tokio::test]
async fn import_counts_skips_by_reason_and_registers_feeds() {
    let env = Env::new().await;
    env.engine
        .set_rule("blocked.example", RuleAction::Block)
        .await
        .unwrap();
    let report = env
        .engine
        .import(vec![
            bookmark("https://example.org/a#one"),
            bookmark("https://EXAMPLE.org/a"),
            bookmark("https://blocked.example/x"),
            bookmark("http://intranet/x"),
            bookmark("http://printer.local/x"),
            bookmark("ftp://example.org/file"),
            bookmark("not a url"),
            item("https://example.org/feed.xml", ImportKind::Feed),
            item("https://example.org/feed.xml", ImportKind::Feed),
            item("http://localhost/feed.xml", ImportKind::Feed),
            item("https://example.org/star", ImportKind::Starred),
        ])
        .await
        .unwrap();
    assert_eq!(
        report,
        ImportReport {
            seen: 11,
            enqueued: 2,
            duplicates: 2,
            skipped_blocked: 1,
            skipped_other: 5,
            feeds_added: 1,
            ..ImportReport::default()
        }
    );
    // Feeds are registered as feeds, never queued as pages.
    assert_eq!(env.count("SELECT count(*) FROM feeds"), 1);
    assert_eq!(
        env.count("SELECT count(*) FROM frontier WHERE url LIKE '%feed.xml%'"),
        0
    );
    let queue = env.engine.crawl_queue(10).await.unwrap();
    let star = queue.iter().find(|q| q.url.path() == "/star").unwrap();
    assert_eq!(star.source, DocSource::Starred);
}

#[tokio::test]
async fn import_github_uses_the_token_without_returning_it() {
    let env = Env::new().await;
    let api = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/user/starred"))
        .and(header("authorization", "Bearer ghp_testtoken123"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            {"html_url": "https://example.org/repo", "full_name": "a/b", "description": null,
             "homepage": null, "topics": []}
        ])))
        .up_to_n_times(1)
        .mount(&api)
        .await;
    Mock::given(method("GET"))
        .and(path("/user/starred"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&api)
        .await;
    let secrets = env.dir.path().join("credentials.toml");
    std::fs::write(&secrets, "github_token = \"ghp_testtoken123\"\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let engine = env.engine.with_secrets_file(secrets);
    let base = url::Url::parse(&api.uri()).unwrap();
    let report = engine.import_github_from(&base, None).await.unwrap();
    assert_eq!(report.enqueued, 1);
    let shown = format!("{report:?}");
    assert!(!shown.contains("ghp_"));
    let queue = engine.crawl_queue(5).await.unwrap();
    assert_eq!(queue[0].source, DocSource::Starred);

    // No token and no user is a configuration error, not a request.
    let none = engine.import_raindrop_from(&base).await.unwrap_err();
    assert!(matches!(none, EngineError::Import(_)), "{none}");
}

#[tokio::test]
async fn index_domain_seeds_sitemap() {
    let env = Env::new().await;
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!("User-agent: *\nAllow: /\nSitemap: {}/map.xml\n", site.uri()),
            "text/plain",
        ))
        .mount(&site)
        .await;
    let seed = env
        .engine
        .index_domain(&site.uri(), Some(7), Some(2))
        .await
        .unwrap();
    assert_eq!((seed.sitemaps, seed.enqueued), (2, 1));
    assert_eq!(
        env.count("SELECT count(*) FROM feeds WHERE kind = 'sitemap'"),
        2
    );
    let approved = env.engine.approved_domains().await.unwrap();
    assert_eq!(approved.len(), 1);
    assert_eq!(
        (
            approved[0].domain.as_str(),
            approved[0].max_pages,
            approved[0].max_depth
        ),
        ("127.0.0.1", 7, 2)
    );
    let queue = env.engine.crawl_queue(5).await.unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(
        (queue[0].priority, queue[0].source),
        (priority::EXPLICIT, DocSource::Explicit)
    );
    assert_eq!(queue[0].url.path(), "/");
    // Seeding again changes nothing.
    let again = env
        .engine
        .index_domain(&site.uri(), None, None)
        .await
        .unwrap();
    assert_eq!(again.sitemaps, 0);
    assert_eq!(env.count("SELECT count(*) FROM feeds"), 2);

    assert!(env.engine.remove_domain("127.0.0.1").await.unwrap());
    assert!(env.engine.approved_domains().await.unwrap().is_empty());
    let bad = env.engine.index_domain("ftp://x.example", None, None).await;
    assert!(matches!(bad, Err(EngineError::Domain(_))));
}

#[tokio::test]
async fn index_domain_ignores_robots_sitemaps_on_other_hosts() {
    let env = Env::new().await;
    let site = MockServer::start().await;
    // `localhost` is a different host than the approved `127.0.0.1` (ports do not count).
    let other = format!("http://localhost:{}/evil.xml", site.address().port());
    Mock::given(method("GET"))
        .and(path("/robots.txt"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            format!(
                "User-agent: *\nAllow: /\nSitemap: {other}\nSitemap: {}/map.xml\n",
                site.uri()
            ),
            "text/plain",
        ))
        .mount(&site)
        .await;
    let seed = env
        .engine
        .index_domain(&site.uri(), None, None)
        .await
        .unwrap();
    // The same-host robots sitemap and the default /sitemap.xml only.
    assert_eq!(seed.sitemaps, 2);
    assert_eq!(
        env.count("SELECT count(*) FROM feeds WHERE url LIKE '%localhost%'"),
        0
    );
    assert_eq!(
        env.count("SELECT count(*) FROM feeds WHERE url LIKE '%/map.xml'"),
        1
    );
}

#[tokio::test]
async fn pin_then_inspect() {
    let env = Env::new().await;
    let (_site, url) = site("/p", &page("Pinned page", "Content about axolotls.")).await;
    // Pinning an unindexed URL indexes it first.
    assert!(env.engine.pin(&url, true).await.unwrap());
    let seen = env.engine.inspect(&url).await.unwrap().unwrap();
    assert!(seen.doc.pinned);
    assert_eq!(seen.doc.source, DocSource::Explicit);
    assert!(seen.snapshots.is_empty() && !seen.queued);
    assert_eq!(env.engine.pinned(10).await.unwrap().len(), 1);
    assert_eq!(env.engine.crawl_status().await.unwrap().pinned, 1);

    // Queued once its refresh is due and something imports it again.
    env.clock.advance(8 * 86_400);
    env.engine.import(vec![bookmark(&url)]).await.unwrap();
    assert!(env.engine.inspect(&url).await.unwrap().unwrap().queued);

    assert!(env.engine.pin(&url, false).await.unwrap());
    assert!(env.engine.pinned(10).await.unwrap().is_empty());
    // Unpinning something that is not indexed does nothing, and fetches nothing.
    assert!(
        !env.engine
            .pin("https://example.org/never", false)
            .await
            .unwrap()
    );
    assert!(
        env.engine
            .inspect("https://example.org/never")
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn domains_paginate_by_bytes() {
    let env = Env::new().await;
    // Five hosts (distinct local ports) with page sizes in a known order.
    let mut servers = Vec::new();
    for (i, repeat) in [3usize, 9, 1, 12, 6].into_iter().enumerate() {
        let text = format!("Host {i} text. ").repeat(repeat * 4);
        let (server, url) = site("/p", &page(&format!("Host {i}"), &text)).await;
        assert_eq!(
            env.engine.index_url(&url).await.unwrap(),
            IndexOutcome::Indexed
        );
        servers.push(server);
    }
    env.engine
        .set_rule("127.0.0.1", RuleAction::Boost)
        .await
        .unwrap();
    let all = env.engine.domains(10, 0).await.unwrap();
    assert_eq!(all.len(), 5);
    assert!(all.windows(2).all(|w| w[0].bytes >= w[1].bytes));
    assert!(all.iter().all(|d| d.documents == 1 && d.bytes > 0));
    assert!(all.iter().all(|d| d.host.starts_with("127.0.0.1:")));
    assert!(
        all.iter()
            .all(|d| d.rule == Some(RuleAction::Boost) && !d.approved)
    );
    assert!(all.iter().all(|d| d.last_fetched == Some(NOW)));
    // Largest to smallest: repeat 12, 9, 6, 3, 1 = servers 3, 1, 4, 0, 2.
    let order: Vec<_> = [3, 1, 4, 0, 2]
        .iter()
        .map(|i| format!("127.0.0.1:{}", servers[*i].address().port()))
        .collect();
    assert_eq!(
        all.iter().map(|d| d.host.clone()).collect::<Vec<_>>(),
        order
    );

    let page2 = env.engine.domains(2, 2).await.unwrap();
    assert_eq!(page2.len(), 2);
    assert_eq!(page2[0].host, order[2]);
    assert_eq!(page2[1].host, order[3]);
    assert!(env.engine.domains(2, 5).await.unwrap().is_empty());

    // A host with only queued URLs is listed too, and approvals show up.
    env.engine
        .index_domain("127.0.0.1", None, None)
        .await
        .unwrap();
    let all = env.engine.domains(10, 0).await.unwrap();
    assert!(all.iter().all(|d| d.approved));
    let queued: u64 = all.iter().map(|d| d.queued).sum();
    assert_eq!(queued, 1);
}

#[tokio::test]
async fn forget_domain_removes_everything() {
    let env = Env::new().await;
    let (a, url_a) = site("/one", &page("One", "Content about pangolins.")).await;
    serve(&a, "/two", &page("Two", "Content about okapis.")).await;
    let (b, url_b) = site("/three", &page("Three", "Content about tapirs.")).await;
    for url in [&url_a, &format!("{}/two", a.uri()), &url_b] {
        env.engine.index_url(url).await.unwrap();
    }
    // A snapshot for /one: the page changes, then is indexed again.
    a.reset().await;
    serve(
        &a,
        "/one",
        &page("One", "Content about pangolins, rewritten entirely."),
    )
    .await;
    env.clock.advance(3600);
    env.engine.index_url(&url_a).await.unwrap();
    assert_eq!(env.count("SELECT count(*) FROM snapshots"), 1);
    env.engine.index_domain(&a.uri(), None, None).await.unwrap();
    env.engine
        .import(vec![
            bookmark(&format!("{}/queued", a.uri())),
            item(&format!("{}/feed.xml", a.uri()), ImportKind::Feed),
            bookmark(&format!("{}/other", b.uri())),
        ])
        .await
        .unwrap();

    // Forgetting one origin leaves the other (same host name, other port) alone.
    let host_a = format!("127.0.0.1:{}", a.address().port());
    let removed = env
        .engine
        .forget(ForgetTarget::Domain(host_a))
        .await
        .unwrap();
    assert_eq!(removed, 2);
    assert_eq!(env.count("SELECT count(*) FROM documents"), 1);
    assert_eq!(env.count("SELECT count(*) FROM snapshots"), 0);
    assert_eq!(
        env.count("SELECT count(*) FROM frontier WHERE url LIKE '%/other'"),
        1
    );
    assert_eq!(
        env.count("SELECT count(*) FROM frontier WHERE url LIKE '%/queued'"),
        0
    );
    assert_eq!(
        env.count("SELECT count(*) FROM feeds WHERE url LIKE '%feed.xml'"),
        0
    );
    // The approval is by host name, so a port-limited forget keeps it.
    assert_eq!(env.engine.approved_domains().await.unwrap().len(), 1);
    assert!(
        env.engine
            .search("pangolins", Mode::Local, 5)
            .await
            .unwrap()
            .results
            .is_empty()
    );
    assert_eq!(
        env.engine
            .search("tapirs", Mode::Local, 5)
            .await
            .unwrap()
            .results
            .len(),
        1
    );

    // Forgetting the host name takes the rest and the approval.
    let removed = env
        .engine
        .forget(ForgetTarget::Domain("127.0.0.1".into()))
        .await
        .unwrap();
    assert_eq!(removed, 1);
    for table in [
        "documents",
        "passages",
        "frontier",
        "feeds",
        "domains",
        "snapshots",
    ] {
        assert_eq!(
            env.count(&format!("SELECT count(*) FROM {table}")),
            0,
            "{table}"
        );
    }
    assert!(
        env.engine
            .search("tapirs", Mode::Local, 5)
            .await
            .unwrap()
            .results
            .is_empty()
    );
}

#[tokio::test]
async fn forget_url_and_history() {
    let env = Env::with(|c| c.imports.allow_history = true).await;
    let (site, url) = site("/keep", &page("Keep", "Content about lemurs.")).await;
    serve(&site, "/gone", &page("Gone", "Content about gibbons.")).await;
    serve(&site, "/seen", &page("Seen", "Content about tarsiers.")).await;
    let gone = format!("{}/gone", site.uri());
    let seen = format!("{}/seen", site.uri());
    env.engine.index_url(&url).await.unwrap();
    env.engine.index_url(&gone).await.unwrap();
    env.engine
        .import(vec![item(&seen, ImportKind::History { visits: 2 })])
        .await
        .unwrap();
    assert_eq!(env.crawl().await.indexed, 1);
    env.engine
        .import(vec![item(
            "https://example.org/later",
            ImportKind::History { visits: 1 },
        )])
        .await
        .unwrap();

    assert_eq!(
        env.engine
            .forget(ForgetTarget::Url(gone.clone()))
            .await
            .unwrap(),
        1
    );
    assert_eq!(env.engine.forget(ForgetTarget::Url(gone)).await.unwrap(), 0);
    assert_eq!(
        env.engine.forget(ForgetTarget::AllHistory).await.unwrap(),
        1
    );
    assert_eq!(env.count("SELECT count(*) FROM documents"), 1);
    assert_eq!(env.count("SELECT count(*) FROM frontier"), 0);
    assert!(env.engine.inspect(&url).await.unwrap().is_some());
    assert!(
        env.engine
            .search("tarsiers", Mode::Local, 5)
            .await
            .unwrap()
            .results
            .is_empty()
    );
    // Compaction after the deletes leaves the index searchable.
    assert_eq!(
        env.engine
            .search("lemurs", Mode::Local, 5)
            .await
            .unwrap()
            .results
            .len(),
        1
    );
    assert_eq!(
        env.engine
            .forget(ForgetTarget::Source(DocSource::Explicit))
            .await
            .unwrap(),
        1
    );
}

#[tokio::test]
async fn export_jsonl_roundtrip() {
    let env = Env::new().await;
    let (site, url) = site("/e1", &page("First", "Content about wombats.")).await;
    serve(&site, "/e2", &page("Second", "Content about dingos.")).await;
    let url2 = format!("{}/e2", site.uri());
    env.engine.index_url(&url).await.unwrap();
    env.engine.pin(&url2, true).await.unwrap();
    // 60 more rows so the export spans more than one page.
    for i in 0..60 {
        serve(
            &site,
            &format!("/bulk{i}"),
            &page(&format!("Bulk {i}"), &format!("Bulk text {i}.")),
        )
        .await;
        env.engine
            .index_url(&format!("{}/bulk{i}", site.uri()))
            .await
            .unwrap();
    }

    let mut out = Vec::new();
    let written = env.engine.export(&mut out).await.unwrap();
    assert_eq!(written, 62);
    let lines: Vec<serde_json::Value> = String::from_utf8(out)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(lines.len(), 62);
    let first = &lines[0];
    assert_eq!(first["url"], url.as_str());
    assert_eq!(first["title"], "First");
    assert_eq!(first["source"], "explicit");
    assert_eq!(first["fetched_at"], NOW);
    assert_eq!(first["pinned"], false);
    assert!(first["markdown"].as_str().unwrap().contains("wombats"));
    assert_eq!(lines[1]["pinned"], true);
    assert!(lines[1]["markdown"].as_str().unwrap().contains("dingos"));

    // A document stored with a secret in its URL (an older version, say) is never exported.
    let mut store = furrowly_core::store::Store::open(&env.dir.path().join("furrowly.db")).unwrap();
    store
        .upsert(&furrowly_core::store::NewDocument {
            url: url::Url::parse("https://example.org/cb?access_token=hunter2").unwrap(),
            title: "Leaky".into(),
            markdown: "leaky page".into(),
            text: "leaky page".into(),
            passages: vec!["leaky page".into()],
            fetched_at: NOW,
            source: DocSource::Explicit,
        })
        .unwrap();
    drop(store);
    let mut again = Vec::new();
    assert_eq!(env.engine.export(&mut again).await.unwrap(), 62);
    assert!(!String::from_utf8(again).unwrap().contains("hunter2"));
}

#[tokio::test]
async fn fetch_page_pdf_returns_text() {
    let env = Env::new().await;
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/doc.pdf"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(pdf("Quarterly pelican migration report"), "application/pdf"),
        )
        .mount(&site)
        .await;
    let url = format!("{}/doc.pdf", site.uri());
    let out = env.engine.fetch_page(&url, true).await.unwrap();
    assert!(out.markdown.contains("pelican"), "{}", out.markdown);
    assert_eq!(out.indexed, IndexOutcome::Indexed);
    let found = env.engine.search("pelican", Mode::Local, 5).await.unwrap();
    assert_eq!(found.results.len(), 1);
    let seen = env.engine.inspect(&url).await.unwrap().unwrap();
    assert_eq!(
        seen.doc.content_kind,
        furrowly_core::store::ContentKind::Pdf
    );
    assert_eq!(seen.doc.source, DocSource::AgentFetch);

    // A pool that is not isolated refuses PDFs whatever the config says.
    let env = Env::custom(|_| {}, false, true).await;
    let err = env.engine.fetch_page(&url, false).await.unwrap_err();
    assert!(matches!(err, EngineError::Unsupported(_)), "{err}");
}

#[tokio::test]
async fn changes_reports_diff_after_refresh() {
    let env = Env::new().await;
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/news"))
        .respond_with(html(&page("News", "The harbour opens at dawn with kelp.")))
        .up_to_n_times(1)
        .mount(&site)
        .await;
    Mock::given(method("GET"))
        .and(path("/news"))
        .respond_with(html(&page(
            "News",
            "The harbour opens at noon with oysters.",
        )))
        .mount(&site)
        .await;
    let url = format!("{}/news", site.uri());
    env.engine.index_url(&url).await.unwrap();
    assert!(matches!(
        env.engine.changes(Some(&url), None, 10).await.unwrap(),
        Changes::Diff(None)
    ));
    env.clock.advance(86_400);
    env.engine.index_url(&url).await.unwrap();

    let Changes::Diff(Some(diff)) = env.engine.changes(Some(&url), None, 10).await.unwrap() else {
        panic!("expected a diff");
    };
    assert!(diff.added_lines > 0 && diff.removed_lines > 0);
    assert!(diff.unified.contains("oysters") && diff.unified.contains("kelp"));
    assert_eq!(diff.from_fetched_at, NOW);
    assert_eq!(diff.to_fetched_at, NOW + 86_400);

    let Changes::List(list) = env.engine.changes(None, Some(NOW), 10).await.unwrap() else {
        panic!("expected a list");
    };
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].snapshots, 1);
    let Changes::List(list) = env
        .engine
        .changes(None, Some(NOW + 86_400), 10)
        .await
        .unwrap()
    else {
        panic!("expected a list");
    };
    assert!(list.is_empty());
    assert_eq!(env.engine.crawl_status().await.unwrap().snapshots, 1);
}

#[tokio::test]
async fn preferences_and_status_pass_through() {
    let env = Env::new().await;
    env.engine
        .set_rule("spam.example", RuleAction::Block)
        .await
        .unwrap();
    env.engine
        .set_rule("good.example", RuleAction::Boost)
        .await
        .unwrap();
    env.engine
        .set_topic(Topic {
            name: "rust".into(),
            terms: vec!["rust".into(), "cargo".into()],
            weight: 1.5,
        })
        .await
        .unwrap();
    let prefs = env.engine.prefs().await.unwrap();
    assert_eq!(prefs.rules.len(), 2);
    assert!(prefs.is_blocked("spam.example") && prefs.is_blocked("www.spam.example"));
    assert_eq!(prefs.topics.len(), 1);
    assert!(env.engine.remove_rule("good.example").await.unwrap());
    assert!(!env.engine.remove_rule("good.example").await.unwrap());
    assert!(env.engine.remove_topic("rust").await.unwrap());
    assert!(!env.engine.remove_topic("rust").await.unwrap());
    env.engine
        .set_topic(Topic {
            name: "go".into(),
            terms: vec!["go".into()],
            weight: 1.2,
        })
        .await
        .unwrap();
    // Resetting clears topics; domain rules stay.
    env.engine.reset_prefs().await.unwrap();
    let prefs = env.engine.prefs().await.unwrap();
    assert!(prefs.topics.is_empty());
    assert_eq!(prefs.rules.len(), 1);
    assert!(env.engine.remove_rule("spam.example").await.unwrap());

    env.engine
        .import(vec![
            bookmark("https://example.org/q1"),
            bookmark("https://example.org/q2"),
        ])
        .await
        .unwrap();
    let status = env.engine.crawl_status().await.unwrap();
    assert_eq!((status.frontier.queued, status.frontier.hosts), (2, 1));
    assert_eq!(
        status.daily_cap,
        Config::default().resources.daily_bandwidth_bytes
    );
    assert_eq!(
        (status.bandwidth_today, status.feeds, status.snapshots),
        (0, 0, 0)
    );
    assert_eq!(env.engine.crawl_queue(1).await.unwrap().len(), 1);
}

async fn redirect_to(server: &MockServer, from: &str, to: &str) {
    Mock::given(method("GET"))
        .and(path(from))
        .respond_with(ResponseTemplate::new(302).insert_header("location", to))
        .mount(server)
        .await;
}

#[tokio::test]
async fn credential_urls_are_refused_before_any_request() {
    let env = Env::new().await;
    let site = MockServer::start().await;
    serve(&site, "/x", &page("X", "A page about gannets.")).await;
    let base = site.uri();
    let userinfo = base.replace("http://", "http://user:hunter2@");
    for bad in [
        format!("{base}/x?access_token=sekret1"),
        format!("{base}/x#access_token=sekret2"),
        format!("{userinfo}/x"),
    ] {
        let out = env.engine.index_url(&bad).await.unwrap();
        assert!(matches!(out, IndexOutcome::Skipped(_)), "{out:?}");
        assert!(!env.engine.pin(&bad, true).await.unwrap());
        let err = env.engine.fetch_page(&bad, true).await.unwrap_err();
        assert!(matches!(err, EngineError::Refused(_)), "{err}");
        let shown = format!("{err} {out:?}");
        assert!(
            !shown.contains("sekret") && !shown.contains("hunter2"),
            "{shown}"
        );
    }
    assert!(site.received_requests().await.unwrap().is_empty());
    // A URL that is not crawlable at all (intranet name) is refused the same way.
    let out = env.engine.index_url("http://intranet/x").await.unwrap();
    assert!(matches!(out, IndexOutcome::Skipped(_)));
    assert_eq!(env.count("SELECT count(*) FROM documents"), 0);
}

#[tokio::test]
async fn redirect_to_credential_url_is_not_stored() {
    let env = Env::new().await;
    let site = MockServer::start().await;
    serve(&site, "/landing", &page("Landing", "A page about skuas.")).await;
    redirect_to(&site, "/start", "/landing?access_token=sekret3").await;
    let url = format!("{}/start", site.uri());

    let out = env.engine.index_url(&url).await.unwrap();
    assert!(matches!(out, IndexOutcome::Skipped(_)), "{out:?}");
    let fetched = env.engine.fetch_page(&url, true).await.unwrap();
    assert!(matches!(fetched.indexed, IndexOutcome::Skipped(_)));
    assert!(fetched.markdown.contains("skuas"));
    assert!(!env.engine.pin(&url, true).await.unwrap());
    assert_eq!(env.count("SELECT count(*) FROM documents"), 0);
    assert_eq!(
        env.count("SELECT count(*) FROM documents WHERE url LIKE '%sekret%'"),
        0
    );
}

#[tokio::test]
async fn pin_stores_and_pins_the_final_url() {
    let env = Env::new().await;
    let site = MockServer::start().await;
    serve(&site, "/b", &page("Moved", "A page about fulmars.")).await;
    redirect_to(&site, "/a", "/b").await;
    let from = format!("{}/a", site.uri());
    let to = format!("{}/b", site.uri());
    assert!(env.engine.pin(&from, true).await.unwrap());
    assert!(env.engine.inspect(&to).await.unwrap().unwrap().doc.pinned);
    assert!(env.engine.inspect(&from).await.unwrap().is_none());
}

#[tokio::test]
async fn pin_survives_a_tight_budget() {
    let env = Env::with(|c| c.storage_budget_bytes = 1_000).await;
    let (_site, url) = site("/p", &page("Tight", "A page about petrels.")).await;
    assert!(env.engine.pin(&url, true).await.unwrap());
    let seen = env.engine.inspect(&url).await.unwrap().unwrap();
    assert!(seen.doc.pinned);
}

#[tokio::test]
async fn forget_domain_takes_subdomain_approvals_hosts_and_null_host_docs() {
    use furrowly_core::frontier::ApprovedDomain;
    let env = Env::new().await;
    let mut store = furrowly_core::store::Store::open(&env.dir.path().join("furrowly.db")).unwrap();
    for domain in ["example.org", "docs.example.org", "other.net"] {
        let d = ApprovedDomain {
            domain: domain.into(),
            max_pages: 10,
            max_depth: 1,
        };
        store.approve_domain(&d, NOW).unwrap();
    }
    drop(store);
    let db = env.db();
    for host in ["example.org", "docs.example.org:8080", "other.net"] {
        db.execute("INSERT INTO hosts (host) VALUES (?1)", [host])
            .unwrap();
    }
    // A document whose host column is NULL (older rows) is matched by its URL.
    db.execute(
        "INSERT INTO documents (url, title, markdown, content_hash, source, fetched_at, \
         last_accessed) VALUES ('https://docs.example.org/x', 't', 'm', 'h1', 'explicit', 1, 1)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO documents (url, title, markdown, content_hash, source, fetched_at, \
         last_accessed) VALUES ('https://other.net/x', 't', 'm', 'h2', 'explicit', 1, 1)",
        [],
    )
    .unwrap();
    drop(db);

    let removed = env
        .engine
        .forget(ForgetTarget::Domain("example.org".into()))
        .await
        .unwrap();
    assert_eq!(removed, 1);
    let left: Vec<_> = env
        .engine
        .approved_domains()
        .await
        .unwrap()
        .into_iter()
        .map(|d| d.domain)
        .collect();
    assert_eq!(left, ["other.net"]);
    assert_eq!(env.count("SELECT count(*) FROM hosts"), 1);
    assert_eq!(env.count("SELECT count(*) FROM documents"), 1);
}

#[tokio::test]
async fn import_skips_private_ip_literals() {
    let urls = [
        "http://192.168.1.5/a",
        "http://10.0.0.1/a",
        "http://172.16.5.5/a",
        "http://127.0.0.1/a",
        "http://169.254.1.1/a",
        "http://[::1]/a",
        "http://[fc00::1]/a",
        "http://[fe80::1]/a",
    ];
    let items: Vec<_> = urls
        .iter()
        .chain(["http://93.184.216.34/a"].iter())
        .map(|u| bookmark(u))
        .collect();
    let env = Env::custom(|_| {}, true, false).await;
    let report = env.engine.import(items.clone()).await.unwrap();
    assert_eq!(
        (report.enqueued, report.skipped_other),
        (1, 8),
        "{report:?}"
    );
    // Tests that talk to loopback servers allow v4 literals explicitly (v6 literals are never
    // crawlable: a host without a dot counts as intranet).
    let env = Env::new().await;
    assert_eq!(env.engine.import(items).await.unwrap().enqueued, 6);
}

#[tokio::test]
async fn domain_errors_do_not_echo_secrets() {
    let env = Env::new().await;
    let err = env
        .engine
        .index_domain(
            "http://user:hunter2@host.example/?token=sekret4",
            None,
            None,
        )
        .await
        .unwrap_err();
    let shown = err.to_string();
    assert!(
        !shown.contains("hunter2") && !shown.contains("sekret4"),
        "{shown}"
    );
    let err = env
        .engine
        .forget(ForgetTarget::Domain(
            "user:hunter2@host.example/?token=sekret5".into(),
        ))
        .await
        .unwrap_err();
    let shown = err.to_string();
    assert!(
        !shown.contains("hunter2") && !shown.contains("sekret5"),
        "{shown}"
    );
}

#[tokio::test]
async fn crawl_locked_runs_for_a_caller_that_holds_the_lock() {
    let env = Env::new().await;
    let site = MockServer::start().await;
    serve(&site, "/held", &page("Held", "Quolls hold the lock.")).await;
    env.engine
        .import(parse_netscape_html(&format!(
            "<DL><DT><A HREF=\"{}/held\">H</A></DL>",
            site.uri()
        )))
        .await
        .unwrap();
    let lock = furrowly_core::crawler::acquire_crawl_lock(env.dir.path())
        .unwrap()
        .expect("lock is free");
    // A second handle in the same process is refused, so the plain crawl backs off.
    assert!(env.crawl().await.another_crawler_active);
    let mode = || RunMode::Foreground {
        wait_for_due: false,
        max_pages: None,
    };
    let report = env.engine.crawl_locked(mode()).await.unwrap();
    assert!(!report.another_crawler_active);
    assert_eq!(report.indexed, 1, "{report:?}");
    drop(lock);
    assert!(
        furrowly_core::crawler::acquire_crawl_lock(env.dir.path())
            .unwrap()
            .is_some()
    );
}
