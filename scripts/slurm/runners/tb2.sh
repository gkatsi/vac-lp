#!/usr/bin/env bash
# toulbar2 (uploaded with --tool) on a weighted CSP: its bound at the root and
# the best bounds its search reaches. One line in OUTDIR/results.tsv:
# "tb2\t<exit status>\t<wall s>\t<JSON>"; the JSON holds the root bounds
# ("Initial lower and upper bounds", after preprocessing), the final dual and
# primal bounds (equal when it proves an optimum), whether it did, and its own
# times. toulbar2 prints bounds in the instance's cost units, so with -C they
# are the scaled bounds divided back. Its output, less the per-solution lines,
# is kept in OUTDIR/tb2.log.xz.
#   runner.sh INSTANCE OUTDIR      (BIN_DIR, TIME_LIMIT from deploy.sh)
# TB2_FLAGS (default "-A -C=1000000"; a bare -A is VAC in preprocessing and
# at the root) and TB2_LIMIT, CPU seconds (default 3600); give deploy.sh
# --time-limit a few minutes above TB2_LIMIT.
set -uo pipefail
inst="$1" out="$2"
limit=${TB2_LIMIT:-3600}
read -r -a flags <<<"${TB2_FLAGS:--A -C=1000000}"
grep -q '^tb2	' "$out/results.tsv" 2>/dev/null && exit 0
work=$(mktemp -d "${TMPDIR:-/tmp}/tb2.XXXXXX")
trap 'rm -rf "$work"' EXIT
now() { date +%s.%N; }

start=$(now)
timeout -s INT -k 60 $((limit + 120)) "$BIN_DIR/toulbar2" "$inst" "${flags[@]}" -timer="$limit" >"$work/tb2.txt" 2>&1
status=$?
wall=$(awk -v a="$start" -v b="$(now)" 'BEGIN { printf "%.3f", b - a }')
json=$(awk '
  function num(s) { gsub(/[^-0-9.e+]/, "", s); return s == "" ? "null" : s }
  /^Preprocessing time:/ { pre = num($3) }
  /^Initial lower and upper bounds:/ {
    s = $0; sub(/.*\[/, "", s); sub(/\].*/, "", s); split(s, b, ",")
    rlb = num(b[1]); rub = num(b[2]) }
  /^Optimum:/ { opt = 1; lb = ub = num($2); t = $0; sub(/ seconds.*/, "", t); sub(/.* and /, "", t); time = num(t) }
  /^Dual bound:/ { lb = num($3) }
  /^Primal bound:/ { ub = num($3); t = $0; sub(/ seconds.*/, "", t); sub(/.* and /, "", t); time = num(t) }
  /^No solution in/ { inf = 1 }
  /^No solution found/ { tl = 1 }
  /^Time limit expired/ { tl = 1 }
  END {
    st = opt ? "optimum" : (inf ? "infeasible" : (tl ? "time_limit" : "unknown"))
    printf "{\"status\":\"%s\",\"root_lb\":%s,\"root_ub\":%s,\"lb\":%s,\"ub\":%s,\"preprocessing_secs\":%s,\"time_secs\":%s}",
      st, (rlb == "" ? "null" : rlb), (rub == "" ? "null" : rub), (lb == "" ? "null" : lb),
      (ub == "" ? "null" : ub), (pre == "" ? "null" : pre), (time == "" ? "null" : time) }' "$work/tb2.txt")
printf 'tb2\t%s\t%s\t%s\n' "$status" "$wall" "$json" >>"$out/results.tsv"
grep -v -e '^New solution:' -e '^Optimality gap:' "$work/tb2.txt" | xz >"$out/tb2.log.xz"
