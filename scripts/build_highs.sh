#!/usr/bin/env bash
# Build HiGHS as a static library for the `highs` cargo feature (the Farkas
# oracle, `--oracle-directions`). Prints the directory to pass as
# HIGHS_LIB_DIR. A cached build of the same version is reused.
#   scripts/build_highs.sh [PREFIX]      (default .highs)
# Needs git, cmake and a C++ compiler.
set -euo pipefail
version=v1.14.0
prefix=$(realpath -m "${1:-.highs}")
lib="$prefix/$version/lib"
if [[ -f "$lib/libhighs.a" ]]; then
  echo "$lib"
  exit 0
fi
src="$prefix/src-$version"
rm -rf "$src"
git clone -q --depth 1 --branch "$version" https://github.com/ERGO-Code/HiGHS.git "$src" >&2
cmake -S "$src" -B "$src/build" -DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=OFF \
  -DFAST_BUILD=ON -DZLIB=OFF -DBUILD_TESTING=OFF -DCMAKE_INSTALL_PREFIX="$prefix/$version" \
  -DCMAKE_INSTALL_LIBDIR=lib >&2
cmake --build "$src/build" --parallel "$(nproc)" >&2
cmake --install "$src/build" >&2
rm -rf "$src"
echo "$lib"
