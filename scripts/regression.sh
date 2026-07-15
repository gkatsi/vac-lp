#!/usr/bin/env bash
#
# Longer-running bound regression suite.
#
# Decompresses each instance listed in instances/regression/expected.tsv, solves
# it to completion with the release binary, and asserts the lower bound and stop
# reason match the recorded expectation exactly. The solver is deterministic, so
# any divergence is a genuine regression (or an intended bound change that must be
# reflected in the manifest).
#
# Usage:
#   scripts/regression.sh                 # build release binary if needed, run all
#   VAC_LP_BIN=/path/to/vac-lp scripts/regression.sh
#   MANIFEST=instances/regression/expected-rational.tsv scripts/regression.sh
#                                         # pin against a different manifest (the
#                                         # backends converge to different bounds)
#   REGRESSION_TIMEOUT=900 scripts/regression.sh   # per-instance wall-clock guard (s)
#
# Exit status: 0 if every instance matches, 1 otherwise.

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTANCE_DIR="$ROOT/instances/regression"
MANIFEST="${MANIFEST:-$INSTANCE_DIR/expected.tsv}"
TIMEOUT="${REGRESSION_TIMEOUT:-900}"

# Locate (or build) the release binary.
BIN="${VAC_LP_BIN:-$ROOT/target/release/vac-lp}"
if [[ ! -x "$BIN" ]]; then
    echo "Release binary not found at $BIN; building..."
    cargo build --release -p vac-lp --bin vac-lp --manifest-path "$ROOT/Cargo.toml"
    BIN="$ROOT/target/release/vac-lp"
fi

command -v xz >/dev/null 2>&1 || { echo "error: xz not found on PATH"; exit 2; }

# Guard against unexpanded Git LFS pointer files (repo cloned without lfs pull).
if head -c 64 "$INSTANCE_DIR"/*.lp.xz 2>/dev/null | grep -q 'git-lfs'; then
    echo "error: instances look like Git LFS pointers; run 'git lfs pull' first" >&2
    exit 2
fi

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

pass=0
fail=0
failed_names=()

# Extract a JSON field via grep; the binary emits a flat object with no nesting
# beyond the lower_bound num/den, so a targeted grep is sufficient and avoids a
# jq dependency in the CI image.
json_field() { grep -o "\"$2\":[0-9]*" <<<"$1" | head -1 | cut -d: -f2; }

while IFS=$'\t' read -r file stop num den; do
    [[ -z "${file:-}" || "${file:0:1}" == "#" ]] && continue

    src="$INSTANCE_DIR/$file"
    if [[ ! -f "$src" ]]; then
        echo "MISSING  $file (not found in $INSTANCE_DIR)"
        fail=$((fail + 1)); failed_names+=("$file"); continue
    fi

    lp="$tmp/${file%.xz}"
    xz -dc "$src" >"$lp"

    start=$(date +%s.%N)
    out="$(timeout "$TIMEOUT" "$BIN" --clamp --output-format json "$lp" 2>/dev/null)"
    rc=$?
    elapsed=$(awk -v s="$start" -v e="$(date +%s.%N)" 'BEGIN{printf "%.1f", e-s}')
    rm -f "$lp"

    if [[ $rc -ne 0 ]]; then
        echo "FAIL     $file (solver exit $rc after ${elapsed}s; timeout=${TIMEOUT}s)"
        fail=$((fail + 1)); failed_names+=("$file"); continue
    fi

    got_stop="$(grep -o '"stop_reason":"[^"]*"' <<<"$out" | cut -d'"' -f4)"
    got_num="$(json_field "$out" num)"
    got_den="$(json_field "$out" den)"

    if [[ "$got_stop" == "$stop" && "$got_num" == "$num" && "$got_den" == "$den" ]]; then
        echo "ok       $file  -> $got_num/$got_den ($got_stop, ${elapsed}s)"
        pass=$((pass + 1))
    else
        echo "FAIL     $file  (${elapsed}s)"
        echo "             expected: $num/$den ($stop)"
        echo "             got:      $got_num/$got_den ($got_stop)"
        fail=$((fail + 1)); failed_names+=("$file")
    fi
done <"$MANIFEST"

echo
echo "regression: $pass passed, $fail failed"
if [[ $fail -ne 0 ]]; then
    printf '  failed: %s\n' "${failed_names[@]}"
    exit 1
fi
