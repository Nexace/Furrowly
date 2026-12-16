//! Team mode: API key store, scope matrix, `call_tool_as` and the audit store.

use std::net::IpAddr;
use std::path::PathBuf;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use furrowly_core::config::{Config, ProviderConfig};
use furrowly_core::engine::Engine;
use furrowly_core::fetch::FetchLimits;
use furrowly_core::scrape::{RenderMode, ScrapeOptions};
use furrowly_core::store::{Store, StoreError};
use furrowly_core::team::{AuditEntry, Caller, Scope, restrict_scrape, tool_decision, tool_scope};
use furrowly_core::tools::{ToolError, call_tool, call_tool_as, tool_specs};
use furrowly_testkit::mount_searxng;
use serde_json::json;
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const NOW: i64 = 1_700_000_000;

fn store() -> (Store, PathBuf, TempDir) {
    let dir = TempDir::new().unwrap();
    let db = dir.path().join("index.sqlite");
    (Store::open(&db).unwrap(), db, dir)
}

fn key_shape_ok(key: &str) -> bool {
    regex::Regex::new("^fwk_[a-z2-7]{8}_[A-Za-z0-9_-]{43}$")
        .unwrap()
        .is_match(key)
}

#[test]
fn verify_expired_key_refused() {
    let (mut store, _, _dir) = store();
    let key = store
        .create_api_key("expiring", Scope::Search, None, Some(NOW + 100), NOW)
        .unwrap();
    assert!(store.verify_api_key(&key.key, NOW + 99).unwrap().is_some());
    assert!(store.verify_api_key(&key.key, NOW + 100).unwrap().is_none());
    assert!(
        store
            .create_api_key("expired", Scope::Search, None, Some(NOW), NOW)
            .is_err()
    );
}

/// Replaces the byte at `at` with a different base64url character.
fn flip(key: &str, at: usize) -> String {
    let mut bytes = key.as_bytes().to_vec();
    bytes[at] = if bytes[at] == b'A' { b'B' } else { b'A' };
    String::from_utf8(bytes).unwrap()
}

#[test]
fn key_format_and_hash_only_stored() {
    let (mut store, db, _dir) = store();
    let new = store
        .create_api_key("ci bot", Scope::Search, None, None, NOW)
        .unwrap();
    assert!(key_shape_ok(&new.key), "{}", new.key);
    assert_eq!(&new.key[4..12], new.id);
    let secret = &new.key[13..];
    assert_eq!(URL_SAFE_NO_PAD.decode(secret).unwrap().len(), 32);

    let conn = rusqlite::Connection::open(&db).unwrap();
    let (id, name, hash, scopes): (String, String, Vec<u8>, String) = conn
        .query_row("SELECT id, name, key_hash, scopes FROM api_keys", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .unwrap();
    assert_eq!(
        (id.as_str(), name.as_str(), scopes.as_str()),
        (new.id.as_str(), "ci bot", "search")
    );
    assert_eq!(hash, Sha256::digest(secret.as_bytes()).to_vec());
    // No column of any row holds the secret or the full key.
    let dump: String = conn
        .query_row(
            "SELECT id || name || hex(key_hash) || scopes || created_at FROM api_keys",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!dump.contains(secret) && !dump.contains(&new.key));

    let listed = store.list_api_keys().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].scope, Scope::Search);
    assert_eq!(listed[0].created_at, NOW);
    assert_eq!(listed[0].last_used_at, None);
}

#[test]
fn ids_are_distinct() {
    let (mut store, _db, _dir) = store();
    let a = store
        .create_api_key("a", Scope::Index, Some(30), None, NOW)
        .unwrap();
    let b = store
        .create_api_key("b", Scope::Index, None, None, NOW)
        .unwrap();
    assert_ne!(a.id, b.id);
    assert_ne!(a.key[13..], b.key[13..]);
}

#[test]
fn verify_good_bad_revoked() {
    let (mut store, _db, _dir) = store();
    let new = store
        .create_api_key("agent", Scope::Index, Some(30), None, NOW)
        .unwrap();
    let info = store.verify_api_key(&new.key, NOW).unwrap().unwrap();
    assert_eq!(info.id, new.id);
    assert_eq!(info.name, "agent");
    assert_eq!(info.scope, Scope::Index);
    assert_eq!(info.rate_per_min, Some(30));

    // Unknown id with a well-formed secret.
    let unknown = format!("fwk_aaaaaaaa_{}", &new.key[13..]);
    assert_eq!(store.verify_api_key(&unknown, NOW).unwrap(), None);

    assert!(store.revoke_api_key(&new.id, NOW + 5, 60).unwrap());
    assert!(
        !store.revoke_api_key(&new.id, NOW + 6, 60).unwrap(),
        "already revoked"
    );
    assert!(!store.revoke_api_key("zzzzzzzz", NOW, 60).unwrap());
    assert_eq!(store.verify_api_key(&new.key, NOW + 10).unwrap(), None);
    assert_eq!(store.list_api_keys().unwrap()[0].revoked_at, Some(NOW + 5));
}

