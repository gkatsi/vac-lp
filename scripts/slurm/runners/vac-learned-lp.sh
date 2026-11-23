#!/usr/bin/env bash
# The bound against the LP its own learned rows give. Runs vac-lp once per
# line of GRID, as vac-grid.sh does ("<id> <TAB> <vac-lp flags>", a discarded
# warm-up first), each with --write-mip: the program the solve leaves, model
# rows + live learned rows + root fixings. HiGHS (uploaded with --tool) then
# solves the LP relaxation, single thread, of
#   lp          the model alone (written by vac-lp --pure-lp, fixings freed)
#   <id>+rows   the model and that run's learned rows, fixings freed
#               (written only when the run learned rows)
#   <id>+fix    the same with the root fixings as bounds (written only when
#               the run fixed a column at the root)
# One line per run in OUTDIR/results.tsv: "<id>\t<exit status>\t<JSON>",
# vac-lp's own JSON for a configuration, for HiGHS {model_status, objective,
# iterations, time_secs, wall, rows, offset}; `offset` is a weighted CSP's
# arity-0 cost, in vac-lp's bound but not in the written objective. The
# programs live on node-local scratch and are deleted; HiGHS runs there too
# (vac-mip.sh: a shared Highs.log serialises thousands of processes).
#   runner.sh INSTANCE OUTDIR      (BIN_DIR from deploy.sh)
# Extra vac-lp arguments for every configuration: VACLP_ARGS. Each vac-lp run
# gets CONFIG_LIMIT s (default 300), each HiGHS run LP_LIMIT s (default 300);
# give deploy.sh --time-limit >= (lines + 1) * CONFIG_LIMIT
# + (2 * lines + 1) * LP_LIMIT.
set -uo pipefail
inst="$1" out="$2"
grid="$BIN_DIR/$(basename "${GRID:?set GRID to the uploaded configuration file}")"
[[ -s "$grid" ]] || { echo "no configuration file: $grid" >&2; exit 2; }
read -r -a extra <<<"${VACLP_ARGS:-}"
limit=${CONFIG_LIMIT:-300}
lp_limit=${LP_LIMIT:-300}
warmup=${WARMUP:-1}
work=$(mktemp -d "${TMPDIR:-/tmp}/vac-learned-lp.XXXXXX")
trap 'rm -rf "$work"' EXIT
cd "$work" || exit 2
done_run() { grep -q "^$1	" "$out/results.tsv" 2>/dev/null; }
now() { date +%s.%N; }
since() { awk -v a="$1" -v b="$(now)" 'BEGIN { printf "%.3f", b - a }'; }
# Root fixings are written as `x<j> = <0|1>` in Bounds; free them.
free_fixings() { sed -E 's/^ (x[0-9]+) = [01]$/ 0 <= \1 <= 1/' "$1" >"$2"; }
learned_rows() { grep -c '^ l[0-9]*:' "$1"; }
fixings() { grep -cE '^ x[0-9]+ = [01]$' "$1"; }

highs_lp() { # id program
  local id=$1 lp=$2 start status wall json offset rows
  done_run "$id" && return
  [[ -s "$lp" ]] || { printf '%s\tno-program\tnull\n' "$id" >>"$out/results.tsv"; return; }
  offset=$(sed -n '1s/.*objective offset:\? *\(-\?[0-9]*\).*/\1/p' "$lp")
  rows=$(learned_rows "$lp")
  printf 'threads = 1\nsolve_relaxation = true\ntime_limit = %s\nlog_file = %s\n' \
    "$lp_limit" "$work/highs-file.log" >"$work/options.txt"
  start=$(now)
  timeout $((lp_limit + 60)) "$BIN_DIR/highs" --options_file "$work/options.txt" "$lp" >"$work/highs.txt" 2>&1
  status=$? wall=$(since "$start")
  json=$(awk -F: '
    /^Model status/         { gsub(/^ +| +$/, "", $2); s = $2 }
    /^Objective value/      { gsub(/ /, "", $2); o = $2 }
    /^Simplex   iterations/ { gsub(/ /, "", $2); i = $2 }
    /^HiGHS run time/       { gsub(/ /, "", $2); t = $2 }
    END { printf "{\"model_status\":\"%s\",\"objective\":%s,\"iterations\":%s,\"time_secs\":%s,\"wall\":%s,\"rows\":%s,\"offset\":%s}",
          s, (o == "" ? "null" : o), (i == "" ? "null" : i), (t == "" ? "null" : t), w, r, (off == "" ? 0 : off) }' \
    off="${offset:-0}" w="$wall" r="$rows" "$work/highs.txt")
  printf '%s\t%s\t%s\n' "$id" "$status" "$json" >>"$out/results.tsv"
}

if ! done_run lp; then
  "$BIN_DIR/vac-lp" --pure-lp --tick-budget 1 -q --write-mip "$work/orig.mip.lp" "$inst" >/dev/null 2>&1
  free_fixings "$work/orig.mip.lp" "$work/orig.lp"
  highs_lp lp "$work/orig.lp"
  rm -f "$work/orig.mip.lp" "$work/orig.lp"
fi

while IFS= read -r line; do
  id=$(cut -sf1 <<<"$line") flags=$(cut -sf2 <<<"$line")
  [[ -z "$id" || "$id" == \#* ]] && continue
  done_run "$id" && continue
  read -r -a f <<<"$flags"
  if [[ "$warmup" == 1 ]]; then
    warmup=0
    timeout "$limit" "$BIN_DIR/vac-lp" --output-format json "${f[@]}" "${extra[@]}" "$inst" >/dev/null 2>&1
  fi
  mip="$work/$id.mip.lp"
  rm -f "$mip"
  json=$(timeout "$limit" "$BIN_DIR/vac-lp" --output-format json "${f[@]}" "${extra[@]}" \
    --write-mip "$mip" "$inst" 2>"$work/err" | tail -1)
  status=${PIPESTATUS[0]}
  if [[ -s "$work/err" ]]; then
    { echo "== $id"; cat "$work/err"; } >>"$out/stderr.txt"
  fi
  # The configuration's line goes last, so that a rerun of OUTDIR resumes
  # with the first configuration whose LPs are not all in.
  if [[ -s "$mip" ]]; then
    if [[ $(learned_rows "$mip") -gt 0 ]]; then
      free_fixings "$mip" "$work/$id.lp"
      highs_lp "$id+rows" "$work/$id.lp"
      rm -f "$work/$id.lp"
    fi
    [[ $(fixings "$mip") -gt 0 ]] && highs_lp "$id+fix" "$mip"
  fi
  rm -f "$mip"
  printf '%s\t%s\t%s\n' "$id" "$status" "$json" >>"$out/results.tsv"
done <"$grid"
