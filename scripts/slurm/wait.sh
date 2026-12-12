#!/usr/bin/env bash
# Wait for cluster runs to finish, then fetch each one and delete it remotely.
#   scripts/slurm/wait.sh [--interval SECONDS] [--prune] RUN.env...
# Polls fetch.sh (which also brings home what has finished so far) on each
# run in turn, every
# SECONDS (default 300). A run is done when its "N/M finished" line has N = M.
# A fetch.sh that fails, or prints no such line, three polls in a row stops
# the script with an error instead of polling on: a broken check must not
# look like a slow run. One failure alone (a dropped connection) is retried.
# A held task (fetch.sh's "held:" lines; Slurm holds a task whose launch
# failed) stops the script too: it would never finish. Release it with
# `scontrol release JOB_TASK` on the cluster and wait again.
# --prune passes --prune to fetch.sh: each finished instance is deleted on
# the cluster once it is home, which keeps a large run inside the cluster's
# file-count quota.
set -euo pipefail
interval=300 prune=()
while [[ ${1-} == --* ]]; do
  case $1 in
    --interval) interval=$2; shift 2 ;;
    --prune) prune=(--prune); shift ;;
    *) echo "unknown option $1" >&2; exit 2 ;;
  esac
done
(($# > 0)) || { echo "usage: $0 [--interval SECONDS] [--prune] RUN.env..." >&2; exit 2; }
here=$(dirname "$0")
pending=("$@")
declare -A failures
while ((${#pending[@]} > 0)); do
  still=()
  for env in "${pending[@]}"; do
    progress=
    if out=$("$here/fetch.sh" "$env" "${prune[@]}" 2>&1); then
      progress=$(awk '{ for (i = 1; i < NF; i++) if ($(i + 1) ~ /^finished/ && $i ~ /^[0-9]+\/[0-9]+$/) { print $i; exit } }' <<<"$out")
    fi
    if [[ -z $progress ]]; then
      failures[$env]=$((${failures[$env]:-0} + 1))
      echo "$out" >&2
      ((failures[$env] < 3)) || { echo "wait.sh: fetch.sh failed or printed no 'N/M finished' line ${failures[$env]} times on $env" >&2; exit 1; }
      still+=("$env")
      continue
    fi
    failures[$env]=0
    if held=$(grep '^  held: ' <<<"$out"); then
      echo "$held" >&2
      echo "wait.sh: $(basename "$env" .env) has held tasks, which never run on their own; release them (scontrol release) and wait again" >&2
      exit 1
    fi
    done_n=${progress%/*} total=${progress#*/}
    echo "$(date +%H:%M) $(basename "$env" .env): $progress"
    if ((done_n == total)); then
      "$here/fetch.sh" "$env" --clean 2>&1 | tail -2
    else
      still+=("$env")
    fi
  done
  pending=("${still[@]}")
  ((${#pending[@]} > 0)) && sleep "$interval"
done
exit 0
