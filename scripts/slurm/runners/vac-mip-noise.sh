#!/usr/bin/env bash
# How much of the HiGHS difference between the original 0/1 program and the
# one vac-lp writes (vac-mip.sh) is HiGHS's own run-to-run variability.
# Per instance, both programs are written as in vac-mip.sh, then HiGHS
# (uploaded with --tool; one thread, gap 0, MIP_LIMIT s) runs on:
#   orig-s<k>      the original program, random_seed = k, for k in SEEDS
#   vac-s<k>       vac-lp's program, random_seed = k
#   vac-cutsfirst  vac-lp's program with the learned rows before the model
#                  rows, random_seed = 0 (seed 0 as given is in vac-mip.sh)
# One line per run in OUTDIR/results.tsv, as in vac-mip.sh; logs in
# OUTDIR/logs.tar.xz. HiGHS runs in node-local scratch with its own log file.
#   runner.sh INSTANCE OUTDIR      (BIN_DIR from deploy.sh)
# Give deploy.sh --time-limit >= VAC_LIMIT + (2 * |SEEDS| + 1) * MIP_LIMIT + 300.
set -uo pipefail
inst="$1" out="$2"
vac_limit=${VAC_LIMIT:-300}
mip_limit=${MIP_LIMIT:-600}
read -r -a seeds <<<"${SEEDS:-1 2}"
read -r -a vac_flags <<<"${VAC_FLAGS:---cut-mode always --tolerance 1/128 --tick-budget 30000000000}"
work=$(mktemp -d "${TMPDIR:-/tmp}/vac-mip-noise.XXXXXX")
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
timeout "$vac_limit" "$BIN_DIR/vac-lp" --output-format json "${vac_flags[@]}" \
  --write-mip "$work/vac.lp" "$inst" >"$work/vac.json" 2>"$logs/vac.err"
status=$? wall=$(since "$start")
if ! done_run vac; then
  mip=$(sed -n 's/^mip: \(.*\)/\1/p' "$logs/vac.err" | tail -1)
  printf 'vac\t%s\t%s\t{"mip":"%s","run":%s}\n' "$status" "$wall" "$mip" "$(tail -1 "$work/vac.json" | grep . || echo null)" >>"$out/results.tsv"
fi
# Learned rows (named l<id>) moved to the top of the Subject To section.
[[ -s "$work/vac.lp" ]] && awk '
  /^Subject To/ { print; s = 1; next }
  s && /^Bounds/ { for (i = 1; i <= nl; i++) print L[i]; for (i = 1; i <= nc; i++) print C[i]; s = 0 }
  s { if ($1 ~ /^l[0-9]+:$/) L[++nl] = $0; else C[++nc] = $0; next }
  { print }' "$work/vac.lp" >"$work/vac-cutsfirst.lp"

highs_run() { # id program seed
  local id=$1 lp=$2 seed=$3
  done_run "$id" && return
  [[ -s "$lp" ]] || { printf '%s\t%s\t0\tnull\n' "$id" "no-program" >>"$out/results.tsv"; return; }
  printf 'threads = 1\nmip_rel_gap = 0\ntime_limit = %s\nrandom_seed = %s\nlog_file = %s\n' \
    "$mip_limit" "$seed" "$work/highs-file.log" >"$work/options.txt"
  local start status wall json
  start=$(now)
  timeout $((mip_limit + 60)) "$BIN_DIR/highs" --options_file "$work/options.txt" "$lp" >"$logs/$id.log" 2>&1
  status=$? wall=$(since "$start")
  json=$(awk '
    function val(s) { sub(/^ *[A-Za-z. -]+  +/, "", s); gsub(/^ +| +$/, "", s); return s }
    function num(s) { return (s ~ /^-?[0-9.]+(e[-+]?[0-9]+)?$/) ? s : "null" }
    /^Solving report/       { r = 1 }
    r && /^  Status /       { st = val($0) }
    r && /^  Primal bound / { pb = val($0) }
    r && /^  Dual bound /   { db = val($0) }
    r && /^  Timing /       { t = val($0) }
    r && /^  Nodes /        { nd = val($0) }
    r && /^  LP iterations/ { it = val($0); r = 0 }
    END { printf "{\"status\":\"%s\",\"primal\":%s,\"dual\":%s,\"time_secs\":%s,\"nodes\":%s,\"lp_iterations\":%s,\"offset\":%s,\"seed\":%s}",
          st, num(pb), num(db), num(t), num(nd), num(it), (off == "" ? 0 : off), seed }' off="$offset" seed="$seed" "$logs/$id.log")
  printf '%s\t%s\t%s\t%s\n' "$id" "$status" "$wall" "$json" >>"$out/results.tsv"
}
for k in "${seeds[@]}"; do
  highs_run "orig-s$k" "$work/orig.lp" "$k"
  highs_run "vac-s$k" "$work/vac.lp" "$k"
done
highs_run vac-cutsfirst "$work/vac-cutsfirst.lp" 0

rm -f "$work/highs-file.log"
tar -C "$work" -cJf "$out/logs.tar.xz" logs
