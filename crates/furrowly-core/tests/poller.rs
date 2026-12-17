use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use furrowly_core::budget::{MIN_ALLOWANCE, utc_day};
use furrowly_core::engine::EngineError;
use furrowly_core::fetch::{FEED_MAX_BYTES, FetchLimits, Fetcher};
use furrowly_core::frontier::{ApprovedDomain, FrontierCaps};
use furrowly_core::poller::{Allowance, FeedKind, PollCtx, PollReport, poll_due_feeds};
use furrowly_core::prefs::{Prefs, RuleAction};
use furrowly_core::robots::RobotsCache;
use furrowly_core::schedule::{
    Clock, DAY, INITIAL_FEED_INTERVAL, ManualClock, SITEMAP_INTERVAL, url_failure_backoff,
};
use furrowly_core::store::{DocSource, NewDocument, Store};
use tempfile::TempDir;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

// 2023-11-16 22:13:20 UTC.
const NOW: i64 = 1_700_000_000 + 2 * 86_400;

struct Harness {
    dir: TempDir,
    store: Arc<Mutex<Store>>,
    fetcher: Fetcher,
    robots: RobotsCache,
    prefs: Prefs,
    clock: ManualClock,
    caps: FrontierCaps,
    host_delay_ms: u64,
}

impl Harness {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        let store = Store::open(&dir.path().join("db.sqlite")).unwrap();
        let prefs = store.load_prefs(false).unwrap();
        Self {
            dir,
            store: Arc::new(Mutex::new(store)),
            fetcher: Fetcher::new(FetchLimits {
                allow_private: true,
                timeout: Duration::from_secs(5),
                ..FetchLimits::default()
            })
            .unwrap(),
            robots: RobotsCache::new(),
            prefs,
            clock: ManualClock::new(NOW),
            caps: FrontierCaps::default(),
            host_delay_ms: 0,
        }
    }

    fn store<T>(&self, f: impl FnOnce(&mut Store) -> T) -> T {
        f(&mut self.store.lock().unwrap())
    }

    async fn poll(&self, allowance: Allowance) -> PollReport {
        self.try_poll(allowance).await.unwrap()
    }

    async fn try_poll(&self, allowance: Allowance) -> Result<PollReport, EngineError> {
        let ctx = PollCtx {
            store: &self.store,
            fetcher: &self.fetcher,
            robots: &self.robots,
            prefs: &self.prefs,
            caps: self.caps,
            clock: &self.clock,
            allowance,
            host_delay_ms: self.host_delay_ms,
        };
        poll_due_feeds(&ctx, 50).await
    }

    fn add_feed(&self, url: &Url, kind: FeedKind) {
        self.store(|s| s.add_feed(url, kind, NOW).unwrap());
    }

    fn approve(&self, domain: &str, max_pages: u32) {
        let d = ApprovedDomain {
            domain: domain.to_owned(),
            max_pages,
            max_depth: 2,
        };
        self.store(|s| s.approve_domain(&d, NOW).unwrap());
    }

    fn queued(&self) -> Vec<(String, i32, DocSource)> {
        let mut rows = self.store(|s| {
            s.frontier_list(NOW, 1000)
                .unwrap()
                .into_iter()
                .map(|q| (q.url.to_string(), q.priority, q.source))
                .collect::<Vec<_>>()
        });
        rows.sort_by(|a, b| a.0.cmp(&b.0));
        rows
    }

    /// `(interval_secs, next_poll_at, fail_count, etag)` of a feed row.
    fn feed_row(&self, url: &Url) -> (i64, i64, i64, Option<String>) {
        let db = rusqlite::Connection::open(self.dir.path().join("db.sqlite")).unwrap();
        db.query_row(
            "SELECT interval_secs, next_poll_at, fail_count, etag FROM feeds WHERE url = ?1",
            [url.as_str()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap()
    }

    fn feed_count(&self) -> i64 {
        let db = rusqlite::Connection::open(self.dir.path().join("db.sqlite")).unwrap();
        db.query_row("SELECT count(*) FROM feeds", [], |r| r.get(0))
            .unwrap()
    }

    fn ledger(&self) -> u64 {
        self.store(|s| s.bandwidth_used(&utc_day(NOW)).unwrap())
    }

    fn doc(&self, url: &str, fetched_at: i64) {
        let doc = NewDocument {
            url: Url::parse(url).unwrap(),
            title: "t".into(),
            markdown: "m".into(),
            text: "t".into(),
            passages: vec!["p".into()],
            fetched_at,
            source: DocSource::AgentFetch,
        };
        self.store(|s| s.upsert(&doc).unwrap());
    }
}

fn u(server: &MockServer, p: &str) -> Url {
    Url::parse(&format!("{}{p}", server.uri())).unwrap()
}

async fn serve(server: &MockServer, p: &str, template: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(p))
        .respond_with(template)
        .mount(server)
        .await;
}

fn xml(body: impl Into<Vec<u8>>) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_raw(body.into(), "application/xml")
}

fn rss(items: &[(&str, &str, &str)]) -> String {
    let items: String = items
        .iter()
        .map(|(link, title, date)| {
            format!(
                "<item><title>{title}</title><link>{link}</link><pubDate>{date}</pubDate></item>"
            )
        })
        .collect();
    format!(
        "<?xml version=\"1.0\"?><rss version=\"2.0\"><channel><title>f</title>\
         <link>http://x.test/</link><description>d</description>{items}</channel></rss>"
    )
}

