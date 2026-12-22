//! Phase 3 CLI tests: documentation search and documentation packs.
//! Every test uses isolated data, config and home directories and never touches the network.

use std::path::Path;

use assert_cmd::Command;
use furrowly_core::chunk::chunk;
use furrowly_core::docs::{Ecosystem, PackageRef};
use furrowly_core::pack::read::read_manifest;
use furrowly_core::store::{DocSource, NewDocument, Store};
use tempfile::TempDir;
use url::Url;

const NOTICE: &str = "Packs redistribute the pages they contain. Share a pack only if you have the right to redistribute its content.";

/// A command isolated from the user's config, data and browsers.
fn cmd(dir: &TempDir) -> Command {
    let mut command = Command::cargo_bin("furrowly").unwrap();
    command
        .env("FURROWLY_DATA_DIR", dir.path())
        .env("FURROWLY_CONFIG_DIR", dir.path().join("cfg"))
        .env("HOME", dir.path().join("home"))
        .env("USERPROFILE", dir.path().join("home"))
        .env_remove("FURROWLY_RAINDROP_TOKEN")
        .env_remove("FURROWLY_GITHUB_TOKEN")
        .env_remove("XDG_CONFIG_HOME")
        .env_remove("APPDATA")
        .env_remove("LOCALAPPDATA")
        .arg("--config")
        .arg({
            let cfg = dir.path().join("absent.toml");
            if !cfg.exists() {
                let _ = std::fs::write(&cfg, "");
            }
            cfg
        });
    command
}

fn stdout(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stdout).into_owned()
}

fn stderr(assert: &assert_cmd::assert::Assert) -> String {
    String::from_utf8_lossy(&assert.get_output().stderr).into_owned()
}

/// Three documents linked to `crates:demo@1.0.0`, each mentioning "runtime".
fn seed_docs(dir: &TempDir) {
    let mut store = Store::open(&dir.path().join("furrowly.db")).unwrap();
    let docs = [
        (
            "https://docs.rs/demo/1.0.0/demo/",
            "# demo\n\nThe runtime starts a gearbox.",
        ),
        (
            "https://docs.rs/demo/1.0.0/demo/struct.Widget.html",
            "# Widget\n\nA Widget holds a runtime flywheel.",
        ),
        (
            "https://docs.rs/demo/1.0.0/demo/fn.spin.html",
            "# spin\n\nspin runs the runtime.",
        ),
    ];
    let mut new = Vec::new();
    for (url, markdown) in docs {
        new.push(NewDocument {
            url: Url::parse(url).unwrap(),
            title: format!("Title of {url}"),
            markdown: markdown.to_owned(),
            text: markdown.to_owned(),
            passages: chunk(markdown),
            fetched_at: 1_700_000_000,
            source: DocSource::Explicit,
        });
    }
    let ids = store.upsert_batch(&new).unwrap();
    let pkg = PackageRef {
        ecosystem: Ecosystem::Crates,
        name: "demo".into(),
        version: "1.0.0".into(),
    };
    let id = store
        .upsert_package(
            &pkg,
            "docs.rs rustdoc-json v53",
            "https://docs.rs/demo/1.0.0/",
        )
        .unwrap();
    store.link_docs(id, &ids).unwrap();
}

fn export(dir: &TempDir, out: &Path) -> assert_cmd::assert::Assert {
    cmd(dir)
        .args(["pack", "export"])
        .arg(out)
        .args([
            "--name",
            "demo-pack",
            "--title",
            "Demo",
            "--package",
            "crates:demo",
        ])
        .assert()
}

#[test]
fn pack_roundtrip_between_data_dirs() {
    let a = tempfile::tempdir().unwrap();
    seed_docs(&a);
    let scratch = tempfile::tempdir().unwrap();
    let pack = scratch.path().join("out.fpack");
    export(&a, &pack).success();

    let b = tempfile::tempdir().unwrap();
    let assert = cmd(&b)
        .args(["pack", "import"])
        .arg(&pack)
        .assert()
        .success();
    let out = stdout(&assert);
    assert!(out.contains("imported 3"), "{out}");
    // The pack id and expected size come before the import itself.
    assert!(out.contains("pack id:"), "{out}");
    assert!(out.contains("estimated") && out.contains("MB"), "{out}");
    let estimate = out.find("estimated").unwrap();
    let imported = out.find("imported 3").unwrap();
    assert!(estimate < imported, "estimate printed after import: {out}");

    let assert = cmd(&b)
        .args(["docs", "search", "crates:demo@1.0.0", "runtime", "--json"])
        .assert()
        .success();
    let value: serde_json::Value = serde_json::from_str(&stdout(&assert)).unwrap();
    assert!(!value["passages"].as_array().unwrap().is_empty(), "{value}");
}

