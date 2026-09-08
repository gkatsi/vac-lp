#!/usr/bin/env bash
# MIPLIB LP-bound comparison: Rational vs Dyadic vac-lp vs SoPlex (§3.1).
#
# For each MPS instance, solves the **LP relaxation** three ways and tabulates
# the results:
#   - SoPlex, exact rational LP optimum (`--solvemode=2`): the ground truth.
#   - vac-lp, `Ratio<i64>` backend: the VAC lower bound (≤ LP_opt).
#   - vac-lp, dyadic backend (default features): the dyadic VAC lower bound.
#
# Purpose: measure how the dyadic backend (finest-step-with-exponent-cap, see
# PERF_FINDINGS / --refine-max-exp) compares to the exact `Ratio` backend and
# to the true LP optimum on real, non-unit-coefficient instances — the regime
# the MaxSAT corpus does not exercise.
#
# Fair-comparison scope: vac-lp can only represent 0/1 variable domains, so it is
# run WITHOUT `--clamp`; instances with non-0/1 bounds are *rejected* by vac-lp
# and skipped here (clamping them would make vac-lp and SoPlex solve different
# LPs). On the instances that pass, all three solve the *same* LP relaxation
# (integrality markers are ignored — SoPlex solves the relaxation, vac-lp is an
# LP-bound solver), so the bounds are directly comparable.
#
# Soundness gate: the dyadic run uses `--verify-dual` (exact dual-feasibility +
# bound certification). A dyadic bound that verifies is a certified valid lower
# bound (≤ LP_opt); the script counts verification failures as hard failures.
# The VAC bounds are NOT expected to equal LP_opt (VAC stops at a consistent
# fixpoint, ≤ the optimum), so a positive gap is normal, not an error.
#
# Usage:
#   scripts/miplib_compare.sh [instance.mps[.gz|.xz] ...]
#   scripts/miplib_compare.sh                 # default: $MIPLIB_DIR/*.mps.gz
#
# Environment knobs:
#   MIPLIB_DIR      directory scanned when no instances are given (def: miplib-2017)
#   LIMIT           max instances to run from the default scan      (def: 30)
#   VAC_TIMEOUT     wall-clock timeout per vac-lp run, seconds      (def: 120)
#   SOPLEX_TIMEOUT  wall-clock timeout per SoPlex run, seconds      (def: 120)
#   TICK_BUDGET     vac-lp --tick-budget (0 = unlimited)            (def: 0)
#   REFINE_MAXEXP   dyadic --refine-max-exp exponent cap            (def: unset → binary default 30)
#
# Output: one TSV row per instance to stdout (plus a header and a final summary
# to stderr), so `scripts/miplib_compare.sh > results.tsv` keeps a clean table.

set -u
cd "$(dirname "$0")/.."

MIPLIB_DIR="${MIPLIB_DIR:-miplib-2017}"
LIMIT="${LIMIT:-30}"
VAC_TIMEOUT="${VAC_TIMEOUT:-120}"
SOPLEX_TIMEOUT="${SOPLEX_TIMEOUT:-120}"
TICK_BUDGET="${TICK_BUDGET:-0}"

if ! command -v soplex >/dev/null 2>&1; then
    echo "error: soplex not found on PATH" >&2
    exit 2
fi

RATIONAL_BIN="$(mktemp -t vac-rational.XXXXXX)"
DYADIC_BIN="$(mktemp -t vac-dyadic.XXXXXX)"
WORK="$(mktemp -d -t miplib-cmp.XXXXXX)"
cleanup() { rm -rf "$RATIONAL_BIN" "$DYADIC_BIN" "$WORK"; }
trap cleanup EXIT

# The oracle builds into target/rational so it never displaces the dyadic
# binary in target/release. See CLAUDE.md, "Build and test".
echo "Building reference (Ratio<i64>) binary..." >&2
cargo build --quiet --release --no-default-features --target-dir target/rational \
    --bin vac-lp || exit 1
cp target/rational/release/vac-lp "$RATIONAL_BIN"; chmod +x "$RATIONAL_BIN"
echo "Building dyadic binary..." >&2
cargo build --quiet --release --bin vac-lp || exit 1
cp target/release/vac-lp "$DYADIC_BIN"; chmod +x "$DYADIC_BIN"

# Instance list.
if [ "$#" -gt 0 ]; then
    INSTANCES=("$@")
