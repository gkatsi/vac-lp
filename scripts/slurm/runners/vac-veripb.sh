#!/usr/bin/env bash
# Certify vac-lp's bound on INSTANCE: solve with VACLP_ARGS and --prooflog,
# check the proof with VeriPB (uploaded with --tool; build it with
# RUSTFLAGS="-C target-feature=+crt-static", nodes may have an older glibc), and write one line to
# OUTDIR/results.tsv: "<vac-lp status>\t<Lower bound line>\t<veripb status>\t
# <veripb verdict line>". The proof is written to node-local scratch
# ($TMPDIR, else /tmp) and deleted: proofs can be large, results stay small.
#   runner.sh INSTANCE OUTDIR      (BIN_DIR, TIME_LIMIT from deploy.sh)
# VERIPB_LIMIT (seconds, default half of TIME_LIMIT) bounds the check; the
# solve gets the rest.
set -uo pipefail
inst="$1" out="$2"
# A VeriPB that cannot start (a binary linked against a newer glibc than the
# node's) would otherwise read as a failed check on every instance.
"$BIN_DIR/veripb" --version >/dev/null 2>&1 || {
  "$BIN_DIR/veripb" --version >&2; echo "veripb does not run on $(hostname)" >&2; exit 2; }
read -r -a args <<<"${VACLP_ARGS:-}"
total=${TIME_LIMIT:-1800}
check=${VERIPB_LIMIT:-$((total / 2))}
work=$(mktemp -d "${TMPDIR:-/tmp}/vac-veripb.XXXXXX")
trap 'rm -rf "$work"' EXIT

timeout $((total - check)) "$BIN_DIR/vac-lp" "${args[@]}" \
  --proof-opb "$work/p.opb" --proof-pbp "$work/p.pbp" "$inst" >"$work/solve.txt" 2>"$work/solve.err"
solved=$?
bound=$(grep -m1 '^Lower bound' "$work/solve.txt")
if ((solved == 0)); then
  timeout "$check" "$BIN_DIR/veripb" "$work/p.opb" "$work/p.pbp" >"$work/veripb.txt" 2>&1
  checked=$?
  verdict=$(grep -v '^\s*$' "$work/veripb.txt" | tail -1)
else
  checked=-1 verdict=""
fi
printf '%s\t%s\t%s\t%s\n' "$solved" "$bound" "$checked" "$verdict" >>"$out/results.tsv"
if ((solved != 0 || checked != 0)); then
  tail -20 "$work/solve.err" "$work/veripb.txt" >"$out/stderr.txt" 2>/dev/null
fi
