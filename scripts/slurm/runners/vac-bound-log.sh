#!/usr/bin/env bash
# The bound against time, for anytime plots. Runs vac-lp once per line of
# GRID, as vac-grid.sh does ("<id> <TAB> <vac-lp flags> [<TAB> <binary>]", the
# optional binary another vac-lp uploaded with --tool; a discarded warm-up
# first), each with --bound-log; then HiGHS's dual simplex on the LP
# relaxation (the model alone, written by vac-lp --pure-lp, fixings freed),
# single thread, cost perturbation off so that every phase-2 objective with no
# dual infeasibility is a lower bound, at log_dev_level 1 for a line per
# rebuild, each line stamped with the wall clock as it arrives.
#   OUTDIR/results.tsv  "<id>\t<exit status>\t<JSON>": vac-lp's JSON, or for
#                       `highs` {model_status, objective, time_secs, wall, offset}
#   OUTDIR/bounds.tsv   "<id>\t<time_secs>\t<ticks>\t<bound>"; ticks are empty
#                       for `highs`. vac-lp's lines are --bound-log's; HiGHS's
#                       are dual phase-2 lines with no dual infeasibility, kept
#                       only when HiGHS ends Optimal or at its time limit, time
#                       from its first line after the file is read (vac-lp's
#                       time also excludes reading), bound with `offset` added.
#   runner.sh INSTANCE OUTDIR      (BIN_DIR from deploy.sh)
# Extra vac-lp arguments for every configuration: VACLP_ARGS. Each vac-lp run
# gets CONFIG_LIMIT s (default 300), HiGHS LP_LIMIT s (default 300).
set -uo pipefail
export LC_ALL=C   # EPOCHREALTIME and awk read a decimal point
inst="$1" out="$2"
grid="$BIN_DIR/$(basename "${GRID:?set GRID to the uploaded configuration file}")"
[[ -s "$grid" ]] || { echo "no configuration file: $grid" >&2; exit 2; }
read -r -a extra <<<"${VACLP_ARGS:-}"
limit=${CONFIG_LIMIT:-300}
lp_limit=${LP_LIMIT:-300}
warmup=${WARMUP:-1}
work=$(mktemp -d "${TMPDIR:-/tmp}/vac-bound-log.XXXXXX")
trap 'rm -rf "$work"' EXIT
cd "$work" || exit 2
done_run() { grep -q "^$1	" "$out/results.tsv" 2>/dev/null; }

while IFS= read -r line; do
  id=$(cut -sf1 <<<"$line") flags=$(cut -sf2 <<<"$line") bin=$(cut -sf3 <<<"$line")
  [[ -z "$id" || "$id" == \#* ]] && continue
  done_run "$id" && continue
  read -r -a f <<<"$flags"
  if [[ "$warmup" == 1 ]]; then
    warmup=0
    timeout "$limit" "$BIN_DIR/${bin:-vac-lp}" --output-format json "${f[@]}" "${extra[@]}" "$inst" >/dev/null 2>&1
  fi
  rm -f "$work/log"
  json=$(timeout "$limit" "$BIN_DIR/${bin:-vac-lp}" --output-format json "${f[@]}" "${extra[@]}" \
    --bound-log "$work/log" "$inst" 2>"$work/err" | tail -1)
  status=${PIPESTATUS[0]}
  if [[ -s "$work/err" ]]; then
    { echo "== $id"; cat "$work/err"; } >>"$out/stderr.txt"
  fi
  # A run killed by the time limit still leaves the lines written so far.
  [[ -s "$work/log" ]] && grep -v '^#' "$work/log" | sed "s/^/$id\t/" >>"$out/bounds.tsv"
  printf '%s\t%s\t%s\n' "$id" "$status" "${json:-null}" >>"$out/results.tsv"
done <"$grid"

if ! done_run highs; then
  "$BIN_DIR/vac-lp" --pure-lp --tick-budget 1 -q --write-mip "$work/orig.mip.lp" "$inst" >/dev/null 2>&1
  sed -E 's/^ (x[0-9]+) = [01]$/ 0 <= \1 <= 1/' "$work/orig.mip.lp" >"$work/orig.lp"
  rm -f "$work/orig.mip.lp"
  offset=$(sed -n '1s/.*objective offset:\? *\(-\?[0-9]*\).*/\1/p' "$work/orig.lp")
  printf '%s\n' 'threads = 1' 'solve_relaxation = true' 'simplex_strategy = 1' \
    'dual_simplex_cost_perturbation_multiplier = 0' 'log_dev_level = 1' \
    "time_limit = $lp_limit" "log_file = $work/highs-file.log" >"$work/options.txt"
  start=$EPOCHREALTIME
  timeout $((lp_limit + 60)) "$BIN_DIR/highs" --options_file "$work/options.txt" "$work/orig.lp" 2>&1 |
    while IFS= read -r l; do printf '%s %s\n' "$EPOCHREALTIME" "$l"; done >"$work/highs.txt"
  status=${PIPESTATUS[0]}
  awk -v start="$start" -v off="${offset:-0}" -v id=highs -v res="$out/results.tsv" -v bl="$out/bounds.tsv" '
    { t = $1; $1 = ""; sub(/^ /, "") }
    !t0 && /^Coefficient ranges/ { t0 = t }
    /^DuPh2 / && t0 && !/Du: [1-9]/ { n++; bt[n] = t - t0; bv[n] = $3 + off }
    /^Model status/ { s = $0; sub(/^[^:]*: */, "", s); sub(/ +$/, "", s); tend = t }
    /^Objective value/ { o = $0; sub(/^[^:]*: */, "", o); gsub(/ /, "", o) }
    END {
      if (!t0) t0 = start
      # A phase-2 objective is a bound only if HiGHS ends optimal or at its
      # time limit; a numerical failure logs values that are no bound.
      if (s == "Optimal" || s == "Time limit reached")
        for (i = 1; i <= n; i++) printf "%s\t%.6f\t\t%.17g\n", id, bt[i], bv[i] >>bl
      if (s == "Optimal" && o != "")
        printf "%s\t%.6f\t\t%.17g\n", id, tend - t0, o + off >>bl
      printf "%s\t%s\t{\"model_status\":\"%s\",\"objective\":%s,\"time_secs\":%.6f,\"wall\":%.3f,\"offset\":%s}\n",
        id, status, s, (o == "" ? "null" : o), (tend ? tend - t0 : 0), (tend ? tend : t) - start, off >>res
    }' status="$status" "$work/highs.txt"
fi
