//! `furrowly doctor`: the checks, their statuses and exit codes, on healthy, old, damaged and
//! missing indexes.

mod common;

use std::path::{Path, PathBuf};

use common::index_with;
use furrowly_core::doctor::{self, Options, Report, Status};
use rusqlite::Connection;

fn run(path: &Path, deep: bool) -> Report {
    doctor::run(
        path,
        Options {
            deep,
            core_running: false,
            ..Default::default()
        },
    )
}

fn status_of(report: &Report, name: &str) -> Status {
    report
        .checks
        .iter()
        .find(|c| c.name == name)
        .unwrap_or_else(|| panic!("no check {name}: {}", report.render()))
        .status
}

fn raw(path: &Path) -> Connection {
    Connection::open(path).unwrap()
}

fn healthy() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = index_with(dir.path(), "furrowly.db", 6);
    (dir, path)
}

#[test]
fn a_healthy_index_is_all_ok_in_both_modes() {
    let (_dir, path) = healthy();
    for deep in [false, true] {
        let report = run(&path, deep);
        assert_eq!(report.exit_code(), 0, "{}", report.render());
        assert_eq!(report.status, Status::Ok);
        assert!(
            report
                .checks
                .iter()
                .all(|c| matches!(c.status, Status::Ok | Status::Skipped | Status::Untested)),
            "{}",
            report.render()
        );
    }
    assert_eq!(status_of(&run(&path, true), "foreign_keys"), Status::Ok);
    assert_eq!(
        status_of(&run(&path, false), "foreign_keys"),
        Status::Skipped
    );
}

/// An index whose newest commits are only in its `-wal`: the files of a running writer,
/// copied (what a crash leaves behind). A checkpoint by the doctor would change both files.
fn with_uncheckpointed_wal() -> (tempfile::TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let scratch = dir.path().join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    let source = index_with(&scratch, "furrowly.db", 3);
    let mut store = furrowly_core::store::Store::open(&source).unwrap();
    store
        .upsert(&common::doc(
            "https://docs.synth.test/wal",
            "only in the wal",
        ))
        .unwrap();
    let path = dir.path().join("furrowly.db");
    for suffix in ["", "-wal", "-shm"] {
        std::fs::copy(
            format!("{}{suffix}", source.display()),
            format!("{}{suffix}", path.display()),
        )
        .unwrap();
    }
    drop(store);
    assert!(
        std::fs::metadata(format!("{}-wal", path.display()))
            .unwrap()
            .len()
            > 0
    );
    (dir, path)
}

#[test]
fn doctor_does_not_change_the_main_file_or_the_wal() {
    let (_dir, path) = with_uncheckpointed_wal();
    let wal = format!("{}-wal", path.display());
    let (main_before, wal_before) = (std::fs::read(&path).unwrap(), std::fs::read(&wal).unwrap());
    for deep in [false, true] {
        let report = run(&path, deep);
        assert_eq!(report.exit_code(), 0, "{}", report.render());
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.reason.contains("4 documents"))
        );
        assert_eq!(std::fs::read(&path).unwrap(), main_before, "deep={deep}");
        assert_eq!(std::fs::read(&wal).unwrap(), wal_before, "deep={deep}");
    }
}

#[test]
fn every_past_schema_is_degraded_never_failed_and_not_migrated() {
    for version in 1..=8 {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("store.db");
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/db")
                .join(format!("v{version}.sqlite")),
            &path,
        )
        .unwrap();
        let report = run(&path, true);
        let expected = if version == doctor::expected_schema_version() {
            0
        } else {
            1
        };
        assert_eq!(
            report.exit_code(),
            expected,
            "v{version}: {}",
            report.render()
        );
        assert_eq!(
            raw(&path)
                .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            version,
            "the doctor must not migrate"
        );
    }
}

#[test]
fn a_newer_schema_is_failed() {
    let (_dir, path) = healthy();
    raw(&path).pragma_update(None, "user_version", 99).unwrap();
    let report = run(&path, false);
    assert_eq!(status_of(&report, "schema_version"), Status::Failed);
    assert_eq!(report.exit_code(), 2);
}

#[test]
fn a_database_with_ruined_pages_is_failed_with_guidance() {
    let (_dir, path) = healthy();
    let mut bytes = std::fs::read(&path).unwrap();
    // Pages 2 to 5 (4 KiB each) hold b-tree roots and leaves: all ones is no valid page.
    for byte in &mut bytes[4096..4096 * 5] {
        *byte = 0xFF;
    }
    std::fs::write(&path, &bytes).unwrap();
    for deep in [false, true] {
        let report = run(&path, deep);
        assert_eq!(report.exit_code(), 2, "deep={deep}: {}", report.render());
        let failed = report
            .checks
            .iter()
            .find(|c| c.status == Status::Failed)
            .unwrap();
        assert!(
            failed
                .next_step
                .as_deref()
                .unwrap()
                .contains("furrowly restore")
        );
    }
    assert_eq!(
        std::fs::read(&path).unwrap(),
        bytes,
        "never repaired or deleted"
    );
}

