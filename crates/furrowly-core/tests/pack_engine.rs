//! Pack export, inspection and import through the engine. Two engines, each with its own
//! data dir; documents are seeded straight into the store, so nothing touches the network.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use furrowly_core::chunk::chunk;
use furrowly_core::config::Config;
use furrowly_core::docs::{DocsError, Ecosystem, PackageRef, PackageSpec, parse_spec};
use furrowly_core::engine::{Engine, EngineError, EngineOptions};
use furrowly_core::pack::engine::PackSelection;
use furrowly_core::pack::read::read_manifest;
use furrowly_core::pack::write::PackMeta;
use furrowly_core::pack::{
    DOCUMENTS_PATH, IMPORT_BATCH, MANIFEST_PATH, PackDocument, PackError, PackManifest,
    estimated_db_bytes,
};
use furrowly_core::schedule::ManualClock;
use furrowly_core::store::{DocSource, NewDocument, Store};
use furrowly_core::worker::Isolation;
use rusqlite::{Connection, OpenFlags};
use tempfile::TempDir;
use url::Url;

const NOW: i64 = 1_700_000_000;
const SOURCE: &str = "docs.rs rustdoc-json v57";
const GEARBOX: &str = "https://docs.rs/demo/1.0.0/demo/";
const FLYWHEEL: &str = "https://docs.rs/demo/1.0.0/demo/struct.Widget.html";
const SPROCKET: &str = "https://docs.rs/demo/1.0.0/demo/fn.spin.html";
const TURBINE: &str = "https://docs.rs/demo/2.0.0/demo/";
const NOTES_A: &str = "https://example.com/notes/a";
const NOTES_B: &str = "https://example.com/notes/b";
const EXTRA: &str = "https://docs.rs/demo/1.0.0/demo/struct.Extra.html";

struct Env {
    engine: Engine,
    dir: TempDir,
}

impl Env {
    /// An engine over a fresh data dir, after `seed` has filled its store.
    async fn open(seed: impl FnOnce(&mut Store), tweak: impl FnOnce(&mut Config)) -> Env {
        let dir = TempDir::new().unwrap();
        let mut config = Config {
            data_dir: dir.path().to_path_buf(),
            ..Config::default()
        };
        tweak(&mut config);
        fs::create_dir_all(config.db_path().parent().unwrap()).unwrap();
        {
            let mut store = Store::open(&config.db_path()).unwrap();
            seed(&mut store);
        }
        let engine = Engine::open_with_options(
            config,
            EngineOptions {
                isolation: Isolation::InProcess,
                clock: Arc::new(ManualClock::new(NOW)),
                ..EngineOptions::default()
            },
        )
        .await
        .unwrap();
        Env { engine, dir }
    }

    /// The source engine: demo 1.0.0 (three documents), demo 2.0.0 (one) and two plain pages.
    async fn source() -> Env {
        Env::open(seed_source, |_| {}).await
    }

    async fn empty() -> Env {
        Env::open(|_| {}, |_| {}).await
    }

    fn db_path(&self) -> std::path::PathBuf {
        Config {
            data_dir: self.dir.path().to_path_buf(),
            ..Config::default()
        }
        .db_path()
    }