else
    mapfile -t INSTANCES < <(ls "$MIPLIB_DIR"/*.mps.gz "$MIPLIB_DIR"/*.mps.xz "$MIPLIB_DIR"/*.mps 2>/dev/null | head -n "$LIMIT")
fi
if [ "${#INSTANCES[@]}" -eq 0 ]; then
    echo "error: no instances (looked in $MIPLIB_DIR)" >&2
    exit 2
fi

# Decompress (if needed) to a plain .mps SoPlex can read; echoes the path.
plain_mps() {
    local f="$1" out="$WORK/cur.mps"
    case "$f" in
        *.gz) zcat "$f" >"$out" 2>/dev/null ;;
        *.xz) xzcat "$f" >"$out" 2>/dev/null ;;
        *)    cp "$f" "$out" ;;
    esac
    printf '%s' "$out"
}

# SoPlex exact-rational LP optimum, or empty on failure/timeout/infeasible.
soplex_opt() {
    local mps="$1" out
    out="$(timeout "$SOPLEX_TIMEOUT" soplex --readmode=1 --solvemode=2 "$mps" 2>/dev/null)"
    printf '%s' "$out" | grep -qiE '\[infeasible\]|\[unbounded\]' && { printf 'inf/unb'; return; }
    printf '%s' "$out" | awk -F: '/Objective value/ {gsub(/ /,"",$2); print $2; exit}'
}

# vac-lp JSON field extractor.
jget() { grep -oE "\"$2\":(\"[^\"]*\"|[0-9.eE+-]+)" <<<"$1" | head -1 | sed -E 's/.*:"?([^"]*)"?/\1/'; }

DFLAGS=()
[ -n "${REFINE_MAXEXP:-}" ] && DFLAGS=(--refine-max-exp "$REFINE_MAXEXP")

# OBJSENSE from the MPS (default MINIMIZE); MAX instances are flagged — vac-lp
# minimizes, so its bound is not directly comparable to a maximized optimum.
objsense() {
    awk 'toupper($1)=="OBJSENSE"{getline; print toupper($1); exit} END{}' "$1" \
        | grep -oE 'MAX|MIN' | head -1
}

printf 'instance\tsense\tsoplex_opt\tR_bound\tD_bound\tR_gap\tD_gap\tD_valid\tD_vs_R\tR_ticks\tD_ticks\tnote\n'

n=0; fails=0; ran=0
for f in "${INSTANCES[@]}"; do
    [ -f "$f" ] || continue
    n=$((n + 1))
    name="$(basename "$f")"
    name="${name%.gz}"; name="${name%.xz}"; name="${name%.mps}"

    # Rational run first — also our 0/1-acceptance probe.
    r_out="$(timeout "$VAC_TIMEOUT" "$RATIONAL_BIN" --output-format json --tick-budget "$TICK_BUDGET" "$f" 2>/dev/null)"
    r_rc=$?
    if [ "$r_rc" -ne 0 ] || [ -z "$r_out" ]; then
        note="skipped"; [ "$r_rc" -eq 124 ] && note="vac timeout"
        # Distinguish a clean reject (non-0/1 bounds) from a crash.
        if "$RATIONAL_BIN" "$f" 2>&1 >/dev/null | grep -qiE 'bound|0/1|domain'; then note="non-0/1 (skipped)"; fi
        printf '%s\t-\t-\t-\t-\t-\t-\t-\t-\t-\t-\t%s\n' "$name" "$note"
        continue
    fi
    ran=$((ran + 1))

    mps="$(plain_mps "$f")"
    sense="$(objsense "$mps")"; sense="${sense:-MIN}"
    opt="$(soplex_opt "$mps")"

    d_out="$(timeout "$VAC_TIMEOUT" "$DYADIC_BIN" "${DFLAGS[@]}" --verify-dual --output-format json --tick-budget "$TICK_BUDGET" "$f" 2>/dev/null)"
    d_rc=$?

    r_bound="$(jget "$r_out" lower_bound_decimal)"
    r_ticks="$(jget "$r_out" ticks)"
    if [ "$d_rc" -eq 0 ] && [ -n "$d_out" ]; then
        d_valid="yes"
        d_bound="$(jget "$d_out" lower_bound_decimal)"
        d_ticks="$(jget "$d_out" ticks)"
    else
        d_valid="NO"; d_bound="-"; d_ticks="-"
        [ "$d_rc" -eq 124 ] && d_valid="timeout"
        [ "$d_valid" = "NO" ] && fails=$((fails + 1))
    fi

    # Gaps to the LP optimum (only meaningful for MIN sense with a numeric opt).
    gap() { # $1=opt $2=bound
        { [ -z "$1" ] || [ -z "$2" ] || [ "$1" = "inf/unb" ] || [ "$2" = "-" ]; } && { printf '%s' "-"; return; }
        awk -v o="$1" -v b="$2" 'BEGIN{printf "%.4g", o-b}'
    }
    r_gap="$(gap "$opt" "$r_bound")"
    d_gap="$(gap "$opt" "$d_bound")"
    # Dyadic vs rational bound (validity allows either direction).
    d_vs_r="-"
    if [ -n "$r_bound" ] && [ "$d_bound" != "-" ]; then
        d_vs_r="$(awk -v r="$r_bound" -v d="$d_bound" 'BEGIN{if(d>r)print "tighter"; else if(d<r)print "looser"; else print "equal"}')"
    fi
    note=""; [ "$sense" = "MAX" ] && note="MAX-sense (gap n/a)"

    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
        "$name" "$sense" "${opt:--}" "${r_bound:--}" "$d_bound" \
        "$r_gap" "$d_gap" "$d_valid" "$d_vs_r" "${r_ticks:--}" "$d_ticks" "$note"
done

{
    echo
    echo "scanned $n, ran $ran (others skipped: non-0/1 bounds / timeout / error)."
    if [ "$fails" -eq 0 ]; then
        echo "PASS: every dyadic run that ran is dual-certified valid."
    else
        echo "FAIL: $fails dyadic run(s) failed verify-dual (soundness)."
    fi
} >&2
exit "$fails"
