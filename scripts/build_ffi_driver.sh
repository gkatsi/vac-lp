#!/usr/bin/env bash
# Build the retained C++/FFI command-line driver.
#
# Usage:
#   scripts/build_ffi_driver.sh [OUTPUT]
#   CARGO_FEATURE_ARGS=--no-default-features scripts/build_ffi_driver.sh [OUTPUT]

set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
OUTPUT="${1:-$ROOT/target/release/vac-lp-ffi}"
read -r -a FEATURE_ARGS <<<"${CARGO_FEATURE_ARGS:-}"

cargo build --release -p vac-lp --lib "${FEATURE_ARGS[@]}" --manifest-path "$ROOT/Cargo.toml"

TARGET_DIR="$(cargo metadata --no-deps --format-version 1 --manifest-path "$ROOT/Cargo.toml" \
    | python3 -c 'import json,sys; print(json.load(sys.stdin)["target_directory"])')"

mkdir -p "$(dirname "$OUTPUT")"
g++ -O3 -DNDEBUG -std=c++17 \
    -I"$TARGET_DIR/cxxbridge/include" \
    -I"$TARGET_DIR/cxxbridge" \
    "$ROOT/cxx/src/driver.cc" \
    "$TARGET_DIR/release/libvac_lp.a" \
    -lpthread -ldl -o "$OUTPUT"

echo "$OUTPUT"