fn urlset(entries: &[(&str, Option<&str>)]) -> String {
    let entries: String = entries
        .iter()
        .map(|(loc, lastmod)| {
            let lastmod = lastmod.map_or(String::new(), |m| format!("<lastmod>{m}</lastmod>"));
            format!("<url><loc>{loc}</loc>{lastmod}</url>")
        })
        .collect();
    format!(
        "<?xml version=\"1.0\"?><urlset xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\
         {entries}</urlset>"
    )
}

// Feed dates: three days and one day before NOW.
const OLD: &str = "Mon, 13 Nov 2023 22:13:20 GMT";
const NEW: &str = "Wed, 15 Nov 2023 22:13:20 GMT";
const OLD_TS: i64 = NOW - 2 * 86_400;

#[tokio::test]
async fn robots_policy_returns_delay_and_sitemaps() {
    let server = MockServer::start().await;
    let other = MockServer::start().await;
    let body = format!(
        "User-agent: *\nCrawl-delay: 7\nDisallow: /private\nSitemap: {}\nSitemap: {}\nSitemap: ftp://x/y\n",
        u(&server, "/sm.xml"),
        u(&other, "/elsewhere.xml"),
    );
    serve(
        &server,
        "/robots.txt",
        ResponseTemplate::new(200).set_body_raw(body, "text/plain"),
    )
    .await;
    let h = Harness::new();
    let cache = RobotsCache::new();
    let policy = cache.policy(&h.fetcher, &u(&server, "/page")).await;
    assert!(policy.allowed);
    assert_eq!(policy.crawl_delay, Some(Duration::from_secs(7)));
    assert_eq!(policy.sitemaps, vec![u(&server, "/sm.xml")]);
    let blocked = cache.policy(&h.fetcher, &u(&server, "/private/x")).await;
    assert!(!blocked.allowed);
    assert!(cache.allowed(&h.fetcher, &u(&server, "/ok")).await);
}

#[tokio::test]
async fn rss_new_entries_enqueued() {
    let server = MockServer::start().await;
    let (a, b, c, d) = (
        u(&server, "/known-same"),
        u(&server, "/known-updated"),
        u(&server, "/new"),
        u(&server, "/new.zip"),
    );
    let title = "Hello\u{7}\u{202E} World".to_owned() + &"x".repeat(300);
    let body = rss(&[
        (a.as_str(), "same", OLD),
        (b.as_str(), "updated", NEW),
        (c.as_str(), &title, NEW),
        (d.as_str(), "pdf", NEW),
        ("https://intranet/post", "intranet", NEW),
        ("https://blocked.test/post", "blocked", NEW),
    ]);
    serve(&server, "/feed", xml(body)).await;
    let mut h = Harness::new();
    let feed = u(&server, "/feed");
    h.add_feed(&feed, FeedKind::Rss);
    h.doc(a.as_str(), NOW - 10); // fetched after its entry's date: unchanged
    h.doc(b.as_str(), OLD_TS); // fetched before the entry's date: changed
    h.prefs = h.store(|s| {
        s.set_rule("blocked.test", RuleAction::Block).unwrap();
        s.load_prefs(false).unwrap()
    });

    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!(
        (report.polled, report.enqueued, report.failed),
        (1, 2, 0),
        "{report:?}"
    );
    let queued = h.queued();
    let urls: Vec<_> = queued.iter().map(|q| q.0.as_str()).collect();
    assert_eq!(urls, [b.as_str(), c.as_str()]);
    assert!(queued.iter().all(|q| q.1 == 60 && q.2 == DocSource::Feed));
    assert!(report.bytes > 0);
    assert_eq!(h.ledger(), report.bytes);
    // New entries halve the interval; the row keeps its validators.
    let (interval, next, fails, _) = h.feed_row(&feed);
    assert_eq!(
        (interval, next, fails),
        (INITIAL_FEED_INTERVAL / 2, NOW + interval, 0)
    );
}

#[tokio::test]
async fn rss_title_hint_is_sanitized() {
    let server = MockServer::start().await;
    let c = u(&server, "/new");
    let title = format!("Hello\u{7}\u{202E} World{}", "x".repeat(300));
    serve(&server, "/feed", xml(rss(&[(c.as_str(), &title, NEW)]))).await;
    let h = Harness::new();
    h.add_feed(&u(&server, "/feed"), FeedKind::Rss);
    h.poll(Allowance::Unlimited).await;
    let db = rusqlite::Connection::open(h.dir.path().join("db.sqlite")).unwrap();
    let hint: String = db
        .query_row("SELECT title_hint FROM frontier", [], |r| r.get(0))
        .unwrap();
    assert!(hint.starts_with("Hello World"), "{hint}");
    assert_eq!(hint.chars().count(), 200);
}

#[tokio::test]
async fn rss_304_doubles_interval() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed"))
        .and(wiremock::matchers::header("if-none-match", "\"v1\""))
        .respond_with(ResponseTemplate::new(304).insert_header("etag", "\"v1\""))
        .mount(&server)
        .await;
    serve(
        &server,
        "/feed",
        xml(rss(&[])).insert_header("etag", "\"v1\""),
    )
    .await;
    let h = Harness::new();
    let feed = u(&server, "/feed");
    h.add_feed(&feed, FeedKind::Rss);

    let first = h.poll(Allowance::Unlimited).await;
    assert_eq!(
        (first.polled, first.not_modified, first.enqueued),
        (1, 0, 0)
    );
    let (interval, _, _, etag) = h.feed_row(&feed);
    assert_eq!(interval, INITIAL_FEED_INTERVAL * 2); // empty feed: no new entries
    assert_eq!(etag.as_deref(), Some("\"v1\""));

    h.clock.advance(interval);
    let second = h.poll(Allowance::Unlimited).await;
    assert_eq!(
        (second.polled, second.not_modified, second.enqueued),
        (1, 1, 0)
    );
    let (interval2, next, fails, etag) = h.feed_row(&feed);
    assert_eq!(interval2, interval * 2);
    assert_eq!(next, NOW + interval + interval2);
    assert_eq!((fails, etag.as_deref()), (0, Some("\"v1\"")));
}

