#!/usr/bin/env bash
# Build the retained C++/FFI command-line driver.
#
# Usage:
#   scripts/build_ffi_driver.sh [OUTPUT]
#   CARGO_FEATURE_ARGS=--no-default-features scripts/build_ffi_driver.sh [OUTPUT]
#
# With CARGO_FEATURE_ARGS set the driver is built from target/rational and,
# unless OUTPUT says otherwise, written there — so the dyadic driver at
# target/release/vac-lp-ffi is never overwritten by an oracle build.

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
    DEFAULT_OUTPUT="$TARGET_DIR/release/vac-lp-ffi"
else
    TARGET_DIR="$BASE_TARGET"
    DEFAULT_OUTPUT="$TARGET_DIR/release/vac-lp-ffi"
fi
OUTPUT="${1:-$DEFAULT_OUTPUT}"

cargo build --release -p vac-lp --lib "${FEATURE_ARGS[@]}" \
    --target-dir "$TARGET_DIR" --manifest-path "$ROOT/Cargo.toml"

mkdir -p "$(dirname "$OUTPUT")"
g++ -O3 -DNDEBUG -std=c++17 \
    -I"$TARGET_DIR/cxxbridge/include" \
    -I"$TARGET_DIR/cxxbridge" \
    -I"$ROOT/cxx/include" \
    "$ROOT/cxx/src/driver.cc" \
    "$TARGET_DIR/release/libvac_lp.a" \
    -lpthread -ldl -o "$OUTPUT"

echo "$OUTPUT"
