#!/usr/bin/env bash
# Build the C++/FFI incremental-program driver used by the API fuzzer to
# cross-check the bridge against the native Rust API (docs/FUZZING.md §3.2, §10.3).
#
# Unlike build_ffi_driver.sh (the file-based `driver.cc`), this compiles
# `cxx/src/api_driver.cc`, which replays an action stream and prints per-solve
# observation signatures for the fuzzer to compare.
#
# Usage:
#   scripts/build_ffi_api_driver.sh [OUTPUT]
#   CARGO_FEATURE_ARGS=--no-default-features scripts/build_ffi_api_driver.sh [OUTPUT]
#
# With CARGO_FEATURE_ARGS set the driver is built from target/rational and,
# unless OUTPUT says otherwise, written there — so the dyadic driver at
# target/release/vac-lp-api-ffi is never overwritten by an oracle build.

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
read -r -a FEATURE_ARGS <<<"${CARGO_FEATURE_ARGS:-}"

# The two backends never share a target directory: target/ holds the dyadic
# build and target/rational/ the exact Ratio<i64> oracle. A shared one lets
# whichever backend built last decide what a later `target/release/...` path
# means, which has repeatedly produced measurements of the wrong binary.
# See CLAUDE.md, "Build and test".
BASE_TARGET="${CARGO_TARGET_DIR:-$ROOT/target}"
if [[ ${#FEATURE_ARGS[@]} -gt 0 ]]; then
    TARGET_DIR="$BASE_TARGET/rational"
    DEFAULT_OUTPUT="$TARGET_DIR/release/vac-lp-api-ffi"
else
    TARGET_DIR="$BASE_TARGET"
    DEFAULT_OUTPUT="$TARGET_DIR/release/vac-lp-api-ffi"
fi
OUTPUT="${1:-$DEFAULT_OUTPUT}"

cargo build --release -p vac-lp --lib "${FEATURE_ARGS[@]}" \
    --target-dir "$TARGET_DIR" --manifest-path "$ROOT/Cargo.toml"

mkdir -p "$(dirname "$OUTPUT")"
g++ -O3 -DNDEBUG -std=c++17 \
    -I"$TARGET_DIR/cxxbridge/include" \
    -I"$TARGET_DIR/cxxbridge" \
    -I"$ROOT/cxx/include" \
    "$ROOT/cxx/src/api_driver.cc" \
    "$TARGET_DIR/release/libvac_lp.a" \
    -lpthread -ldl -o "$OUTPUT"

echo "$OUTPUT"