#[test]
fn a_file_that_is_not_a_database_is_failed_not_a_panic() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("furrowly.db");
    std::fs::write(
        &path,
        b"this is certainly not a sqlite database, just text".repeat(100),
    )
    .unwrap();
    let report = run(&path, true);
    assert_eq!(report.exit_code(), 2, "{}", report.render());
    assert!(path.exists());
}

#[test]
fn a_missing_index_or_directory_could_not_run() {
    let dir = tempfile::tempdir().unwrap();
    for path in [
        dir.path().join("furrowly.db"),
        dir.path().join("nope/furrowly.db"),
    ] {
        let report = run(&path, false);
        assert_eq!(report.exit_code(), 3, "{}", report.render());
        assert!(
            report.checks[0].reason.contains("no index"),
            "{}",
            report.render()
        );
        assert!(!path.exists(), "the doctor must not create the index");
    }
}

#[test]
fn a_directory_in_place_of_the_index_could_not_run() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(run(dir.path(), false).exit_code(), 3);
}

#[cfg(unix)]
fn running_as_root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(unix)]
#[test]
fn a_read_only_file_is_checked_and_a_read_only_directory_is_reported() {
    use std::os::unix::fs::PermissionsExt;
    if running_as_root() {
        eprintln!(
            "SKIPPED (root): a_read_only_file_is_checked_and_a_read_only_directory_is_reported; root ignores file permissions, so this check did not run"
        );
        return;
    }
    let (dir, path) = healthy();
    // A read-only file in a writable directory still works: -shm can be created next to it.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
    assert_eq!(run(&path, false).exit_code(), 0);
    // Deep mode cannot run the FTS5 command on a read-only file: that check is skipped.
    let deep = run(&path, true);
    assert_eq!(
        status_of(&deep, "fts_consistency"),
        Status::Skipped,
        "{}",
        deep.render()
    );
    assert_eq!(deep.exit_code(), 0);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

    // A WAL index in a read-only directory without -shm cannot be opened at all.
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(format!("{}{suffix}", path.display()));
    }
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let report = run(&path, false);
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(report.exit_code(), 3, "{}", report.render());
    assert!(
        report.checks[0]
            .next_step
            .as_deref()
            .unwrap()
            .contains("read-only")
    );
}

#[test]
fn invariants_report_orphans_without_repairing() {
    let (_dir, path) = healthy();
    {
        let conn = raw(&path);
        conn.execute_batch(
            "PRAGMA foreign_keys = OFF;
             INSERT INTO passages (doc_id, ordinal, text) VALUES (9999, 0, 'orphan');
             INSERT INTO doc_vectors (doc_id, model, content_hash, dims, count, vecs)
               VALUES (9998, 'm', 'h', 2, 1, x'0102');
             INSERT INTO links (src_doc_id, dst_url, anchor) VALUES (9997, 'https://a.test/', 'a');
             INSERT INTO jobs (id, kind, status, request, max_items, created_at, updated_at)
               VALUES ('j1', 'crawl', 'running', '{}', 1, 1, 1);",
        )
        .unwrap();
    }
    let report = run(&path, true);
    assert_eq!(report.exit_code(), 1, "{}", report.render());
    for name in [
        "passages_have_documents",
        "vectors_have_documents",
        "links_have_documents",
        "jobs_have_runner",
        "foreign_keys",
        "fts_consistency", // the orphan passage has no full-text row
    ] {
        assert_eq!(
            status_of(&report, name),
            Status::Degraded,
            "{name}: {}",
            report.render()
        );
    }
    // With a core up, a running job is expected.
    let with_core = doctor::run(
        &path,
        Options {
            deep: false,
            core_running: true,
            ..Default::default()
        },
    );
    assert_eq!(status_of(&with_core, "jobs_have_runner"), Status::Ok);
    let n: i64 = raw(&path)
        .query_row(
            "SELECT count(*) FROM passages WHERE doc_id = 9999",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 1, "report only: the orphan is still there");
}

