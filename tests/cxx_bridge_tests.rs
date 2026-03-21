//! Integration test: compile and run the C++ bridge test program (§11.2).
//!
//! Requires `g++` on PATH. Skips gracefully if not found.
//! The C++ binary is compiled into `CARGO_TARGET_TMPDIR` so Cargo cleans it up.

use std::path::PathBuf;
use std::process::Command;

/// Compile `cxx/src/test.cc` against the built static library, then run it.
#[test]
fn cpp_bridge_tests_pass() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    // Locate the static library: target/{profile}/libvac_lp.a
    let profile = if cfg!(debug_assertions) {
        "debug"
    } else {
        "release"
    };
    let target_dir = manifest_dir.join("target");
    let target_profile = target_dir.join(profile);
    let lib_path = target_profile.join("libvac_lp.a");

    // cxx-generated headers live in target/cxxbridge/
    let cxxbridge_include = target_dir.join("cxxbridge").join("include");
    let cxxbridge_dir = target_dir.join("cxxbridge");

    let test_src = manifest_dir.join("cxx").join("src").join("test.cc");

    // Output binary goes into CARGO_TARGET_TMPDIR (cleaned by Cargo between runs).
    let tmp_dir = std::env::var("CARGO_TARGET_TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    let test_bin = tmp_dir.join("vac_lp_cxx_test");

    // Skip if g++ is not available.
    if Command::new("g++").arg("--version").output().is_err() {
        eprintln!("Skipping C++ bridge tests: g++ not found on PATH");
        return;
    }

    // Skip if the static library hasn't been built yet (shouldn't happen in CI,
    // but avoids confusing errors in partial builds).
    if !lib_path.exists() {
        eprintln!(
            "Skipping C++ bridge tests: static library not found at {}",
            lib_path.display()
        );
        return;
    }

    // ── Compile ───────────────────────────────────────────────────────────────

    let compile = Command::new("g++")
        .args([
            "-std=c++17",
            &format!("-I{}", cxxbridge_include.display()),
            &format!("-I{}", cxxbridge_dir.display()),
            test_src.to_str().expect("test_src path"),
            lib_path.to_str().expect("lib path"),
            "-lpthread",
            "-ldl",
            "-o",
            test_bin.to_str().expect("test_bin path"),
        ])
        .output()
        .expect("failed to invoke g++");

    if !compile.status.success() {
        panic!(
            "C++ compilation failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&compile.stdout),
            String::from_utf8_lossy(&compile.stderr),
        );
    }

    // ── Run ───────────────────────────────────────────────────────────────────

    let run = Command::new(&test_bin)
        .output()
        .expect("failed to run C++ test binary");

    if !run.status.success() {
        panic!(
            "C++ tests failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr),
        );
    }

    // Echo the C++ test output so it's visible in `cargo test -- --nocapture`.
    print!("{}", String::from_utf8_lossy(&run.stdout));
}
