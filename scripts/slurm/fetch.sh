#!/usr/bin/env bash
# Fetch the results of a run submitted by deploy.sh, over one uncompressed
# `ssh | tar` stream (no scp; gzip on the login node was slower than the
# link). Safe to repeat while the job runs: each call brings back everything
# finished so far.
#
#   scripts/slurm/fetch.sh slurm-runs/RUN.env [--dest DIR] [--all] [--clean]
#   scripts/slurm/fetch.sh --remote USER@HOST --remote-dir DIR [--job-id ID]
#
# DIR defaults to slurm-runs/RUN/. Without --all only outputs/ of instances
# that have finished (outputs/*/done) and slurm/logs/ are transferred.
#
# --clean, once the job has left the queue: fetch everything but the uploaded
# instances/ and bin/, check that the local copy has every such file of the
# remote run, then delete the run directory on the cluster. Results are not meant to stay there: clusters cap
# both space and file counts, and a full quota fails the next job's writes.
set -Eeuo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
remote="${VACLP_REMOTE:-}"
remote_dir=""
job_id=""
dest=""
all=0
clean=0

die() { printf 'fetch.sh: %s\n' "$*" >&2; exit 1; }

while (($#)); do
  case "$1" in
    --remote) remote="$2"; shift ;;
    --remote-dir) remote_dir="$2"; shift ;;
    --job-id) job_id="$2"; shift ;;
    --dest) dest="$2"; shift ;;
    --all) all=1 ;;
    --clean) clean=1 ;;
    -h | --help) sed -n '2,16p' "$0"; exit 0 ;;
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
  # A held task (a launch failure is requeued held) never runs on its own:
  # it gets a "held:" line naming it, which wait.sh stops on.
  queue=$(ssh "$remote" "squeue -h -j $job_id -r -o '%i|%T|%r' 2>/dev/null" || true)
  if [[ -n "$queue" ]]; then
    cut -d'|' -f2 <<<"$queue" | sort | uniq -c | sed 's/^/  queue: /' >&2
    awk -F'|' 'tolower($3) ~ /held/ { print "  held: " $1 " (" $3 ")" }' <<<"$queue" >&2
  fi
fi

if ((clean)); then
  ssh "$remote" "tar -C $rdir --exclude=./instances --exclude=./bin -cf - ." | tar -xf - -C "$dest"
elif ((all)); then
  ssh "$remote" "tar -C $rdir -cf - ." | tar -xf - -C "$dest"
else
  # Finished instance dirs only: a running one would arrive half-written.
  # slurm/logs appears only once a task has started.
  ssh "$remote" "cd $rdir && { ls -d outputs/*/done 2>/dev/null | sed 's|/done\$||'; for p in slurm/logs instances.tsv deploy.txt; do [ -e \$p ] && echo \$p; done; } |
    tar -cf - -T -" | tar -xf - -C "$dest"
fi

total=$(wc -l <"$dest/instances.tsv")
# Before any task finishes there is no outputs/: none done, none failed.
done_n=$({ find "$dest/outputs" -mindepth 2 -maxdepth 2 -name done 2>/dev/null || true; } | wc -l)
failed=$({ grep -L '^status=0$' "$dest"/outputs/*/done 2>/dev/null || true; } | wc -l)
printf '%s: %d/%d finished, %d non-zero status -> %s\n' "$run_name" "$done_n" "$total" "$failed" "$dest" >&2

if ((clean)); then
  [[ -n "$job_id" ]] || die "--clean needs the job id (a RUN.env or --job-id)"
  if [[ -n "$(ssh "$remote" "squeue -h -j $job_id 2>/dev/null")" ]]; then
    die "job $job_id is still queued or running; not cleaning"
  fi
  count='find . -path ./instances -prune -o -path ./bin -prune -o -type f -print | wc -l'
  remote_files=$(ssh "$remote" "cd $rdir && $count")
  local_files=$(cd "$dest" && eval "$count")
  ((local_files >= remote_files)) ||
    die "local copy has $local_files files, the remote run $remote_files; not cleaning"
  ssh "$remote" "rm -rf $rdir"
  printf '%s: removed from %s (%d files, all fetched)\n' "$run_name" "$remote" "$remote_files" >&2
fi