#[test]
fn keys_differing_only_in_secret_are_refused() {
    let (mut store, _db, _dir) = store();
    let new = store
        .create_api_key("k", Scope::Search, None, None, NOW)
        .unwrap();
    for at in [13, 30, new.key.len() - 1] {
        let forged = flip(&new.key, at);
        assert!(key_shape_ok(&forged));
        assert_eq!(store.verify_api_key(&forged, NOW).unwrap(), None, "{at}");
    }
    // A second key's secret does not open the first key's id.
    let other = store
        .create_api_key("o", Scope::Admin, None, None, NOW)
        .unwrap();
    let mixed = format!("fwk_{}_{}", new.id, &other.key[13..]);
    assert_eq!(store.verify_api_key(&mixed, NOW).unwrap(), None);
}

#[test]
fn malformed_keys_rejected_without_lookup() {
    let (mut store, db, _dir) = store();
    let new = store
        .create_api_key("k", Scope::Search, None, None, NOW)
        .unwrap();
    let local_token = URL_SAFE_NO_PAD.encode([7u8; 32]);
    let malformed = [
        String::new(),
        "fwk_x".to_owned(),
        local_token,
        format!("Bearer {}", new.key),
        new.key[..new.key.len() - 1].to_owned(),
        format!("{}A", new.key),
        new.key.to_uppercase(),
        new.key.replacen("fwk_", "fwk-", 1),
        format!("fwk_{}_{}=", new.id, &new.key[13..55]),
        format!("fwk_{}1_{}", &new.id[..7], &new.key[13..]),
        format!("fwk_{}_{}", new.id, "é".repeat(21)),
        format!("fwk_{}_{}", new.id, "😀".repeat(10)),
        format!("fwk_{}_{}ü", new.id, &new.key[13..54]),
        "x".repeat(10 * 1024),
        format!("{}{}", new.key, "a".repeat(10 * 1024)),
    ];
    for key in &malformed {
        assert_eq!(store.verify_api_key(key, NOW).unwrap(), None, "{key:.80}");
    }
    // Proof of "no lookup": with the table gone, malformed input still answers
    // `None`, while a well-formed key reaches the database and fails.
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute_batch("DROP TABLE api_keys")
        .unwrap();
    for key in &malformed {
        assert_eq!(store.verify_api_key(key, NOW).unwrap(), None, "{key:.80}");
    }
    assert!(store.verify_api_key(&new.key, NOW).is_err());
}

#[test]
fn last_used_written_at_most_once_a_minute() {
    let (mut store, _db, _dir) = store();
    let new = store
        .create_api_key("k", Scope::Search, None, None, NOW)
        .unwrap();
    let used = |store: &Store| store.list_api_keys().unwrap()[0].last_used_at;
    store.verify_api_key(&new.key, NOW).unwrap().unwrap();
    assert_eq!(used(&store), Some(NOW));
    store.verify_api_key(&new.key, NOW + 59).unwrap().unwrap();
    assert_eq!(used(&store), Some(NOW));
    let info = store.verify_api_key(&new.key, NOW + 60).unwrap().unwrap();
    assert_eq!(used(&store), Some(NOW + 60));
    assert_eq!(info.last_used_at, Some(NOW + 60));
}

#[test]
fn key_names_checked() {
    let (mut store, _db, _dir) = store();
    let bidi = "admin\u{202e}yek";
    let zero_width = "ci\u{200b}bot";
    let bom = "\u{feff}bot";
    let too_long = "n".repeat(65);
    for bad in [
        "",
        "tab\there",
        "line\nbreak",
        "del\u{7f}",
        "ünïcødé",
        "名前",
        "😀",
        bidi,
        zero_width,
        bom,
        &too_long,
    ] {
        assert!(
            matches!(
                store.create_api_key(bad, Scope::Search, None, None, NOW),
                Err(StoreError::Invalid(_))
            ),
            "{bad:?}"
        );
    }
    assert!(store.list_api_keys().unwrap().is_empty());
    let printable: String = (0x20u8..=0x7e).map(char::from).take(64).collect();
    store
        .create_api_key(&printable, Scope::Search, None, None, NOW)
        .unwrap();
    store
        .create_api_key("x", Scope::Search, None, None, NOW + 1)
        .unwrap();
    assert_eq!(store.list_api_keys().unwrap()[0].name, printable);
}

