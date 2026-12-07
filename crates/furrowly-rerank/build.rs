//! macOS: ONNX Runtime's prebuilt static library calls `___isPlatformVersionAtLeast` (CoreML
//! availability checks), which Rust's `compiler_builtins` does not provide under release LTO.
//! Link clang's runtime, which does.
fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let Ok(out) = std::process::Command::new("clang")
        .arg("--print-resource-dir")
        .output()
    else {
        println!(
            "cargo:warning=clang not found; the release link may miss ___isPlatformVersionAtLeast"
        );
        return;
    };
    let dir = String::from_utf8_lossy(&out.stdout);
    let dir = dir.trim();
    if dir.is_empty() {
        return;
    }
    println!("cargo:rustc-link-search=native={dir}/lib/darwin");
    println!("cargo:rustc-link-lib=static=clang_rt.osx");
}