#[tokio::test]
async fn sitemap_lastmod_newer_enqueues_only_changed() {
    let server = MockServer::start().await;
    let page = |p: &str| u(&server, p).to_string();
    let body = urlset(&[
        (&page("/unchanged"), Some("2023-11-13T22:13:20Z")),
        (&page("/changed"), Some("2023-11-15T22:13:20Z")),
        (&page("/new"), None),
        (&page("/no-lastmod-known"), None),
        ("https://elsewhere.test/x", None),
    ]);
    serve(&server, "/sitemap.xml", xml(body)).await;
    let h = Harness::new();
    h.approve("127.0.0.1", 100);
    let feed = u(&server, "/sitemap.xml");
    h.add_feed(&feed, FeedKind::Sitemap);
    h.doc(&page("/unchanged"), NOW - 10);
    h.doc(&page("/changed"), OLD_TS);
    h.doc(&page("/no-lastmod-known"), OLD_TS);

    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!(
        (report.enqueued, report.ignored_off_host, report.failed),
        (2, 1, 0),
        "{report:?}"
    );
    let queued = h.queued();
    let urls: Vec<_> = queued.iter().map(|q| q.0.clone()).collect();
    assert_eq!(urls, [page("/changed"), page("/new")]);
    assert!(
        queued
            .iter()
            .all(|q| q.1 == 50 && q.2 == DocSource::Sitemap)
    );
    assert_eq!(h.feed_row(&feed).0, SITEMAP_INTERVAL);
}

#[tokio::test]
async fn sitemap_unapproved_host_enqueues_nothing() {
    let server = MockServer::start().await;
    serve(
        &server,
        "/sitemap.xml",
        xml(urlset(&[(u(&server, "/a").as_str(), None)])),
    )
    .await;
    let h = Harness::new();
    h.add_feed(&u(&server, "/sitemap.xml"), FeedKind::Sitemap);
    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!((report.polled, report.enqueued, report.failed), (1, 0, 0));
    assert!(h.queued().is_empty());
}

#[tokio::test]
async fn sitemap_index_adds_children_same_host_only() {
    let server = MockServer::start().await;
    let sibling = MockServer::start().await; // same IP, other port: another host key
    let child = u(&server, "/child.xml");
    let index = format!(
        "<?xml version=\"1.0\"?><sitemapindex xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">\
         <sitemap><loc>{child}</loc></sitemap>\
         <sitemap><loc>{}</loc></sitemap>\
         <sitemap><loc>https://other.test/s.xml</loc></sitemap></sitemapindex>",
        u(&sibling, "/s.xml"),
    );
    serve(&server, "/index.xml", xml(index)).await;
    let h = Harness::new();
    h.approve("127.0.0.1", 100);
    let feed = u(&server, "/index.xml");
    h.add_feed(&feed, FeedKind::Sitemap);

    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!(
        (report.feeds_added, report.ignored_off_host, report.failed),
        (1, 2, 0),
        "{report:?}"
    );
    let due = h.store(|s| s.due_feeds(NOW, 10).unwrap());
    assert_eq!(due.len(), 1);
    assert_eq!(
        (due[0].url.clone(), due[0].kind),
        (child, FeedKind::Sitemap)
    );
}

#[tokio::test]
async fn sitemap_respects_domain_max_pages() {
    let server = MockServer::start().await;
    let loc = |n: u32| u(&server, &format!("/p{n}")).to_string();
    let locs: Vec<String> = (0..5).map(loc).collect();
    let entries: Vec<(&str, Option<&str>)> = locs.iter().map(|l| (l.as_str(), None)).collect();
    serve(&server, "/sitemap.xml", xml(urlset(&entries))).await;
    let h = Harness::new();
    h.approve("127.0.0.1", 3);
    h.doc(u(&server, "/stored").as_str(), NOW - 10); // counts toward the cap
    h.add_feed(&u(&server, "/sitemap.xml"), FeedKind::Sitemap);

    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!(report.enqueued, 2, "{report:?}");
    assert_eq!(h.queued().len(), 2);
}

#[tokio::test]
async fn feed_failure_backs_off() {
    let server = MockServer::start().await;
    serve(&server, "/feed", ResponseTemplate::new(500)).await;
    let h = Harness::new();
    let feed = u(&server, "/feed");
    h.add_feed(&feed, FeedKind::Rss);

    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!((report.polled, report.failed), (1, 1));
    let (interval, next, fails, _) = h.feed_row(&feed);
    assert_eq!(
        (interval, next, fails),
        (INITIAL_FEED_INTERVAL, NOW + url_failure_backoff(1), 1)
    );

    // Not due yet: nothing happens.
    assert_eq!(h.poll(Allowance::Unlimited).await, PollReport::default());
    h.clock.advance(url_failure_backoff(1));
    h.poll(Allowance::Unlimited).await;
    let (_, next, fails, _) = h.feed_row(&feed);
    assert_eq!(
        (next, fails),
        (NOW + url_failure_backoff(1) + url_failure_backoff(2), 2)
    );
}