#[test]
fn scope_order_and_caller() {
    assert!(Scope::Admin > Scope::Index && Scope::Index > Scope::Search);
    assert_eq!(serde_json::to_value(Scope::Index).unwrap(), json!("index"));
    let local = Caller::local();
    assert_eq!(
        (local.key_id.as_deref(), local.scope, local.remote),
        (None, Scope::Admin, false)
    );
    assert_eq!(local.owner(), None);
    assert!(local.sees_all());
    let key = Caller {
        key_id: Some("abcdefgh".into()),
        scope: Scope::Index,
        remote: true,
    };
    assert_eq!(key.owner(), Some("abcdefgh"));
    assert!(!key.sees_all());
    let admin = Caller {
        scope: Scope::Admin,
        ..key.clone()
    };
    assert!(admin.sees_all());
}

#[test]
fn scope_matrix() {
    let expect = [
        ("web_search", Some(Scope::Search)),
        ("search_local_index", Some(Scope::Search)),
        ("search_passages", Some(Scope::Search)),
        ("get_passage", Some(Scope::Search)),
        ("search_docs", Some(Scope::Search)),
        ("map_site", Some(Scope::Search)),
        ("find_similar", Some(Scope::Search)),
        ("page_changes", Some(Scope::Search)),
        ("related_pages", Some(Scope::Search)),
        ("research", Some(Scope::Search)),
        ("index_status", Some(Scope::Search)),
        ("index_inspect", Some(Scope::Search)),
        ("monitor_list", Some(Scope::Search)),
        ("monitor_log", Some(Scope::Search)),
        ("dataset_get", Some(Scope::Search)),
        ("excluded_domains", None),
        ("fetch_page", Some(Scope::Search)),
        ("extract", Some(Scope::Search)),
        ("index_url", Some(Scope::Index)),
        ("index_docs", Some(Scope::Index)),
        ("monitor_add", Some(Scope::Index)),
        ("monitor_remove", Some(Scope::Index)),
        ("monitor_check", Some(Scope::Index)),
        ("dataset_start", Some(Scope::Index)),
        ("dataset_cancel", Some(Scope::Index)),
        ("browser_open", None),
        ("browser_snapshot", None),
        ("browser_click", None),
        ("browser_type", None),
        ("browser_select", None),
        ("browser_scroll", None),
        ("browser_press", None),
        ("browser_wait", None),
        ("browser_navigate", None),
        ("browser_screenshot", None),
        ("browser_read", None),
        ("browser_close", None),
        ("no_such_tool", None),
        ("", None),
    ];
    for (tool, scope) in expect {
        assert_eq!(tool_scope(tool), scope, "{tool}");
    }
    // Every shipped tool needs a reviewed row above, not just any decision.
    for spec in tool_specs() {
        assert!(
            expect.iter().any(|(tool, _)| *tool == spec.name),
            "{} is missing from the scope matrix test",
            spec.name
        );
    }
}

/// Tools later Phase 7 tasks add; listed so a misspelt entry fails once they land.
const FUTURE_TOOLS: &[&str] = &[];

#[test]
fn every_tool_has_a_scope_decision() {
    let specs = tool_specs();
    assert!(specs.len() >= 35);
    for name in specs
        .iter()
        .map(|s| s.name)
        .chain(FUTURE_TOOLS.iter().copied())
    {
        assert!(
            tool_decision(name).is_some(),
            "{name} has no scope decision"
        );
    }
    for spec in &specs {
        if spec.name.starts_with("browser_") {
            assert_eq!(tool_decision(spec.name), Some(None), "{}", spec.name);
        }
    }
    assert_eq!(tool_decision("no_such_tool"), None);
    assert_eq!(tool_decision("Web_Search"), None);
}

struct Env {
    engine: Engine,
    site: MockServer,
    _dir: TempDir,
}

const PAGE: &str = "<html><head><title>Team page</title></head><body><article><h1>Team page</h1>\
<p>This paragraph explains the topic in enough words for extraction to keep it as the main \
content of the page, with a second sentence for good measure.</p></article></body></html>";

