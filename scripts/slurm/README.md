# Cluster runs (Slurm)

For sweeps too large to run locally, `scripts/slurm/deploy.sh` builds a static
dyadic `vac-lp` (in `target/static`, so `target/release` is untouched),
uploads it with a runner script and the listed instances, and submits a job
array; `scripts/slurm/fetch.sh` brings back the finished outputs and can be
rerun while the job is in progress. A resubmitted array skips instances that
already finished. Site settings (login host, remote directory, partition)
come from a config file passed with `--config` or from `VACLP_*` environment
variables; see `slurm.conf.example`. Keep them out of the repository. Runners
live in `scripts/slurm/runners/`. Each is called as `runner.sh INSTANCE OUTDIR`.
`vac-veripb.sh` solves with `--prooflog` and checks the proof with a VeriPB
binary uploaded with `--tool`, keeping the proof on node-local scratch.
`vac-highs.sh` times HiGHS's dual simplex on the LP relaxation against vac-lp
configurations on the same node.
`vac-grid.sh` runs one instance under every configuration line of a file
uploaded with `--tool`, after a discarded warm-up run of the first
configuration (the first run on an instance is 6–8% slower; `WARMUP=0` skips
it), so give `--time-limit` = (configurations + 1) × limit per configuration.
Even after the warm-up, the second run of a pair is 1–5% faster than the first
(`docs/notebook/2026-10.md`, "Run order on the cluster"), enough to fake a
result of that size. To compare two builds or settings by time, mirror
them in the grid, A-B-B-A (each line its own id, e.g. `base`, `new`, `new2`,
`base2`; with more settings, A-B-C-C-B-A), and compare per build over both
positions. A-B alone is biased towards B, and so is A-B-A-B, where B runs one
slot later than A in each pair; mirroring cancels a constant drift per slot
(`docs/notebook/2026-11.md`, "WCSP slowdown of the five memory changes").
`vac-bound-log.sh` runs the same grid with `--bound-log` and then HiGHS's
dual simplex, cost perturbation off, with its log stamped line by line: the
bound against time for every configuration and for HiGHS, in one `bounds.tsv`.
`deploy.txt` in each run records the commit, whether the tree
was dirty, and `vac-lp --version`; a dirty tree also ships its diff. Commit
before a run that has to be reproducible.

A cluster's nodes may differ in CPU, and then the same run takes different
times on different nodes. Where time matters (a wall-clock limit that can cut
runs short, or a timing), keep the run on one node type with `--constraint`,
and compare configurations by a tick budget rather than by a wall-clock limit.

Results do not stay on the cluster. Once a job has left the queue,
`fetch.sh RUN.env --clean` brings the run home and deletes it remotely.
`wait.sh RUN.env...` waits for runs to finish, polling `fetch.sh`, then does
that for each; it stops with an error on any `fetch.sh` output it cannot
read, rather than polling on, and on a held task (Slurm requeues a task whose
launch failed as held, and it never runs on its own; `fetch.sh` names it):
release it with `scontrol release` and wait again. Use it instead of a
hand-written polling loop.
Clusters cap the number of files as well as space, and a full quota makes the
next job's writes fail in its first minute. So a runner writes a few files per
instance, not one per configuration: `vac-grid.sh` appends every
configuration's JSON to a single `results.tsv`.
By default the job writes each instance's outputs to node-local scratch and,
when it finishes, packs them into one `packed/<instance>.tar` on the shared
filesystem and deletes the uploaded instance (`deploy.sh --no-pack` writes
`outputs/<instance>/` in place instead). `fetch.sh` unpacks the tars into
`outputs/`, so the local layout is the same either way. Packing matters twice:
a shared filesystem serves small files slowly (tens of milliseconds each, so a
fetch of tens of thousands of files takes an hour), and a corpus-sized array
of several-file instances can fill a file quota on its own.
`fetch.sh --prune` (and `wait.sh --prune`, which passes it on every poll)
deletes on the cluster each finished instance once it is home, so a long run
holds only its pending instances. Run several large arrays at once only under
`wait.sh --prune`.

