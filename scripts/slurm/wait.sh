#!/usr/bin/env bash
# Wait for cluster runs to finish, then fetch each one and delete it remotely.
#   scripts/slurm/wait.sh [--interval SECONDS] RUN.env...
# Polls fetch.sh (which also brings home what has finished so far) every
# SECONDS (default 300). A run is done when its "N/M finished" line has N = M.
# Any fetch.sh output without that line is an error, and the script stops at
# once instead of polling on: a broken check must not look like a slow run.
set -euo pipefail
interval=300
if [[ ${1-} == --interval ]]; then interval=$2; shift 2; fi
(($# > 0)) || { echo "usage: $0 [--interval SECONDS] RUN.env..." >&2; exit 2; }
here=$(dirname "$0")
for env in "$@"; do
  while :; do
    out=$("$here/fetch.sh" "$env" 2>&1) || { echo "$out" >&2; echo "wait.sh: fetch.sh failed on $env" >&2; exit 1; }
    progress=$(awk '{ for (i = 1; i < NF; i++) if ($(i + 1) ~ /^finished/ && $i ~ /^[0-9]+\/[0-9]+$/) { print $i; exit } }' <<<"$out")
    [[ -n $progress ]] || { echo "$out" >&2; echo "wait.sh: no 'N/M finished' line for $env" >&2; exit 1; }
    done_n=${progress%/*} total=${progress#*/}
    echo "$(date +%H:%M) $(basename "$env" .env): $progress"
    ((done_n == total)) && break
    sleep "$interval"
  done
  "$here/fetch.sh" "$env" --clean 2>&1 | tail -2
done