async fn env(provider: Option<&MockServer>) -> Env {
    let dir = TempDir::new().unwrap();
    let mut config = Config {
        data_dir: dir.path().to_path_buf(),
        ..Config::default()
    };
    config.providers = provider
        .map(|p| ProviderConfig::Searxng { base_url: p.uri() })
        .into_iter()
        .collect();
    config.crawl.per_host_delay_ms = 0;
    let limits = FetchLimits {
        allow_private: true,
        timeout: Duration::from_secs(10),
        ..FetchLimits::default()
    };
    let engine = Engine::open_with(config, limits).await.unwrap();
    let site = MockServer::start().await;
    for p in ["/a", "/b", "/c"] {
        Mock::given(method("GET"))
            .and(path(p))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_raw(PAGE.as_bytes().to_vec(), "text/html; charset=utf-8"),
            )
            .mount(&site)
            .await;
    }
    Env {
        engine,
        site,
        _dir: dir,
    }
}

fn remote(scope: Scope) -> Caller {
    Caller {
        key_id: Some("abcdefgh".into()),
        scope,
        remote: true,
    }
}

async fn documents(engine: &Engine) -> u64 {
    engine.status().await.unwrap().documents
}

#[tokio::test]
async fn search_scope_forces_no_index() {
    let e = env(None).await;
    let url = format!("{}/a", e.site.uri());
    let search = remote(Scope::Search);

    let out = call_tool_as(
        &e.engine,
        "fetch_page",
        json!({"url": url, "index": true, "render": "never"}),
        &search,
    )
    .await
    .unwrap();
    assert!(!out.content.is_empty());
    let extract = json!({"urls": [format!("{}/b", e.site.uri())], "schema": {
        "type": "object", "properties": {"title": {"type": "string"}}}, "render": "never"});
    call_tool_as(&e.engine, "extract", extract.clone(), &search)
        .await
        .unwrap();
    assert_eq!(documents(&e.engine).await, 0, "a search key stored a page");

    // The control: an index key (and the local caller) do store.
    call_tool_as(
        &e.engine,
        "fetch_page",
        json!({"url": url, "render": "never"}),
        &remote(Scope::Index),
    )
    .await
    .unwrap();
    assert_eq!(documents(&e.engine).await, 1);
    call_tool(&e.engine, "extract", extract).await.unwrap();
    assert_eq!(documents(&e.engine).await, 2);
}

#[tokio::test]
async fn search_scope_research_does_not_index() {
    let live = MockServer::start().await;
    let e = env(Some(&live)).await;
    let url = format!("{}/c", e.site.uri());
    mount_searxng(&live, &[(url.as_str(), "Team page", "snippet")]).await;
    let out = call_tool_as(
        &e.engine,
        "research",
        json!({"query": "team page", "max_fetches": 1}),
        &remote(Scope::Search),
    )
    .await
    .unwrap();
    let source = &out.structured["sources"][0];
    assert_eq!(
        (&source["from"], &source["status"]),
        (&json!("fetched"), &json!("ok"))
    );
    assert_eq!(documents(&e.engine).await, 0, "a search key stored a page");
    // The control: the local caller's research does store the page.
    call_tool(
        &e.engine,
        "research",
        json!({"query": "team page", "max_fetches": 1}),
    )
    .await
    .unwrap();
    assert_eq!(documents(&e.engine).await, 1);
}

#[tokio::test]
async fn search_scope_find_similar_does_not_index() {
    let e = env(None).await;
    let args = |p: &str| json!({"url": format!("{}/{p}", e.site.uri()), "include_web": false});
    let out = call_tool_as(&e.engine, "find_similar", args("a"), &remote(Scope::Search))
        .await
        .unwrap();
    assert_eq!(out.structured["method"], "terms");
    assert_eq!(documents(&e.engine).await, 0, "a search key stored a page");
    // The control: an index key stores the page it fetches.
    call_tool_as(&e.engine, "find_similar", args("b"), &remote(Scope::Index))
        .await
        .unwrap();
    assert_eq!(documents(&e.engine).await, 1);
}

