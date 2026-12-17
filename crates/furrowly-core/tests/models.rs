use std::time::Duration;

use furrowly_core::fetch::{FetchLimits, Fetcher};
use furrowly_core::models::{
    ModelError, ModelFile, ModelManifest, ModelState, install_model, model_state, remove_model,
};
use sha2::{Digest, Sha256};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const A: &[u8] = b"model bytes";
const B: &[u8] = b"tokenizer bytes";

fn hex(data: &[u8]) -> String {
    Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn client() -> reqwest::Client {
    Fetcher::new(FetchLimits {
        allow_private: true,
        timeout: Duration::from_secs(600),
        ..Default::default()
    })
    .unwrap()
    .client()
    .clone()
}

fn file(server: &MockServer, p: &str, data: &[u8], arch: Option<&str>) -> ModelFile {
    ModelFile {
        path: p.to_string(),
        url: format!("{}/{p}", server.uri()),
        sha256: hex(data),
        size: data.len() as u64,
        arch: arch.map(String::from),
    }
}

fn manifest(server: &MockServer) -> ModelManifest {
    ModelManifest {
        name: "test-model".into(),
        display_name: "Test".into(),
        license: "MIT".into(),
        homepage: "https://example.com".into(),
        files: vec![
            file(server, "model.onnx", A, Some("x86_64")),
            file(server, "tokenizer.json", B, None),
        ],
    }
}

async fn serve(server: &MockServer, p: &str, template: ResponseTemplate) {
    Mock::given(method("GET"))
        .and(path(format!("/{p}")))
        .respond_with(template)
        .mount(server)
        .await;
}

async fn serve_ok(server: &MockServer) {
    serve(
        server,
        "model.onnx",
        ResponseTemplate::new(200).set_body_bytes(A),
    )
    .await;
    serve(
        server,
        "tokenizer.json",
        ResponseTemplate::new(200).set_body_bytes(B),
    )
    .await;
}

fn no_progress() -> impl FnMut(u64, u64) {
    |_, _| {}
}

#[tokio::test]
async fn a_concurrent_install_is_refused_until_the_lock_is_free() {
    let server = MockServer::start().await;
    serve_ok(&server).await;
    let tmp = tempfile::tempdir().unwrap();
    let m = manifest(&server);
    let held = std::fs::File::create(tmp.path().join("test-model.lock")).unwrap();
    held.lock().unwrap();
    let err = install_model(tmp.path(), &m, "x86_64", &client(), &mut no_progress())
        .await
        .unwrap_err();
    assert_eq!(err, ModelError::AlreadyInstalling("test-model".into()));
    assert!(!tmp.path().join("test-model.partial").exists());
    drop(held);
    install_model(tmp.path(), &m, "x86_64", &client(), &mut no_progress())
        .await
        .unwrap();
}

#[tokio::test]
async fn installs_and_verifies() {
    let server = MockServer::start().await;
    serve_ok(&server).await;
    let tmp = tempfile::tempdir().unwrap();
    let m = manifest(&server);
    let mut last = (0, 0);
    let dir = install_model(tmp.path(), &m, "x86_64", &client(), &mut |d, t| {
        last = (d, t)
    })
    .await
    .unwrap();
    assert_eq!(dir, tmp.path().join("test-model"));
    assert_eq!(
        last,
        ((A.len() + B.len()) as u64, (A.len() + B.len()) as u64)
    );
    let listing = std::fs::read_to_string(dir.join("manifest.sha256")).unwrap();
    assert_eq!(listing.lines().count(), 2);
    assert!(listing.contains(&format!("{}  model.onnx", hex(A))));
    assert_eq!(
        model_state(tmp.path(), "test-model"),
        ModelState::Installed {
            dir,
            bytes: (A.len() + B.len()) as u64
        }
    );
}

#[tokio::test]
async fn checksum_mismatch_deletes_partial() {
    let server = MockServer::start().await;
    serve(
        &server,
        "model.onnx",
        ResponseTemplate::new(200).set_body_bytes(&b"evil bytes!"[..]),
    )
    .await;
    serve(
        &server,
        "tokenizer.json",
        ResponseTemplate::new(200).set_body_bytes(B),
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let err = install_model(
        tmp.path(),
        &manifest(&server),
        "x86_64",
        &client(),
        &mut no_progress(),
    )
    .await
    .unwrap_err();
    assert_eq!(
        err,
        ModelError::ChecksumMismatch {
            file: "model.onnx".into()
        }
    );
    assert!(!tmp.path().join("test-model").exists());
    assert!(!tmp.path().join("test-model.partial").exists());
}

#[tokio::test]
async fn oversize_body_aborts() {
    let server = MockServer::start().await;
    let mut big = A.to_vec();
    big.push(0);
    serve(
        &server,
        "model.onnx",
        ResponseTemplate::new(200).set_body_bytes(big),
    )
    .await;
    serve(
        &server,
        "tokenizer.json",
        ResponseTemplate::new(200).set_body_bytes(B),
    )
    .await;
    let tmp = tempfile::tempdir().unwrap();
    let err = install_model(
        tmp.path(),
        &manifest(&server),
        "x86_64",
        &client(),
        &mut no_progress(),
    )
    .await
    .unwrap_err();
    assert!(matches!(err, ModelError::SizeMismatch { .. }), "{err:?}");
    // Only the (empty) advisory lock file may remain.
    let left: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["test-model.lock"]);
}

#[tokio::test]
async fn interrupted_download_leaves_no_installed_model() {
    let server = MockServer::start().await;
    serve(
        &server,
        "model.onnx",
        ResponseTemplate::new(200).set_body_bytes(A),
    )
    .await;
    serve(&server, "tokenizer.json", ResponseTemplate::new(500)).await;
    let tmp = tempfile::tempdir().unwrap();
    let err = install_model(
        tmp.path(),
        &manifest(&server),
        "x86_64",
        &client(),
        &mut no_progress(),
    )
    .await
    .unwrap_err();
    assert_eq!(err, ModelError::Http(500));
    assert_eq!(
        model_state(tmp.path(), "test-model"),
        ModelState::NotInstalled
    );
    // Only the (empty) advisory lock file may remain.
    let left: Vec<_> = std::fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(left, ["test-model.lock"]);
}

#[tokio::test]
async fn reinstall_replaces_existing() {
    let server = MockServer::start().await;
    serve_ok(&server).await;
    let tmp = tempfile::tempdir().unwrap();
    let stale = tmp.path().join("test-model");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("stale.bin"), "old").unwrap();
    install_model(
        tmp.path(),
        &manifest(&server),
        "x86_64",
        &client(),
        &mut no_progress(),
    )
    .await
    .unwrap();
    assert!(!stale.join("stale.bin").exists());
    assert!(matches!(
        model_state(tmp.path(), "test-model"),
        ModelState::Installed { .. }
    ));
}

