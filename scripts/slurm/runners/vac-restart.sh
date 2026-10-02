#!/usr/bin/env bash
# θ-schedule restart sweep: vac-lp on INSTANCE with --no-restart and with the
# restart (default policy, adjusted by RESTART_ARGS, e.g.
# "--restart-max-ratio 0 --restart-min-gain 1/1000").
# Writes base.json, restart.json, and the stderr of each to OUTDIR.
#   runner.sh INSTANCE OUTDIR      (BIN_DIR, TIME_LIMIT from deploy.sh)
# Extra vac-lp arguments for both runs: VACLP_ARGS (e.g. "--clamp" for MIPLIB / dumps).
set -uo pipefail
inst="$1" out="$2"
read -r -a extra <<<"${VACLP_ARGS:-}"
read -r -a restart <<<"${RESTART_ARGS:-}"
# Each variant gets half the instance's limit, so both always run.
half=$((${TIME_LIMIT:-1800} / 2))

"$BIN_DIR/vac-lp" --version >"$out/version.txt"
timeout "$half" "$BIN_DIR/vac-lp" --output-format json --no-restart "${extra[@]}" "$inst" \
  >"$out/base.json" 2>"$out/base.err"
echo "base_status=$?" >>"$out/status.txt"
timeout "$half" "$BIN_DIR/vac-lp" --output-format json "${restart[@]}" "${extra[@]}" "$inst" \
  >"$out/restart.json" 2>"$out/restart.err"
echo "restart_status=$?" >>"$out/status.txt"