#[test]
fn firecrawl_scrape_helper_clears_index_for_search_keys() {
    let mut opts = ScrapeOptions::default();
    assert!(opts.index);
    restrict_scrape(&Caller::local(), &mut opts).unwrap();
    assert!(
        opts.index && opts.render == RenderMode::Auto,
        "local: unchanged"
    );
    restrict_scrape(&remote(Scope::Index), &mut opts).unwrap();
    assert!(
        opts.index && opts.render == RenderMode::Never,
        "remote: no browser"
    );
    restrict_scrape(&remote(Scope::Search), &mut opts).unwrap();
    assert!(!opts.index);
    let profile = ScrapeOptions {
        profile: Some("work".into()),
        ..ScrapeOptions::default()
    };
    for opts in [
        profile.clone(),
        ScrapeOptions {
            profile: None,
            ..profile
        },
    ] {
        let mut opts = ScrapeOptions {
            formats: furrowly_core::scrape::Formats {
                screenshot: opts
                    .profile
                    .is_none()
                    .then_some(furrowly_core::scrape::ScreenshotOpts { full_page: false }),
                ..Default::default()
            },
            ..opts
        };
        assert_eq!(
            restrict_scrape(&remote(Scope::Admin), &mut opts),
            Err(furrowly_core::team::REMOTE_BROWSER_REFUSED)
        );
        assert!(restrict_scrape(&Caller::local(), &mut opts).is_ok());
    }
}

#[tokio::test]
async fn remote_browser_tool_is_unknown() {
    let e = env(None).await;
    for scope in [Scope::Search, Scope::Index, Scope::Admin] {
        let err = call_tool_as(&e.engine, "browser_open", json!({}), &remote(scope))
            .await
            .unwrap_err();
        assert_eq!(err, ToolError::UnknownTool("browser_open".into()));
    }
    let err = call_tool_as(&e.engine, "no_such_tool", json!({}), &remote(Scope::Admin))
        .await
        .unwrap_err();
    assert_eq!(err, ToolError::UnknownTool("no_such_tool".into()));
    // Scope too low: forbidden, checked before the arguments are read.
    let err = call_tool_as(
        &e.engine,
        "index_url",
        json!({"bad": 1}),
        &remote(Scope::Search),
    )
    .await
    .unwrap_err();
    assert!(
        matches!(&err, ToolError::Forbidden(m) if m.contains("index_url")),
        "{err:?}"
    );
    // A local caller keeps the browser tools (argument error, not unknown).
    let err = call_tool(&e.engine, "browser_open", json!({}))
        .await
        .unwrap_err();
    assert!(matches!(err, ToolError::InvalidArgs(_)), "{err:?}");
    let ok = call_tool_as(&e.engine, "index_status", json!({}), &remote(Scope::Search)).await;
    assert!(ok.is_ok(), "{ok:?}");
}

fn entry(at: i64, tool: Option<&str>) -> AuditEntry {
    AuditEntry {
        at,
        key_id: Some("abcdefgh".into()),
        peer: "203.0.113.9".parse::<IpAddr>().unwrap(),
        method: "POST".into(),
        route: "/api/v1/tools/{name}".into(),
        tool: tool.map(str::to_owned),
        target_host: Some("example.com".into()),
        status: 403,
    }
}

#[test]
fn audit_prune() {
    let (mut store, _db, _dir) = store();
    let day = 86_400;
    for i in 0..5 {
        store
            .audit(&entry(NOW + i * day, Some("index_url")))
            .unwrap();
    }
    let mut anonymous = entry(NOW + 5 * day, None);
    anonymous.key_id = None;
    anonymous.peer = "::1".parse().unwrap();
    anonymous.target_host = None;
    anonymous.status = 401;
    store.audit(&anonymous).unwrap();

    let all = store.audit_since(0, 100).unwrap();
    assert_eq!(all.len(), 6);
    assert_eq!(all[0], entry(NOW, Some("index_url")));
    assert_eq!(all[5], anonymous);
    assert_eq!(store.audit_since(NOW + 3 * day, 100).unwrap().len(), 3);
    assert_eq!(store.audit_since(0, 2).unwrap().len(), 2);

    assert_eq!(store.prune_audit(NOW + 2 * day).unwrap(), 2);
    let left = store.audit_since(0, 100).unwrap();
    assert_eq!(left.len(), 4);
    assert_eq!(left[0].at, NOW + 2 * day);
    assert_eq!(store.prune_audit(NOW + 2 * day).unwrap(), 0);
}

#[test]
fn audit_limit_and_long_or_unicode_fields_capped() {
    let (mut store, _db, _dir) = store();
    for i in 0..1005 {
        store.audit(&entry(NOW + i, None)).unwrap();
    }
    assert_eq!(store.audit_since(0, usize::MAX).unwrap().len(), 1000);

    let mut big = entry(NOW + 2000, Some(&"t".repeat(10 * 1024)));
    big.route = "é".repeat(10 * 1024);
    big.target_host = Some("名".repeat(5000));
    store.audit(&big).unwrap();
    let got = store.audit_since(NOW + 2000, 10).unwrap().remove(0);
    for text in [
        &got.route,
        got.tool.as_ref().unwrap(),
        got.target_host.as_ref().unwrap(),
    ] {
        assert!(text.len() <= 256, "{}", text.len());
        assert!(!text.is_empty());
    }
    assert!(got.route.chars().all(|c| c == 'é'));
    assert!(got.target_host.unwrap().chars().all(|c| c == '名'));
}

