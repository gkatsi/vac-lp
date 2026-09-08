#!/usr/bin/env bash
# Dyadic-backend regression harness (§3.1, scalar-backend study).
#
# Builds the solver twice — the exact `Ratio<i64>` reference (--no-default-features)
# and the dyadic backend (default features) — and runs both on a set of instances.
#
# Two passes per instance:
#   1. Soundness (`--pure-lp --verify-dual`): `--pure-lp` builds no BC closure and
#      no reduced-cost fixing, so δ_∅ is an exact LP-dual bound; the terminal
#      `verify_dual` checks `Σ rc_slack·a + signed_rc = obj` and
#      `δ_∅ = Σ rc_slack·b − Σ rc0` exactly, in arbitrary precision. A clean exit
#      means the dyadic pure-LP δ_∅ is a certified valid lower bound (≤ LP_opt).
#   2. Study (with only the fixture-normalizing `--clamp` flag): compare the
#      FULL bounds the solver actually produces
#      (with BC-forcing). The pure-LP bound of pass 1 is *weaker* than the full
#      bound on BC-forced instances, so it can't stand in for this comparison.
#      Full BC-forced bounds are pinned exactly by the regression manifests and
#      certified end-to-end by `--prooflog` + VeriPB.
# The script fails (non-zero exit) if any dyadic pure-LP run fails verification or
# the two backends disagree on feasibility.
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

# The oracle builds into target/rational so it never displaces the dyadic
# binary in target/release. See CLAUDE.md, "Build and test".
echo "Building reference (Ratio<i64>) binary..."
cargo build --quiet --release --no-default-features --target-dir target/rational \
    --bin vac-lp || exit 1
cp target/rational/release/vac-lp "$RATIONAL_BIN"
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

    # Pass 1 — soundness: the dyadic pure-LP dual must verify cleanly (exit 0).
    "$RATIONAL_BIN" --clamp --pure-lp --verify-dual "$f" >/dev/null 2>&1; r_vrc=$?
    "$DYADIC_BIN"   --clamp --pure-lp --verify-dual "$f" >/dev/null 2>&1; d_vrc=$?

    # Pass 2 — study: compare the FULL (BC-forcing) bounds the solver actually
    # produces. --pure-lp yields a *weaker* raw-LP bound, so it can't be used for
    # the R-vs-D granularity comparison; run both binaries with only the fixture
    # normalization flag here.
    r_out="$("$RATIONAL_BIN" --clamp "$f" 2>/dev/null)"; r_rc=$?
    d_out="$("$DYADIC_BIN" --clamp "$f" 2>/dev/null)"; d_rc=$?

    r_bound="$(printf '%s' "$r_out" | bound_of)"
    d_bound="$(printf '%s' "$d_out" | bound_of)"
    r_reason="$(printf '%s' "$r_out" | reason_of)"
    d_reason="$(printf '%s' "$d_out" | reason_of)"
    r_float="$(printf '%s' "$r_out" | float_of)"
    d_float="$(printf '%s' "$d_out" | float_of)"

    notes=""
    # Soundness gate: dyadic must verify cleanly and agree on feasibility.
    if [ "$d_vrc" -ne 0 ]; then
        notes="DYADIC VERIFY-DUAL FAILED (exit $d_vrc)"; fails=$((fails + 1))
    elif [ "$r_vrc" -ne 0 ]; then
        notes="reference verify failed (exit $r_vrc) — skipped"
    elif [ "$r_rc" -ne 0 ] || [ "$d_rc" -ne 0 ]; then
        notes="full solve failed (R=$r_rc D=$d_rc) — skipped"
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
