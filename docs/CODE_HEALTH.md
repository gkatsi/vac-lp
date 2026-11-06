# Code health: what is left

A review of readability, modularity and complexity in `src/` (2026-11-05), cut
down to the work not yet done. The rest of that review has been carried out:
the main loop moved into the `src/vac/` modules, option structs and labels
(`src/vac/options.rs`), and the cut-mode, queue-order and restart/perturbation
policies (`CutMode`, `QueueOrder`, `RunControl`). The rule for adding a new
option is in `CLAUDE.md`, "Coding conventions".

Work in small, bit-identical steps: after each one, the regression suite
(`./scripts/regression.sh`, both backends) and the exact-tick fixtures must not
change. A pure refactor that moves a bound is a bug. The main loop is hot, so a
change there also needs a timing run (on the code-health refactor, moving the
enqueue scan into a `&mut self` method cost 8% until its borrows were split).

## What remains (2026-11-06)

| measure | value |
|---|---|
| `vac_with_stats` (`src/vac/mod.rs`) | ~1,125 lines, 12 parameters, 4 local macros |
| `main` (`src/bin/vac-lp.rs`) | ~1,325 lines |
| `analyze_conflict_with_buffers` (`src/conflict.rs`) | ~750 lines |
| `emit_prooflog` (`src/vac/prooflog_emit.rs`) | ~670 lines |
| `Solver` `set_*` methods | 28 |
| `#[allow(clippy::too_many_arguments)]` | 26 |

## Steps

1. **One struct for the main loop's state.** Introduce
   `VacLoop { problem, state, buffers, stats, opts }`, with one method per
   phase: the enqueue scan, propagation, conflict analysis, the step, rc-fixing,
   and the end of a θ level. The phases still share mutable locals (`stalled`,
   `replay_pending`, `integer_level`, …), and four local macros (`finish!`,
   `stop_past_box!`, `integer_analysis!`, `step_size!`) work around the borrow
   checker; both become fields and methods. Do this before the ablation study,
   with a cluster timing run, so the ablation measures the restructured loop.
2. **A policy object for dual verification.** `verify_dual_each_iteration`
   is still tested in about ten places in `src/vac/mod.rs`. A `Checker` trait
   object or an `Option<&mut Verifier>` would leave one call per phase:
   `if let Some(v) = verifier { v.after_step(..) }`.
3. **One path for options from the CLI to the solver.** A
   `SolverOptions { propagation, schedule, tables, nested, step, … }` held by
   `Solver` as one field, with the existing `set_*` methods kept as thin
   wrappers so the FFI and the tests do not change. On the CLI side, `clap`
   derive (or a table-driven parser) fills `SolverOptions` directly, so `main`
   loses its hand-written flag parsing and locals. Do it when the CLI next needs
   a new flag.
4. **Leave for now:** `analyze_conflict_with_buffers` and `solve_once`. They
   are long but cohesive. Revisit them only if step 1 shows that options leak
   into conflict analysis.

## After the publication

Tag the artifact commit. Then delete the options labelled *Experimental* whose
result was rejected, with the policy variants they own. Keep the *Ablation*
switches the paper's tables depend on, so the artifact's results stay
reproducible from the current code. Then reassess
`analyze_conflict_with_buffers`.
