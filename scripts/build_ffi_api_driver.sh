#!/usr/bin/env bash
# Build the C++/FFI incremental-program driver used by the API fuzzer to
# cross-check the bridge against the native Rust API (FUZZING.md §3.2, §10.3).
#
# Unlike build_ffi_driver.sh (the file-based `driver.cc`), this compiles
# `cxx/src/api_driver.cc`, which replays an action stream and prints per-solve
# observation signatures for the fuzzer to compare.
#
# Usage:
#   scripts/build_ffi_api_driver.sh [OUTPUT]
#   CARGO_FEATURE_ARGS=--no-default-features scripts/build_ffi_api_driver.sh [OUTPUT]

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUTPUT="${1:-$ROOT/target/release/vac-lp-api-ffi}"
read -r -a FEATURE_ARGS <<<"${CARGO_FEATURE_ARGS:-}"

cargo build --release -p vac-lp --lib "${FEATURE_ARGS[@]}" --manifest-path "$ROOT/Cargo.toml"

TARGET_DIR="$(cargo metadata --no-deps --format-version 1 --manifest-path "$ROOT/Cargo.toml" \
    | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"

mkdir -p "$(dirname "$OUTPUT")"
g++ -O3 -DNDEBUG -std=c++17 \
    -I"$TARGET_DIR/cxxbridge/include" \
    -I"$TARGET_DIR/cxxbridge" \
    "$ROOT/cxx/src/api_driver.cc" \
    "$TARGET_DIR/release/libvac_lp.a" \
    -lpthread -ldl -o "$OUTPUT"

echo "$OUTPUT"
