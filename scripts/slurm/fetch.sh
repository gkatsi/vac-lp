#!/usr/bin/env bash
# Fetch the results of a run submitted by deploy.sh, over one `ssh | tar`
# stream (no scp). Safe to repeat while the job runs: each call brings back
# everything finished so far.
#
#   scripts/slurm/fetch.sh slurm-runs/RUN.env [--dest DIR] [--all]
#   scripts/slurm/fetch.sh --remote USER@HOST --remote-dir DIR [--job-id ID]
#
# DIR defaults to slurm-runs/RUN/. Without --all only outputs/ of instances
# that have finished (outputs/*/done) and slurm/logs/ are transferred.
set -Eeuo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
remote="${VACLP_REMOTE:-}"
remote_dir=""
job_id=""
dest=""
all=0

die() { printf 'fetch.sh: %s\n' "$*" >&2; exit 1; }

while (($#)); do
  case "$1" in
    --remote) remote="$2"; shift ;;
    --remote-dir) remote_dir="$2"; shift ;;
    --job-id) job_id="$2"; shift ;;
    --dest) dest="$2"; shift ;;
    --all) all=1 ;;
    -h | --help) sed -n '2,11p' "$0"; exit 0 ;;
    *.env)
      # shellcheck disable=SC1090
      source "$1" ;;
    *) die "unknown argument: $1" ;;
  esac
  shift
done
[[ -n "$remote" && -n "$remote_dir" ]] || die "need a RUN.env or --remote and --remote-dir"
run_name="$(basename "$remote_dir")"
dest="${dest:-$repo_root/slurm-runs/$run_name}"
mkdir -p "$dest"

rdir="$(printf %q "$remote_dir")"
if [[ -n "$job_id" ]]; then
  # One line per state, e.g. "12 RUNNING", "300 PENDING"; empty when done.
  ssh "$remote" "squeue -h -j $job_id -r -o %T 2>/dev/null | sort | uniq -c" |
    sed 's/^/  queue: /' >&2 || true
fi

if ((all)); then
  ssh "$remote" "tar -C $rdir -czf - ." | tar -xzf - -C "$dest"
else
  # Finished instance dirs only: a running one would arrive half-written.
  ssh "$remote" "cd $rdir && { ls -d outputs/*/done 2>/dev/null | sed 's|/done\$||'; echo slurm/logs; echo instances.tsv; echo deploy.txt; } |
    tar -czf - -T -" | tar -xzf - -C "$dest"
fi

total=$(wc -l <"$dest/instances.tsv")
done_n=$(find "$dest/outputs" -mindepth 2 -maxdepth 2 -name done 2>/dev/null | wc -l)
failed=$(grep -L '^status=0$' "$dest"/outputs/*/done 2>/dev/null | wc -l)
printf '%s: %d/%d finished, %d non-zero status -> %s\n' "$run_name" "$done_n" "$total" "$failed" "$dest" >&2
