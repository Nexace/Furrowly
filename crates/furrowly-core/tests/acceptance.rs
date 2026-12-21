//! Phase 2 acceptance tests: first-run import, offline search, a simulated week of refreshing
//! within budget, and tokens staying out of the index. Wiremock sites on 127.0.0.1 (each server
//! is its own host), in-process workers and a `ManualClock`.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use furrowly_core::budget::utc_day;
use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::crawler::{CrawlReport, RunMode};
use furrowly_core::engine::{Engine, EngineOptions, Mode, OFFLINE_NOTICE, SearchRequest};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::imports::chromium::read_chromium_bookmarks;
use furrowly_core::imports::netscape::parse_netscape_html;
use furrowly_core::imports::{ImportItem, ImportKind};
use furrowly_core::merge::Origin;
use furrowly_core::schedule::{Clock, DAY, ManualClock};
use furrowly_core::snapshots::list_snapshots;
use furrowly_core::store::Store;
use furrowly_core::urlnorm::Url;
use furrowly_core::worker::Isolation;
use tempfile::TempDir;
use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

/// A letters-only word unique to `i` (tokenizers keep it whole).
fn word(prefix: &str, i: usize) -> String {
    let (a, b) = (i / 26, i % 26);
    let letter = |n: usize| char::from(b'a' + u8::try_from(n % 26).unwrap());
    format!("{prefix}{}{}", letter(a), letter(b))
}

fn page(title: &str, unique: &str, filler: usize) -> String {
    let padding = " The quick survey continues with plain words about weather, gardens and rivers."
        .repeat(filler);
    format!(
        "<html><head><title>{title}</title></head><body><article><h1>{title}</h1>\
         <p>All about {unique}. This paragraph explains the topic in enough words for extraction \
         to keep it as the main content of the page, with a second sentence for good \
         measure.{padding}</p></article></body></html>"
    )
}

struct Env {
    engine: Engine,
    dir: TempDir,
    clock: Arc<ManualClock>,
}

impl Env {
    async fn new(start: i64, provider_base: &str, tweak: impl FnOnce(&mut Config)) -> Env {
        let dir = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: dir.path().to_path_buf(),
            providers: vec![ProviderConfig::Searxng {
                base_url: provider_base.to_owned(),
            }],
            ..Config::default()
        };
        config.crawl.per_host_delay_ms = 10;
        tweak(&mut config);
        let clock = Arc::new(ManualClock::new(start));
        let engine = Engine::open_with_options(
            config,
            EngineOptions {
                limits: FetchLimits {
                    allow_private: true,
                    timeout: Duration::from_secs(5),
                    ..FetchLimits::default()
                },
                isolation: Isolation::InProcess,
                clock: clock.clone(),
                ..EngineOptions::default()
            },
        )
        .await
        .unwrap();
        Env { engine, dir, clock }
    }

    fn db_path(&self) -> std::path::PathBuf {
        self.dir.path().join("furrowly.db")
    }

    fn sql<T: rusqlite::types::FromSql>(&self, sql: &str) -> T {
        rusqlite::Connection::open(self.db_path())
            .unwrap()
            .query_row(sql, [], |r| r.get(0))
            .unwrap()
    }

    async fn foreground(&self) -> CrawlReport {
        self.engine
            .crawl(RunMode::Foreground {
                wait_for_due: false,
                max_pages: None,
            })
            .await
            .unwrap()
    }
}

fn bookmark(url: &str) -> ImportItem {
    ImportItem {
        url: url.to_owned(),
        title: None,
        tags: Vec::new(),
        added_at: None,
        kind: ImportKind::Bookmark,
    }
}

/// Five hosts with ten pages each: page `n` is `/p{n}` and mentions its own unique word.
async fn five_hosts_of_ten(label: &str) -> (Vec<MockServer>, Vec<(String, String)>) {
    let mut servers = Vec::new();
    let mut pages = Vec::new();
    for host in 0..5 {
        let server = MockServer::start().await;
        for n in 0..10 {
            let unique = word(label, host * 10 + n);
            Mock::given(method("GET"))
                .and(path(format!("/p{n}")))
                .respond_with(ResponseTemplate::new(200).set_body_raw(
                    page(&format!("Page {unique}"), &unique, 1).into_bytes(),
                    "text/html; charset=utf-8",
                ))
                .mount(&server)
                .await;
            pages.push((format!("{}/p{n}", server.uri()), unique));
        }
        servers.push(server);
    }
    (servers, pages)
}

