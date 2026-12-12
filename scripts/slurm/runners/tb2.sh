#!/usr/bin/env bash
# toulbar2 (uploaded with --tool) on a weighted CSP: its bound at the root and
# the best bounds its search reaches. One line in OUTDIR/results.tsv:
# "<id>\t<exit status>\t<wall s>\t<JSON>"; the JSON holds the root bounds
# ("Initial lower and upper bounds", after preprocessing), the final dual and
# primal bounds (equal when it proves an optimum), whether it did, and its own
# times. toulbar2 prints bounds in the instance's cost units, so with -C they
# are the scaled bounds divided back. Its output, less the per-solution lines,
# is kept in OUTDIR/<id>.log.xz.
#   runner.sh INSTANCE OUTDIR      (BIN_DIR, TIME_LIMIT from deploy.sh)
# TB2_FLAGS (default "-A -C=1000000"; a bare -A is VAC in preprocessing and
# at the root) and TB2_LIMIT, CPU seconds (default 3600); give deploy.sh
# --time-limit a few minutes above TB2_LIMIT. TB2_ID (default tb2) names the
# run, in results.tsv and the log, so that runs with other flags can share
# OUTDIR.
#
# An LP (.lp, .lp.xz) is first written out as a weighted CSP by toulbar2's own
# reader (-z), which posts each linear row as a knapsack constraint, because
# toulbar2 refuses -C on an LP. The reader leaves the forbidding cost at its
# default (about 5.7e16), which overflows once scaled, so it is lowered to one
# more than the sum of the largest finite cost of every cost table. The time
# taken is reported as "convert_secs".
set -uo pipefail
inst="$1" out="$2"
limit=${TB2_LIMIT:-3600}
read -r -a flags <<<"${TB2_FLAGS:--A -C=1000000}"
id=${TB2_ID:-tb2}
grep -q "^$id	" "$out/results.tsv" 2>/dev/null && exit 0
work=$(mktemp -d "${TMPDIR:-/tmp}/tb2.XXXXXX")
trap 'rm -rf "$work"' EXIT
now() { date +%s.%N; }

convert=null
case "$inst" in
*.lp | *.lp.xz)
    start=$(now)
    "$BIN_DIR/toulbar2" "$inst" -z="$work/raw.wcsp" -v=-1 -bt=0 >"$work/convert.txt" 2>&1
    awk '
      function finite(c) { return c != top }
      NR == 1 { top = $5; next }
      NR == 2 { next }
      pending > 0 { if (finite($NF) && $NF + 0 > best) best = $NF + 0
                    if (--pending == 0) sum += best; next }
      /[a-zA-Z]/ { next }
      { a = $1; d = $(a + 2); best = finite(d) ? d + 0 : 0; pending = $(a + 3) + 0
        if (pending == 0) sum += best }
      END { printf "%.0f\n", sum + 1 }' "$work/raw.wcsp" >"$work/top.txt"
    newtop=$(cat "$work/top.txt")
    oldtop=$(awk 'NR == 1 { print $5; exit }' "$work/raw.wcsp")
    sed -E "s/(^| )$oldtop( |$)/\1$newtop\2/g; s/(^| )$oldtop( |$)/\1$newtop\2/g" "$work/raw.wcsp" >"$work/inst.wcsp"
    rm -f "$work/raw.wcsp"*
    convert=$(awk -v a="$start" -v b="$(now)" 'BEGIN { printf "%.3f", b - a }')
    inst="$work/inst.wcsp"
    ;;
esac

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
json="${json%\}},\"convert_secs\":$convert}"
printf '%s\t%s\t%s\t%s\n' "$id" "$status" "$wall" "$json" >>"$out/results.tsv"
grep -v -e '^New solution:' -e '^Optimality gap:' "$work/tb2.txt" | xz >"$out/$id.log.xz"
