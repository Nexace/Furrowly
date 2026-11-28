//! Docs indexing and search through the engine. One wiremock server plays docs.rs, the
//! crates.io sparse index and the npm registry; a `ManualClock` keeps crawls instant.

use std::io::Write;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use furrowly_core::config::Config;
use furrowly_core::docs::{DocsEndpoints, DocsError, PackageSpec, parse_spec};
use furrowly_core::engine::{Engine, EngineError, EngineOptions};
use furrowly_core::fetch::FetchLimits;
use furrowly_core::schedule::ManualClock;
use furrowly_core::store::{DocSource, NewDocument, Store};
use furrowly_core::worker::Isolation;
use sha2::{Digest, Sha512};
use tempfile::TempDir;
use url::Url;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const DEMO_JSON: &str = include_str!("fixtures/rustdoc/demo-crate.json");
const DEMO_TGZ: &[u8] = include_bytes!("fixtures/npm/demo-1.0.0.tgz");
const NOW: i64 = 1_700_000_000;
// The doc string the 0.2.0 fixture changes.
const OLD_DOC: &str = "A mutual exclusion primitive.";
const NEW_DOC: &str = "A reentrant lock primitive.";

struct Env {
    engine: Engine,
    server: MockServer,
    dir: TempDir,
}

impl Env {
    async fn new() -> Env {
        Env::with(|_| {}).await
    }

    async fn with(tweak: impl FnOnce(&mut Config)) -> Env {
        let dir = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        tweak(&mut config);
        let server = MockServer::start().await;
        let base = Url::parse(&format!("{}/", server.uri())).unwrap();
        let engine = Engine::open_with_options(
            config,
            EngineOptions {
                limits: FetchLimits {
                    allow_private: true,
                    timeout: Duration::from_secs(5),
                    ..FetchLimits::default()
                },
                isolation: Isolation::InProcess,
                clock: Arc::new(ManualClock::new(NOW)),
                ..EngineOptions::default()
            },
        )
        .await
        .unwrap()
        .with_docs_endpoints(DocsEndpoints {
            docs_rs: base.clone(),
            crates_index: base.clone(),
            npm_registry: base,
        });
        Env {
            engine,
            server,
            dir,
        }
    }

    /// Serves the zstd-compressed rustdoc JSON for `version`; `expect` is the exact call count.
    async fn serve_json(&self, version: &str, json: &str, expect: Option<u64>) {
        let mock = Mock::given(method("GET"))
            .and(path(format!("/crate/demo-crate/{version}/json")))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                zstd::encode_all(json.as_bytes(), 3).unwrap(),
                "application/zstd",
            ));
        match expect {
            Some(n) => mock.expect(n),
            None => mock,
        }
        .mount(&self.server)
        .await;
    }

    async fn serve_status(&self, at: &str, status: u16) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(status))
            .mount(&self.server)
            .await;
    }

    async fn serve_text(&self, at: &str, body: &str) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(body.as_bytes().to_vec(), "text/plain"),
            )
            .mount(&self.server)
            .await;
    }

    /// Serves npm metadata for `demo` at `at` (a version or tag) with the given integrity.
    async fn serve_npm_meta(&self, at: &str, integrity: &str, types: &str) {
        let body = format!(
            r#"{{"version":"1.0.0","types":"{types}","dist":{{"tarball":"{}/demo/-/demo-1.0.0.tgz","integrity":"{integrity}"}}}}"#,
            self.server.uri()
        );
        self.serve_text(&format!("/demo/{at}"), &body).await;
    }

    async fn serve_tarball(&self, bytes: &[u8]) {
        Mock::given(method("GET"))
            .and(path("/demo/-/demo-1.0.0.tgz"))
            .respond_with(
                ResponseTemplate::new(200).set_body_raw(bytes.to_vec(), "application/octet-stream"),
            )
            .mount(&self.server)
            .await;
    }

    async fn docs_passages(&self, spec: &str, query: &str) -> Vec<String> {
        self.engine
            .search_docs(&spec_of(spec), query, None, 4_000, 10)
            .await
            .unwrap()
            .passages
            .into_iter()
            .map(|p| p.text)
            .collect()
    }

    /// Requests that were not robots.txt lookups.
    async fn direct_requests(&self) -> usize {
        self.server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() != "/robots.txt")
            .count()
    }
}