// --- final review: revocation and the remote monitor cap ---

fn monitor_spec(url: &str) -> furrowly_core::monitor::store::MonitorSpec {
    serde_json::from_value(json!({ "url": url })).unwrap()
}

#[tokio::test]
async fn revoking_a_key_stops_its_monitors_and_jobs() {
    use furrowly_core::jobs::{CrawlSpec, JobStatus};
    use furrowly_core::monitor::store::Owner;
    let e = env(None).await;
    let key = e
        .engine
        .create_api_key("k".into(), Scope::Index, None, None)
        .await
        .unwrap();
    let caller = Caller {
        key_id: Some(key.id.clone()),
        scope: Scope::Index,
        remote: true,
    };
    let page = format!("{}/a", e.site.uri());
    call_tool_as(&e.engine, "monitor_add", json!({ "url": page }), &caller)
        .await
        .unwrap();
    call_tool(
        &e.engine,
        "monitor_add",
        json!({ "url": format!("{}/b", e.site.uri()) }),
    )
    .await
    .unwrap();
    let url = furrowly_core::urlnorm::canonicalize(&page).unwrap();
    let job = e
        .engine
        .start_crawl(CrawlSpec::new(url), None, &caller)
        .await
        .unwrap();
    assert!(e.engine.revoke_api_key(key.id.clone()).await.unwrap());
    let monitors = e.engine.monitors(Owner::All).await.unwrap();
    assert_eq!(monitors.len(), 2);
    assert!(
        monitors.iter().all(|m| m.enabled == m.owner.is_none()),
        "only the key's monitor is disabled"
    );
    let row = e.engine.job(&job, &Caller::local()).await.unwrap().unwrap();
    assert_eq!(row.status, JobStatus::Cancelled);
    assert_eq!(row.counts.pending, 0);

    // Belt and braces: even switched back on, a revoked key's work is never picked up.
    let db = e._dir.path().join("furrowly.db");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute("UPDATE monitors SET enabled = 1, next_check_at = 0", [])
        .unwrap();
    conn.execute("UPDATE jobs SET status = 'queued'", [])
        .unwrap();
    let store = Store::open(&db).unwrap();
    let due = store.due_monitors(i64::MAX / 2, 10).unwrap();
    assert_eq!(due.len(), 1, "only the local monitor is due");
    assert!(store.runnable_jobs(10, NOW).unwrap().is_empty());
}

/// A key that has expired holds no work: its monitors and jobs stop at the expiry second,
/// the sweep tears them down like a revoke, and they stop counting toward the remote caps.
#[test]
fn an_expired_keys_monitors_and_jobs_stop_at_expiry() {
    use furrowly_core::jobs::{JobKind, JobStatus, NewJob};
    use furrowly_core::monitor::store::Owner;
    let (mut store, _db, _dir) = store();
    let exp = NOW + 100;
    let key = store
        .create_api_key("expiring", Scope::Index, None, Some(exp), NOW)
        .unwrap()
        .id;
    let forever = store
        .create_api_key("forever", Scope::Index, None, None, NOW)
        .unwrap()
        .id;
    let mut monitor = |owner: &str, url: &str| {
        store
            .add_monitor(&monitor_spec(url), Some(owner), false, 1000, NOW)
            .unwrap()
            .id
    };
    let (m_exp, m_live) = (
        monitor(&key, "https://a.example/"),
        monitor(&forever, "https://b.example/"),
    );
    let mut job = |owner: &str| {
        store
            .create_job(
                &NewJob {
                    kind: JobKind::Crawl,
                    request: json!({ "url": "https://a.example/" }),
                    webhook: None,
                    max_items: 1,
                    owner: Some(owner.to_owned()),
                },
                NOW,
            )
            .unwrap()
    };
    let (j_exp, j_live) = (job(&key), job(&forever));
    store
        .set_job_status(&j_exp, JobStatus::Running, None, NOW, 60)
        .unwrap();

    // Before expiry both owners' work is runnable and counted.
    let mut due = store.due_monitors(exp - 1, 10).unwrap();
    due.sort();
    let mut both = vec![m_exp.clone(), m_live.clone()];
    both.sort();
    assert_eq!(due, both);
    assert_eq!(store.runnable_jobs(10, exp - 1).unwrap().len(), 2);
    assert_eq!(store.active_remote_job_count(exp - 1).unwrap(), 2);

    // At the expiry second the expired key's work is neither due nor counted, even before
    // any sweep has run.
    assert_eq!(store.due_monitors(exp, 10).unwrap(), vec![m_live.clone()]);
    let runnable = store.runnable_jobs(10, exp).unwrap();
    assert_eq!(
        runnable.iter().map(|j| j.id.as_str()).collect::<Vec<_>>(),
        vec![j_live.as_str()]
    );
    assert_eq!(store.active_remote_job_count(exp).unwrap(), 1);

    // The sweep applies the revoke teardown, once.
    assert_eq!(store.expire_api_keys(exp - 1, 60).unwrap(), 0);
    assert_eq!(store.expire_api_keys(exp, 60).unwrap(), 1);
    assert_eq!(store.expire_api_keys(exp + 1, 60).unwrap(), 0);
    let job = store.job(&j_exp).unwrap().unwrap();
    assert_eq!(job.status, JobStatus::Cancelled);
    assert_eq!(
        store.job(&j_live).unwrap().unwrap().status,
        JobStatus::Queued
    );
    let monitors = store.monitors(Owner::All).unwrap();
    for m in &monitors {
        assert_eq!(m.enabled, m.id == m_live);
    }
    // The key itself stays listed as expired, not revoked.
    let info = store
        .list_api_keys()
        .unwrap()
        .into_iter()
        .find(|k| k.id == key)
        .unwrap();
    assert_eq!((info.revoked_at, info.expires_at), (None, Some(exp)));
}

