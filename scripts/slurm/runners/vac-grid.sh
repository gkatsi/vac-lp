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
# evenly), so give deploy.sh --time-limit = (configurations + 1) * CONFIG_LIMIT.
# Extra vac-lp arguments for every run: VACLP_ARGS. In flags, @OUT@ becomes
# OUTDIR and @ID@ the configuration id (e.g. --oracle-call-log @OUT@/@ID@.tsv). A configuration already
# in results.tsv is skipped, so a rerun of OUTDIR resumes.
# Before the first configuration, a warm-up run of it is made and discarded:
# the first run on an instance is otherwise 6-8% slower, which biases any
# timing comparison against whichever configuration comes first. WARMUP=0
# turns it off. With the warm-up on, the default CONFIG_LIMIT splits
# TIME_LIMIT over configurations + 1.
set -uo pipefail
inst="$1" out="$2"
grid="$BIN_DIR/$(basename "${GRID:?set GRID to the uploaded configuration file}")"
[[ -s "$grid" ]] || { echo "no configuration file: $grid" >&2; exit 2; }
read -r -a extra <<<"${VACLP_ARGS:-}"
n=$(grep -v '^#' "$grid" | grep -c .)
warmup=${WARMUP:-1}
limit=${CONFIG_LIMIT:-$((${TIME_LIMIT:-1800} / (n + warmup)))}
err="${TMPDIR:-/tmp}/vac-grid.$$.err"
trap 'rm -f "$err"' EXIT

while IFS= read -r line; do
  # Not `read` with a tab IFS: it merges the two tabs around empty flags.
  id=$(cut -sf1 <<<"$line") flags=$(cut -sf2 <<<"$line") bin=$(cut -sf3 <<<"$line")
  [[ -z "$id" || "$id" == \#* ]] && continue
  grep -q "^$id	" "$out/results.tsv" 2>/dev/null && continue
  flags=${flags//@OUT@/$out} flags=${flags//@ID@/$id}
  read -r -a f <<<"$flags"
  if [[ "$warmup" == 1 ]]; then
    warmup=0
    timeout "$limit" "$BIN_DIR/${bin:-vac-lp}" --output-format json "${f[@]}" "${extra[@]}" "$inst" \
      >/dev/null 2>&1
  fi
  json=$(timeout "$limit" "$BIN_DIR/${bin:-vac-lp}" --output-format json "${f[@]}" "${extra[@]}" "$inst" 2>"$err" | tail -1)
  status=${PIPESTATUS[0]}
  if [[ -s "$err" ]]; then
    { echo "== $id"; cat "$err"; } >>"$out/stderr.txt"
  fi
  printf '%s\t%s\t%s\n' "$id" "$status" "$json" >>"$out/results.tsv"
done <"$grid"