#[test]
fn export_prints_redistribution_notice() {
    let a = tempfile::tempdir().unwrap();
    seed_docs(&a);
    let scratch = tempfile::tempdir().unwrap();
    let assert = export(&a, &scratch.path().join("out.fpack")).success();
    let err = stderr(&assert);
    assert!(err.lines().any(|line| line == NOTICE), "{err}");
}

#[test]
fn pack_info_prints_manifest_and_pack_id() {
    let a = tempfile::tempdir().unwrap();
    seed_docs(&a);
    let scratch = tempfile::tempdir().unwrap();
    let pack = scratch.path().join("out.fpack");
    export(&a, &pack).success();
    let (manifest, pack_id) = read_manifest(&pack).unwrap();

    let assert = cmd(&a).args(["pack", "info"]).arg(&pack).assert().success();
    let out = stdout(&assert);
    for want in [
        manifest.name.as_str(),
        manifest.pack_version.as_str(),
        pack_id.as_str(),
    ] {
        assert!(out.contains(want), "missing {want:?}: {out}");
    }
    assert_eq!(pack_id.len(), 64);
    assert!(out.contains("3 documents"), "{out}");
    assert!(out.contains("estimated") && out.contains("MB"), "{out}");
}

#[test]
fn pack_info_missing_file_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    let assert = cmd(&dir)
        .args(["pack", "info"])
        .arg(dir.path().join("absent.fpack"))
        .assert()
        .code(2);
    assert!(!stderr(&assert).is_empty());
}

#[test]
fn pack_import_garbage_exits_1() {
    let b = tempfile::tempdir().unwrap();
    let file = b.path().join("junk.fpack");
    std::fs::write(&file, b"this is not a pack").unwrap();
    let assert = cmd(&b).args(["pack", "import"]).arg(&file).assert().code(1);
    assert!(
        stderr(&assert).contains("not a Furrowly pack"),
        "{}",
        stderr(&assert)
    );
    let status = stdout(&cmd(&b).arg("status").assert().success());
    assert!(status.contains("0 documents"), "{status}");
}

#[test]
fn bad_spec_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    let assert = cmd(&dir)
        .args(["docs", "search", "crates:", "runtime"])
        .assert()
        .code(2);
    assert!(
        stderr(&assert).contains("invalid package spec"),
        "{}",
        stderr(&assert)
    );
}

#[test]
fn docs_search_unindexed_prints_notice() {
    let dir = tempfile::tempdir().unwrap();
    let assert = cmd(&dir)
        .args(["docs", "search", "crates:absent@1.0.0", "mutex"])
        .assert()
        .success();
    assert!(
        stderr(&assert).contains("is not indexed"),
        "{}",
        stderr(&assert)
    );
}

#[test]
fn bad_spec_later_in_docs_index_exits_2_before_any_download() {
    let dir = tempfile::tempdir().unwrap();
    // The first spec is valid; with no network the run must still fail on the second one first.
    let assert = cmd(&dir)
        .args(["docs", "index", "crates:serde@1.0.210", "crates:"])
        .assert()
        .code(2);
    assert!(
        stderr(&assert).contains("invalid package spec"),
        "{}",
        stderr(&assert)
    );
}

#[test]
fn export_bad_input_exits_2() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.fpack");
    for args in [
        vec!["--name", "BAD NAME", "--title", "T", "--all"],
        vec![
            "--name",
            "ok",
            "--title",
            "T",
            "--pack-version",
            "nope",
            "--all",
        ],
    ] {
        cmd(&dir)
            .args(["pack", "export"])
            .arg(&out)
            .args(&args)
            .assert()
            .code(2);
    }
    assert!(!out.exists());
}