#[tokio::test]
async fn reinstall_cleans_a_stale_old_directory() {
    let server = MockServer::start().await;
    serve_ok(&server).await;
    let tmp = tempfile::tempdir().unwrap();
    let stale = tmp.path().join("test-model.old-999");
    std::fs::create_dir_all(&stale).unwrap();
    std::fs::write(stale.join("old.bin"), "old").unwrap();
    install_model(
        tmp.path(),
        &manifest(&server),
        "x86_64",
        &client(),
        &mut no_progress(),
    )
    .await
    .unwrap();
    assert!(!stale.exists());
    assert!(matches!(
        model_state(tmp.path(), "test-model"),
        ModelState::Installed { .. }
    ));
}

#[tokio::test]
async fn unsupported_arch_refused() {
    let server = MockServer::start().await;
    serve_ok(&server).await;
    let tmp = tempfile::tempdir().unwrap();
    let err = install_model(
        tmp.path(),
        &manifest(&server),
        "riscv64",
        &client(),
        &mut no_progress(),
    )
    .await
    .unwrap_err();
    assert_eq!(err, ModelError::UnsupportedArch("riscv64".into()));
    assert!(server.received_requests().await.unwrap().is_empty());
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
}

#[tokio::test]
async fn remove_deletes_dir_and_reports_bytes() {
    let server = MockServer::start().await;
    serve_ok(&server).await;
    let tmp = tempfile::tempdir().unwrap();
    install_model(
        tmp.path(),
        &manifest(&server),
        "x86_64",
        &client(),
        &mut no_progress(),
    )
    .await
    .unwrap();
    let freed = remove_model(tmp.path(), "test-model").unwrap();
    assert!(freed >= (A.len() + B.len()) as u64);
    assert_eq!(
        model_state(tmp.path(), "test-model"),
        ModelState::NotInstalled
    );
    assert_eq!(remove_model(tmp.path(), "test-model").unwrap(), 0);
    assert!(matches!(
        remove_model(tmp.path(), "../x"),
        Err(ModelError::UnknownModel(_))
    ));
}