    fn sql(&self) -> Connection {
        Connection::open_with_flags(self.db_path(), OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap()
    }

    fn markdown_of(&self, url: &str) -> Option<String> {
        self.sql()
            .query_row(
                "SELECT markdown FROM documents WHERE url = ?1",
                [url],
                |r| r.get(0),
            )
            .ok()
    }

    fn packs(&self) -> Vec<(String, String, String, i64)> {
        let conn = self.sql();
        let mut stmt = conn
            .prepare("SELECT name, pack_version, pack_id, documents FROM packs ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    async fn documents(&self) -> u64 {
        self.engine.status().await.unwrap().documents
    }

    async fn passages_of(&self, spec: &str, query: &str) -> Vec<String> {
        self.engine
            .search_docs(&spec_of(spec), query, None, 4_000, 10)
            .await
            .unwrap()
            .passages
            .into_iter()
            .map(|p| p.text)
            .collect()
    }

    /// Writes a pack of `sel` to `name` in a scratch dir of its own.
    async fn export(
        &self,
        name: &str,
        sel: PackSelection,
    ) -> (
        TempDir,
        std::path::PathBuf,
        furrowly_core::pack::write::WriteReport,
    ) {
        let out_dir = TempDir::new().unwrap();
        let out = out_dir.path().join(name);
        let report = self.engine.export_pack(&out, meta(), sel).await.unwrap();
        (out_dir, out, report)
    }
}

fn spec_of(s: &str) -> PackageSpec {
    parse_spec(s).unwrap()
}

fn meta() -> PackMeta {
    PackMeta {
        name: "demo-pack".into(),
        title: "Demo pack".into(),
        description: "Docs for the demo crate.".into(),
        pack_version: "1.0.0".into(),
        author: None,
        license: None,
        created_at: NOW,
    }
}

fn demo(version: &str) -> PackageRef {
    PackageRef {
        ecosystem: Ecosystem::Crates,
        name: "demo".into(),
        version: version.into(),
    }
}

fn new_doc(url: &str, markdown: &str, source: DocSource) -> NewDocument {
    NewDocument {
        url: Url::parse(url).unwrap(),
        title: format!("Title of {url}"),
        markdown: markdown.to_owned(),
        text: markdown.to_owned(),
        passages: chunk(markdown),
        fetched_at: NOW,
        source,
    }
}

fn seed_source(store: &mut Store) {
    let v1 = store
        .upsert_batch(&[
            new_doc(
                GEARBOX,
                "# demo\n\nThe demo crate spins a gearbox.\n\nIt also exports a Widget.",
                DocSource::Explicit,
            ),
            new_doc(
                FLYWHEEL,
                "# Widget\n\nA Widget stores a flywheel.",
                DocSource::Explicit,
            ),
            new_doc(
                SPROCKET,
                "# spin\n\nspin turns a sprocket.",
                DocSource::Explicit,
            ),
        ])
        .unwrap();
    let id = store
        .upsert_package(&demo("1.0.0"), SOURCE, "https://docs.rs/demo/1.0.0/")
        .unwrap();
    store.link_docs(id, &v1).unwrap();

    let v2 = store
        .upsert_batch(&[new_doc(
            TURBINE,
            "# demo 2\n\nVersion two spins a turbine.",
            DocSource::Explicit,
        )])
        .unwrap();
    let id = store
        .upsert_package(&demo("2.0.0"), SOURCE, "https://docs.rs/demo/2.0.0/")
        .unwrap();
    store.link_docs(id, &v2).unwrap();

    store
        .upsert_batch(&[
            new_doc(
                NOTES_A,
                "# Notes\n\nA note about marmalade.",
                DocSource::AgentFetch,
            ),
            new_doc(
                NOTES_B,
                "# More notes\n\nA note about quince.",
                DocSource::AgentFetch,
            ),
        ])
        .unwrap();
}

fn all() -> PackSelection {
    PackSelection {
        all: true,
        ..PackSelection::default()
    }
}

fn packages(specs: &[&str]) -> PackSelection {
    PackSelection {
        packages: specs.iter().map(|s| spec_of(s)).collect(),
        ..PackSelection::default()
    }
}

fn pack_error(e: EngineError) -> PackError {
    match e {
        EngineError::Pack(e) => e,
        other => panic!("expected a pack error, got {other:?}"),
    }
}

/// A pack with exactly `lines` as `documents.jsonl`, listing `base`'s packages. The manifest
/// matches the lines (count, size, blake3) unless `wrong_hash` is set.
fn forge(out: &Path, base: &PackManifest, lines: &[String], wrong_hash: bool) {
    let mut docs = Vec::new();
    for line in lines {
        docs.extend_from_slice(line.as_bytes());
        docs.push(b'\n');
    }
    let mut manifest = base.clone();
    manifest.documents = lines.len() as u64;
    manifest.uncompressed_bytes = docs.len() as u64;
    manifest.files[0].bytes = docs.len() as u64;
    manifest.files[0].blake3 = if wrong_hash {
        "0".repeat(64)
    } else {
        blake3::hash(&docs).to_hex().to_string()
    };
    let manifest_bytes = serde_json::to_vec(&manifest).unwrap();

    let mut tar = tar::Builder::new(Vec::new());
    for (name, data) in [
        (MANIFEST_PATH, &manifest_bytes[..]),
        (DOCUMENTS_PATH, &docs[..]),
    ] {
        let mut header = tar::Header::new_ustar();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(NOW as u64);
        tar.append_data(&mut header, name, data).unwrap();
    }
    let tar = tar.into_inner().unwrap();
    fs::write(out, zstd::encode_all(&tar[..], 3).unwrap()).unwrap();
}

fn line(url: &str, package: Option<&PackageRef>) -> String {
    serde_json::to_string(&PackDocument {
        url: url.into(),
        title: "t".into(),
        markdown: "# t\n\nforged".into(),
        text: "forged".into(),
        fetched_at: NOW,
        package: package.cloned(),
    })
    .unwrap()
}

#[tokio::test]
async fn export_then_import_into_fresh_engine() {
    let a = Env::source().await;
    let (_dir, out, report) = a
        .export("demo.fpack", packages(&["crates:demo@1.0.0"]))
        .await;
    assert_eq!(report.documents, 3);
    assert_eq!(report.path, out);

    let b = Env::empty().await;
    let imported = b.engine.import_pack(&out).await.unwrap();
    assert_eq!(imported.pack_id, report.pack_id);
    assert_eq!(imported.name, "demo-pack");
    assert_eq!(imported.pack_version, "1.0.0");
    assert_eq!(imported.imported, 3);
    assert_eq!(imported.skipped_existing, 0);
    assert_eq!(imported.packages, 1);
    assert!(!imported.over_budget);

    // Only the selected package travelled.
    assert_eq!(b.documents().await, 3);
    assert!(b.markdown_of(NOTES_A).is_none());
    assert!(b.markdown_of(TURBINE).is_none());

    for query in ["gearbox", "flywheel", "sprocket", "Widget"] {
        let on_a = a.passages_of("crates:demo@1.0.0", query).await;
        assert!(!on_a.is_empty(), "no hit for {query} on A");
        assert_eq!(on_a, b.passages_of("crates:demo@1.0.0", query).await);
    }
    assert_eq!(a.markdown_of(GEARBOX), b.markdown_of(GEARBOX));

    assert_eq!(
        b.packs(),
        [(
            "demo-pack".to_owned(),
            "1.0.0".to_owned(),
            report.pack_id,
            3
        )]
    );
}

#[tokio::test]
async fn export_selection_by_package_prefix_and_all() {
    let a = Env::source().await;
    let count = |report: &furrowly_core::pack::write::WriteReport| {
        let (manifest, _) = read_manifest(&report.path).unwrap();
        assert_eq!(manifest.documents, report.documents);
        (manifest.documents, manifest.packages.len())
    };

    // A spec without a version selects every indexed version.
    let (_d1, _, r) = a.export("a.fpack", packages(&["crates:demo"])).await;
    assert_eq!(count(&r), (4, 2));
    let (_d2, _, r) = a.export("b.fpack", packages(&["crates:demo@2.0.0"])).await;
    assert_eq!(count(&r), (1, 1));
    // Two specs naming the same package do not repeat its documents.
    let (_d3, _, r) = a
        .export("c.fpack", packages(&["crates:demo@2.0.0", "crates:demo"]))
        .await;
    assert_eq!(count(&r), (4, 2));

    let prefix = PackSelection {
        url_prefixes: vec!["https://example.com/notes/".into()],
        ..PackSelection::default()
    };
    let (_d4, _, r) = a.export("d.fpack", prefix.clone()).await;
    assert_eq!(count(&r), (2, 0));

    // Packages and prefixes add up.
    let both = PackSelection {
        packages: vec![spec_of("crates:demo@1.0.0")],
        ..prefix
    };
    let (_d5, _, r) = a.export("e.fpack", both).await;
    assert_eq!(count(&r), (5, 1));

    let (_d6, _, r) = a.export("f.fpack", all()).await;
    assert_eq!(count(&r), (6, 2));

    // A package that is not indexed is an error, not an empty pack.
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("none.fpack");
    let err = a
        .engine
        .export_pack(&out, meta(), packages(&["crates:nope"]))
        .await
        .unwrap_err();
    assert!(
        matches!(err, EngineError::Docs(DocsError::VersionNotFound(_))),
        "{err:?}"
    );
    let err = a
        .engine
        .export_pack(&out, meta(), packages(&["crates:demo@9.9.9"]))
        .await
        .unwrap_err();
    assert!(
        matches!(err, EngineError::Docs(DocsError::VersionNotFound(_))),
        "{err:?}"
    );
    assert!(!out.exists());

    // An existing file is never overwritten.
    let (_d7, existing, _) = a.export("g.fpack", all()).await;
    let before = fs::read(&existing).unwrap();
    let err = a
        .engine
        .export_pack(&existing, meta(), all())
        .await
        .unwrap_err();
    assert!(matches!(pack_error(err), PackError::Exists(_)));
    assert_eq!(fs::read(&existing).unwrap(), before);
}

#[tokio::test]
async fn export_requires_selector() {
    let a = Env::source().await;
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("empty.fpack");
    let err = a
        .engine
        .export_pack(&out, meta(), PackSelection::default())
        .await
        .unwrap_err();
    assert!(
        matches!(err, EngineError::Docs(DocsError::InvalidSpec(_))),
        "{err:?}"
    );
    assert!(!out.exists());
    assert_eq!(
        fs::read_dir(dir.path()).unwrap().count(),
        0,
        "no temp files"
    );
}

#[tokio::test]
async fn export_aborts_on_a_document_the_pack_would_refuse() {
    let a = Env::open(
        |store| {
            store
                .upsert_batch(&[
                    new_doc(NOTES_A, "# fine", DocSource::AgentFetch),
                    new_doc("http://127.0.0.1/secret", "# local", DocSource::AgentFetch),
                ])
                .unwrap();
        },
        |_| {},
    )
    .await;
    let dir = TempDir::new().unwrap();
    let out = dir.path().join("bad.fpack");
    let err = a.engine.export_pack(&out, meta(), all()).await.unwrap_err();
    assert!(matches!(pack_error(err), PackError::Malformed(_)));
    assert!(!out.exists());
    assert_eq!(
        fs::read_dir(dir.path()).unwrap().count(),
        0,
        "no temp files"
    );
}

#[tokio::test]
async fn import_does_not_overwrite_local_documents() {
    let a = Env::source().await;
    let (_dir, out, _) = a.export("all.fpack", all()).await;

    let b = Env::open(
        |store| {
            store
                .upsert_batch(&[new_doc(NOTES_A, "LOCAL COPY", DocSource::AgentFetch)])
                .unwrap();
        },
        |_| {},
    )
    .await;
    let touch = |env: &Env| -> (String, i64, i64, i64, String) {
        env.sql()
            .query_row(
                "SELECT markdown, access_count, last_accessed, fetched_at, source
                 FROM documents WHERE url = ?1",
                [NOTES_A],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap()
    };
    let before = touch(&b);

    let report = b.engine.import_pack(&out).await.unwrap();
    assert_eq!(report.skipped_existing, 1);
    assert_eq!(report.imported, 5);
    assert_eq!(b.documents().await, 6);
    // Untouched: same text, same source, no access counted.
    assert_eq!(touch(&b), before);
    assert_eq!(b.markdown_of(NOTES_A).as_deref(), Some("LOCAL COPY"));
    assert_eq!(
        b.markdown_of(NOTES_B).as_deref(),
        Some("# More notes\n\nA note about quince.")
    );
    // The package is registered with the documents it did get.
    assert_eq!(report.packages, 2);
}

#[tokio::test]
async fn reimport_same_pack_is_idempotent() {
    let a = Env::source().await;
    let (_dir, out, _) = a
        .export("demo.fpack", packages(&["crates:demo@1.0.0"]))
        .await;

    let b = Env::empty().await;
    let first = b.engine.import_pack(&out).await.unwrap();
    let status = b.engine.status().await.unwrap();
    let second = b.engine.import_pack(&out).await.unwrap();
    assert_eq!((first.imported, second.imported), (3, 3));
    assert_eq!(second.skipped_existing, 0);
    assert_eq!(second.packages, 1);

    let after = b.engine.status().await.unwrap();
    assert_eq!(after.documents, status.documents);
    assert_eq!(after.passages, status.passages);
    let found = b
        .engine
        .search_docs(&spec_of("crates:demo@1.0.0"), "gearbox", None, 4_000, 10)
        .await
        .unwrap();
    assert_eq!(found.package.unwrap().documents, 3);
}

#[tokio::test]
async fn import_honours_the_configured_history_retention() {
    let a = Env::source().await;
    let (_dir, out, _) = a
        .export("demo.fpack", packages(&["crates:demo@1.0.0"]))
        .await;

    // 0 turns the History retention pass off; the default of 90 days must not apply instead.
    let old_visit = "https://example.com/old-visit";
    let b = Env::open(
        |store| {
            let doc = new_doc(old_visit, "A page visited long ago.", DocSource::History);
            store.upsert_batch(&[doc]).unwrap();
        },
        |c| c.retention.history_unaccessed_days = 0,
    )
    .await;
    // An insert stamps the real clock; make the visit 400 days old on the engine's.
    let conn = Connection::open(b.db_path()).unwrap();
    conn.execute(
        "UPDATE documents SET last_accessed = ?1",
        [NOW - 400 * 86_400],
    )
    .unwrap();
    drop(conn);
    b.engine.import_pack(&out).await.unwrap();
    assert!(b.markdown_of(old_visit).is_some(), "evicted by the import");
}

#[tokio::test]
async fn import_over_budget_refused_with_sizes() {
    let a = Env::source().await;
    let (_dir, out, _) = a.export("all.fpack", all()).await;
    let (manifest, _) = read_manifest(&out).unwrap();

    let b = Env::open(|_| {}, |config| config.storage_budget_bytes = 1_000).await;
    let err = pack_error(b.engine.import_pack(&out).await.unwrap_err());
    match err {
        PackError::OverBudget {
            needed,
            available,
            budget,
        } => {
            assert_eq!(needed, estimated_db_bytes(&manifest));
            assert_eq!(budget, 1_000);
            assert_eq!(
                available, 0,
                "a database larger than the budget has no room"
            );
        }
        other => panic!("expected OverBudget, got {other:?}"),
    }
    assert_eq!(b.documents().await, 0);
    assert!(b.packs().is_empty());
}

#[tokio::test]
async fn invalid_pack_writes_nothing() {
    let a = Env::source().await;
    let (_dir, good, _) = a
        .export("demo.fpack", packages(&["crates:demo@1.0.0"]))
        .await;
    let (base, _) = read_manifest(&good).unwrap();
    let pkg = demo("1.0.0");
    let scratch = TempDir::new().unwrap();
    let b = Env::empty().await;

    // Three valid documents, then one the validator refuses.
    let mut lines: Vec<String> = [GEARBOX, FLYWHEEL, SPROCKET]
        .iter()
        .map(|u| line(u, Some(&pkg)))
        .collect();
    lines.push(line("file:///etc/passwd", None));
    let bad_last = scratch.path().join("bad-last.fpack");
    forge(&bad_last, &base, &lines, false);
    let err = pack_error(b.engine.import_pack(&bad_last).await.unwrap_err());
    assert!(matches!(err, PackError::Malformed(_)), "{err:?}");
    assert_eq!(b.documents().await, 0);
    assert!(b.packs().is_empty());

    // Every line is valid but the declared hash is wrong: only known after streaming.
    lines.pop();
    let bad_hash = scratch.path().join("bad-hash.fpack");
    forge(&bad_hash, &base, &lines, true);
    let err = pack_error(b.engine.import_pack(&bad_hash).await.unwrap_err());
    assert!(matches!(err, PackError::Integrity(_)), "{err:?}");
    assert_eq!(b.documents().await, 0);
    assert!(b.packs().is_empty());

    // More valid lines than one write batch: a single-pass import would already have stored
    // the first batch by the time the pack turns out to be bad.
    let mut many: Vec<String> = (0..IMPORT_BATCH + 10)
        .map(|i| line(&format!("https://example.com/gen/{i}"), None))
        .collect();
    let big_bad_hash = scratch.path().join("big-bad-hash.fpack");
    forge(&big_bad_hash, &base, &many, true);
    let err = pack_error(b.engine.import_pack(&big_bad_hash).await.unwrap_err());
    assert!(matches!(err, PackError::Integrity(_)), "{err:?}");
    assert_eq!(b.documents().await, 0);
    many.push(line("file:///etc/passwd", None));
    let big_bad_last = scratch.path().join("big-bad-last.fpack");
    forge(&big_bad_last, &base, &many, false);
    let err = pack_error(b.engine.import_pack(&big_bad_last).await.unwrap_err());
    assert!(matches!(err, PackError::Malformed(_)), "{err:?}");
    assert_eq!(b.documents().await, 0);
    assert!(b.packs().is_empty());

    // The same lines with an honest manifest import fine.
    let honest = scratch.path().join("honest.fpack");
    forge(&honest, &base, &lines, false);
    assert_eq!(b.engine.import_pack(&honest).await.unwrap().imported, 3);

    // Not a pack at all.
    let junk = scratch.path().join("junk.fpack");
    fs::write(&junk, b"hello").unwrap();
    assert!(b.engine.import_pack(&junk).await.is_err());
    assert!(b.engine.inspect_pack(&junk).await.is_err());
}

#[tokio::test]
async fn a_failure_in_a_later_batch_publishes_nothing() {
    let a = Env::source().await;
    let (_dir, good, _) = a
        .export("demo.fpack", packages(&["crates:demo@1.0.0"]))
        .await;
    let (base, _) = read_manifest(&good).unwrap();
    let pkg = demo("1.0.0");
    let scratch = TempDir::new().unwrap();
    let lines: Vec<String> = (0..IMPORT_BATCH + 1)
        .map(|i| line(&format!("https://example.com/gen/{i}"), Some(&pkg)))
        .collect();
    let pack = scratch.path().join("late-fail.fpack");
    forge(&pack, &base, &lines, false);

    let b = Env::empty().await;
    // The first batch succeeds inside the import transaction; the first document of the second
    // batch fails at the store (as a full disk or a busy database could).
    let conn = Connection::open(b.db_path()).unwrap();
    conn.execute_batch(&format!(
        "CREATE TRIGGER injected_failure BEFORE INSERT ON documents
         WHEN NEW.url = 'https://example.com/gen/{IMPORT_BATCH}'
         BEGIN SELECT RAISE(ABORT, 'injected failure'); END;"
    ))
    .unwrap();
    let err = pack_error(b.engine.import_pack(&pack).await.unwrap_err());
    assert!(matches!(err, PackError::Store(_)), "{err:?}");

    assert_eq!(b.documents().await, 0);
    assert!(b.packs().is_empty());
    let counts: (i64, i64, i64, i64, i64) = conn
        .query_row(
            "SELECT (SELECT count(*) FROM documents), (SELECT count(*) FROM passages),
                    (SELECT count(*) FROM passages_fts),
                    (SELECT count(*) FROM packages), (SELECT count(*) FROM package_docs)",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    assert_eq!(counts, (0, 0, 0, 0, 0));
}

#[tokio::test]
async fn inspect_verifies_without_writing() {
    let a = Env::source().await;
    let (dir, out, report) = a.export("all.fpack", all()).await;

    let b = Env::empty().await;
    let info = b.engine.inspect_pack(&out).await.unwrap();
    let (manifest, pack_id) = read_manifest(&out).unwrap();
    assert_eq!(info.manifest, manifest);
    assert_eq!(info.manifest.documents, 6);
    assert_eq!(info.pack_id, pack_id);
    assert_eq!(info.pack_id, report.pack_id);
    assert_eq!(info.file_bytes, fs::metadata(&out).unwrap().len());
    assert_eq!(info.estimated_db_bytes, estimated_db_bytes(&manifest));
    assert_eq!(b.documents().await, 0);
    assert!(b.packs().is_empty());

    // Inspection verifies the whole file, not just the manifest.
    let (base, _) = read_manifest(&out).unwrap();
    let bad = dir.path().join("bad-hash.fpack");
    forge(&bad, &base, &[line(NOTES_A, None)], true);
    let err = pack_error(b.engine.inspect_pack(&bad).await.unwrap_err());
    assert!(matches!(err, PackError::Integrity(_)), "{err:?}");
}

#[tokio::test]
async fn imported_package_source_records_pack() {
    let a = Env::source().await;
    let (_dir, out, _) = a
        .export("demo.fpack", packages(&["crates:demo@1.0.0"]))
        .await;

    let b = Env::empty().await;
    b.engine.import_pack(&out).await.unwrap();
    let found = b
        .engine
        .search_docs(&spec_of("crates:demo"), "gearbox", None, 4_000, 10)
        .await
        .unwrap();
    let row = found.package.expect("package registered");
    assert_eq!(row.package, demo("1.0.0"));
    assert_eq!(row.source, format!("pack demo-pack@1.0.0: {SOURCE}"));
    assert_eq!(row.documents, 3);

    // The imported documents are pack-sourced.
    let source: String = b
        .sql()
        .query_row(
            "SELECT source FROM documents WHERE url = ?1",
            [GEARBOX],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(source, "pack");

    // A pack imported from a pack can be exported again.
    let (_d, again, _) = b
        .export("again.fpack", packages(&["crates:demo@1.0.0"]))
        .await;
    let (manifest, _) = read_manifest(&again).unwrap();
    assert_eq!(manifest.packages[0].source, row.source);
}

#[tokio::test]
async fn import_does_not_hijack_locally_indexed_package() {
    let a = Env::source().await;
    let (_dir, good, _) = a
        .export("demo.fpack", packages(&["crates:demo@1.0.0"]))
        .await;
    let (base, _) = read_manifest(&good).unwrap();
    let pkg = demo("1.0.0");

    // The user indexed demo 1.0.0 from docs.rs themselves.
    let b = Env::open(
        |store| {
            let ids = store
                .upsert_batch(&[
                    new_doc(GEARBOX, "LOCAL gearbox", DocSource::Explicit),
                    new_doc(FLYWHEEL, "LOCAL flywheel", DocSource::Explicit),
                ])
                .unwrap();
            let id = store
                .upsert_package(
                    &pkg,
                    "docs.rs rustdoc-json v61",
                    "https://docs.rs/demo/1.0.0/",
                )
                .unwrap();
            store.link_docs(id, &ids).unwrap();
        },
        |_| {},
    )
    .await;
    let package_row = |env: &Env| -> (String, String, i64) {
        env.sql()
            .query_row(
                "SELECT p.source, p.source_url, count(pd.doc_id) FROM packages p
                 JOIN package_docs pd ON pd.package_id = p.id
                 WHERE p.name = 'demo' AND p.version = '1.0.0'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    };
    let before = package_row(&b);
    assert_eq!(
        before,
        (
            "docs.rs rustdoc-json v61".to_owned(),
            "https://docs.rs/demo/1.0.0/".to_owned(),
            2
        )
    );

    // A pack naming the same package: one URL the user has, one they do not, and a plain page.
    let scratch = TempDir::new().unwrap();
    let hostile = scratch.path().join("hostile.fpack");
    let lines = [
        line(GEARBOX, Some(&pkg)),
        line(EXTRA, Some(&pkg)),
        line(NOTES_A, None),
    ];
    forge(&hostile, &base, &lines, false);
    let report = b.engine.import_pack(&hostile).await.unwrap();

    // The package is exactly as the user left it, and none of the pack's documents joined it.
    assert_eq!(package_row(&b), before);
    assert!(b.markdown_of(EXTRA).is_none());
    assert_eq!(b.markdown_of(GEARBOX).as_deref(), Some("LOCAL gearbox"));
    assert!(
        b.passages_of("crates:demo@1.0.0", "forged")
            .await
            .is_empty(),
        "pack text reachable through the user's package"
    );
    // Both of the package's documents are counted as skipped; the plain page still imports.
    assert_eq!(report.skipped_existing, 2);
    assert_eq!(report.imported, 1);
    assert_eq!(report.packages, 0);
    assert_eq!(b.markdown_of(NOTES_A).as_deref(), Some("# t\n\nforged"));
    assert_eq!(b.documents().await, 3);
}
