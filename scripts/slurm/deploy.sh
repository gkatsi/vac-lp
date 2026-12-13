#!/usr/bin/env bash
# Upload an experiment (binaries, a runner script, the instances it tests) to a
# Slurm cluster and submit it as a job array. Results come back with fetch.sh.
#
# Everything travels as `tar | ssh` streams: scp is far slower on many small
# files. Instances are uploaded, not assumed to exist remotely.
#
# Settings, lowest precedence first:
#   built-in defaults < --config FILE (or $VACLP_SLURM_CONFIG) < VACLP_* env < flags
# Every config variable NAME can be given as the environment variable
# VACLP_<NAME in upper case>, e.g. remote -> VACLP_REMOTE.
#
# Remote layout of one run, $remote_dir_base/JOBNAME-DATE-COMMIT[-dirty]:
#   bin/            vac-lp, --tool files, runner.sh, lib/ (bundled .so files)
#   instances/      NNNNN-<basename>, one per line of instances.tsv
#   instances.tsv   index <TAB> uploaded path <TAB> original local path
#   slurm/          job.sbatch, logs/
#   packed/NNNNN-<basename>.tar the instance's output directory, packed when
#                   it finishes (the default): the runner writes to node-local
#                   scratch, and the run leaves one file per instance on the
#                   cluster's filesystem; the uploaded instance is deleted
#   outputs/NNNNN-<basename>/   with --no-pack: whatever the runner writes,
#                   plus run.log and done, in place
#   deploy.txt      the deploy command, commit, vac-lp --version
#   working-tree.diff           when the tree was dirty
set -Eeuo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
original_argv=("$0" "$@")

# ── Defaults ────────────────────────────────────────────────────────────────
remote=""
remote_dir_base=""
job_name="vaclp"
partition=""
account=""
qos=""
constraint=""                 # node features, e.g. one CPU type for timings
cpus_per_task="1"
slurm_mem="8G"
mem_limit_mb="7168"           # ulimit -v / runsolver -M, below slurm_mem
time_limit_seconds="1800"     # per instance (runsolver -C, else timeout)
slurm_time=""                 # default: per-task instances * time limit + 10 min
instances_per_task="1"        # >1 packs several instances into one array task
max_concurrent_tasks=""
runsolver_source=""           # local runsolver to upload; empty = no runsolver
remote_runsolver=""           # or an existing remote path
runner=""                     # local runner script: runner INSTANCE OUTDIR
instance_list=""              # local file, one instance path per line
tools=()                      # extra local files for bin/
bundle_libs=0                 # copy non-libc shared libs of tools into bin/lib
build_vaclp=1                 # build and upload a static vac-lp
runner_env=()                 # NAME=VALUE pairs exported to the runner
dry_run=0
pack=1                        # pack each finished instance into one file

config_vars=(remote remote_dir_base job_name partition account qos constraint cpus_per_task
  slurm_mem mem_limit_mb time_limit_seconds slurm_time instances_per_task
  max_concurrent_tasks runsolver_source remote_runsolver runner instance_list
  bundle_libs build_vaclp)

