#!/usr/bin/env bash
# Fetch the results of a run submitted by deploy.sh, over one uncompressed
# `ssh | tar` stream (no scp; gzip on the login node was slower than the
# link). Safe to repeat while the job runs: each call brings back everything
# finished so far.
#
#   scripts/slurm/fetch.sh slurm-runs/RUN.env [--dest DIR] [--all] [--clean|--prune]
#   scripts/slurm/fetch.sh --remote USER@HOST --remote-dir DIR [--job-id ID]
#
# DIR defaults to slurm-runs/RUN/. Without --all only outputs/ of instances
# that have finished (outputs/*/done) and slurm/logs/ are transferred.
#
# --clean, once the job has left the queue: fetch everything but the uploaded
# instances/ and bin/, check that the local copy has every such file of the
# remote run, then delete the run directory on the cluster. Results are not meant to stay there: clusters cap
# both space and file counts, and a full quota fails the next job's writes.
#
# --prune, while the job runs: after the fetch, delete on the cluster every
# finished instance that is home: its packed/<name>.tar, or for an unpacked
# run its outputs/ directory and uploaded instance when the local copy has at
# least as many files. A long run's file count then stays near that of its
# pending instances.
#
# Packed instances (deploy.sh's default) arrive as packed/<name>.tar and are
# unpacked into outputs/<name>/ here, so the local layout is the same.
set -Eeuo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
remote="${VACLP_REMOTE:-}"
remote_dir=""
job_id=""
dest=""
all=0
clean=0
prune=0

die() { printf 'fetch.sh: %s\n' "$*" >&2; exit 1; }

while (($#)); do
  case "$1" in
    --remote) remote="$2"; shift ;;
    --remote-dir) remote_dir="$2"; shift ;;
    --job-id) job_id="$2"; shift ;;
    --dest) dest="$2"; shift ;;
    --all) all=1 ;;
    --clean) clean=1 ;;
    --prune) prune=1 ;;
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

# Remote tar exits 1 when a file changed as it was read (a running task's
# Slurm log): the copy of that file is stale, not the stream.
tar_ok='rc=$?; [ $rc -le 1 ]'
# A deploy.sh run packs each finished instance into packed/<name>.tar (unless
# --no-pack); unpack those into outputs/<name>/, the layout of the unpacked
# runs, and drop the local tar.
unpack() {
  local t
  mkdir -p "$dest/outputs"
  for t in "$dest"/packed/*.tar; do
    [[ -e "$t" ]] || continue
    tar -xf "$t" -C "$dest/outputs" && rm -f "$t"
  done
}
# Packed instances not yet unpacked here, one per line.
new_packed() {
  ssh "$remote" "cd $rdir && { ls packed 2>/dev/null | grep '\.tar\$' || true; }" |
    while read -r t; do [[ -e "$dest/outputs/${t%.tar}/done" ]] || echo "packed/$t"; done
}
if ((clean)); then
  ssh "$remote" "tar -C $rdir --exclude=./instances --exclude=./bin -cf - .; $tar_ok" | tar -xf - -C "$dest"
  unpack
elif ((all)); then
  ssh "$remote" "tar -C $rdir -cf - .; $tar_ok" | tar -xf - -C "$dest"
  unpack
else
  # Finished instance dirs only: a running one would arrive half-written.
  # slurm/logs appears only once a task has started.
  { new_packed; } >"$dest/.fetch-list"
  ssh "$remote" "cd $rdir && { cat; ls -d outputs/*/done 2>/dev/null | sed 's|/done\$||'; for p in slurm/logs instances.tsv deploy.txt; do [ -e \$p ] && echo \$p; done; } |
    tar -cf - -T -; $tar_ok" <"$dest/.fetch-list" | tar -xf - -C "$dest"
  rm -f "$dest/.fetch-list"
  unpack
fi

total=$(wc -l <"$dest/instances.tsv")
# Before any task finishes there is no outputs/: none done, none failed.
done_n=$({ find "$dest/outputs" -mindepth 2 -maxdepth 2 -name done 2>/dev/null || true; } | wc -l)
failed=$({ grep -L '^status=0$' "$dest"/outputs/*/done 2>/dev/null || true; } | wc -l)
printf '%s: %d/%d finished, %d non-zero status -> %s\n' "$run_name" "$done_n" "$total" "$failed" "$dest" >&2

if ((prune && !clean)); then
  # "<name> <local file count>" for every finished instance fetched; the
  # cluster deletes those whose remote copy has no more files.
  # A packed instance is deleted once it is unpacked here (its done file
  # comes last in the tar, so a whole directory is home).
  pruned=$(cd "$dest" && { find outputs -mindepth 2 -maxdepth 2 -name done 2>/dev/null || true; } |
    while read -r d; do d=${d%/done}; printf '%s %s\n' "${d#outputs/}" "$(find "$d" -type f | wc -l)"; done |
    ssh "$remote" "cd $rdir && n=0; while read -r name cnt; do
        if [ -f \"packed/\$name.tar\" ]; then rm -f \"packed/\$name.tar\"; n=\$((n + 1)); continue; fi
        [ -d \"outputs/\$name\" ] || continue
        [ \$(find \"outputs/\$name\" -type f | wc -l) -le \$cnt ] || continue
        rm -rf \"outputs/\$name\" \"instances/\$name\"; n=\$((n + 1))
      done; echo \$n")
  printf '%s: pruned %s finished instances on the cluster\n' "$run_name" "$pruned" >&2
fi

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
