//! Integration test: compile and run the C++ bridge test program (§11.2).
//!
//! Requires `g++` on PATH. Skips gracefully if not found.
//! The C++ binary is compiled into `CARGO_TARGET_TMPDIR` so Cargo cleans it up.

use std::fmt::Write;
use std::path::PathBuf;
use std::process::Command;
use vac_lp::lp_parser::{detect_input_format, parse_with_warnings};
use vac_lp::model::ConstraintId;

fn write_fixture_manifest(path: &std::path::Path) {
    let fixture_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("instances/fixtures");
    let mut fixtures: Vec<_> = std::fs::read_dir(fixture_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|fixture| {
            matches!(
                fixture.extension().and_then(|extension| extension.to_str()),
                Some("lp" | "mps")
            )
        })
        .collect();
    fixtures.sort();

    let mut manifest = String::new();
    writeln!(manifest, "{}", fixtures.len()).unwrap();
    for fixture in fixtures {
        let input = std::fs::read_to_string(&fixture).unwrap();
        let (model, _) = parse_with_warnings(&input, detect_input_format(&fixture), false)
            .unwrap_or_else(|error| panic!("failed to parse {}: {error}", fixture.display()));
        writeln!(
            manifest,
            "{} {} {}",
            fixture.file_name().unwrap().to_string_lossy(),
            model.num_vars,
            model.matrix.num_constraints()
        )
        .unwrap();
        for objective in &model.obj {
            write!(manifest, "{objective} ").unwrap();
        }
        writeln!(manifest).unwrap();
        for row in 0..model.matrix.num_constraints() {
            let row = ConstraintId(row as u32);
            let terms: Vec<_> = model.matrix.row(row).collect();
            write!(
                manifest,
                "{} {} {}",
                u8::from(model.matrix.is_equality(row)),
                model.matrix.rhs(row),
                terms.len()
            )
            .unwrap();
            for (var, coefficient) in terms {
                write!(manifest, " {} {}", var.0, coefficient).unwrap();
            }
            writeln!(manifest).unwrap();
        }
    }
    std::fs::write(path, manifest).unwrap();
}

/// Compile `cxx/src/test.cc` against the built static library, then run it.
#[test]
fn cpp_bridge_tests_pass() {
    let manifest_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    // Build the un-hashed static-library artifact explicitly. `cargo test` also
    // creates hashed static libraries under `deps`, but a pre-existing
    // target/{profile}/libvac_lp.a may otherwise be stale.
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
    let fixture_manifest = tmp_dir.join("vac_lp_cxx_fixtures.txt");

    let mut cargo_build = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    cargo_build.args(["build", "-p", "vac-lp", "--lib"]);
    if !cfg!(feature = "dyadic") {
        cargo_build.arg("--no-default-features");
    }
    let build = cargo_build
        .env("CCACHE_TEMPDIR", tmp_dir.join("ccache"))
        .output()
        .expect("failed to build current static library");
    if !build.status.success() {
        panic!(
            "static-library build failed:\nstdout: {}\nstderr: {}",
            String::from_utf8_lossy(&build.stdout),
            String::from_utf8_lossy(&build.stderr),
        );
    }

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

    write_fixture_manifest(&fixture_manifest);
    let run = Command::new(&test_bin)
        .arg(&fixture_manifest)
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
