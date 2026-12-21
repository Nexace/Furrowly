//! Upgrade tests: databases written by past builds (one fixture per `PRAGMA user_version` 1 to 8,
//! built from the commit that last wrote that version, with synthetic documents only) must open
//! with the current code, keep their data and keep working.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use furrowly_core::eval::Url;
use furrowly_core::eval::search_docs;
use furrowly_core::eval::{DocSource, NewDocument, Store};
use rusqlite::Connection;

const CURRENT_VERSION: i64 = 10;
const ALPHA: &str = "https://docs.synth.test/alpha";
const FIXTURE_DOCS: i64 = 5;
const FIXTURE_PASSAGES: i64 = 11;
/// Links in every fixture: stored for v7 and v8, backfilled from the Markdown for v1 to v6.
const FIXTURE_LINKS: u64 = 6;

fn url(text: &str) -> Url {
    Url::parse(text).unwrap()
}

/// Copies `tests/fixtures/db/v<n>.sqlite` into a temp dir so the original is never touched.
fn fixture(n: i64) -> (tempfile::TempDir, PathBuf) {
    let src = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/db")
        .join(format!("v{n}.sqlite"));
    let dir = tempfile::tempdir().unwrap();
    let dst = dir.path().join("store.db");
    std::fs::copy(&src, &dst).unwrap();
    (dir, dst)
}

fn raw(path: &Path) -> Connection {
    Connection::open(path).unwrap()
}

fn user_version(conn: &Connection) -> i64 {
    conn.query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap()
}

/// Everything a build before the upgrade stored, in a form comparable across schema versions.
#[derive(Debug, PartialEq)]
struct Snapshot {
    /// url -> (title, markdown, fetched_at, pinned)
    docs: BTreeMap<String, (String, String, i64, i64)>,
    /// (url, ordinal, text)
    passages: Vec<(String, i64, String)>,
    /// Row counts of every table that exists, except the FTS index and its shadow tables.
    counts: BTreeMap<String, i64>,
    history: Vec<(String, String, i64)>,
    /// url -> content_hash
    hashes: BTreeMap<String, String>,
    /// Every row of the tables that hold user settings and crawl state, which no step rewrites.
    settings: BTreeMap<String, Vec<String>>,
}

const SETTINGS_TABLES: [&str; 7] = [
    "domain_rules",
    "topics",
    "domains",
    "feeds",
    "bandwidth",
    "hosts",
    "feedback",
];

fn has_table(conn: &Connection, name: &str) -> bool {
    conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
        [name],
        |r| r.get::<_, i64>(0),
    )
    .unwrap()
        > 0
}