#[tokio::test]
async fn first_run_import_produces_searchable_index() {
    let (_servers, pages) = five_hosts_of_ten("kzf").await;
    let env = Env::new(1_700_000_000, "http://127.0.0.1:1", |_| {}).await;

    // 25 links in a Netscape export, 25 in a Chromium Bookmarks file.
    let netscape: String = pages[..25]
        .iter()
        .map(|(url, _)| format!("<DT><A HREF=\"{url}\">link</A>"))
        .collect();
    let mut items = parse_netscape_html(&format!(
        "<!DOCTYPE NETSCAPE-Bookmark-file-1><DL><p>{netscape}</DL>"
    ));
    let children: Vec<_> = pages[25..]
        .iter()
        .map(|(url, _)| serde_json::json!({"type": "url", "name": "link", "url": url}))
        .collect();
    let chromium = env.dir.path().join("Bookmarks");
    std::fs::write(
        &chromium,
        serde_json::json!({"roots": {"bookmark_bar": {
            "type": "folder", "name": "Bar", "children": children}}})
        .to_string(),
    )
    .unwrap();
    items.extend(read_chromium_bookmarks(&chromium).unwrap());
    assert_eq!(items.len(), 50);

    let imported = env.engine.import(items).await.unwrap();
    assert_eq!((imported.seen, imported.enqueued), (50, 50), "{imported:?}");
    let report = env.foreground().await;
    assert_eq!(report.failed, 0, "{report:?}");

    let mut found = 0;
    for (_, unique) in &pages {
        let hits = env
            .engine
            .search(SearchRequest::new(unique, Mode::Local, 5))
            .await
            .unwrap();
        if hits.results.iter().any(|r| r.origin == Origin::Local) {
            found += 1;
        }
    }
    assert!(found >= 48, "{found} of 50 unique words found; {report:?}");
}

#[tokio::test]
async fn offline_search_works() {
    let site = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/okapi"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            page("Okapi field guide", "the okapi lives in forests", 1).into_bytes(),
            "text/html; charset=utf-8",
        ))
        .mount(&site)
        .await;
    // The provider base is a listener that has accepted nothing yet.
    let provider = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    provider.set_nonblocking(true).unwrap();
    let base = format!("http://127.0.0.1:{}", provider.local_addr().unwrap().port());
    let env = Env::new(1_700_000_000, &base, |_| {}).await;
    env.engine
        .index_url(&format!("{}/okapi", site.uri()))
        .await
        .unwrap();

    let local = env
        .engine
        .search(SearchRequest::new("okapi", Mode::Local, 10))
        .await
        .unwrap();
    assert!(!local.offline);
    assert_eq!(local.results.len(), 1);
    assert!(
        provider.accept().is_err(),
        "a local search must not contact the provider"
    );

    drop(provider);
    let hybrid = env
        .engine
        .search(SearchRequest::new("okapi", Mode::Hybrid, 10))
        .await
        .unwrap();
    assert!(hybrid.offline, "{:?}", hybrid.notices);
    assert!(hybrid.notices.iter().any(|n| n == OFFLINE_NOTICE));
    assert_eq!(hybrid.results.len(), 1);
    assert_eq!(hybrid.results[0].origin, Origin::Local);
    assert_eq!(hybrid.results[0].fetched_at, Some(1_700_000_000));
    assert!(hybrid.coverage.local_matches > 0);
}

// ---- the simulated week ----------------------------------------------------------------

const PAGES: usize = 200;
const HOSTS: usize = 4;
const DAILY_CAP: u64 = 2_000_000;
const STORAGE_BUDGET: u64 = 3_000_000;

/// How many times page `i` has changed by `day`: it changes on day `d` when `d % 5 == i % 5`,
/// so every day exactly one fifth of the pages change.
fn version(i: usize, day: usize) -> usize {
    (1..=day).filter(|d| d % 5 == i % 5).count()
}

/// Serves `/p{i}` with an ETag and Last-Modified for its current version, and honours
/// `If-None-Match` and `If-Modified-Since` with 304.
struct Versioned {
    day: Arc<AtomicUsize>,
    full: Arc<AtomicU64>,
    not_modified: Arc<AtomicU64>,
}

