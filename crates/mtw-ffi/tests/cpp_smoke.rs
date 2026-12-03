//! C++ smoke test: compile `smoke/smoke.cpp` against the committed `mtw.h`
//! and the staticlib, run it on a corpus oracle, require exit 0.
//!
//! This is the consumer's-eye view JASP will have: header + link + call flow.
//! Linux-only (g++ + the ELF staticlib); ignored elsewhere.

use std::path::PathBuf;
use std::process::Command;

fn manifest() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn repo_root() -> PathBuf {
    manifest().join("../..").canonicalize().expect("repo root")
}

#[test]
#[cfg(unix)]
fn cpp_smoke_links_and_runs() {
    let root = repo_root();
    let manifest_dir = manifest();

    // ---- locate the staticlib (always (re)build: `cargo test` refreshes
    // rlibs but NOT the cdylib/staticlib artifacts) ------------------------
    let profile = if cfg!(debug_assertions) { "debug" } else { "release" };
    let target_dir = manifest_dir.join("../../target").canonicalize().expect("target dir");
    let lib = target_dir.join(profile).join("libmtw_ffi.a");
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let status = Command::new(cargo)
        .args(["build", "-q", "-p", "mtw-ffi"])
        .current_dir(manifest_dir.join("../.."))
        .status()
        .expect("cargo build");
    assert!(status.success(), "cargo build -p mtw-ffi failed");
    assert!(lib.exists(), "staticlib missing at {}", lib.display());

    // ---- compile the smoke consumer ---------------------------------------
    let exe = std::env::temp_dir().join(format!("mtw_ffi_smoke_{}", std::process::id()));
    let compile = Command::new("g++")
        .args([
            "-std=c++17",
            "-O0",
            "-I",
            manifest_dir.to_str().expect("manifest str"),
            manifest_dir.join("smoke/smoke.cpp").to_str().expect("cpp path"),
            lib.to_str().expect("lib path"),
            "-lpthread",
            "-ldl",
            "-lm",
            "-o",
            exe.to_str().expect("exe path"),
        ])
        .status()
        .expect("g++ not available");
    assert!(compile.success(), "g++ compile failed");

    // ---- run it on an oracle ------------------------------------------------
    let oracle = root.join("fixtures/identity_4c_4r.mtw");
    assert!(oracle.exists(), "oracle missing: {}", oracle.display());
    let run = Command::new(&exe)
        .arg(&oracle)
        .output()
        .expect("run smoke");
    let stdout = String::from_utf8_lossy(&run.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&run.stderr).into_owned();
    println!("--- smoke stdout ---\n{stdout}--- smoke stderr ---\n{stderr}");
    assert!(
        run.status.success(),
        "smoke exited {:?}: {}",
        run.status.code(),
        stderr
    );
    assert!(stdout.contains("SMOKE OK"), "smoke did not report OK");
    assert!(stdout.contains("kind=0 format_version=18"), "unexpected doc facts");
    assert!(stdout.contains("non-missing"), "numeric read missing");
    let _ = std::fs::remove_file(&exe);
}