fn snapshot(conn: &Connection) -> Snapshot {
    let has_pins = conn.prepare("SELECT pinned FROM documents LIMIT 1").is_ok();
    let sql = if has_pins {
        "SELECT url, title, markdown, fetched_at, pinned FROM documents"
    } else {
        "SELECT url, title, markdown, fetched_at, 0 FROM documents"
    };
    let docs = conn
        .prepare(sql)
        .unwrap()
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?),
            ))
        })
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let passages = conn
        .prepare(
            "SELECT d.url, p.ordinal, p.text FROM passages p JOIN documents d ON d.id = p.doc_id
             ORDER BY d.url, p.ordinal",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let names: Vec<String> = conn
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
             AND name NOT LIKE 'passages_fts%'",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let counts = names
        .into_iter()
        .map(|name| {
            let n = conn
                .query_row(&format!("SELECT COUNT(*) FROM \"{name}\""), [], |r| {
                    r.get(0)
                })
                .unwrap();
            (name, n)
        })
        .collect();
    let history = if has_table(conn, "history") {
        conn.prepare("SELECT query, mode, at FROM history ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    } else {
        Vec::new()
    };
    let hashes = conn
        .prepare("SELECT url, content_hash FROM documents")
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    let settings = SETTINGS_TABLES
        .into_iter()
        .filter(|t| has_table(conn, t))
        .map(|t| {
            let mut stmt = conn.prepare(&format!("SELECT * FROM {t}")).unwrap();
            let cols = stmt.column_count();
            let mut rows: Vec<String> = stmt
                .query_map([], |r| {
                    Ok((0..cols)
                        .map(|i| format!("{:?}", r.get_ref(i).unwrap()))
                        .collect::<Vec<_>>()
                        .join("|"))
                })
                .unwrap()
                .map(Result::unwrap)
                .collect();
            rows.sort();
            (t.to_owned(), rows)
        })
        .collect();
    Snapshot {
        hashes,
        settings,
        docs,
        passages,
        counts,
        history,
    }
}

fn hit_urls(store: &Store, query: &str) -> Vec<String> {
    let mut urls: Vec<String> = search_docs(store, query, 10)
        .unwrap()
        .into_iter()
        .map(|h| h.url.to_string())
        .collect();
    urls.sort();
    urls
}

fn check_upgrade(n: i64) {
    let (_dir, path) = fixture(n);

    let before = {
        let conn = raw(&path);
        assert_eq!(user_version(&conn), n, "fixture v{n} has the wrong version");
        snapshot(&conn)
    };
    assert_eq!(before.docs.len() as i64, FIXTURE_DOCS);
    assert_eq!(before.passages.len() as i64, FIXTURE_PASSAGES);

    let mut store = Store::open(&path).unwrap();

    let conn = raw(&path);
    assert_eq!(user_version(&conn), CURRENT_VERSION);
    let after = snapshot(&conn);
    assert_eq!(after.docs, before.docs, "documents changed (v{n})");
    assert_eq!(after.passages, before.passages, "passages changed (v{n})");
    assert_eq!(after.history, before.history, "history changed (v{n})");
    assert_eq!(after.hashes, before.hashes, "content hashes changed (v{n})");
    for (table, rows) in &before.settings {
        assert_eq!(&after.settings[table], rows, "{table} changed (v{n})");
    }
    for (table, count) in &before.counts {
        assert_eq!(
            after.counts.get(table),
            Some(count),
            "table {table} lost rows (v{n})"
        );
    }
    if n >= 2 {
        let pinned: Vec<&String> = after
            .docs
            .iter()
            .filter(|(_, v)| v.3 == 1)
            .map(|(u, _)| u)
            .collect();
        assert_eq!(
            pinned,
            [ALPHA, "https://wiki.synth.test/delta"],
            "pins (v{n})"
        );
    }
    if n >= 6 {
        assert_eq!(after.history.len(), 3);
    }
    assert_eq!(
        conn.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    let violations: i64 = conn
        .prepare("PRAGMA foreign_key_check")
        .unwrap()
        .query_map([], |_| Ok(()))
        .unwrap()
        .count() as i64;
    assert_eq!(violations, 0, "foreign key violations (v{n})");
    if n >= 5 {
        // The version 8 step rebuilds the jobs tables; job_items must still point at `jobs`.
        let parent: String = conn
            .query_row(
                "SELECT \"table\" FROM pragma_foreign_key_list('job_items')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(parent, "jobs");
        assert!(has_table(&conn, "monitors") && has_table(&conn, "audit_log"));
    }

    // The doctor agrees, in its deepest mode.
    let report = furrowly_core::eval::run_doctor(
        &path,
        furrowly_core::eval::DoctorOptions {
            deep: true,
            core_running: false,
            ..Default::default()
        },
    );
    assert_eq!(
        report.exit_code(),
        0,
        "doctor after upgrade (v{n}): {}",
        report.render()
    );

    // The index answers queries, including the CJK text the version 3 step re-segments.
    let status = store.status(0).unwrap();
    assert_eq!(status.documents as i64, FIXTURE_DOCS);
    assert_eq!(status.passages as i64, FIXTURE_PASSAGES);
    assert_eq!(hit_urls(&store, "zorbelflux"), [ALPHA]);
    assert_eq!(
        hit_urls(&store, "quillmarsh"),
        [ALPHA, "https://docs.synth.test/beta"]
    );
    assert_eq!(
        hit_urls(&store, "动力"),
        ["https://cjk.synth.test/propeller"],
        "CJK search (v{n})"
    );

    // The link graph: backfilled by the version 7 step for older fixtures, rebuilt idempotently.
    let link_rows = |conn: &Connection| -> i64 {
        conn.query_row("SELECT COUNT(*) FROM links", [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(
        link_rows(&conn) as u64,
        FIXTURE_LINKS,
        "links after open (v{n})"
    );
    let related = store.related(&url(ALPHA), 10).unwrap();
    assert_eq!(related.outbound.len(), 2);
    assert_eq!(related.inbound.len(), 3);
    for _ in 0..2 {
        assert_eq!(store.rebuild_links().unwrap(), FIXTURE_LINKS);
        assert_eq!(link_rows(&conn) as u64, FIXTURE_LINKS);
    }

    // A new document is stored and found.
    let passages = vec!["The snorplewick gauge reads in furlongs.".to_string()];
    store
        .upsert(&NewDocument {
            url: url("https://docs.synth.test/new"),
            title: "Fresh page".into(),
            markdown: "# Fresh\n".into(),
            text: passages.join("\n"),
            passages,
            fetched_at: 1_800_000_000,
            source: DocSource::AgentFetch,
        })
        .unwrap();
    assert_eq!(
        hit_urls(&store, "snorplewick"),
        ["https://docs.synth.test/new"]
    );
    assert_eq!(store.status(0).unwrap().documents as i64, FIXTURE_DOCS + 1);

    // Opening again, with the first handle still open and after closing it, changes nothing.
    let second = Store::open(&path).unwrap();
    drop(second);
    drop(store);
    let store = Store::open(&path).unwrap();
    assert_eq!(user_version(&conn), CURRENT_VERSION);
    assert_eq!(store.status(0).unwrap().documents as i64, FIXTURE_DOCS + 1);
    assert_eq!(link_rows(&conn) as u64, FIXTURE_LINKS);
    assert_eq!(hit_urls(&store, "zorbelflux"), [ALPHA]);
}

macro_rules! upgrade_tests {
    ($($name:ident: $n:expr),* $(,)?) => {
        $(#[test] fn $name() { check_upgrade($n); })*
    };
}

upgrade_tests! {
    opens_v1_database: 1,
    opens_v2_database: 2,
    opens_v3_database: 3,
    opens_v4_database: 4,
    opens_v5_database: 5,
    opens_v6_database: 6,
    opens_v7_database: 7,
    opens_v8_database: 8,
}

#[test]
fn upgrade_v9_to_v10_preserves_keys_and_jobs() {
    let (_dir, path) = fixture(8);
    let conn = raw(&path);
    conn.execute_batch("ALTER TABLE doc_vectors ADD COLUMN model_version TEXT NOT NULL DEFAULT '';
        ALTER TABLE doc_vectors ADD COLUMN chunker_version INTEGER NOT NULL DEFAULT 0;
        PRAGMA user_version=9;
        INSERT INTO api_keys (id,name,key_hash,scopes,created_at) VALUES ('key','test',x'01','search',1);
        INSERT INTO jobs (id,kind,status,request,max_items,created_at,updated_at,owner)
          VALUES ('job','batch_scrape','running','{}',2,1,1,'key');
        INSERT INTO job_items (job_id,seq,url,status) VALUES
          ('job',0,'https://example.test/one','pending'), ('job',1,'https://example.test/two','running');").unwrap();
    drop(conn);
    let _store = Store::open(&path).unwrap();
    let conn = raw(&path);
    assert_eq!(user_version(&conn), 10);
    let key: (String, Option<i64>) = conn
        .query_row(
            "SELECT name,expires_at FROM api_keys WHERE id='key'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(key, ("test".into(), None));
    let job: (String, i64, String) = conn
        .query_row(
            "SELECT status,recoveries,owner FROM jobs WHERE id='job'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(job, ("running".into(), 0, "key".into()));
    assert_eq!(
        conn.query_row(
            "SELECT count(*) FROM job_items WHERE job_id='job'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        2
    );
    assert_eq!(
        conn.query_row("SELECT count(*) FROM excluded_domains", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
}

/// Documents in the generated database for the timing test.
const TIMING_DOCS: i64 = 20_000;
/// The migration of [`TIMING_DOCS`] documents must finish within this; see the measured figures
/// in the Phase 8 report.
const TIMING_LIMIT: Duration = Duration::from_secs(30);

/// Fills a v1 database (the oldest, so every later step has work to do) with synthetic pages
/// shaped like real ones: about 1.5 KB of Markdown, three passages and two links each.
fn generate_v1(path: &Path, docs: i64) {
    let mut conn = raw(path);
    let tx = conn.transaction().unwrap();
    {
        let mut doc = tx
            .prepare(
                "INSERT INTO documents (id, url, title, markdown, content_hash, source, fetched_at,
                 last_accessed) VALUES (?1, ?2, ?3, ?4, ?5, 'agent_fetch', ?6, ?6)",
            )
            .unwrap();
        let mut passage = tx
            .prepare("INSERT INTO passages (id, doc_id, ordinal, text) VALUES (?1, ?2, ?3, ?4)")
            .unwrap();
        let mut fts = tx
            .prepare("INSERT INTO passages_fts (rowid, title, text) VALUES (?1, ?2, ?3)")
            .unwrap();
        for id in 1000..1000 + docs {
            let host = id % 400;
            let title = format!("Synthetic page {id} about topic{}", id % 97);
            let markdown = format!(
                "# {title}\n\nSee [next](https://h{host}.synth.test/p{}) and [other](/p{}).\n\n{}",
                id + 1,
                id + 2,
                "Lorem ipsum dolor sit amet, consectetur adipiscing elit. ".repeat(24)
            );
            doc.execute(rusqlite::params![
                id,
                format!("https://h{host}.synth.test/p{id}"),
                title,
                markdown,
                format!("hash{id}"),
                1_700_000_000 + id
            ])
            .unwrap();
            for ordinal in 0..3 {
                let pid = id * 3 + ordinal;
                let text = format!(
                    "Passage {ordinal} of page {id}: word{} word{} {}",
                    id % 1000,
                    pid % 313,
                    "lorem ipsum dolor sit amet ".repeat(12)
                );
                passage
                    .execute(rusqlite::params![pid, id, ordinal, text])
                    .unwrap();
                fts.execute(rusqlite::params![pid, title, text]).unwrap();
            }
        }
    }
    tx.commit().unwrap();
}

#[test]
fn migrating_a_large_v1_database_finishes_in_time() {
    let (_dir, path) = fixture(1);
    generate_v1(&path, TIMING_DOCS);
    let size = std::fs::metadata(&path).unwrap().len();

    let started = Instant::now();
    let store = Store::open(&path).unwrap();
    let elapsed = started.elapsed();

    let documents = store.status(0).unwrap().documents as i64;
    eprintln!(
        "v1 -> v8 migration: {} documents, {} MB, {:.1} s ({:.1} s per 10k documents)",
        documents,
        size / 1_000_000,
        elapsed.as_secs_f64(),
        elapsed.as_secs_f64() * 10_000.0 / documents as f64
    );
    assert_eq!(documents, TIMING_DOCS + FIXTURE_DOCS);
    assert_eq!(user_version(&raw(&path)), CURRENT_VERSION);
    assert!(
        elapsed < TIMING_LIMIT,
        "migration took {elapsed:?}, limit {TIMING_LIMIT:?}"
    );
    assert!(!hit_urls(&store, "topic5").is_empty());
}

/// A v8 index with vectors made before the generation columns existed: the rows stay, count as
/// stale (back in the backlog, never ranked) and a rerun of the step changes nothing.
#[test]
fn v8_vectors_survive_as_stale() {
    use furrowly_core::eval::{BYTES_PER_VECTOR, DIMS};
    let (_dir, path) = fixture(8);
    let hashes: Vec<(i64, String)> = {
        let conn = raw(&path);
        conn.prepare("SELECT id, content_hash FROM documents ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    };
    {
        let conn = raw(&path);
        for (id, hash) in &hashes {
            // The v8 column set: no model version, no chunker version.
            let mut blob = vec![0_u8; BYTES_PER_VECTOR];
            blob[4] = 127;
            conn.execute(
                "INSERT INTO doc_vectors (doc_id, model, content_hash, dims, count, vecs)
                 VALUES (?1, 'minilm-l6-embed-int8', ?2, ?3, 1, ?4)",
                rusqlite::params![id, hash, DIMS as i64, blob],
            )
            .unwrap();
        }
    }
    let store = Store::open(&path).unwrap();
    let conn = raw(&path);
    assert_eq!(user_version(&conn), 10);
    let rows = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
    assert_eq!(rows("SELECT count(*) FROM doc_vectors"), FIXTURE_DOCS);
    assert_eq!(
        rows("SELECT count(*) FROM doc_vectors WHERE model_version = '' AND chunker_version = 0"),
        FIXTURE_DOCS
    );
    // Same content hash, but the generation is unknown: every document is pending, none ranks.
    let model = "minilm-l6-embed-int8";
    assert_eq!(
        store.embed_backlog_count(model).unwrap() as i64,
        FIXTURE_DOCS
    );
    let mut query = vec![0.0_f32; DIMS];
    query[0] = 1.0;
    assert!(
        store
            .vector_search(model, &query, 10, None)
            .unwrap()
            .is_empty()
    );
    drop(store);
    assert_eq!(
        Store::open(&path)
            .unwrap()
            .embed_backlog_count(model)
            .unwrap() as i64,
        FIXTURE_DOCS
    );
    assert_eq!(rows("SELECT count(*) FROM doc_vectors"), FIXTURE_DOCS);
}

/// The doctor never migrates, and a pre-v9 index has no generation columns: the backlog check
/// must not turn that into a FAILED "damaged index" with advice to discard it.
#[test]
fn doctor_on_a_v8_index_with_semantic_search_is_not_failed() {
    let (_dir, path) = fixture(8);
    let report = furrowly_core::eval::run_doctor(
        &path,
        furrowly_core::eval::DoctorOptions {
            semantic_model: Some("minilm-l6-embed-int8".into()),
            ..Default::default()
        },
    );
    let check = report
        .checks
        .iter()
        .find(|c| c.name == "vector_backlog")
        .unwrap();
    assert_ne!(
        check.status,
        furrowly_core::eval::DoctorStatus::Failed,
        "{}",
        report.render()
    );
    assert!(
        !report.render().contains("furrowly restore"),
        "{}",
        report.render()
    );
    assert_eq!(user_version(&raw(&path)), 8, "doctor must not migrate");
}
