#!/usr/bin/env bash
# Parameter grid: vac-lp on INSTANCE once per line of the configuration file
# GRID (uploaded with --tool; "<id> <TAB> <vac-lp flags>"), writing <id>.json
# and <id>.err to OUTDIR and "<id> <exit status>" to status.txt.
#   runner.sh INSTANCE OUTDIR      (BIN_DIR, TIME_LIMIT from deploy.sh)
# Each configuration gets CONFIG_LIMIT seconds (default: TIME_LIMIT split
# evenly), so give deploy.sh --time-limit = configurations * CONFIG_LIMIT.
# Extra vac-lp arguments for every run: VACLP_ARGS. A configuration that
# already has a status line is skipped, so a rerun of OUTDIR resumes.
set -uo pipefail
inst="$1" out="$2"
grid="$BIN_DIR/$(basename "${GRID:?set GRID to the uploaded configuration file}")"
[[ -s "$grid" ]] || { echo "no configuration file: $grid" >&2; exit 2; }
read -r -a extra <<<"${VACLP_ARGS:-}"
n=$(grep -c . "$grid")
limit=${CONFIG_LIMIT:-$((${TIME_LIMIT:-1800} / n))}

"$BIN_DIR/vac-lp" --version >"$out/version.txt"
while IFS=$'\t' read -r id flags; do
  [[ -z "$id" || "$id" == \#* ]] && continue
  grep -q "^$id " "$out/status.txt" 2>/dev/null && continue
  read -r -a f <<<"$flags"
  timeout "$limit" "$BIN_DIR/vac-lp" --output-format json "${f[@]}" "${extra[@]}" "$inst" \
    >"$out/$id.json" 2>"$out/$id.err"
  echo "$id $?" >>"$out/status.txt"
done <"$grid"
