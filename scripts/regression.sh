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
# A manifest row may carry a fifth column of extra solver arguments, so the same
# instance can be pinned under several configurations — that is how the
# upper-bound path (reduced-cost fixing, bound-consistency forcing, and the
# infeasibility proof) is covered, since no unbounded solve reaches it.
#
# The backend selects the binary and the manifest together: the two backends
# converge to different exact bounds, so a binary checked against the other
# backend's manifest reports failures that are not regressions.
#
# Usage:
#   scripts/regression.sh                 # dyadic backend (default features)
#   scripts/regression.sh --rational      # exact Ratio<i64> reference backend
#   VAC_LP_BIN=/path/to/vac-lp scripts/regression.sh
#                                         # run a prebuilt binary as-is (no build;
#                                         # pairing it with the right manifest is
#                                         # then the caller's responsibility)
#   MANIFEST=instances/regression/expected-rational.tsv scripts/regression.sh
#                                         # pin against a different manifest
#   REGRESSION_TIMEOUT=900 scripts/regression.sh   # per-instance wall-clock guard (s)
#
# Exit status: 0 if every instance matches, 1 otherwise.

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
INSTANCE_DIR="$ROOT/instances/regression"
TIMEOUT="${REGRESSION_TIMEOUT:-900}"

backend=dyadic
for arg in "$@"; do
    case "$arg" in
        --dyadic) backend=dyadic ;;
        --rational|--no-default-features) backend=rational ;;
        *) echo "error: unknown argument '$arg'" >&2; exit 2 ;;
    esac
done

if [[ "$backend" == rational ]]; then
    # A separate target dir so the two backends do not evict each other's build.
    feature_args=(--no-default-features --target-dir "$ROOT/target/rational")
    default_bin="$ROOT/target/rational/release/vac-lp"
    default_manifest="$INSTANCE_DIR/expected-rational.tsv"
else
    feature_args=()
    default_bin="$ROOT/target/release/vac-lp"
    default_manifest="$INSTANCE_DIR/expected.tsv"
fi
MANIFEST="${MANIFEST:-$default_manifest}"

# Build unconditionally rather than only when the binary is missing. `target/`
# holds one binary per target dir and several scripts build into it under either
# backend, so an existing file is no evidence that it matches this run's backend
# or even the current source; cargo is a no-op when it does.
if [[ -n "${VAC_LP_BIN:-}" ]]; then
    BIN="$VAC_LP_BIN"
    [[ -x "$BIN" ]] || { echo "error: VAC_LP_BIN=$BIN is not executable" >&2; exit 2; }
else
    cargo build --release -p vac-lp --bin vac-lp \
        --manifest-path "$ROOT/Cargo.toml" "${feature_args[@]}" || exit 2
    BIN="$default_bin"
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
json_field() { grep -o "\"$2\":-\?[0-9]*" <<<"$1" | head -1 | cut -d: -f2; }

while IFS=$'\t' read -r file stop num den args; do
    [[ -z "${file:-}" || "${file:0:1}" == "#" ]] && continue

    # Optional fifth column: extra solver arguments, so one instance can be
    # pinned under several configurations. A row without it reads as empty and
    # behaves exactly as before. Split on whitespace deliberately — the column
    # holds a flag list, not a single value.
    read -r -a extra_args <<<"${args:-}"
    label="$file"
    [[ -n "${args:-}" ]] && label="$file [$args]"

    src="$INSTANCE_DIR/$file"
    if [[ ! -f "$src" ]]; then
        echo "MISSING  $label (not found in $INSTANCE_DIR)"
        fail=$((fail + 1)); failed_names+=("$label"); continue
    fi

    lp="$tmp/${file%.xz}"
    xz -dc "$src" >"$lp"

    start=$(date +%s.%N)
    out="$(timeout "$TIMEOUT" "$BIN" --clamp --output-format json \
        ${extra_args[@]+"${extra_args[@]}"} "$lp" 2>/dev/null)"
    rc=$?
    elapsed=$(awk -v s="$start" -v e="$(date +%s.%N)" 'BEGIN{printf "%.1f", e-s}')
    rm -f "$lp"

    if [[ $rc -ne 0 ]]; then
        echo "FAIL     $label (solver exit $rc after ${elapsed}s; timeout=${TIMEOUT}s)"
        fail=$((fail + 1)); failed_names+=("$label"); continue
    fi

    got_stop="$(grep -o '"stop_reason":"[^"]*"' <<<"$out" | cut -d'"' -f4)"
    got_num="$(json_field "$out" num)"
    got_den="$(json_field "$out" den)"

    if [[ "$got_stop" == "$stop" && "$got_num" == "$num" && "$got_den" == "$den" ]]; then
        echo "ok       $label  -> $got_num/$got_den ($got_stop, ${elapsed}s)"
        pass=$((pass + 1))
    else
        echo "FAIL     $label  (${elapsed}s)"
        echo "             expected: $num/$den ($stop)"
        echo "             got:      $got_num/$got_den ($got_stop)"
        fail=$((fail + 1)); failed_names+=("$label")
    fi
done <"$MANIFEST"

echo
echo "regression: $pass passed, $fail failed"
if [[ $fail -ne 0 ]]; then
    printf '  failed: %s\n' "${failed_names[@]}"
    exit 1
fi
