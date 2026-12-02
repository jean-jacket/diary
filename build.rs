//! ONNX Runtime's prebuilt static library (pulled in by the optional
//! `semantic` feature) uses Objective-C `@available` checks, which need
//! `___isPlatformVersionAtLeast` from clang's compiler-rt. rustc links with
//! `-nodefaultlibs`, so link compiler-rt explicitly on macOS.

use std::path::PathBuf;
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let macos = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("macos");
    if !macos || std::env::var_os("CARGO_FEATURE_SEMANTIC").is_none() {
        return;
    }
    let Ok(out) = Command::new("clang").arg("--print-resource-dir").output() else { return };
    let dir = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()).join("lib").join("darwin");
    if dir.join("libclang_rt.osx.a").exists() {
        println!("cargo:rustc-link-search=native={}", dir.display());
        println!("cargo:rustc-link-lib=static=clang_rt.osx");
    }
}
