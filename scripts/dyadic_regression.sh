#!/usr/bin/env bash
# Dyadic-backend regression harness (§3.1, scalar-backend study).
#
# Builds the solver twice — the exact `Ratio<i64>` reference (--no-default-features)
# and the dyadic backend (default features) — and runs both on a set of instances.
#
# Soundness gate: the dyadic run uses `--verify-dual`, which checks dual
# feasibility (Σ rc_slack·a + signed_rc = obj, exactly) and bound correctness
# (δ_∅ equals the dual bound) with arbitrary-precision arithmetic. If that
# passes, the dyadic δ_∅ is a *certified valid* lower bound (≤ LP_opt). The
# script fails (non-zero exit) if any dyadic run fails verification or disagrees
# with the reference on feasibility.
#
# NOTE: the dyadic bound is NOT required to be ≤ the rational bound. The dyadic
# step granularity makes the trajectory non-monotonic, so the dyadic bound can be
# looser OR tighter than the reference while staying valid (see PERF_FINDINGS /
# the finest-step exponent cap, --refine-max-exp). The script reports both for
# comparison but only asserts validity + feasibility agreement.
#
# Usage:
#   scripts/dyadic_regression.sh [instance.lp ...]
# With no arguments it uses instances/fixtures/*.lp plus instances/regression/*.lp
# (the latter only if present — it is Git-LFS stored, see scripts/regression.sh).

set -u
cd "$(dirname "$0")/.."

RATIONAL_BIN="$(mktemp -t vac-rational.XXXXXX)"
DYADIC_BIN="$(mktemp -t vac-dyadic.XXXXXX)"
cleanup() { rm -f "$RATIONAL_BIN" "$DYADIC_BIN"; }
trap cleanup EXIT

echo "Building reference (Ratio<i64>) binary..."
cargo build --quiet --release --no-default-features --bin vac-lp || exit 1
cp target/release/vac-lp "$RATIONAL_BIN"
chmod +x "$RATIONAL_BIN"

echo "Building dyadic binary..."
cargo build --quiet --release --bin vac-lp || exit 1
cp target/release/vac-lp "$DYADIC_BIN"
chmod +x "$DYADIC_BIN"

if [ "$#" -gt 0 ]; then
    INSTANCES=("$@")
else
    INSTANCES=(instances/fixtures/*.lp)
    if compgen -G "instances/regression/*.lp" >/dev/null; then
        INSTANCES+=(instances/regression/*.lp)
    fi
fi

# Extract "Lower bound: NUM/DEN (FLOAT)" -> "NUM/DEN".
bound_of() { grep -i "lower bound" | head -1 | sed -E 's/.*: ([^ ]+).*/\1/'; }
# Extract "Stop reason: X".
reason_of() { grep -i "stop reason" | head -1 | sed -E 's/.*: //'; }
# Float in parens, for human comparison.
float_of() { grep -i "lower bound" | head -1 | sed -E 's/.*\(([^)]*)\).*/\1/'; }
# Is a "num/den" (or integer) dyadic? den is 1 or a power of two.
is_dyadic() {
    local d="${1#*/}"
    [ "$d" = "$1" ] && return 0          # integer: denominator 1
    [ $(( d & (d - 1) )) -eq 0 ]         # power of two
}

fails=0
printf '%-45s %-22s %-22s %s\n' "instance" "reference" "dyadic" "notes"
for f in "${INSTANCES[@]}"; do
    [ -f "$f" ] || continue
    r_out="$("$RATIONAL_BIN" --verify-dual "$f" 2>/dev/null)"
    r_rc=$?
    d_out="$("$DYADIC_BIN" --verify-dual "$f" 2>/dev/null)"
    d_rc=$?

    r_bound="$(printf '%s' "$r_out" | bound_of)"
    d_bound="$(printf '%s' "$d_out" | bound_of)"
    r_reason="$(printf '%s' "$r_out" | reason_of)"
    d_reason="$(printf '%s' "$d_out" | reason_of)"
    r_float="$(printf '%s' "$r_out" | float_of)"
    d_float="$(printf '%s' "$d_out" | float_of)"

    notes=""
    # Soundness gate: dyadic must verify cleanly.
    if [ "$d_rc" -ne 0 ]; then
        notes="DYADIC VERIFY-DUAL FAILED (exit $d_rc)"; fails=$((fails + 1))
    elif [ "$r_rc" -ne 0 ]; then
        notes="reference failed (exit $r_rc) — skipped"
    elif [ "$r_reason" != "$d_reason" ]; then
        notes="FEASIBILITY MISMATCH ($r_reason vs $d_reason)"; fails=$((fails + 1))
    else
        if [ -n "$d_bound" ] && is_dyadic "$d_bound"; then notes="dyadic-den✓"; else notes="dyadic-den✗"; fi
        [ "$r_bound" = "$d_bound" ] && notes="$notes equal" || notes="$notes (R=$r_float D=$d_float)"
    fi
    printf '%-45s %-22s %-22s %s\n' "$(basename "$f")" "${r_float:-—}" "${d_float:-—}" "$notes"
done

echo
if [ "$fails" -eq 0 ]; then
    echo "PASS: every dyadic run is dual-certified valid and agrees on feasibility."
else
    echo "FAIL: $fails instance(s) failed the soundness gate."
fi
exit "$fails"