#[test]
fn a_stale_vector_is_pending_not_corruption() {
    let (_dir, path) = healthy();
    {
        let conn = raw(&path);
        let id: i64 = conn
            .query_row("SELECT min(id) FROM documents", [], |r| r.get(0))
            .unwrap();
        conn.execute(
            "INSERT INTO doc_vectors (doc_id, model, content_hash, dims, count, vecs)
             VALUES (?1, 'm', 'an old hash', 2, 1, x'0102')",
            [id],
        )
        .unwrap();
    }
    let report = run(&path, true);
    assert_eq!(report.exit_code(), 0, "{}", report.render());
    let check = report
        .checks
        .iter()
        .find(|c| c.name == "vectors_have_documents")
        .unwrap();
    assert!(
        check.reason.contains("pending re-embedding"),
        "{}",
        check.reason
    );
}

#[test]
fn the_json_shape_is_stable() {
    let (_dir, path) = healthy();
    let json = serde_json::to_string_pretty(&run(&path, true)).unwrap();
    let mut normalized = json.replace(env!("CARGO_PKG_VERSION"), "VERSION");
    if cfg!(windows) {
        normalized = normalized.replace("named pipe probe", "local socket probe");
    }
    insta::assert_snapshot!(normalized);
    let report = run(&path, false);
    let json = serde_json::to_value(&report).unwrap();
    let keys: Vec<_> = json.as_object().unwrap().keys().cloned().collect();
    assert_eq!(
        keys,
        ["checks", "counters", "exit_code", "status", "version"]
    );
    let check_keys: Vec<_> = json["checks"][0]
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(check_keys, ["name", "next_step", "reason", "status"]);
}

#[test]
fn offline_checks_are_untested_without_affecting_status() {
    let (_dir, path) = healthy();
    let report = doctor::run(
        &path,
        Options {
            providers: vec![furrowly_core::config::ProviderSummary {
                name: "brave",
                detail: "api key configured".into(),
                key_configured: true,
            }],
            ..Default::default()
        },
    );
    assert_eq!(report.exit_code(), 0);
    assert_eq!(report.status, Status::Ok);
    for name in ["core_socket", "provider_probe", "provider_breaker"] {
        assert_eq!(status_of(&report, name), Status::Untested);
    }
    let provider = report
        .checks
        .iter()
        .find(|c| c.name == "providers")
        .unwrap();
    assert_eq!(provider.status, Status::Ok);
    assert_eq!(provider.reason, "brave: api key configured");
}

#[test]
fn a_keyed_provider_without_a_key_is_degraded_not_ok() {
    let (_dir, path) = healthy();
    let providers = |brave_key: bool| {
        vec![
            furrowly_core::config::ProviderSummary {
                name: "brave",
                detail: if brave_key {
                    "api key configured"
                } else {
                    "api key missing"
                }
                .into(),
                key_configured: brave_key,
            },
            // Marginalia has a public fallback key, so it never needs one.
            furrowly_core::config::ProviderSummary {
                name: "marginalia",
                detail: "public key".into(),
                key_configured: false,
            },
        ]
    };
    let report = doctor::run(
        &path,
        Options {
            providers: providers(false),
            ..Default::default()
        },
    );
    assert_eq!(status_of(&report, "providers"), Status::Degraded);
    assert_eq!(report.exit_code(), 1);
    let report = doctor::run(
        &path,
        Options {
            providers: providers(true),
            ..Default::default()
        },
    );
    assert_eq!(status_of(&report, "providers"), Status::Ok);
}

#[test]
fn the_model_worker_is_checked_for_semantic_search_alone() {
    let (_dir, path) = healthy();
    let report = doctor::run(
        &path,
        Options {
            semantic_model: Some("minilm-l6-embed-int8".into()),
            ..Default::default()
        },
    );
    let check = report
        .checks
        .iter()
        .find(|c| c.name == "models_workers")
        .unwrap();
    assert!(check.reason.contains("model worker"), "{}", check.reason);
}

#[test]
fn a_missing_browser_override_is_degraded() {
    let (_dir, path) = healthy();
    let report = doctor::run(
        &path,
        Options {
            probe_browser: true,
            browser_executable: Some("/nonexistent/furrowly-test-browser".into()),
            ..Default::default()
        },
    );
    assert_eq!(status_of(&report, "browser"), Status::Degraded);
}

#[test]
fn missing_vectors_and_models_are_degraded() {
    let (_dir, path) = healthy();
    let report = doctor::run(
        &path,
        Options {
            semantic_model: Some("minilm-l6-embed-int8".into()),
            rerank_model: Some("minilm-l6-int8".into()),
            ..Default::default()
        },
    );
    assert_eq!(status_of(&report, "vector_backlog"), Status::Degraded);
    assert_eq!(status_of(&report, "models_workers"), Status::Degraded);
    assert_eq!(report.exit_code(), 1);
}

