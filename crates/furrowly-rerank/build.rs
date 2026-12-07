//! macOS: ONNX Runtime's prebuilt static library calls `___isPlatformVersionAtLeast` (CoreML
//! availability checks), which Rust's `compiler_builtins` does not provide under release LTO.
//! Link clang's runtime, which does.
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=PATH");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("macos") {
        return;
    }
    let dir = std::process::Command::new("clang")
        .arg("--print-resource-dir")
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|dir| !dir.is_empty());
    let Some(dir) = dir else {
        println!(
            "cargo:warning=clang not found; a release link may miss ___isPlatformVersionAtLeast"
        );
        return;
    };
    let lib = Path::new(&dir).join("lib/darwin/libclang_rt.osx.a");
    if !lib.exists() {
        println!(
            "cargo:warning={} not found; a release link may miss ___isPlatformVersionAtLeast",
            lib.display()
        );
        return;
    }
    println!("cargo:rerun-if-changed={}", lib.display());
    println!("cargo:rustc-link-search=native={dir}/lib/darwin");
    println!("cargo:rustc-link-lib=static=clang_rt.osx");
}
