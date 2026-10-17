#!/usr/bin/env bash
# Parameter grid: vac-lp on INSTANCE once per line of the configuration file
# GRID (uploaded with --tool; "<id> <TAB> <vac-lp flags> [<TAB> <binary>]",
# the optional binary another vac-lp uploaded with --tool, to compare two
# builds on the same node). Appends one line
# per configuration to OUTDIR/results.tsv: "<id>\t<exit status>\t<JSON>",
# with the JSON empty when the run printed none (timeout, memory). A run's
# stderr goes to OUTDIR/stderr.txt only when it is not empty: one file per
# instance, however many configurations, since clusters cap file counts.
#   runner.sh INSTANCE OUTDIR      (BIN_DIR, TIME_LIMIT from deploy.sh)
# Each configuration gets CONFIG_LIMIT seconds (default: TIME_LIMIT split
# evenly), so give deploy.sh --time-limit = configurations * CONFIG_LIMIT.
# Extra vac-lp arguments for every run: VACLP_ARGS. A configuration already
# in results.tsv is skipped, so a rerun of OUTDIR resumes.
set -uo pipefail
inst="$1" out="$2"
grid="$BIN_DIR/$(basename "${GRID:?set GRID to the uploaded configuration file}")"
[[ -s "$grid" ]] || { echo "no configuration file: $grid" >&2; exit 2; }
read -r -a extra <<<"${VACLP_ARGS:-}"
n=$(grep -c . "$grid")
limit=${CONFIG_LIMIT:-$((${TIME_LIMIT:-1800} / n))}
err="${TMPDIR:-/tmp}/vac-grid.$$.err"
trap 'rm -f "$err"' EXIT

while IFS= read -r line; do
  # Not `read` with a tab IFS: it merges the two tabs around empty flags.
  id=$(cut -sf1 <<<"$line") flags=$(cut -sf2 <<<"$line") bin=$(cut -sf3 <<<"$line")
  [[ -z "$id" || "$id" == \#* ]] && continue
  grep -q "^$id	" "$out/results.tsv" 2>/dev/null && continue
  read -r -a f <<<"$flags"
  json=$(timeout "$limit" "$BIN_DIR/${bin:-vac-lp}" --output-format json "${f[@]}" "${extra[@]}" "$inst" 2>"$err" | tail -1)
  status=${PIPESTATUS[0]}
  if [[ -s "$err" ]]; then
    { echo "== $id"; cat "$err"; } >>"$out/stderr.txt"
  fi
  printf '%s\t%s\t%s\n' "$id" "$status" "$json" >>"$out/results.tsv"
done <"$grid"
