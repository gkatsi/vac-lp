#!/usr/bin/env bash
# ShrinkRay interestingness test for the apply_constraint_ept overflow panic.
#
# Direct usage (ShrinkRay should invoke it with the candidate as `$1`):
#   scripts/interesting.sh <candidate.mps>
#
# Exit 0 exactly when the candidate reproduces the target panic. Any parse
# error, normal solver result, different failure, or timeout is uninteresting.

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BIN="${VAC_LP_BIN:-$ROOT/target/release/vac-lp}"
TIMEOUT="${SHRINKRAY_TIMEOUT:-30}"
TICK_BUDGET="${SHRINKRAY_TICK_BUDGET:-10000000}"

if [[ $# -ne 1 ]]; then
    echo "usage: $0 <candidate.mps>" >&2
    exit 2
fi
if [[ ! -x "$BIN" ]]; then
    echo "error: VAC-LP binary not found at $BIN" >&2
    echo "build it with: cargo build --release -p vac-lp --bin vac-lp" >&2
    exit 2
fi
if ! command -v timeout >/dev/null 2>&1; then
    echo "error: timeout is required" >&2
    exit 2
fi

candidate="$1"
output="$(timeout "$TIMEOUT" "$BIN" --tick-budget "$TICK_BUDGET" "$candidate" 2>&1)"

grep -qF "apply_constraint_ept: overflow" <<<"$output" || exit 1
grep -qF "step size too large (bug in knapsack or FOIC)" <<<"$output" || exit 1
exit 0