/// An expired key's monitors do not fill the remote monitor cap.
#[test]
fn expired_keys_do_not_count_toward_the_remote_monitor_cap() {
    use furrowly_core::team::{KEY_MAX_MONITORS, REMOTE_MAX_MONITORS};
    let (mut store, _db, _dir) = store();
    let exp = NOW + 100;
    let per_key = REMOTE_MAX_MONITORS / KEY_MAX_MONITORS;
    let mut expiring = Vec::new();
    for i in 0..per_key {
        let id = store
            .create_api_key(&format!("e{i}"), Scope::Index, None, Some(exp), NOW)
            .unwrap()
            .id;
        for n in 0..KEY_MAX_MONITORS {
            let spec = monitor_spec(&format!("https://e{i}-{n}.example/"));
            store
                .add_monitor(&spec, Some(&id), false, 1000, NOW)
                .unwrap();
        }
        expiring.push(id);
    }
    let fresh = store
        .create_api_key("fresh", Scope::Index, None, None, NOW)
        .unwrap()
        .id;
    let spec = monitor_spec("https://over.example/");
    assert!(
        store
            .add_monitor(&spec, Some(&fresh), false, 1000, exp - 1)
            .is_err()
    );
    store
        .add_monitor(&spec, Some(&fresh), false, 1000, exp)
        .unwrap();
}

#[test]
fn remote_monitors_capped_across_keys() {
    use furrowly_core::monitor::MonitorError;
    use furrowly_core::team::{KEY_MAX_MONITORS, REMOTE_MAX_MONITORS};
    let (mut store, _db, _dir) = store();
    let keys: Vec<String> = (0..4)
        .map(|i| {
            store
                .create_api_key(&format!("k{i}"), Scope::Index, None, None, NOW)
                .unwrap()
                .id
        })
        .collect();
    let per_key = REMOTE_MAX_MONITORS / KEY_MAX_MONITORS;
    for (k, key) in keys.iter().take(per_key as usize).enumerate() {
        for i in 0..KEY_MAX_MONITORS {
            let spec = monitor_spec(&format!("https://m{k}-{i}.example/"));
            store
                .add_monitor(&spec, Some(key), false, 1000, NOW)
                .unwrap();
        }
    }
    let spec = monitor_spec("https://over.example/");
    assert!(matches!(
        store.add_monitor(&spec, Some(&keys[3]), false, 1000, NOW),
        Err(MonitorError::RemoteLimit)
    ));
    // The local user's monitors do not count toward the remote cap.
    store.add_monitor(&spec, None, false, 1000, NOW).unwrap();
}

