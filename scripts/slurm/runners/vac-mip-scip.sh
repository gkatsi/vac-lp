#!/usr/bin/env bash
# vac-lp's learned rows given to SCIP as rows, or as user cuts that SCIP adds
# to its LP only when the LP solution violates them. Per instance:
#   orig   the 0/1 program as read (vac-lp --pure-lp --write-mip)
#   vac    vac-lp with VAC_FLAGS, writing the program it leaves (--write-mip:
#          model rows, learned rows, root fixings)
#   then SCIP (uploaded with --tool; static, no TBB, so one thread), gap 0,
#   MIP_LIMIT s, on:
#   scip-orig     the original program
#   scip-vac      vac-lp's program, learned rows in Subject To
#   scip-vaccuts  vac-lp's program, learned rows in a User Cuts section
# One line per run in OUTDIR/results.tsv: "<id>\t<exit status>\t<wall s>\t<JSON>",
# as in vac-mip.sh; `offset` is the arity-0 cost of a weighted CSP, which
# vac-lp's bound includes and the written objective does not. SCIP's logs
# (node table and statistics) end in OUTDIR/logs.tar.xz. Everything runs in
# node-local scratch.
#   runner.sh INSTANCE OUTDIR      (BIN_DIR from deploy.sh)
# SCIP_RUNS lists the programs SCIP runs on (default "orig vac vaccuts").
# Give deploy.sh --time-limit >= VAC_LIMIT + |SCIP_RUNS| * MIP_LIMIT + 300.
set -uo pipefail
inst="$1" out="$2"
vac_limit=${VAC_LIMIT:-300}
mip_limit=${MIP_LIMIT:-600}
mem_mb=${SCIP_MEM_MB:-12000}
read -r -a scip_runs <<<"${SCIP_RUNS:-orig vac vaccuts}"
read -r -a vac_flags <<<"${VAC_FLAGS:---cut-mode always --tolerance 1/128 --tick-budget 30000000000}"
work=$(mktemp -d "${TMPDIR:-/tmp}/vac-mip-scip.XXXXXX")
trap 'rm -rf "$work"' EXIT
logs="$work/logs"
mkdir -p "$logs"
cd "$work" || exit 2
done_run() { grep -q "^$1	" "$out/results.tsv" 2>/dev/null; }
now() { date +%s.%N; }
since() { awk -v a="$1" -v b="$(now)" 'BEGIN { printf "%.3f", b - a }'; }

"$BIN_DIR/vac-lp" --pure-lp --tick-budget 1 -q --write-mip "$work/orig.lp" "$inst" \
  >/dev/null 2>"$logs/orig-export.err"
offset=$(sed -n '1s/.*objective offset:\? *\(-\?[0-9]*\).*/\1/p' "$work/orig.lp")

start=$(now)
timeout "$vac_limit" "$BIN_DIR/vac-lp" --output-format json --verb "${vac_flags[@]}" \
  --write-mip "$work/vac.lp" "$inst" >"$work/vac.json" 2>"$logs/vac.verb"
status=$? wall=$(since "$start")
if ! done_run vac; then
  json=$(tail -1 "$work/vac.json")
  mip=$(sed -n 's/^mip: \(.*\)/\1/p' "$logs/vac.verb" | tail -1)
  printf 'vac\t%s\t%s\t{"mip":"%s","run":%s}\n' "$status" "$wall" "$mip" "${json:-null}" >>"$out/results.tsv"
fi
# The same program with the learned rows (named l<id>) in a User Cuts section.
# SCIP's LP reader looks one token past a row's right-hand side before creating
# the row, so the row just before the section header becomes a user cut (not
# checked, not in the LP); a vacuous row takes that place.
[[ -s "$work/vac.lp" ]] && awk '
  /^Subject To/ { print; s = 1; next }
  s && /^Bounds/ { if (nl) print " guard: + 1 x0 >= 0\nUser Cuts"; for (i = 1; i <= nl; i++) print L[i]; s = 0 }
  s && $1 ~ /^l[0-9]+:$/ { L[++nl] = $0; next }
  { print }' "$work/vac.lp" >"$work/vaccuts.lp"

scip_run() { # id program
  local id=$1 lp=$2
  done_run "$id" && return
  [[ -s "$lp" ]] || { printf '%s\t%s\t0\tnull\n' "$id" "no-program" >>"$out/results.tsv"; return; }
  local start status wall json
  start=$(now)
  timeout $((mip_limit + 120)) "$BIN_DIR/scip" \
    -c "set limits time $mip_limit" -c "set limits gap 0" -c "set limits memory $mem_mb" \
    -c "set display freq 1000" -c "read $lp" -c "optimize" -c "display statistics" -c "quit" \
    </dev/null >"$logs/$id.log" 2>&1
  status=$? wall=$(since "$start")
  json=$(awk '
    function num(s) { return (s ~ /^[-+]?[0-9.]+(e[-+]?[0-9]+)?$/) ? s + 0 : "null" }
    /^SCIP Status +:/          { st = $0; sub(/^SCIP Status +: +/, "", st) }
    /^Solving Time \(sec\) +:/ { t = $NF }
    /^Solving Nodes +:/        { nd = $4 }
    /^Primal Bound +:/         { pb = $4 }
    /^Dual Bound +:/           { db = $4 }
    /^  First LP value +:/     { flp = $5 }
    /^  Final Dual Bound +:/   { rdb = $5 }
    /^  First LP Iters +:/     { fli = $5 }
    /^  Final Root Iters +:/   { rli = $5 }
    END { gsub(/"/, "", st)
          printf "{\"status\":\"%s\",\"primal\":%s,\"dual\":%s,\"time_secs\":%s,\"nodes\":%s,\"first_lp\":%s,\"root_dual\":%s,\"first_lp_iters\":%s,\"root_iters\":%s,\"offset\":%s}",
          st, num(pb), num(db), num(t), num(nd), num(flp), num(rdb), num(fli), num(rli), (off == "" ? 0 : off) }' off="$offset" "$logs/$id.log")
  printf '%s\t%s\t%s\t%s\n' "$id" "$status" "$wall" "$json" >>"$out/results.tsv"
}
for p in "${scip_runs[@]}"; do scip_run "scip-$p" "$work/$p.lp"; done

tar -C "$work" -cJf "$out/logs.tar.xz" logs