impl Respond for Versioned {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        let i: usize = request.url.path().trim_start_matches("/p").parse().unwrap();
        let v = version(i, self.day.load(Ordering::SeqCst));
        let etag = format!("\"p{i}-v{v}\"");
        let modified = format!("Mon, 01 Jan 2024 {:02}:00:00 GMT", v.min(23));
        let header = |name: &str| {
            request
                .headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(str::to_owned)
        };
        let fresh = match (header("if-none-match"), header("if-modified-since")) {
            (Some(tag), _) => tag == etag,
            (None, Some(since)) => since == modified,
            (None, None) => false,
        };
        if fresh {
            self.not_modified.fetch_add(1, Ordering::SeqCst);
            return ResponseTemplate::new(304)
                .insert_header("etag", etag.as_str())
                .insert_header("last-modified", modified.as_str());
        }
        self.full.fetch_add(1, Ordering::SeqCst);
        let unique = word("kzw", i);
        let body = page(
            &format!("Page {unique}"),
            &format!("{unique} version {}", word("kzv", v)),
            40,
        );
        ResponseTemplate::new(200)
            .set_body_raw(body.into_bytes(), "text/html; charset=utf-8")
            .insert_header("etag", etag.as_str())
            .insert_header("last-modified", modified.as_str())
    }
}

#[tokio::test]
async fn refresh_stays_within_budgets_over_simulated_week() {
    let day = Arc::new(AtomicUsize::new(0));
    let (full, not_modified) = (Arc::new(AtomicU64::new(0)), Arc::new(AtomicU64::new(0)));
    let mut servers = Vec::new();
    for _ in 0..HOSTS {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path_regex(r"^/p\d+$"))
            .respond_with(Versioned {
                day: day.clone(),
                full: full.clone(),
                not_modified: not_modified.clone(),
            })
            .mount(&server)
            .await;
        servers.push(server);
    }

    // Start at noon UTC today: `last_accessed` is stamped from the wall clock inside the store
    // (preflight B), so the simulated week begins at the real date, and noon keeps each
    // simulated day inside one UTC day.
    let real = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap();
    let start = real - real % DAY + DAY / 2;
    let env = Env::new(start, "http://127.0.0.1:1", |config| {
        config.resources.daily_bandwidth_bytes = DAILY_CAP;
        config.resources.bandwidth_bytes_per_sec = 1_000_000_000;
        config.storage_budget_bytes = STORAGE_BUDGET;
    })
    .await;

    let items: Vec<ImportItem> = (0..PAGES)
        .map(|i| bookmark(&format!("{}/p{i}", servers[i % HOSTS].uri())))
        .collect();
    assert_eq!(env.engine.import(items).await.unwrap().enqueued, 200);
    let first = env.foreground().await;
    assert_eq!(first.indexed as usize, PAGES, "{first:?}");
    assert_eq!(full.load(Ordering::SeqCst) as usize, PAGES);

    // Make every page due again each day, so refreshes (not just the first fetch) are tested.
    let store = Store::open(&env.db_path()).unwrap();
    rusqlite::Connection::open(env.db_path())
        .unwrap()
        .execute(
            "UPDATE documents SET refresh_interval_secs = ?1, next_refresh_at = fetched_at + ?1",
            [DAY],
        )
        .unwrap();
    assert!(store.bandwidth_used(&utc_day(env.clock.now())).unwrap() <= DAILY_CAP);

    let (mut changed, mut unchanged) = (0, 0);
    for d in 1..=7 {
        day.store(d, Ordering::SeqCst);
        env.clock.advance(DAY);
        let today = utc_day(env.clock.now());
        let report = env
            .engine
            .crawl(RunMode::Background {
                max_runtime: Duration::from_secs(20 * 60),
            })
            .await
            .unwrap();
        assert_eq!(utc_day(env.clock.now()), today, "day {d} crossed midnight");
        assert_eq!(report.failed, 0, "day {d}: {report:?}");

        let used = store.bandwidth_used(&today).unwrap();
        assert!(used <= DAILY_CAP, "day {d} used {used} bytes");
        if report.changed > 0 {
            assert!(used > 0, "day {d} downloaded bodies but charged nothing");
        }
        let status = env.engine.status().await.unwrap();
        let only_pinned = env.sql::<i64>("SELECT count(*) FROM documents WHERE pinned = 0") == 0;
        let over = report.eviction.as_ref().is_some_and(|e| e.over_budget);
        assert!(
            status.db_bytes <= STORAGE_BUDGET || (over && only_pinned),
            "day {d}: {} bytes, {report:?}",
            status.db_bytes
        );
        eprintln!(
            "day {d}: fetched {} changed {} 304 {} bytes {} db {}",
            report.fetched, report.changed, report.not_modified, report.bytes, status.db_bytes
        );
        changed += report.changed;
        unchanged += report.not_modified;
    }

    // Day 1 alone changes a fifth of the pages; the rest answer 304.
    assert!(changed >= 40, "only {changed} changes seen");
    assert!(unchanged >= 100, "only {unchanged} 304s seen");
    // The server saw the same number of 304s as the crawler counted, and sent bodies only for
    // the first fetch and for changed pages.
    assert_eq!(not_modified.load(Ordering::SeqCst), u64::from(unchanged));
    assert_eq!(
        full.load(Ordering::SeqCst),
        PAGES as u64 + u64::from(changed)
    );
    // Every change left a snapshot of the previous version, and all of day 1's changes did.
    let snapshots: i64 = env.sql("SELECT count(*) FROM snapshots");
    assert_eq!(snapshots, i64::from(changed));
    for i in (0..PAGES).filter(|i| i % 5 == 1) {
        let url = Url::parse(&format!("{}/p{i}", servers[i % HOSTS].uri())).unwrap();
        let doc = store.doc_by_url(&url).unwrap().unwrap();
        assert!(
            !list_snapshots(&store, doc.id).unwrap().is_empty(),
            "page {i} changed on day 1 but has no snapshot"
        );
    }
    // Search serves the refreshed text, not the replaced one.
    let v1 = env
        .engine
        .search(SearchRequest::new(&word("kzv", 1), Mode::Local, 100))
        .await
        .unwrap();
    assert!(v1.results.len() >= 40, "{} pages at v1", v1.results.len());
    let v0 = env
        .engine
        .search(SearchRequest::new(&word("kzv", 0), Mode::Local, 200))
        .await
        .unwrap();
    for i in (0..PAGES).filter(|i| i % 5 == 1) {
        let url = format!("{}/p{i}", servers[i % HOSTS].uri());
        assert!(
            v0.results.iter().all(|r| r.url.as_str() != url),
            "page {i} still indexed at its first version"
        );
    }
}