#[test]
fn budget_probe_and_breaker_are_degraded() {
    let (_dir, path) = healthy();
    let report = doctor::run(
        &path,
        Options {
            storage_budget_bytes: 1,
            network_probe: Some(vec![doctor::ProbeOutcome {
                name: "brave".into(),
                ok: false,
                reason: "unavailable".into(),
            }]),
            breaker_states: Some(vec![furrowly_core::provider::BreakerState {
                name: "brave".into(),
                state: "open",
                cooldown_remaining_secs: 10,
                auth_failed: false,
            }]),
            ..Default::default()
        },
    );
    for name in ["storage_budget", "provider_probe", "provider_breaker"] {
        assert_eq!(status_of(&report, name), Status::Degraded);
    }
}

#[test]
fn supplied_counters_are_reported() {
    let (_dir, path) = healthy();
    let counters = furrowly_core::observability::CountersSnapshot {
        source: "core".into(),
        cache_hits: 3,
        cache_misses: 1,
        cache_hit_ratio: Some(0.75),
        ..Default::default()
    };
    let report = doctor::run(
        &path,
        Options {
            counters: Some(counters),
            ..Default::default()
        },
    );
    assert_eq!(report.counters.cache_hit_ratio, Some(0.75));
    assert!(
        report
            .render()
            .contains("counters (core): cache-hit ratio 75.0% (3/4)")
    );
}

#[test]
fn queued_jobs_are_counted_without_a_core() {
    let (_dir, path) = healthy();
    raw(&path)
        .execute_batch(
            "INSERT INTO jobs (id, kind, status, request, max_items, created_at, updated_at)
         VALUES ('j1', 'crawl', 'queued', '{}', 1, 1, 1);",
        )
        .unwrap();
    let report = run(&path, false);
    let check = report
        .checks
        .iter()
        .find(|c| c.name == "job_queue")
        .unwrap();
    assert_eq!(check.status, Status::Ok);
    assert!(check.reason.contains("queued 1, running 0"));
    assert_eq!(report.exit_code(), 0);
    let report = doctor::run(
        &path,
        Options {
            core_running: true,
            ..Default::default()
        },
    );
    assert_eq!(status_of(&report, "job_queue"), Status::Ok);
}

#[test]
fn vectors_of_another_model_revision_are_pending_not_corruption() {
    let (_dir, path) = healthy();
    {
        let conn = raw(&path);
        let (id, hash): (i64, String) = conn
            .query_row(
                "SELECT id, content_hash FROM documents ORDER BY id LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        // The current chunker and a known model, but a revision this build does not pin.
        conn.execute(
            "INSERT INTO doc_vectors (doc_id, model, content_hash, dims, count, vecs,
                                      model_version, chunker_version)
             VALUES (?1, 'minilm-l6-embed-int8', ?2, 384, 1, x'00', 'oldrevision', ?3)",
            rusqlite::params![id, hash, furrowly_core::chunk::CHUNKER_VERSION],
        )
        .unwrap();
    }
    let report = run(&path, true);
    assert_eq!(report.exit_code(), 0, "{}", report.render());
    let check = report
        .checks
        .iter()
        .find(|c| c.name == "vectors_have_documents")
        .unwrap();
    assert!(
        check.reason.contains("1 vectors are pending"),
        "{}",
        check.reason
    );
}

#[tokio::test]
async fn the_probe_never_sends_a_key_to_a_redirect_target_or_prints_a_url() {
    use furrowly_core::config::ProviderConfig;
    use furrowly_core::fetch::{FetchLimits, Fetcher};
    use wiremock::matchers::any;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let target = MockServer::start().await;
    Mock::given(any())
        .respond_with(ResponseTemplate::new(200))
        .mount(&target)
        .await;
    let origin = MockServer::start().await;
    Mock::given(any())
        .respond_with(
            ResponseTemplate::new(302)
                .insert_header("location", format!("{}/stolen", target.uri())),
        )
        .mount(&origin)
        .await;
    let fetcher = Fetcher::new(FetchLimits {
        allow_private: true,
        ..Default::default()
    })
    .unwrap();
    let providers = [
        ProviderConfig::Marginalia {
            api_key: Some("FAKEKEY-not-real".into()),
            base_url: Some(origin.uri()),
        },
        // A SearXNG URL whose query carries a secret, and nothing listening there.
        ProviderConfig::Searxng {
            base_url: "http://127.0.0.1:9/?api_key=FAKEKEY-not-real".into(),
        },
    ];
    let outcomes = doctor::probe_providers(&providers, &fetcher).await;
    assert!(
        target.received_requests().await.unwrap().is_empty(),
        "a redirect was followed with the provider key"
    );
    for outcome in &outcomes {
        assert!(!outcome.ok, "{outcome:?}");
        assert!(!outcome.reason.contains("FAKEKEY"), "{outcome:?}");
        assert!(!outcome.reason.contains("api_key"), "{outcome:?}");
    }
}