#[tokio::test]
async fn unparseable_and_wrong_type_bodies_are_failures() {
    let server = MockServer::start().await;
    serve(&server, "/garbage", xml("this is not a feed")).await;
    serve(
        &server,
        "/html",
        ResponseTemplate::new(200).set_body_raw("<html></html>", "text/html"),
    )
    .await;
    serve(&server, "/gone", ResponseTemplate::new(404)).await;
    serve(&server, "/bad-sitemap", xml("<nope/>")).await;
    let h = Harness::new();
    for (p, kind) in [
        ("/garbage", FeedKind::Rss),
        ("/html", FeedKind::Rss),
        ("/gone", FeedKind::Rss),
        ("/bad-sitemap", FeedKind::Sitemap),
    ] {
        h.add_feed(&u(&server, p), kind);
    }
    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!((report.polled, report.failed, report.enqueued), (4, 4, 0));
    assert!(
        h.store(|s| s.due_feeds(NOW + DAY, 10).unwrap())
            .iter()
            .all(|f| f.fail_count == 1)
    );
}

#[tokio::test]
async fn rate_limited_feed_backs_off_the_host_too() {
    let server = MockServer::start().await;
    serve(
        &server,
        "/feed",
        ResponseTemplate::new(429).insert_header("retry-after", "7200"),
    )
    .await;
    let h = Harness::new();
    let feed = u(&server, "/feed");
    h.add_feed(&feed, FeedKind::Rss);
    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!(report.failed, 1);
    // The larger of the per-URL back-off (1 h) and Retry-After (2 h).
    assert_eq!(h.feed_row(&feed).1, NOW + 7200);
    let db = rusqlite::Connection::open(h.dir.path().join("db.sqlite")).unwrap();
    let (until, fails): (i64, i64) = db
        .query_row(
            "SELECT backoff_until, consecutive_failures FROM hosts WHERE host = ?1",
            [furrowly_core::urlnorm::host_key(&feed)],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((until, fails), (NOW + 7200, 1));
}

/// Serves `/robots.txt` as 404 and everything else as a body that stops after `sent` of the
/// 5000 bytes it promises.
fn truncating_server(sent: usize) -> Url {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let Ok(mut sock) = sock else { return };
            let mut buf = [0u8; 2048];
            let n = sock.read(&mut buf).unwrap_or(0);
            if String::from_utf8_lossy(&buf[..n]).contains("/robots.txt") {
                let _ = sock.write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\n\r\n");
            } else {
                let head = "HTTP/1.1 200 OK\r\ncontent-type: application/xml\r\ncontent-length: 5000\r\n\r\n";
                let _ = sock.write_all(head.as_bytes());
                let _ = sock.write_all(&vec![b' '; sent]);
            }
        }
    });
    Url::parse(&format!("http://{addr}/feed")).unwrap()
}

/// Serves `/robots.txt` (404 when `robots` is 0) and every other path as close-delimited bodies of
/// `robots` and `feed` bytes, with no Content-Length. Counts the non-robots requests.
fn streaming_server(robots: usize, feed: usize) -> (Url, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&hits);
    std::thread::spawn(move || {
        for sock in listener.incoming() {
            let Ok(mut sock) = sock else { return };
            let mut buf = [0u8; 2048];
            let n = sock.read(&mut buf).unwrap_or(0);
            let is_robots = String::from_utf8_lossy(&buf[..n]).contains("/robots.txt");
            let (total, byte) = if is_robots {
                (robots, b'#')
            } else {
                counter.fetch_add(1, Ordering::SeqCst);
                (feed, b' ')
            };
            let head = if total == 0 {
                "HTTP/1.1 404 Not Found\r\nconnection: close\r\n\r\n"
            } else {
                if is_robots {
                    "HTTP/1.1 200 OK\r\ncontent-type: text/plain\r\nconnection: close\r\n\r\n"
                } else {
                    "HTTP/1.1 200 OK\r\ncontent-type: application/xml\r\nconnection: close\r\n\r\n"
                }
            };
            let _ = sock.write_all(head.as_bytes());
            let chunk = vec![byte; 64 * 1024];
            let mut left = total;
            while left > 0 {
                let part = left.min(chunk.len());
                if sock.write_all(&chunk[..part]).is_err() {
                    break;
                }
                left -= part;
            }
        }
    });
    (Url::parse(&format!("http://{addr}/")).unwrap(), hits)
}

#[tokio::test]
async fn interrupted_body_is_charged_and_counts_as_failure() {
    let feed = truncating_server(300);
    let h = Harness::new();
    h.add_feed(&feed, FeedKind::Rss);
    let report = h.poll(Allowance::Daily(10 * MIN_ALLOWANCE)).await;
    assert_eq!(
        (report.polled, report.failed, report.deferred),
        (1, 1, 0),
        "{report:?}"
    );
    assert_eq!(report.bytes, 300);
    assert_eq!(h.ledger(), 300);
}

#[tokio::test]
async fn too_large_feed_is_charged_and_counts_as_failure() {
    // No Content-Length, so the read runs to the 50 MiB sitemap-decompression ceiling.
    let (server, _) = streaming_server(0, 51 * 1024 * 1024);
    let h = Harness::new();
    let feed = server.join("/feed").unwrap();
    h.add_feed(&feed, FeedKind::Rss);
    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!((report.polled, report.failed), (1, 1), "{report:?}");
    assert!(report.bytes > FEED_MAX_BYTES as u64 && h.ledger() == report.bytes);
    assert_eq!(h.feed_row(&feed).2, 1);
}

