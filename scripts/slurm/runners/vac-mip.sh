#!/usr/bin/env bash
# vac-lp as a preprocessor for a MIP solver, against the MIP solver alone.
# Per instance:
#   orig   the 0/1 program as read (vac-lp --pure-lp --write-mip, so both
#          programs are written by the same code and differ only in what
#          vac-lp adds)
#   vac    vac-lp with VAC_FLAGS, writing the 0/1 program it leaves: model
#          rows, learned rows, root fixings (--write-mip); --verb gives its
#          bound over time
#   then HiGHS (uploaded with --tool), one thread, gap 0, on each program:
#   root   stopped after the root node (mip_max_nodes = 1), ROOT_LIMIT s
#   full   to optimality, MIP_LIMIT s
# One line per run in OUTDIR/results.tsv: "<id>\t<exit status>\t<wall s>\t<JSON>".
# HiGHS's JSON holds its solving report; `offset` is the arity-0 cost of a
# weighted CSP, which vac-lp's bound includes and the written objective does
# not. Logs (HiGHS's B&B table is the anytime record) end in OUTDIR/logs.tar.xz.
# Everything is written on node-local scratch until then, and HiGHS runs there:
# its default log file is Highs.log in the working directory, and thousands of
# processes appending to one Highs.log on a shared filesystem block on it (a
# 4-row model took 150 s of wall time for under a second of CPU).
#   runner.sh INSTANCE OUTDIR      (BIN_DIR from deploy.sh)
# Give deploy.sh --time-limit >= VAC_LIMIT + 2 * (ROOT_LIMIT + MIP_LIMIT) + 120.
set -uo pipefail
inst="$1" out="$2"
vac_limit=${VAC_LIMIT:-300}
root_limit=${ROOT_LIMIT:-300}
mip_limit=${MIP_LIMIT:-600}
read -r -a vac_flags <<<"${VAC_FLAGS:---cut-mode always --tolerance 1/128 --tick-budget 30000000000}"
work=$(mktemp -d "${TMPDIR:-/tmp}/vac-mip.XXXXXX")
trap 'rm -rf "$work"' EXIT
logs="$work/logs"
mkdir -p "$logs"
cd "$work" || exit 2
done_run() { grep -q "^$1	" "$out/results.tsv" 2>/dev/null; }
now() { date +%s.%N; }
since() { awk -v a="$1" -v b="$(now)" 'BEGIN { printf "%.3f", b - a }'; }

# The programs are rewritten each time: they live on node-local scratch.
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

highs_run() { # id program mip_max_nodes limit
  local id=$1 lp=$2 nodes=$3 limit=$4
  done_run "$id" && return
  [[ -s "$lp" ]] || { printf '%s\t%s\t0\tnull\n' "$id" "no-program" >>"$out/results.tsv"; return; }
  {
    printf 'threads = 1\nmip_rel_gap = 0\ntime_limit = %s\nlog_file = %s\n' "$limit" "$work/highs-file.log"
    [[ -z "$nodes" ]] || printf 'mip_max_nodes = %s\n' "$nodes"
  } >"$work/options.txt"
  local start status wall json
  start=$(now)
  timeout $((limit + 60)) "$BIN_DIR/highs" --options_file "$work/options.txt" "$lp" >"$logs/$id.log" 2>&1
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
    END { printf "{\"status\":\"%s\",\"primal\":%s,\"dual\":%s,\"time_secs\":%s,\"nodes\":%s,\"lp_iterations\":%s,\"offset\":%s}",
          st, num(pb), num(db), num(t), num(nd), num(it), (off == "" ? 0 : off) }' off="$offset" "$logs/$id.log")
  printf '%s\t%s\t%s\t%s\n' "$id" "$status" "$wall" "$json" >>"$out/results.tsv"
}
highs_run highs-orig-root "$work/orig.lp" 1 "$root_limit"
highs_run highs-vac-root "$work/vac.lp" 1 "$root_limit"
highs_run highs-orig-full "$work/orig.lp" "" "$mip_limit"
highs_run highs-vac-full "$work/vac.lp" "" "$mip_limit"

rm -f "$work/highs-file.log"
tar -C "$work" -cJf "$out/logs.tar.xz" logs