usage() {
  cat <<'EOF'
Usage:
  scripts/slurm/deploy.sh [--config FILE] --runner RUNNER --instances LIST [options]

Required (flag, config, or VACLP_* env):
  --remote USER@HOST           SSH target                       (VACLP_REMOTE)
  --remote-dir DIR             parent remote dir; the run gets  (VACLP_REMOTE_DIR_BASE)
                               JOBNAME-DATE-COMMIT[-dirty] below it
  --runner FILE                local script, called as          (VACLP_RUNNER)
                               runner.sh INSTANCE OUTDIR, with BIN_DIR,
                               RUN_DIR, TIME_LIMIT, MEM_LIMIT_MB in the env
  --instances FILE             local list of instance paths     (VACLP_INSTANCE_LIST)
                               (`-` reads stdin)

Slurm and limits:
  --job-name NAME              default vaclp
  --partition P  --account A  --qos Q
  --constraint FEATURES        sbatch --constraint: nodes with these features,
                               e.g. one CPU type so that rates are comparable
  --cpus-per-task N            default 1
  --slurm-mem MEM              default 8G
  --mem-limit-mb MB            ulimit -v and runsolver -M; default 7168
  --time-limit SECONDS         per instance; default 1800
  --slurm-time TIME            default: instances-per-task * limit + 10 min
  --instances-per-task N       run N instances sequentially per array task
  --max-concurrent-tasks N     --array=...%N
  --runsolver FILE             upload runsolver and wrap each instance with it
  --remote-runsolver PATH      use an existing remote runsolver

Payload:
  --tool FILE                  extra file for bin/ (repeatable)
  --bundle-libs                also upload the tools' shared libraries
                               (except glibc's) into bin/lib
  --no-vaclp                   do not build/upload vac-lp
  --no-pack                    leave outputs/<instance>/ in place on the
                               cluster instead of one packed/<instance>.tar
  --env NAME=VALUE             export to the runner (repeatable)

Other:
  --config FILE                bash file setting the variables above
                               (see slurm.conf.example); also $VACLP_SLURM_CONFIG
  --dry-run                    print what would happen; stage locally only
EOF
}

die() { printf 'deploy.sh: %s\n' "$*" >&2; exit 1; }

# ── Config file, then env, then flags ───────────────────────────────────────
config_file="${VACLP_SLURM_CONFIG:-}"
for ((i = 1; i <= $#; i++)); do
  if [[ "${!i}" == --config ]]; then j=$((i + 1)); config_file="${!j:-}"; fi
done
if [[ -n "$config_file" ]]; then
  [[ -f "$config_file" ]] || die "config file not found: $config_file"
  # shellcheck disable=SC1090
  source "$config_file"
fi
for v in "${config_vars[@]}"; do
  env_name="VACLP_${v^^}"
  if [[ -n "${!env_name+x}" ]]; then printf -v "$v" '%s' "${!env_name}"; fi
done

while (($#)); do
  case "$1" in
    --config) shift ;;
    --remote) remote="$2"; shift ;;
    --remote-dir) remote_dir_base="$2"; shift ;;
    --runner) runner="$2"; shift ;;
    --instances) instance_list="$2"; shift ;;
    --job-name) job_name="$2"; shift ;;
    --partition) partition="$2"; shift ;;
    --account) account="$2"; shift ;;
    --qos) qos="$2"; shift ;;
    --constraint) constraint="$2"; shift ;;
    --cpus-per-task) cpus_per_task="$2"; shift ;;
    --slurm-mem) slurm_mem="$2"; shift ;;
    --mem-limit-mb) mem_limit_mb="$2"; shift ;;
    --time-limit) time_limit_seconds="$2"; shift ;;
    --slurm-time) slurm_time="$2"; shift ;;
    --instances-per-task) instances_per_task="$2"; shift ;;
    --max-concurrent-tasks) max_concurrent_tasks="$2"; shift ;;
    --runsolver) runsolver_source="$2"; shift ;;
    --remote-runsolver) remote_runsolver="$2"; shift ;;
    --tool) tools+=("$2"); shift ;;
    --bundle-libs) bundle_libs=1 ;;
    --no-vaclp) build_vaclp=0 ;;
    --no-pack) pack=0 ;;
    --env) runner_env+=("$2"); shift ;;
    --dry-run) dry_run=1 ;;
    -h | --help) usage; exit 0 ;;
    *) die "unknown option: $1 (see --help)" ;;
  esac
  shift
done

[[ -n "$remote" ]] || die "--remote is required"
[[ -n "$remote_dir_base" ]] || die "--remote-dir is required"
[[ -n "$runner" && -f "$runner" ]] || die "--runner must name a local file"
[[ -n "$instance_list" ]] || die "--instances is required"
[[ -z "$runsolver_source" || -z "$remote_runsolver" ]] ||
  die "--runsolver and --remote-runsolver are mutually exclusive"
for e in "${runner_env[@]}"; do [[ "$e" == [A-Za-z_]*=* ]] || die "bad --env: $e"; done

# ── Run identity ────────────────────────────────────────────────────────────
commit="$(git -C "$repo_root" rev-parse --short HEAD)"
dirty=""
git -C "$repo_root" diff --quiet HEAD || dirty="-dirty"
run_name="$job_name-$(date +%Y%m%d-%H%M%S)-$commit$dirty"
remote_dir="$remote_dir_base/$run_name"

stage="$(mktemp -d "${TMPDIR:-/tmp}/vaclp-deploy.XXXXXX")"
trap 'rm -rf "$stage"' EXIT
mkdir -p "$stage/bin" "$stage/instances" "$stage/slurm/logs" "$stage/outputs"

# ── Binaries ────────────────────────────────────────────────────────────────
if ((build_vaclp)); then
  # Its own target dir: target/release stays the dyadic default build
  # (CLAUDE.md). crt-static makes it run on any x86_64 glibc-less node.
  RUSTFLAGS="-C target-feature=+crt-static" cargo build --release \
    --manifest-path "$repo_root/Cargo.toml" \
    --target x86_64-unknown-linux-gnu --target-dir "$repo_root/target/static" \
    -p vac-lp --bin vac-lp >&2
  vaclp="$repo_root/target/static/x86_64-unknown-linux-gnu/release/vac-lp"
  cp "$vaclp" "$stage/bin/vac-lp"