#[tokio::test]
async fn declared_oversize_feed_is_a_failure() {
    let server = MockServer::start().await;
    serve(&server, "/feed", xml(vec![b' '; FEED_MAX_BYTES + 1024])).await;
    let h = Harness::new();
    let feed = u(&server, "/feed");
    h.add_feed(&feed, FeedKind::Rss);
    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!((report.polled, report.failed), (1, 1), "{report:?}");
    assert_eq!(h.ledger(), report.bytes);
}

#[tokio::test]
async fn exhausted_allowance_defers_without_a_request_or_failure() {
    let server = MockServer::start().await;
    let hits = Mock::given(method("GET"))
        .respond_with(xml(rss(&[])))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    let h = Harness::new();
    let feed = u(&server, "/feed");
    h.add_feed(&feed, FeedKind::Rss);
    let cap = 1_000_000;
    h.store(|s| {
        s.add_bandwidth(&utc_day(NOW), cap - (MIN_ALLOWANCE - 1))
            .unwrap()
    });

    let report = h.poll(Allowance::Daily(cap)).await;
    assert_eq!(
        (report.deferred, report.polled, report.failed, report.bytes),
        (1, 0, 0, 0)
    );
    let (_, next, fails, _) = h.feed_row(&feed);
    assert_eq!((next, fails), ((NOW / DAY + 1) * DAY, 0));
    drop(hits); // verifies zero requests, robots.txt included
}

#[tokio::test]
async fn allowance_cuts_a_big_feed_short_and_never_overspends() {
    let (server, _) = streaming_server(0, 200_000);
    let h = Harness::new();
    let feed = server.join("/feed").unwrap();
    h.add_feed(&feed, FeedKind::Rss);
    let cap = MIN_ALLOWANCE + 1_000;
    let report = h.poll(Allowance::Daily(cap)).await;
    assert_eq!((report.deferred, report.failed), (1, 0), "{report:?}");
    // `fetch_with` stops at the first chunk past the cap, so it may overshoot by one chunk.
    assert!(
        report.bytes > 0 && report.bytes < 2 * cap,
        "{}",
        report.bytes
    );
    assert_eq!(h.ledger(), report.bytes);
    assert_eq!(h.feed_row(&feed).2, 0); // not a failure
}