#[tokio::test]
async fn token_never_stored_in_index() {
    const TOKEN: &str = "rdrop-sekrit-token-9f3a1c";
    let site = MockServer::start().await;
    let mut links = Vec::new();
    for n in 0..5 {
        let unique = word("kzr", n);
        Mock::given(method("GET"))
            .and(path(format!("/p{n}")))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                page(&format!("Page {unique}"), &unique, 1).into_bytes(),
                "text/html; charset=utf-8",
            ))
            .mount(&site)
            .await;
        links.push(serde_json::json!({
            "link": format!("{}/p{n}", site.uri()), "title": unique, "tags": []}));
    }
    let api = MockServer::start().await;
    for (page_no, items) in [(0, links), (1, Vec::new())] {
        Mock::given(method("GET"))
            .and(path("/rest/v1/raindrops/0"))
            .and(wiremock::matchers::query_param("page", page_no.to_string()))
            .and(wiremock::matchers::header(
                "authorization",
                format!("Bearer {TOKEN}").as_str(),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"items": items})),
            )
            .mount(&api)
            .await;
    }

    let env = Env::new(1_700_000_000, "http://127.0.0.1:1", |_| {}).await;
    let secrets = env.dir.path().join("credentials.toml");
    std::fs::write(&secrets, format!("raindrop_token = \"{TOKEN}\"\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&secrets, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    let Env { engine, dir, .. } = env;
    let engine = engine.with_secrets_file(secrets);
    let base = url::Url::parse(&api.uri()).unwrap();
    let imported = engine.import_raindrop_from(&base).await.unwrap();
    assert_eq!(imported.enqueued, 5, "{imported:?}");
    let report = engine
        .crawl(RunMode::Foreground {
            wait_for_due: false,
            max_pages: None,
        })
        .await
        .unwrap();
    assert_eq!(report.indexed, 5, "{report:?}");
    // The token really was used: the API only answers a matching Authorization header.
    assert!(!api.received_requests().await.unwrap().is_empty());

    let mut export = Vec::new();
    assert_eq!(engine.export(&mut export).await.unwrap(), 5);
    assert!(!export.is_empty());
    let needle = TOKEN.as_bytes();
    let contains = |haystack: &[u8]| haystack.windows(needle.len()).any(|w| w == needle);
    assert!(!contains(&export), "token in export");
    let db = std::fs::read(dir.path().join("furrowly.db")).unwrap();
    assert!(!db.is_empty() && !contains(&db), "token in database");
    // The write-ahead log holds whatever was not yet checkpointed.
    if let Ok(wal) = std::fs::read(dir.path().join("furrowly.db-wal")) {
        assert!(!contains(&wal), "token in -wal");
    }
}