fi
for t in "${tools[@]}"; do
  [[ -f "$t" ]] || die "tool not found: $t"
  cp -L "$t" "$stage/bin/"
  if ((bundle_libs)) && file -L "$t" | grep -q 'dynamically linked'; then
    mkdir -p "$stage/bin/lib"
    # Everything but the C runtime, which must come from the node itself.
    ldd "$t" | awk '$3 ~ /^\// {print $3}' |
      grep -Ev '/(libc|libm|libdl|libpthread|librt|ld-linux[^/]*)\.so' |
      while read -r lib; do cp -L "$lib" "$stage/bin/lib/"; done
  fi
done
[[ -z "$runsolver_source" ]] || cp -L "$runsolver_source" "$stage/bin/runsolver"
cp "$runner" "$stage/bin/runner.sh"
chmod +x "$stage/bin/"* 2>/dev/null || true

# ── Instances: NNNNN-basename, so equal basenames from different dirs coexist
n=0
if [[ "$instance_list" == - ]]; then exec 3<&0; else exec 3<"$instance_list"; fi
while IFS= read -r inst <&3 || [[ -n "$inst" ]]; do
  [[ -z "$inst" || "$inst" == \#* ]] && continue
  [[ -f "$inst" ]] || die "instance not found: $inst"
  n=$((n + 1))
  name="$(printf '%05d' "$n")-$(basename "$inst")"
  ln -s "$(realpath "$inst")" "$stage/instances/$name"
  printf '%d\tinstances/%s\t%s\n' "$n" "$name" "$(realpath "$inst")" >>"$stage/instances.tsv"
done
exec 3<&-
((n > 0)) || die "no instances listed"
tasks=$(((n + instances_per_task - 1) / instances_per_task))

if [[ -z "$slurm_time" ]]; then
  slurm_time="$(((instances_per_task * time_limit_seconds + 600 + 59) / 60))"
fi

# ── Provenance ──────────────────────────────────────────────────────────────
{
  printf 'command:'; printf ' %q' "${original_argv[@]}"; printf '\n'
  printf 'commit: %s%s\n' "$(git -C "$repo_root" rev-parse HEAD)" "$dirty"
  printf 'date: %s\n' "$(date -Is)"
  printf 'instances: %d  tasks: %d  per-task: %d\n' "$n" "$tasks" "$instances_per_task"
  printf 'limits: %ss  %s MB  slurm %s / %s min\n' "$time_limit_seconds" "$mem_limit_mb" "$slurm_mem" "$slurm_time"
  [[ -z "$constraint" ]] || printf 'constraint: %s\n' "$constraint"
  printf 'runner env:'; printf ' %q' "${runner_env[@]}"; printf '\n'
  [[ ! -x "$stage/bin/vac-lp" ]] || "$stage/bin/vac-lp" --version
} >"$stage/deploy.txt"
[[ -z "$dirty" ]] || git -C "$repo_root" diff HEAD >"$stage/working-tree.diff"

# ── Job script ──────────────────────────────────────────────────────────────
rs_path=""
[[ -z "$runsolver_source" ]] || rs_path="$remote_dir/bin/runsolver"
[[ -z "$remote_runsolver" ]] || rs_path="$remote_runsolver"
array="1-$tasks"
[[ -z "$max_concurrent_tasks" ]] || array+="%$max_concurrent_tasks"

{
  printf '#!/usr/bin/env bash\n'
  printf '#SBATCH --job-name=%s\n' "$job_name"
  printf '#SBATCH --array=%s\n' "$array"
  printf '#SBATCH --cpus-per-task=%s\n' "$cpus_per_task"
  printf '#SBATCH --mem=%s\n' "$slurm_mem"
  printf '#SBATCH --time=%s\n' "$slurm_time"
  printf '#SBATCH --output=%s/slurm/logs/%%A_%%a.out\n' "$remote_dir"
  [[ -z "$partition" ]] || printf '#SBATCH --partition=%s\n' "$partition"
  [[ -z "$account" ]] || printf '#SBATCH --account=%s\n' "$account"
  [[ -z "$qos" ]] || printf '#SBATCH --qos=%s\n' "$qos"
  [[ -z "$constraint" ]] || printf '#SBATCH --constraint=%s\n' "$constraint"
  printf 'set -uo pipefail\n'
  printf 'export RUN_DIR=%q BIN_DIR=%q/bin\n' "$remote_dir" "$remote_dir"
  printf 'export TIME_LIMIT=%q MEM_LIMIT_MB=%q\n' "$time_limit_seconds" "$mem_limit_mb"
  printf 'export LD_LIBRARY_PATH="$BIN_DIR/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"\n'
  for e in "${runner_env[@]}"; do printf 'export %q=%q\n' "${e%%=*}" "${e#*=}"; done
  printf 'per_task=%d\n' "$instances_per_task"
  printf 'rs=%q\n' "$rs_path"
  printf 'pack=%d\n' "$pack"
  cat <<'EOS'
cd "$RUN_DIR"
first=$(( (SLURM_ARRAY_TASK_ID - 1) * per_task + 1 ))
last=$(( first + per_task - 1 ))
awk -F'\t' -v a="$first" -v b="$last" '$1 >= a && $1 <= b {print $2}' instances.tsv |
while IFS= read -r inst; do
  base="$(basename "$inst")"
  out="$RUN_DIR/outputs/$base"
  # A finished instance is skipped, so a resubmitted array resumes.
  [[ -f "$out/done" || -f "$RUN_DIR/packed/$base.tar" ]] && continue
  if ((pack)); then
    # Node-local scratch: the shared filesystem serves small files slowly
    # and caps their number.
    scratch=$(mktemp -d "${TMPDIR:-/tmp}/out.XXXXXX")
    out="$scratch/$base"
  fi
  rm -rf "$out"; mkdir -p "$out"
  start=$(date +%s%N)
  if [[ -n "$rs" ]]; then
    "$rs" --timestamp -d 10 -o "$out/run.log" -v "$out/runsolver.vars" \
      -C "$TIME_LIMIT" -M "$MEM_LIMIT_MB" \
      "$BIN_DIR/runner.sh" "$RUN_DIR/$inst" "$out"
  else
    ( ulimit -v $((MEM_LIMIT_MB * 1024))
      timeout --kill-after=30 "$TIME_LIMIT" "$BIN_DIR/runner.sh" "$RUN_DIR/$inst" "$out" ) \
      >"$out/run.log" 2>&1
  fi
  status=$?
  # runsolver exits 0 when it kills the runner at its memory or time limit:
  # record that as a failure (137, as for SIGKILL) with the limit that was hit.
  limit_hit=""
  if [[ -n "$rs" && -f "$out/runsolver.vars" ]]; then
    grep -q '^MEMOUT=true' "$out/runsolver.vars" && limit_hit=memory
    grep -q '^TIMEOUT=true' "$out/runsolver.vars" && limit_hit=time
  fi
  [[ -n $limit_hit && $status == 0 ]] && status=137
  printf 'status=%d\nwall=%s\nhost=%s\njob=%s_%s\n' "$status" \
    "$(awk -v a="$start" -v b="$(date +%s%N)" 'BEGIN{printf "%.3f", (b-a)/1e9}')" "$(hostname)" \
    "$SLURM_ARRAY_JOB_ID" "$SLURM_ARRAY_TASK_ID" >"$out/done"
  [[ -z $limit_hit ]] || printf 'limit=%s\n' "$limit_hit" >>"$out/done"
  if ((pack)); then
    # Written under a temporary name and renamed, so that a packed/*.tar is
    # always complete.
    mkdir -p "$RUN_DIR/packed"
    if tar -C "$scratch" -cf "$RUN_DIR/packed/.$base.tar.part" "$base" &&
      mv "$RUN_DIR/packed/.$base.tar.part" "$RUN_DIR/packed/$base.tar"; then
      rm -f "$RUN_DIR/$inst"
    fi
    rm -rf "$scratch"
  fi
done
EOS
} >"$stage/slurm/job.sbatch"

# ── Upload and submit ───────────────────────────────────────────────────────
local_record="$repo_root/slurm-runs/$run_name.env"
printf 'run: %s\nremote: %s:%s\ninstances: %d in %d tasks\n' "$run_name" "$remote" "$remote_dir" "$n" "$tasks" >&2
if ((dry_run)); then
  printf '[dry run] staged in %s (kept)\n' "$stage" >&2
  trap - EXIT
  exit 0
fi

ssh "$remote" "mkdir -p $(printf %q "$remote_dir")"
# -h uploads the files the instance symlinks point at.
tar -C "$stage" -chf - . | ssh "$remote" "tar -xf - -C $(printf %q "$remote_dir")"
job_id="$(ssh "$remote" "sbatch --parsable $(printf %q "$remote_dir/slurm/job.sbatch")")"
job_id="${job_id%%;*}"

mkdir -p "$(dirname "$local_record")"
printf 'remote=%q\nremote_dir=%q\njob_id=%q\n' "$remote" "$remote_dir" "$job_id" >"$local_record"
printf 'submitted job %s\nfetch with: scripts/slurm/fetch.sh %s\n' "$job_id" "${local_record#"$repo_root"/}" >&2