#[tokio::test]
async fn robots_fetch_is_gated_by_the_allowance() {
    let (server, feed_hits) = streaming_server(200_000, 100);
    let h = Harness::new();
    let feed = server.join("/feed").unwrap();
    h.add_feed(&feed, FeedKind::Rss);
    let cap = MIN_ALLOWANCE + 500;
    let report = h.poll(Allowance::Daily(cap)).await;
    assert_eq!(
        (report.deferred, report.polled, report.failed),
        (1, 0, 0),
        "{report:?}"
    );
    assert!(
        report.bytes > 0 && report.bytes < 2 * cap,
        "{}",
        report.bytes
    );
    assert_eq!(h.ledger(), report.bytes);
    assert_eq!(feed_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn unlimited_allowance_still_counts_bytes() {
    let server = MockServer::start().await;
    let body = rss(&[]);
    serve(&server, "/feed", xml(body.clone())).await;
    let h = Harness::new();
    h.add_feed(&u(&server, "/feed"), FeedKind::Rss);
    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!(report.bytes, body.len() as u64);
    assert_eq!(h.ledger(), body.len() as u64);
}

#[tokio::test]
async fn robots_disallowed_feed_is_skipped() {
    let server = MockServer::start().await;
    serve(
        &server,
        "/robots.txt",
        ResponseTemplate::new(200).set_body_raw("User-agent: *\nDisallow: /feed\n", "text/plain"),
    )
    .await;
    let feed_hits = Mock::given(method("GET"))
        .and(path("/feed"))
        .respond_with(xml(rss(&[])))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    let h = Harness::new();
    let feed = u(&server, "/feed");
    h.add_feed(&feed, FeedKind::Rss);
    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!(
        (
            report.robots_blocked,
            report.polled,
            report.failed,
            report.deferred
        ),
        (1, 0, 0, 0)
    );
    let (_, next, fails, _) = h.feed_row(&feed);
    assert_eq!((next, fails), (NOW + INITIAL_FEED_INTERVAL, 0));
    drop(feed_hits);
}

#[tokio::test]
async fn robots_crawl_delay_and_sitemaps_are_applied() {
    let server = MockServer::start().await;
    let other = MockServer::start().await;
    let robots = format!(
        "User-agent: *\nCrawl-delay: 3\nSitemap: {}\nSitemap: {}\n",
        u(&server, "/robots-sitemap.xml"),
        u(&other, "/foreign.xml"),
    );
    serve(
        &server,
        "/robots.txt",
        ResponseTemplate::new(200).set_body_raw(robots, "text/plain"),
    )
    .await;
    serve(&server, "/feed", xml(rss(&[]))).await;
    let h = Harness::new();
    h.approve("127.0.0.1", 10);
    let feed = u(&server, "/feed");
    h.add_feed(&feed, FeedKind::Rss);

    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!((report.failed, report.feeds_added), (0, 1), "{report:?}");
    assert_eq!(h.feed_count(), 2);
    let db = rusqlite::Connection::open(h.dir.path().join("db.sqlite")).unwrap();
    let delay: i64 = db
        .query_row(
            "SELECT delay_ms FROM hosts WHERE host = ?1",
            [furrowly_core::urlnorm::host_key(&feed)],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(delay, 3000);

    // Unapproved hosts do not get their robots sitemaps registered.
    let bare = Harness::new();
    bare.add_feed(&feed, FeedKind::Rss);
    assert_eq!(bare.poll(Allowance::Unlimited).await.feeds_added, 0);
}

#[tokio::test]
async fn feed_store_round_trip_and_limits() {
    let h = Harness::new();
    let a = Url::parse("https://a.test/feed").unwrap();
    let b = Url::parse("https://b.test/sitemap.xml").unwrap();
    assert!(h.store(|s| s.add_feed(&a, FeedKind::Rss, NOW).unwrap()));
    assert!(!h.store(|s| s.add_feed(&a, FeedKind::Rss, NOW + 5).unwrap()));
    assert!(h.store(|s| s.add_feed(&b, FeedKind::Sitemap, NOW + 10).unwrap()));
    assert_eq!(h.store(|s| s.due_feeds(NOW, 10).unwrap()).len(), 1);
    let due = h.store(|s| s.due_feeds(NOW + 10, 10).unwrap());
    assert_eq!(
        due.iter().map(|f| f.kind).collect::<Vec<_>>(),
        [FeedKind::Rss, FeedKind::Sitemap]
    );
    assert_eq!(due[0].interval_secs, INITIAL_FEED_INTERVAL);
    assert_eq!(due[1].interval_secs, SITEMAP_INTERVAL);
    assert_eq!(h.store(|s| s.due_feeds(NOW + 10, 1).unwrap()).len(), 1);
    assert!(h.store(|s| s.remove_feed(&a).unwrap()));
    assert!(!h.store(|s| s.remove_feed(&a).unwrap()));
}

#[tokio::test]
async fn poisoned_store_is_an_engine_error() {
    let h = Harness::new();
    h.add_feed(&Url::parse("https://a.test/feed").unwrap(), FeedKind::Rss);
    let store = Arc::clone(&h.store);
    let _ = std::thread::spawn(move || {
        let _guard = store.lock().unwrap();
        panic!("poison");
    })
    .join();
    let err = h.try_poll(Allowance::Unlimited).await.unwrap_err();
    assert!(matches!(err, EngineError::Poisoned), "{err:?}");
}

// ---- fix round 1 ----

fn db(h: &Harness) -> rusqlite::Connection {
    rusqlite::Connection::open(h.dir.path().join("db.sqlite")).unwrap()
}

fn host_row(h: &Harness, feed: &Url) -> (i64, i64, i64) {
    db(h)
        .query_row(
            "SELECT delay_ms, backoff_until, next_allowed_ms FROM hosts WHERE host = ?1",
            [furrowly_core::urlnorm::host_key(feed)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
}

#[tokio::test]
async fn sitemap_304_keeps_the_sitemap_interval() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/sitemap.xml"))
        .and(wiremock::matchers::header("if-none-match", "\"s1\""))
        .respond_with(ResponseTemplate::new(304).insert_header("etag", "\"s1\""))
        .mount(&server)
        .await;
    serve(
        &server,
        "/sitemap.xml",
        xml(urlset(&[])).insert_header("etag", "\"s1\""),
    )
    .await;
    let h = Harness::new();
    let feed = u(&server, "/sitemap.xml");
    h.add_feed(&feed, FeedKind::Sitemap);
    h.poll(Allowance::Unlimited).await;
    h.clock.advance(SITEMAP_INTERVAL);
    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!(report.not_modified, 1);
    let (interval, next, ..) = h.feed_row(&feed);
    assert_eq!(
        (interval, next),
        (SITEMAP_INTERVAL, NOW + 2 * SITEMAP_INTERVAL)
    );
}

fn index_of(children: &[&str]) -> String {
    let children: String = children
        .iter()
        .map(|c| format!("<sitemap><loc>{c}</loc></sitemap>"))
        .collect();
    format!(
        "<?xml version=\"1.0\"?><sitemapindex xmlns=\"http://www.sitemaps.org/schemas/sitemap/0.9\">{children}</sitemapindex>"
    )
}

#[tokio::test]
async fn children_of_a_child_index_are_not_registered() {
    let server = MockServer::start().await;
    serve(
        &server,
        "/top.xml",
        xml(index_of(&[u(&server, "/mid.xml").as_str()])),
    )
    .await;
    serve(
        &server,
        "/mid.xml",
        xml(index_of(&[u(&server, "/leaf.xml").as_str()])),
    )
    .await;
    let h = Harness::new();
    h.add_feed(&u(&server, "/top.xml"), FeedKind::Sitemap);
    let first = h.poll(Allowance::Unlimited).await;
    assert_eq!(first.feeds_added, 1);
    let second = h.poll(Allowance::Unlimited).await; // top again is not due; mid is
    assert_eq!(
        (second.feeds_added, second.nested_index_ignored),
        (0, 1),
        "{second:?}"
    );
    assert_eq!(h.feed_count(), 2);
}

#[test]
fn feed_registration_is_capped_per_host_and_in_total() {
    let dir = TempDir::new().unwrap();
    let mut store = Store::open(&dir.path().join("db.sqlite")).unwrap();
    let urls: Vec<Url> = (0..1_005)
        .map(|n| Url::parse(&format!("https://one.test/s{n}.xml")).unwrap())
        .collect();
    let first = store.register_sitemaps(&urls, false, NOW).unwrap();
    assert_eq!(
        (first.added, first.host_full, first.total_full),
        (1_000, 5, 0)
    );
    let again = store.register_sitemaps(&urls[..10], false, NOW).unwrap();
    assert_eq!((again.added, again.host_full), (0, 0)); // already known: not a skip
    // 9 more hosts of 1,000 reach 10,000 in total; further hosts are refused.
    for host in 0..9 {
        let urls: Vec<Url> = (0..1_000)
            .map(|n| Url::parse(&format!("https://h{host}.test/s{n}.xml")).unwrap())
            .collect();
        assert_eq!(
            store.register_sitemaps(&urls, false, NOW).unwrap().added,
            1_000
        );
    }
    let extra = [Url::parse("https://late.test/s.xml").unwrap()];
    let last = store.register_sitemaps(&extra, true, NOW).unwrap();
    assert_eq!((last.added, last.total_full), (0, 1));
}

#[tokio::test]
async fn unsuitable_robots_sitemaps_are_not_registered() {
    let server = MockServer::start().await;
    let robots = format!(
        "User-agent: *\nSitemap: {}\nSitemap: {}\n",
        u(&server, "/good.xml"),
        u(&server, "/archive.zip"),
    );
    serve(
        &server,
        "/robots.txt",
        ResponseTemplate::new(200).set_body_raw(robots, "text/plain"),
    )
    .await;
    serve(&server, "/feed", xml(rss(&[]))).await;
    let h = Harness::new();
    h.approve("127.0.0.1", 10);
    h.add_feed(&u(&server, "/feed"), FeedKind::Rss);
    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!(report.feeds_added, 1);
    assert_eq!(h.feed_count(), 2);
}

#[tokio::test]
async fn blocked_or_uncrawlable_feed_url_is_not_fetched() {
    let server = MockServer::start().await;
    let hits = Mock::given(method("GET"))
        .respond_with(xml(rss(&[])))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    let mut h = Harness::new();
    let feed = u(&server, "/feed");
    h.add_feed(&feed, FeedKind::Rss);
    h.add_feed(&Url::parse("https://intranet/feed").unwrap(), FeedKind::Rss);
    h.prefs = h.store(|s| {
        s.set_rule("127.0.0.1", RuleAction::Block).unwrap();
        s.load_prefs(false).unwrap()
    });
    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!((report.polled, report.failed), (0, 2), "{report:?}");
    assert_eq!(h.feed_row(&feed).2, 1);
    drop(hits);
}

async fn delay_after(body: &'static str, prior_ms: Option<u64>) -> i64 {
    let server = MockServer::start().await;
    serve(
        &server,
        "/robots.txt",
        ResponseTemplate::new(200).set_body_raw(body, "text/plain"),
    )
    .await;
    serve(&server, "/feed", xml(rss(&[]))).await;
    let mut h = Harness::new();
    h.host_delay_ms = 2_000;
    let feed = u(&server, "/feed");
    h.add_feed(&feed, FeedKind::Rss);
    if let Some(ms) = prior_ms {
        let host = furrowly_core::urlnorm::host_key(&feed);
        h.store(|s| s.set_host_delay(&host, ms).unwrap());
    }
    h.poll(Allowance::Unlimited).await;
    host_row(&h, &feed).0
}

#[tokio::test]
async fn crawl_delay_is_capped_never_lowers_config_and_resets() {
    assert_eq!(
        delay_after("User-agent: *\nCrawl-delay: 1e18\n", None).await,
        600_000
    );
    assert_eq!(
        delay_after("User-agent: *\nCrawl-delay: 0\n", None).await,
        2_000
    );
    assert_eq!(
        delay_after("User-agent: *\nCrawl-delay: -5\n", None).await,
        2_000
    );
    assert_eq!(
        delay_after("User-agent: *\nCrawl-delay: 30\n", None).await,
        30_000
    );
    // A delay robots.txt no longer asks for falls back to the configured one.
    assert_eq!(
        delay_after("User-agent: *\nAllow: /\n", Some(30_000)).await,
        2_000
    );
}

#[test]
fn host_done_saturates_next_allowed() {
    let dir = TempDir::new().unwrap();
    let mut store = Store::open(&dir.path().join("db.sqlite")).unwrap();
    store.set_host_delay("h.test", i64::MAX as u64).unwrap();
    store.host_done("h.test", 5_000, true, None).unwrap();
    let conn = rusqlite::Connection::open(dir.path().join("db.sqlite")).unwrap();
    let (kind, next): (String, i64) = conn
        .query_row(
            "SELECT typeof(next_allowed_ms), next_allowed_ms FROM hosts",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((kind.as_str(), next), ("integer", i64::MAX));
}

#[tokio::test]
async fn oversize_chunked_feed_under_a_daily_allowance_is_a_failure_not_a_deferral() {
    let (server, _) = streaming_server(0, 11 * 1024 * 1024);
    let h = Harness::new();
    let feed = server.join("/feed").unwrap();
    h.add_feed(&feed, FeedKind::Rss);
    let report = h.poll(Allowance::Daily(1 << 40)).await;
    assert_eq!((report.failed, report.deferred), (1, 0), "{report:?}");
    assert_eq!(h.ledger(), report.bytes);
    assert_eq!(h.feed_row(&feed).2, 1);
}

#[tokio::test]
async fn host_backoff_defers_the_feed_without_a_request() {
    let server = MockServer::start().await;
    let hits = Mock::given(method("GET"))
        .respond_with(xml(rss(&[])))
        .expect(0)
        .mount_as_scoped(&server)
        .await;
    let h = Harness::new();
    let feed = u(&server, "/feed");
    h.add_feed(&feed, FeedKind::Rss);
    let host = furrowly_core::urlnorm::host_key(&feed);
    h.store(|s| {
        s.host_done(&host, NOW * 1000, false, Some(NOW + 3_600))
            .unwrap()
    });
    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!((report.deferred, report.polled, report.failed), (1, 0, 0));
    assert_eq!(h.feed_row(&feed).1, NOW + 3_600);
    drop(hits);
}

#[tokio::test]
async fn far_politeness_wait_defers_and_a_short_one_sleeps() {
    let server = MockServer::start().await;
    serve(&server, "/feed", xml(rss(&[]))).await;
    let h = Harness::new();
    let feed = u(&server, "/feed");
    h.add_feed(&feed, FeedKind::Rss);
    let host = furrowly_core::urlnorm::host_key(&feed);
    h.store(|s| s.set_host_delay(&host, 0).unwrap());
    db(&h)
        .execute(
            "UPDATE hosts SET next_allowed_ms = ?1 WHERE host = ?2",
            rusqlite::params![NOW * 1000 + 60_000, host],
        )
        .unwrap();
    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!((report.deferred, report.polled), (1, 0));
    assert_eq!(h.feed_row(&feed).1, NOW + 60);

    // A 3 s wait is slept out on the injected clock, and the poll goes ahead.
    db(&h)
        .execute(
            "UPDATE hosts SET next_allowed_ms = ?1 WHERE host = ?2",
            rusqlite::params![NOW * 1000 + 3_000, host],
        )
        .unwrap();
    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!((report.deferred, report.polled), (0, 0)); // feed row not due until NOW + 60
    h.clock.set(NOW + 60);
    db(&h)
        .execute(
            "UPDATE hosts SET next_allowed_ms = ?1 WHERE host = ?2",
            rusqlite::params![(NOW + 60) * 1000 + 3_000, host],
        )
        .unwrap();
    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!(report.polled, 1);
    assert!(h.clock.now() >= NOW + 63);
}

#[tokio::test]
async fn a_poll_does_not_clear_a_host_backoff_it_did_not_set() {
    let server = MockServer::start().await;
    serve(&server, "/feed", xml(rss(&[]))).await;
    let h = Harness::new();
    let feed = u(&server, "/feed");
    h.add_feed(&feed, FeedKind::Rss);
    let host = furrowly_core::urlnorm::host_key(&feed);
    h.store(|s| s.host_done(&host, 0, false, Some(NOW - 5)).unwrap());
    h.poll(Allowance::Unlimited).await;
    assert_eq!(host_row(&h, &feed).1, NOW - 5);
}

#[tokio::test]
async fn future_dated_entries_are_ignored_and_failed_docs_keep_their_schedule() {
    let server = MockServer::start().await;
    let (future, failing, dead, fine) = (
        u(&server, "/future"),
        u(&server, "/failing"),
        u(&server, "/dead"),
        u(&server, "/fine"),
    );
    serve(
        &server,
        "/feed",
        xml(rss(&[
            (future.as_str(), "f", "Fri, 01 Jan 2100 00:00:00 GMT"),
            (failing.as_str(), "x", NEW),
            (dead.as_str(), "d", NEW),
            (fine.as_str(), "ok", NEW),
        ])),
    )
    .await;
    let h = Harness::new();
    h.add_feed(&u(&server, "/feed"), FeedKind::Rss);
    for url in [&future, &failing, &dead, &fine] {
        h.doc(url.as_str(), OLD_TS);
    }
    db(&h)
        .execute(
            "UPDATE documents SET fail_count = 2 WHERE url = ?1",
            [failing.as_str()],
        )
        .unwrap();
    db(&h)
        .execute(
            "UPDATE documents SET crawl_status = 'dead' WHERE url = ?1",
            [dead.as_str()],
        )
        .unwrap();
    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!(report.enqueued, 1, "{report:?}");
    let urls: Vec<_> = h.queued().into_iter().map(|q| q.0).collect();
    assert_eq!(urls, [fine.to_string()]);
    let refresh_at = |url: &Url| -> i64 {
        db(&h)
            .query_row(
                "SELECT next_refresh_at FROM documents WHERE url = ?1",
                [url.as_str()],
                |r| r.get(0),
            )
            .unwrap()
    };
    assert_eq!(refresh_at(&failing), OLD_TS + 7 * DAY);
    assert_eq!(refresh_at(&dead), OLD_TS + 7 * DAY);
    assert_eq!(refresh_at(&future), OLD_TS + 7 * DAY);
}

#[tokio::test]
async fn same_site_uses_the_registered_feed_url_not_the_redirect_target() {
    let origin = MockServer::start().await;
    let mirror = MockServer::start().await;
    let page = u(&origin, "/page").to_string();
    serve(&mirror, "/real.xml", xml(urlset(&[(&page, None)]))).await;
    serve(
        &origin,
        "/sitemap.xml",
        ResponseTemplate::new(302).insert_header("location", u(&mirror, "/real.xml").as_str()),
    )
    .await;
    let h = Harness::new();
    h.approve("127.0.0.1", 10);
    h.add_feed(&u(&origin, "/sitemap.xml"), FeedKind::Sitemap);
    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!(
        (report.enqueued, report.ignored_off_host),
        (1, 0),
        "{report:?}"
    );
}

#[tokio::test]
async fn unreachable_robots_retries_the_feed_within_an_hour() {
    let server = MockServer::start().await;
    serve(&server, "/robots.txt", ResponseTemplate::new(500)).await;
    let h = Harness::new();
    let feed = u(&server, "/feed");
    h.add_feed(&feed, FeedKind::Rss);
    let report = h.poll(Allowance::Unlimited).await;
    assert_eq!((report.robots_blocked, report.failed), (1, 0));
    assert_eq!(h.feed_row(&feed).1, NOW + 3_600);
}
