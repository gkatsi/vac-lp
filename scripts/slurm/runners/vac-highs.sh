#!/usr/bin/env bash
# vac-lp against HiGHS on the same node: HiGHS (uploaded with --tool) solves
# the LP relaxation by dual simplex, single thread, with presolve on and off;
# then vac-lp runs once per line of GRID, as in vac-grid.sh. One line per run
# in OUTDIR/results.tsv: "<id>\t<exit status>\t<wall s>\t<JSON>", the wall
# time including reading the model (HiGHS reads the decompressed file, vac-lp
# the .xz); HiGHS's JSON holds model_status, objective, iterations and
# time_secs from its own report. A weighted CSP is given to HiGHS as the LP
# vac-lp writes for it (`--write-lp`), whose objective leaves out the arity-0
# costs that vac-lp's bound includes: the JSON's `offset` holds them (0
# otherwise).
#   runner.sh INSTANCE OUTDIR      (BIN_DIR, TIME_LIMIT from deploy.sh)
# Each run gets CONFIG_LIMIT seconds (default 600); give deploy.sh
# --time-limit = (2 + GRID lines) * CONFIG_LIMIT.
set -uo pipefail
inst="$1" out="$2"
grid="$BIN_DIR/$(basename "${GRID:?set GRID to the uploaded configuration file}")"
[[ -s "$grid" ]] || { echo "no configuration file: $grid" >&2; exit 2; }
limit=${CONFIG_LIMIT:-600}
work=$(mktemp -d "${TMPDIR:-/tmp}/vac-highs.XXXXXX")
trap 'rm -rf "$work"' EXIT
done_run() { grep -q "^$1	" "$out/results.tsv" 2>/dev/null; }
now() { date +%s.%N; }
since() { awk -v a="$1" -v b="$(now)" 'BEGIN { printf "%.3f", b - a }'; }

case "$inst" in
  *.wcsp | *.wcsp.xz)
    "$BIN_DIR/vac-lp" --tick-budget 1 --write-lp "$work/model.lp" "$inst" >/dev/null 2>&1 ;;
  *.xz) xz -dc "$inst" >"$work/model.lp" ;;
  *.gz) gzip -dc "$inst" >"$work/model.lp" ;;
  *) cp "$inst" "$work/model.lp" ;;
esac
offset=$(sed -n 's/.*objective offset:\? *\(-\?[0-9]*\).*/\1/p' "$work/model.lp" | head -1)
for presolve in on off; do
  id="highs-presolve-$presolve"
  done_run "$id" && continue
  printf 'threads = 1\nsolve_relaxation = true\nsolver = simplex\nsimplex_strategy = 1\npresolve = %s\ntime_limit = %s\n' \
    "$presolve" "$limit" >"$work/options.txt"
  start=$(now)
  timeout $((limit + 60)) "$BIN_DIR/highs" --options_file "$work/options.txt" "$work/model.lp" >"$work/highs.txt" 2>&1
  status=$? wall=$(since "$start")
  json=$(awk -F: '
    /^Model status/        { gsub(/^ +| +$/, "", $2); s = $2 }
    /^Objective value/     { gsub(/ /, "", $2); o = $2 }
    /^Simplex   iterations/ { gsub(/ /, "", $2); i = $2 }
    /^HiGHS run time/      { gsub(/ /, "", $2); t = $2 }
    END { printf "{\"model_status\":\"%s\",\"objective\":%s,\"iterations\":%s,\"time_secs\":%s,\"offset\":%s}",
          s, (o == "" ? "null" : o), (i == "" ? "null" : i), (t == "" ? "null" : t), (off == "" ? 0 : off) }' off="${offset:-0}" "$work/highs.txt")
  printf '%s\t%s\t%s\t%s\n' "$id" "$status" "$wall" "$json" >>"$out/results.tsv"
done
rm -f "$work/model.lp"

while IFS=$'\t' read -r id flags; do
  [[ -z "$id" || "$id" == \#* ]] && continue
  done_run "$id" && continue
  read -r -a f <<<"$flags"
  start=$(now)
  json=$(timeout "$limit" "$BIN_DIR/vac-lp" --output-format json "${f[@]}" "$inst" 2>/dev/null | tail -1)
  status=${PIPESTATUS[0]} wall=$(since "$start")
  printf '%s\t%s\t%s\t%s\n' "$id" "$status" "$wall" "$json" >>"$out/results.tsv"
done <"$grid"