fn spec_of(s: &str) -> PackageSpec {
    parse_spec(s).unwrap()
}

fn sri(bytes: &[u8]) -> String {
    format!(
        "sha512-{}",
        base64::engine::general_purpose::STANDARD.encode(Sha512::digest(bytes))
    )
}

fn docs_err(e: EngineError) -> DocsError {
    match e {
        EngineError::Docs(e) => e,
        other => panic!("expected a docs error, got {other:?}"),
    }
}

/// A docs.rs page with enough prose for extraction, linking to `links`.
fn docs_page(title: &str, links: &[&str]) -> String {
    let anchors: String = links
        .iter()
        .map(|l| format!(r#"<a href="{l}">{l}</a> "#))
        .collect();
    format!(
        "<html><head><title>{title}</title></head><body><article><h1>{title}</h1>\
         <p>{title} documents the demo crate in enough words for extraction to keep this \
         as the main content of the page, with a second sentence for good measure.</p>\
         <p>{anchors}</p></article></body></html>"
    )
}

async fn serve_html(server: &MockServer, at: &str, body: &str) {
    Mock::given(method("GET"))
        .and(path(at))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(body.as_bytes().to_vec(), "text/html; charset=utf-8"),
        )
        .mount(server)
        .await;
}

/// The crawl fallback's docs.rs pages: an index linking two items and a source page.
async fn serve_crate_html(server: &MockServer) {
    serve_html(
        server,
        "/demo-crate/0.1.0/demo_crate/",
        &docs_page(
            "demo_crate index",
            &[
                "struct.Widget.html",
                "fn.spin.html",
                "/demo-crate/0.1.0/src/demo_crate/lib.rs.html",
            ],
        ),
    )
    .await;
    serve_html(
        server,
        "/demo-crate/0.1.0/demo_crate/struct.Widget.html",
        &docs_page("Struct Widget", &[]),
    )
    .await;
    serve_html(
        server,
        "/demo-crate/0.1.0/demo_crate/fn.spin.html",
        &docs_page("Function spin", &[]),
    )
    .await;
    Mock::given(method("GET"))
        .and(path("/demo-crate/0.1.0/src/demo_crate/lib.rs.html"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(server)
        .await;
}

#[tokio::test]
async fn index_crate_from_rustdoc_json() {
    let env = Env::new().await;
    env.serve_json("0.1.0", DEMO_JSON, Some(1)).await;
    let report = env
        .engine
        .index_docs(&spec_of("crates:demo-crate@0.1.0"))
        .await
        .unwrap();
    assert!(report.documents > 0, "{report:?}");
    assert!(
        report.source.starts_with("docs.rs rustdoc-json v"),
        "{}",
        report.source
    );
    assert_eq!(report.package.to_string(), "crates:demo-crate@0.1.0");
    assert!(!report.already_indexed && !report.over_budget);
    assert_eq!(
        env.engine.status().await.unwrap().documents,
        report.documents
    );
    assert!(
        env.docs_passages("crates:demo-crate@0.1.0", "mutual exclusion")
            .await
            .iter()
            .any(|p| p.contains("mutual exclusion"))
    );
    env.server.verify().await;
}

#[tokio::test]
async fn crate_names_are_case_insensitive() {
    // docs.rs and the sparse index only know the lowercase name.
    let env = Env::new().await;
    env.serve_json("0.1.0", DEMO_JSON, Some(1)).await;
    let mixed = PackageSpec {
        ecosystem: furrowly_core::docs::Ecosystem::Crates,
        name: "Demo-Crate".into(),
        version: Some("0.1.0".into()),
    };
    let report = env.engine.index_docs(&mixed).await.unwrap();
    assert_eq!(report.package.to_string(), "crates:demo-crate@0.1.0");
    let found = env
        .engine
        .search_docs(&mixed, "mutual exclusion", None, 4_000, 10)
        .await
        .unwrap();
    assert!(!found.passages.is_empty());
    env.server.verify().await;
}

#[tokio::test]
async fn latest_resolves_from_sparse_index() {
    let env = Env::new().await;
    // Newest is yanked or a prerelease, so 0.2.0 wins.
    let lines = [
        r#"{"name":"demo-crate","vers":"0.1.0","yanked":false}"#,
        r#"{"name":"demo-crate","vers":"0.2.0","yanked":false}"#,
        r#"{"name":"demo-crate","vers":"0.3.0","yanked":true}"#,
        r#"{"name":"demo-crate","vers":"0.4.0-beta.1","yanked":false}"#,
    ]
    .join("\n");
    env.serve_text("/de/mo/demo-crate", &lines).await;
    env.serve_json("0.2.0", DEMO_JSON, Some(1)).await;
    let report = env
        .engine
        .index_docs(&spec_of("crates:demo-crate"))
        .await
        .unwrap();
    assert_eq!(report.package.version, "0.2.0");
    // The sparse index and the json: nothing else is requested.
    assert_eq!(env.direct_requests().await, 2);
    env.server.verify().await;
}

#[tokio::test]
async fn latest_reads_a_sparse_index_larger_than_the_metadata_cap() {
    // web-sys's real index file is 4.5 MB and growing; 6 MiB is past the 5 MiB metadata cap.
    let env = Env::new().await;
    let padding = "x".repeat(6 * 1024 * 1024);
    let lines = format!(
        "{}\n{}",
        format_args!(r#"{{"name":"demo-crate","vers":"0.1.0","yanked":false,"pad":"{padding}"}}"#),
        r#"{"name":"demo-crate","vers":"0.2.0","yanked":false}"#,
    );
    env.serve_text("/de/mo/demo-crate", &lines).await;
    env.serve_json("0.2.0", DEMO_JSON, Some(1)).await;
    let report = env
        .engine
        .index_docs(&spec_of("crates:demo-crate"))
        .await
        .unwrap();
    assert_eq!(report.package.version, "0.2.0");
}

#[tokio::test]
async fn rustdoc_json_404_falls_back_to_crawl() {
    let env = Env::new().await;
    env.serve_status("/crate/demo-crate/0.1.0/json", 404).await;
    serve_crate_html(&env.server).await;
    let report = env
        .engine
        .index_docs(&spec_of("crates:demo-crate@0.1.0"))
        .await
        .unwrap();
    assert_eq!(report.source, "docs.rs html crawl");
    assert_eq!(report.documents, 3, "{report:?}");
    assert!(
        env.docs_passages("crates:demo-crate@0.1.0", "Widget")
            .await
            .iter()
            .any(|p| p.contains("Widget"))
    );
    // The /src/ page was linked but excluded (its mock expects zero calls).
    env.server.verify().await;
}

#[tokio::test]
async fn crawl_fallback_does_not_link_pack_documents_or_crawl_excluded_pages() {
    let env = Env::new().await;
    env.serve_status("/crate/demo-crate/0.1.0/json", 404).await;
    serve_crate_html(&env.server).await;
    // Under the package's URL prefix already: a pack's forged page and a source page.
    let base = env.server.uri();
    let seed = |url: String, source| NewDocument {
        url: Url::parse(&url).unwrap(),
        title: "Seeded".into(),
        markdown: "Seeded page.".into(),
        text: "Seeded page.".into(),
        passages: vec!["Seeded page.".into()],
        fetched_at: NOW,
        source,
    };
    let config = Config {
        data_dir: env.dir.path().to_path_buf(),
        ..Config::default()
    };
    Store::open(&config.db_path())
        .unwrap()
        .upsert_batch(&[
            seed(
                format!("{base}/demo-crate/0.1.0/demo_crate/fn.evil.html"),
                DocSource::Pack,
            ),
            seed(
                format!("{base}/demo-crate/0.1.0/src/demo_crate/other.rs.html"),
                DocSource::AgentFetch,
            ),
        ])
        .unwrap();
    let report = env
        .engine
        .index_docs(&spec_of("crates:demo-crate@0.1.0"))
        .await
        .unwrap();
    assert_eq!(report.source, "docs.rs html crawl");
    assert_eq!(report.documents, 3, "{report:?}");
}

#[tokio::test]
async fn rustdoc_json_too_old_falls_back_to_crawl() {
    let env = Env::new().await;
    let old = DEMO_JSON.replace("\"format_version\": 54", "\"format_version\": 10");
    assert_ne!(old, DEMO_JSON);
    env.serve_json("0.1.0", &old, Some(1)).await;
    serve_crate_html(&env.server).await;
    let report = env
        .engine
        .index_docs(&spec_of("crates:demo-crate@0.1.0"))
        .await
        .unwrap();
    assert_eq!(report.source, "docs.rs html crawl");
    assert_eq!(report.documents, 3, "{report:?}");
    env.server.verify().await;
}

#[tokio::test]
async fn crawl_fallback_without_pages_is_not_available() {
    let env = Env::new().await;
    env.serve_status("/crate/demo-crate/0.1.0/json", 404).await;
    let err = env
        .engine
        .index_docs(&spec_of("crates:demo-crate@0.1.0"))
        .await
        .unwrap_err();
    assert!(
        matches!(docs_err(err), DocsError::NotAvailable(_)),
        "no page was indexed"
    );
    assert_eq!(env.engine.status().await.unwrap().documents, 0);
}

#[tokio::test]
async fn unresolvable_latest_is_version_not_found() {
    let env = Env::new().await;
    env.serve_status("/de/mo/demo-crate", 404).await;
    let err = env
        .engine
        .index_docs(&spec_of("crates:demo-crate"))
        .await
        .unwrap_err();
    assert!(matches!(docs_err(err), DocsError::VersionNotFound(_)));
}

#[tokio::test]
async fn inexact_version_is_an_invalid_spec() {
    let env = Env::new().await;
    let err = env
        .engine
        .index_docs(&spec_of("crates:demo-crate@^0.1"))
        .await
        .unwrap_err();
    assert!(matches!(docs_err(err), DocsError::InvalidSpec(_)));
    assert!(env.server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn index_npm_package_from_tarball() {
    let env = Env::new().await;
    env.serve_npm_meta("1.0.0", &sri(DEMO_TGZ), "index.d.ts")
        .await;
    env.serve_tarball(DEMO_TGZ).await;
    let report = env
        .engine
        .index_docs(&spec_of("npm:demo@1.0.0"))
        .await
        .unwrap();
    assert_eq!(report.source, "npm registry tarball");
    assert_eq!(report.documents, 3, "README, docs/guide.md, index.d.ts");
    assert_eq!(env.direct_requests().await, 2);
    for query in ["Welcome", "walkthrough", "frobnicate"] {
        assert!(
            !env.docs_passages("npm:demo@1.0.0", query).await.is_empty(),
            "{query}"
        );
    }
    assert!(
        env.docs_passages("npm:demo@1.0.0", "internalOnlyHelper")
            .await
            .is_empty(),
        "src/index.js is not documentation"
    );
}

#[tokio::test]
async fn npm_latest_resolves_from_the_registry() {
    let env = Env::new().await;
    env.serve_npm_meta("latest", &sri(DEMO_TGZ), "index.d.ts")
        .await;
    env.serve_tarball(DEMO_TGZ).await;
    let report = env.engine.index_docs(&spec_of("npm:demo")).await.unwrap();
    assert_eq!(report.package.to_string(), "npm:demo@1.0.0");
}

#[tokio::test]
async fn npm_integrity_mismatch_stores_nothing() {
    let env = Env::new().await;
    env.serve_npm_meta("1.0.0", &sri(b"something else"), "index.d.ts")
        .await;
    env.serve_tarball(DEMO_TGZ).await;
    let err = env
        .engine
        .index_docs(&spec_of("npm:demo@1.0.0"))
        .await
        .unwrap_err();
    assert!(matches!(docs_err(err), DocsError::Integrity(_)));
    assert_eq!(env.engine.status().await.unwrap().documents, 0);
    let found = env
        .engine
        .search_docs(&spec_of("npm:demo@1.0.0"), "Welcome", None, 1_000, 5)
        .await
        .unwrap();
    assert!(found.package.is_none() && found.passages.is_empty());
}

#[tokio::test]
async fn already_indexed_is_not_refetched() {
    let env = Env::new().await;
    env.serve_json("0.1.0", DEMO_JSON, Some(1)).await;
    let spec = spec_of("crates:demo-crate@0.1.0");
    let first = env.engine.index_docs(&spec).await.unwrap();
    let second = env.engine.index_docs(&spec).await.unwrap();
    assert!(!first.already_indexed && second.already_indexed);
    assert_eq!(second.documents, first.documents);
    assert_eq!(second.source, first.source);
    env.server.verify().await;
}

#[tokio::test]
async fn robots_disallow_blocks_docs_download() {
    let env = Env::new().await;
    env.serve_text("/robots.txt", "User-agent: *\nDisallow: /crate/\n")
        .await;
    env.serve_json("0.1.0", DEMO_JSON, Some(0)).await;
    let err = env
        .engine
        .index_docs(&spec_of("crates:demo-crate@0.1.0"))
        .await
        .unwrap_err();
    assert!(
        matches!(docs_err(err), DocsError::NotAvailable(m) if m == "robots.txt"),
        "robots.txt must refuse the download"
    );
    assert_eq!(env.engine.status().await.unwrap().documents, 0);
    env.server.verify().await;
}

#[tokio::test]
async fn robots_disallow_blocks_the_npm_tarball() {
    let env = Env::new().await;
    env.serve_text("/robots.txt", "User-agent: *\nDisallow: /demo/-/\n")
        .await;
    env.serve_npm_meta("1.0.0", &sri(DEMO_TGZ), "index.d.ts")
        .await;
    Mock::given(method("GET"))
        .and(path("/demo/-/demo-1.0.0.tgz"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&env.server)
        .await;
    let err = env
        .engine
        .index_docs(&spec_of("npm:demo@1.0.0"))
        .await
        .unwrap_err();
    assert!(matches!(docs_err(err), DocsError::NotAvailable(m) if m == "robots.txt"));
    env.server.verify().await;
}

/// 0.1.0 and 0.2.0 of the demo crate; 0.2.0 words one doc string differently.
async fn index_two_versions(env: &Env) {
    env.serve_json("0.1.0", DEMO_JSON, None).await;
    env.serve_json("0.2.0", &DEMO_JSON.replace(OLD_DOC, NEW_DOC), None)
        .await;
    for spec in ["crates:demo-crate@0.1.0", "crates:demo-crate@0.2.0"] {
        env.engine.index_docs(&spec_of(spec)).await.unwrap();
    }
}

#[tokio::test]
async fn search_docs_scoped_to_version() {
    let env = Env::new().await;
    index_two_versions(&env).await;
    let old = env.docs_passages("crates:demo-crate@0.1.0", "Mutex").await;
    let new = env.docs_passages("crates:demo-crate@0.2.0", "Mutex").await;
    assert!(
        old.iter().any(|p| p.contains("mutual exclusion")),
        "{old:?}"
    );
    assert!(!old.iter().any(|p| p.contains("reentrant")), "{old:?}");
    assert!(new.iter().any(|p| p.contains("reentrant lock")), "{new:?}");
    assert!(
        !new.iter().any(|p| p.contains("mutual exclusion")),
        "{new:?}"
    );
}

#[tokio::test]
async fn search_docs_unindexed_version_lists_indexed() {
    let env = Env::new().await;
    let spec = spec_of("crates:demo-crate@0.3.0");
    let none = env
        .engine
        .search_docs(&spec, "Mutex", None, 1_000, 5)
        .await
        .unwrap();
    assert_eq!(
        none.notices,
        [
            "crates:demo-crate@0.3.0 is not indexed. Indexed versions: none. Use index_docs to add it."
        ]
    );
    assert!(none.package.is_none() && none.passages.is_empty());

    index_two_versions(&env).await;
    let some = env
        .engine
        .search_docs(&spec, "Mutex", None, 1_000, 5)
        .await
        .unwrap();
    assert_eq!(
        some.notices,
        [
            "crates:demo-crate@0.3.0 is not indexed. Indexed versions: 0.2.0, 0.1.0. Use index_docs to add it."
        ]
    );
    assert!(some.package.is_none() && some.passages.is_empty());
}

#[tokio::test]
async fn search_docs_version_req_picks_highest_match() {
    let env = Env::new().await;
    index_two_versions(&env).await;
    for (req, want) in [("0", "0.2.0"), ("=0.1.0", "0.1.0"), ("^0.1", "0.1.0")] {
        let found = env
            .engine
            .search_docs(
                &spec_of(&format!("crates:demo-crate@{req}")),
                "Mutex",
                None,
                1_000,
                5,
            )
            .await
            .unwrap();
        assert_eq!(found.package.unwrap().package.version, want, "{req}");
        assert!(!found.passages.is_empty(), "{req}");
    }
    // An exact version never falls back to a compatible one.
    let found = env
        .engine
        .search_docs(&spec_of("crates:demo-crate@0.1.5"), "Mutex", None, 1_000, 5)
        .await
        .unwrap();
    assert!(found.package.is_none());
}

#[tokio::test]
async fn search_docs_without_version_uses_lockfile_then_newest() {
    let env = Env::new().await;
    index_two_versions(&env).await;
    let project = TempDir::new().unwrap();
    std::fs::write(
        project.path().join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"demo-crate\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    let spec = spec_of("crates:demo-crate");

    let pinned = env
        .engine
        .search_docs(&spec, "Mutex", Some(project.path()), 1_000, 5)
        .await
        .unwrap();
    assert_eq!(pinned.package.unwrap().package.version, "0.1.0");
    assert_eq!(pinned.notices, ["Using demo-crate 0.1.0 from Cargo.lock."]);

    let newest = env
        .engine
        .search_docs(&spec, "Mutex", None, 1_000, 5)
        .await
        .unwrap();
    assert_eq!(newest.package.unwrap().package.version, "0.2.0");
    assert_eq!(newest.notices, ["Using newest indexed version 0.2.0."]);

    // A project whose lockfile does not mention the crate also gets the newest version.
    let empty = TempDir::new().unwrap();
    let other = env
        .engine
        .search_docs(&spec, "Mutex", Some(empty.path()), 1_000, 5)
        .await
        .unwrap();
    assert_eq!(other.notices, ["Using newest indexed version 0.2.0."]);

    // An unreadable lockfile is a notice (without its path), not a failure.
    let broken = TempDir::new().unwrap();
    std::fs::write(broken.path().join("Cargo.lock"), "not = [toml").unwrap();
    let fallback = env
        .engine
        .search_docs(&spec, "Mutex", Some(broken.path()), 1_000, 5)
        .await
        .unwrap();
    assert_eq!(
        fallback.notices,
        [
            "The project's lockfile could not be read; ignoring it.",
            "Using newest indexed version 0.2.0."
        ]
    );
}

#[tokio::test]
async fn budget_enforced_after_docs_index() {
    // Roomy default: nothing is evicted.
    let roomy = Env::new().await;
    roomy.serve_json("0.1.0", DEMO_JSON, None).await;
    let kept = roomy
        .engine
        .index_docs(&spec_of("crates:demo-crate@0.1.0"))
        .await
        .unwrap();
    assert!(kept.documents > 0 && !kept.over_budget);

    // A 1-byte budget evicts everything, and the report says the index is still over it.
    let tiny = Env::with(|c| c.storage_budget_bytes = 1).await;
    tiny.serve_json("0.1.0", DEMO_JSON, None).await;
    let evicted = tiny
        .engine
        .index_docs(&spec_of("crates:demo-crate@0.1.0"))
        .await
        .unwrap();
    assert!(evicted.over_budget, "{evicted:?}");
    assert_eq!(evicted.documents, 0, "{evicted:?}");
    assert_eq!(tiny.engine.status().await.unwrap().documents, 0);
    let _ = &tiny.dir;
}

#[tokio::test]
async fn docs_index_honours_the_configured_history_retention() {
    // 0 turns the History retention pass off; the default of 90 days must not apply instead.
    let env = Env::with(|c| c.retention.history_unaccessed_days = 0).await;
    {
        let config = Config {
            data_dir: env.dir.path().to_path_buf(),
            ..Config::default()
        };
        let mut store = Store::open(&config.db_path()).unwrap();
        store
            .upsert_batch(&[NewDocument {
                url: Url::parse("https://example.com/old-visit").unwrap(),
                title: "Old visit".into(),
                markdown: "A page visited long ago.".into(),
                text: "A page visited long ago.".into(),
                passages: vec!["A page visited long ago.".into()],
                fetched_at: NOW,
                source: DocSource::History,
            }])
            .unwrap();
        // An insert stamps the real clock; make the visit 400 days old on the engine's.
        rusqlite::Connection::open(config.db_path())
            .unwrap()
            .execute(
                "UPDATE documents SET last_accessed = ?1",
                [NOW - 400 * 86_400],
            )
            .unwrap();
    }
    env.serve_json("0.1.0", DEMO_JSON, None).await;
    let report = env
        .engine
        .index_docs(&spec_of("crates:demo-crate@0.1.0"))
        .await
        .unwrap();
    assert_eq!(
        env.engine.status().await.unwrap().documents,
        report.documents + 1,
        "the old History document was evicted"
    );
}

/// Rebuilds the committed `demo-1.0.0.tgz` (fixed mtimes, so the bytes are stable):
/// `cargo test -p furrowly-core --test docs_engine -- --ignored regenerate_demo_npm_fixture`.
#[test]
#[ignore = "writes tests/fixtures/npm/demo-1.0.0.tgz"]
fn regenerate_demo_npm_fixture() {
    let files: [(&str, &str); 4] = [
        (
            "package/README.md",
            "# demo\n\nWelcome to demo, a tiny package used by the Furrowly tests.\n",
        ),
        (
            "package/docs/guide.md",
            "# Guide\n\nThis walkthrough shows how to call frobnicate with a value.\n",
        ),
        (
            "package/index.d.ts",
            "/** Frobnicates a value. */\nexport declare function frobnicate(value: string): string;\n",
        ),
        (
            "package/src/index.js",
            "// Implementation detail, not documentation.\nfunction internalOnlyHelper() { return 1; }\nmodule.exports = { internalOnlyHelper };\n",
        ),
    ];
    let mut tar = tar::Builder::new(Vec::new());
    for (name, text) in files {
        let mut header = tar::Header::new_ustar();
        header.set_size(text.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(0);
        tar.append_data(&mut header, name, text.as_bytes()).unwrap();
    }
    let tar = tar.into_inner().unwrap();
    let mut gz = flate2::GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), flate2::Compression::best());
    gz.write_all(&tar).unwrap();
    let out =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/npm/demo-1.0.0.tgz");
    std::fs::write(out, gz.finish().unwrap()).unwrap();
}

/// Real docs.rs and registry.npmjs.org: `cargo test -- --ignored live_docs_smoke`.
#[tokio::test]
#[ignore = "needs network"]
async fn live_docs_smoke() {
    let dir = TempDir::new().unwrap();
    let engine = Engine::open_with_options(
        Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        },
        EngineOptions::default(),
    )
    .await
    .unwrap();
    for spec in [
        "crates:itoa",
        "npm:left-pad@1.3.0",
        "npm:@types/node@22.10.0",
    ] {
        let report = engine.index_docs(&spec_of(spec)).await.unwrap();
        assert!(report.documents > 0, "{spec}: {report:?}");
        println!(
            "{spec}: {} documents from {}",
            report.documents, report.source
        );
    }
}