#[test]
fn audit_cap_keeps_the_newest_and_latest_reads_the_end_of_a_window() {
    let (mut store, _db, _dir) = store();
    for i in 0..30 {
        store.audit(&entry(NOW + i, None)).unwrap();
    }
    assert_eq!(store.cap_audit(30, 20).unwrap(), 0, "not over the trigger");
    assert_eq!(store.cap_audit(25, 20).unwrap(), 10);
    let left = store.audit_since(0, 1000).unwrap();
    assert_eq!(left.len(), 20);
    assert_eq!(left[0].at, NOW + 10, "the oldest went");
    let latest = store.audit_latest(NOW + 12, 5).unwrap();
    let ats: Vec<i64> = latest.iter().map(|e| e.at).collect();
    assert_eq!(
        ats,
        (25..30).map(|i| NOW + i).collect::<Vec<_>>(),
        "newest five, oldest first"
    );
    assert_eq!(store.audit_since(NOW + 12, 5).unwrap()[0].at, NOW + 12);
}

/// Webhook replay at runner start skips work whose owner's key is no longer active, even
/// before any sweep has disabled its monitors or cancelled its jobs: a dead key's target is
/// never called again.
#[test]
fn replay_skips_events_of_owners_whose_keys_are_inactive() {
    use furrowly_core::jobs::{JobKind, JobStatus, NewJob};
    let (mut store, db, _dir) = store();
    let exp = NOW + 100;
    let dead = store
        .create_api_key("expiring", Scope::Index, None, Some(exp), NOW)
        .unwrap()
        .id;
    let live = store
        .create_api_key("live", Scope::Index, None, None, NOW)
        .unwrap()
        .id;
    let hook: furrowly_core::jobs::webhook::WebhookTarget =
        serde_json::from_value(json!({ "url": "https://hook.example/" })).unwrap();
    let mut monitor = |owner: Option<&str>, url: &str| {
        let mut spec = monitor_spec(url);
        spec.webhook = Some(hook.clone());
        store
            .add_monitor(&spec, owner, false, 1000, NOW)
            .unwrap()
            .id
    };
    let m_dead = monitor(Some(&dead), "https://a.example/");
    let m_live = monitor(Some(&live), "https://b.example/");
    let m_own = monitor(None, "https://c.example/");
    let db_conn = rusqlite::Connection::open(&db).unwrap();
    for id in [&m_dead, &m_live, &m_own] {
        db_conn
            .execute(
                "INSERT INTO monitor_events (monitor_id, at, kind, summary, webhook_sent)
                 VALUES (?1, ?2, 'change', 'stored text', 0)",
                rusqlite::params![id, NOW + 50],
            )
            .unwrap();
    }
    let mut job = |owner: Option<&str>| {
        let id = store
            .create_job(
                &NewJob {
                    kind: JobKind::Crawl,
                    request: json!({ "url": "https://a.example/" }),
                    webhook: Some(json!({ "url": "https://hook.example/" })),
                    max_items: 1,
                    owner: owner.map(str::to_owned),
                },
                NOW,
            )
            .unwrap();
        store
            .set_job_status(&id, JobStatus::Completed, None, NOW + 50, 3600)
            .unwrap();
        id
    };
    let (j_dead, j_live, j_own) = (job(Some(&dead)), job(Some(&live)), job(None));

    let monitors_of = |store: &Store, now: i64| {
        let mut ids: Vec<String> = store
            .unsent_events(NOW, now, 100)
            .unwrap()
            .into_iter()
            .map(|e| e.monitor_id)
            .collect();
        ids.sort();
        ids
    };
    let jobs_of = |store: &Store, now: i64| {
        let mut ids: Vec<String> = store
            .unsent_final_events(now)
            .unwrap()
            .into_iter()
            .map(|j| j.id)
            .collect();
        ids.sort();
        ids
    };
    let sorted = |mut v: Vec<String>| {
        v.sort();
        v
    };
    // Before expiry every owner's events replay.
    assert_eq!(
        monitors_of(&store, exp - 1),
        sorted(vec![m_dead.clone(), m_live.clone(), m_own.clone()])
    );
    assert_eq!(
        jobs_of(&store, exp - 1),
        sorted(vec![j_dead.clone(), j_live.clone(), j_own.clone()])
    );
    // From the expiry second on, the dead key's are skipped though nothing was swept.
    assert_eq!(
        monitors_of(&store, exp),
        sorted(vec![m_live.clone(), m_own.clone()])
    );
    assert_eq!(
        jobs_of(&store, exp),
        sorted(vec![j_live.clone(), j_own.clone()])
    );
    // A revoked key's too.
    store.revoke_api_key(&live, exp, 60).unwrap();
    assert_eq!(monitors_of(&store, exp), vec![m_own]);
    assert_eq!(jobs_of(&store, exp), vec![j_own]);
}
