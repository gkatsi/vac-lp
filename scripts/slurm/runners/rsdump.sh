#!/usr/bin/env bash
# Dump the LP relaxations RoundingSat solves on an OPB instance (RS_DUMP_LP
# patch, ../roundingsat build-dump-static/) and convert them to vac-lp's
# integer LP form. Deploy with
#   --no-vaclp --tool .../roundingsat/build-dump-static/roundingsat
#   --tool scripts/rsdump2lp.py
#   runner.sh INSTANCE OUTDIR
# Writes OUTDIR/lp-<call>-{root,int}.i.lp.xz for calls 0, 1, 4, 16, ..., 1024
# (the docs/NOTEBOOK.md "RoundingSat's LPs" set), roundingsat.log and status.txt.
# RS_TIME (default 30) is RoundingSat's own time limit in seconds.
set -uo pipefail
inst="$1" out="$2"
t="${RS_TIME:-30}"
RS_DUMP_LP="$out/lp" timeout -s INT $((t + 5)) "$BIN_DIR/roundingsat" --time-limit="$t" "$inst" \
  >"$out/roundingsat.log" 2>&1
echo "roundingsat_status=$?" >"$out/status.txt"
shopt -s nullglob
for f in "$out"/lp-*.lp; do
  k=$(basename "$f" | cut -d- -f2)
  case $k in
    0 | 1 | 4 | 16 | 64 | 256 | 1024)
      python3 "$BIN_DIR/rsdump2lp.py" <"$f" | xz -1 >"${f%.lp}.i.lp.xz" ||
        echo "convert_failed=$(basename "$f")" >>"$out/status.txt" ;;
  esac
  rm -f "$f"
done
