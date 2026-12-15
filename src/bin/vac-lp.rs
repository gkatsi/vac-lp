//! Standalone VAC-LP solver binary (§9).
//!
//! Usage: vac-lp [OPTIONS] <input.{lp,mps,wcsp}[.gz|.xz]>
//!
//! The input file is decompressed transparently when its extension is `.gz`
//! (gzip) or `.xz` (LZMA2); any other extension is read verbatim. The problem
//! format is chosen from the (de-compressed) extension: `.mps` selects the MPS
//! reader, `.wcsp` the weighted CSP reader (solved as its local polytope, with
//! the arity-0 costs added to the reported bound), everything else the LP
//! reader.
//!
//! Options:
//!   --tick-budget <N>      Tick budget (0 = unlimited, default: 0)
//!   --time-limit <s>       Also stop after s seconds of wall-clock time (not
//!                          deterministic; stop reason time-limit)
//!   --upper-bound <N>      Upper bound for reduced-cost fixing (integer)
//!   --knapsack             Run the knapsack LP step of propagation (off by default)
//!   --no-knapsack          Propagate bound consistency only (the default)
//!   --no-replay            Do not replay the previous iteration's productive propagations
//!   --no-retract           Ablation: roll back to the seeds and replay after every step, not retract
//!   --no-quiet-rows        Schedule every row every pass, quiet or not
//!   --queue-seed <n>       Seed of the varied queue order, shuffled within each level (default 1)
//!   --no-queue-seed        Keep the default queue order in every pass
//!   --no-queue-vary-on-stall  Vary the queue order in every pass, not only once the restarts stall
//!   --perturb-on-stall <k> Where the restarts end, perturb the best dual solution and run again, k times
//!   --perturb-mode <m>     random (halve multipliers in random order), round (to a 2^-b grid) or both
//!   --perturb-loss-ppm <n> The random move stops at a loss of n ppm of the bound (default 1000)
//!   --perturb-grid <b>     The rounding move's grid, 2^-b (default 10)
//!   --perturb-average      With --perturb-on-stall: from the second stall on, the midpoint of the dual reached and the best other one
//!   --perturb-each-level <p> At the end of every theta level, the random move by at most theta, up to a loss of p% of theta
//!   --queue-random-pick    In the varied order, pop a random row of the lowest level each time
//!   --queue-adaptive       Choose the default or the varied order each pass, by bound per tick
//!   --no-watched-clauses   Ablation: propagate clauses by running sums, not two watched literals
//!   --no-tables            Propagate a .wcsp file's marginalization rows row by row
//!   --no-binary-tables     Propagate binary tables with the general table algorithm
//!   --table-cover          Explain a table's removed value by a cover of its tuples
//!   --no-derived-tables    Fix tuples to 0 above the root in tables of arity >= 3
//!   --no-table-bitsets     Test the supports of binary tables tuple by tuple
//!   --no-theta-buckets     Read every column when theta is lowered
//!   --no-nested-rows       Do not propagate rows derived from nested supports
//!   --nested-defer         Experimental: detect nested rows at the root at the end
//!                          of the first run, not before F∅IC
//!   --count-near-nesting   Also count row pairs one or two literals short of nesting
//!   --near-nesting <m>     Also derive rows from pairs up to m literals short of nesting
//!   --merge-equivalent     Also merge rows modulo the equivalences of exact two-literal rows
//!   --fixpoint-nesting-equivalent  With --fixpoint-nesting, nest modulo those equivalences
//!   --learn-cuts           Learn cutting planes from conflicts with no LP direction,
//!                          restarting with each (same as --cut-mode restart)
//!   --learn-lsq            Learning with the least-squares direction at stalls: --cut-mode
//!                          always --oracle-directions --oracle-backend least-squares
//!                          --oracle-no-fixpoints --oracle-at-stall 20 --oracle-lsq-stop 30,-10
//!                          --oracle-lsq-stop-first -100 (later flags override)
//!   --cut-mode <m>         When to learn cutting planes: off, restart, retry (after
//!                          the LP analysis fails, inside it), level (as retry, then
//!                          first until the threshold changes) or always
//!   --no-linear-cuts       Do not learn a cutting plane whose derivation rounds
//!                          nothing (a combination of rows the LP implies)
//!   --cut-minimize <when>  In cutting-plane analysis, minimize a resolvent that
//!                          is a clause: off, final (the last one), step (each),
//!                          or step-reasons (each, along recorded reasons only);
//!                          default step
//!   --no-slack-literals    In cutting-plane analysis, do not replace a slack term
//!                          under a virtual bound by a literal on the slack (added as
//!                          a column, on by default; --slack-literals turns it on)
//!   --persistent-chain-blocks  With --slack-literals, keep a blocked chain of
//!                          literals blocked for the rest of the solve (experimental)
//!   --learned-rows-first   Propagate learned rows before the model's rows (by
//!                          default they follow them, except the row just learned)
//!   --fixpoint-nesting <p> Also detect exact nestings at fixpoints above the root,
//!                          within p% of the ticks
//!   --fixpoint-free <n>    ... plus n times the cost of the first such detection, until one
//!                          finds no new row (default 4)
//!   --fixpoint-progress <n>  ... past those, only while the bound's relative gain since the
//!                          last detection is n/1000 of the ticks' relative growth (default 5, 0 off)
//!   --fixpoint-cap <n>     Reduce the rows found at fixpoints to the most active half past n (default 100, 0 never)
//!   --fixpoint-cap-growth <n>  Raise that cap by n at each reduction (default 15)
//!   --pure-lp              Solve the raw LP relaxation: no rc-fixing, no BC-forcing
//!   --fold-min <N>         Constraint-fold geometric floor (0 = disable fold; default: 64)
//!   --foic-rounds <N>      Experimental: at most N rounds of F∅IC per call (1 = every row
//!                          once, 0 = none; default: to its fixpoint)
//!   --no-foic-skip-costless  Ablation: F∅IC also solves rows whose columns all have
//!                          zero reduced cost (by default skipped: they cannot gain)
//!   --verify-dual          Verify the dual after every iteration (needs --pure-lp)
//!   --iteration-budget <n> Tooling: stop, as the tick budget does, after n VAC iterations
//!   --test-columns <n>     Test: add up to n slack-threshold columns during the run (cut modes)
//!   --no-verify-dual       Disable dual verification (default)
//!   --output-format <fmt>  text (default) or json
//!   --trace <path>         Write Perfetto trace to <path>
//!   --direction-log <path> Write every applied direction to <path>, one line per step
//!   --oracle-log <path>    Tooling: write every oracle call to <path>, one line per call
//!                          (ladder, rung, theta, restricted problem size, result)
//!   --bound-log <path>     Tooling: write the bound against time to <path>: a line at
//!                          the start, the first pass, each time the ticks grow 5%, and the end
//!   -q, --quiet            Only output the bound value
//!   --verb                 Print progress: one line per VAC theta-level pass
//!   --print-solution       Print duals / reduced costs / fixed literals
//!   --print-non01-vars     Print the names of variables with normalized bounds
//!   --clamp                Add missing bounds and restrict wider bounds to [0,1]
//!   --refine-max-exp <N>   Dyadic finest-step exponent cap E (default: 30)
//!   --step-rule <R>        near (default), interior, first, far or random: where a step stops
//!   --step-random-power <N> Lean of the random rule toward the optimum (default 2)
//!   --write-lp <path>      Write the model being solved in .lp format, then solve
//!   --wcsp-ub              Use a .wcsp file's upper bound for reduced-cost fixing
//!   --write-mip <path>     After solving, write model + learned rows + root fixings as a 0/1 program
//!   --mip-cuts all|tight   Learned rows --write-mip writes: all live ones (default), or only
//!                          those with a nonzero multiplier in the final dual
//!   --mip-user-cuts        --write-mip puts the learned rows in a `User Cuts` section (SCIP,
//!                          CPLEX): the solver adds one to its LP only when it is violated

use std::collections::BTreeSet;
use std::env;
use std::process;

use std::io::Write as _;
use vac_lp::debug::set_debug_output_enabled;
use vac_lp::lp_parser::{
    ParseWarnings, detect_input_format, parse_cli_input, read_lp_file, write_lp,
};
use vac_lp::nested::DetectLimits;
use vac_lp::rational::{Rational, add_rounding_down};
use vac_lp::solver::{IterPhase, SolveResult, SolveStats, Solver};
use vac_lp::table::TableExplanation;
use vac_lp::wcsp::{EncodeOptions, encode_local_polytope, is_wcsp_path, parse_wcsp};

/// `--bound-log`: lines at geometrically spaced tick counts.
struct BoundLog {
    out: std::io::BufWriter<std::fs::File>,
    /// The first write error, reported at the end.
    error: Option<std::io::Error>,
    ticks: u64,
    next: u64,
    /// A weighted CSP's arity-0 cost, part of the printed bound.
    offset: Rational,
}

impl BoundLog {
    fn write(&mut self, secs: f64, bound: &Rational) {
        let b = add_rounding_down(*bound, self.offset);
        let b = *b.numer() as f64 / *b.denom() as f64;
        // Each line is flushed, so a run killed by a time limit keeps every
        // sample written so far (a few hundred lines per solve).
        if self.error.is_none() {
            let res = writeln!(self.out, "{secs:.6}\t{}\t{b:.17e}", self.ticks)
                .and_then(|()| self.out.flush());
            self.error = res.err();
        }
        self.next = self
            .ticks
            .saturating_add(self.ticks / 20)
            .max(self.ticks + 1);
    }
}

fn format_rational_decimal(r: &Rational) -> String {
    const SCALE: i128 = 1_000_000;

    let num = *r.numer() as i128;
    let den = *r.denom() as i128;
    let neg = num < 0;
    let abs_num = num.abs();

    let mut int_part = abs_num / den;
    let scaled_frac = (abs_num % den) * SCALE;
    let mut frac = scaled_frac / den;
    let frac_rem = scaled_frac % den;

    // Round to nearest at the printed precision.
    if frac_rem * 2 >= den {
        frac += 1;
        if frac == SCALE {
            int_part += 1;
            frac = 0;
        }
    }

    format!("{}{}.{:06}", if neg { "-" } else { "" }, int_part, frac)
}

#[derive(Default)]
struct OracleLpStats {
    free_vars: usize,
    fixed_vars: usize,
    rows: usize,
    tight_rows: usize,
    eq_rows: usize,
    dropped_rows: usize,
    violated_rows: usize,
    /// Violated rows whose fixed columns over-satisfy them (tight rows only):
    /// lowering the multiplier gains.
    over_satisfied_rows: usize,
    nonzeros: usize,
}

/// Whether a public row only restates the `[0, 1]` box (`x >= 0`, `-x >= -1`).
fn is_box_row(solver: &Solver, c: vac_lp::model::ConstraintId) -> bool {
    let (rhs, eq) = solver.constraint_metadata(c);
    if eq || solver.constraint_num_terms(c) != 1 {
        return false;
    }
    let (_, a) = solver.constraint_term(c, 0);
    matches!((a, rhs), (1, 0) | (-1, -1))
}

/// Write the feasibility LP that decides whether the current dual is optimal
/// for the LP reduced by the crisp closure.
///
/// A column with a reduced cost above `theta` is fixed at its cheap value, a
/// column in the crisp closure at its closure value, and the rest are free in
/// `[0, 1]`. An inequality whose multiplier exceeds `theta` is written as an
/// equality (its slack has a positive reduced cost). At `theta = 0` a feasible
/// point satisfies complementary slackness with the current dual, so the dual
/// is optimal; infeasibility gives a Farkas ray over the rows, which is an
/// improving direction. Rows are named `c<public id>`, columns `x<index>`, and
/// fixed columns are substituted out.
fn write_oracle_lp(
    solver: &Solver,
    theta: &Rational,
    drop_violated: bool,
    out: &mut impl std::io::Write,
) -> std::io::Result<OracleLpStats> {
    use vac_lp::model::VarId;

    let mut st = OracleLpStats::default();
    let nv = solver.num_variables();
    let closure = solver.crisp_closure();
    let fixed: Vec<Option<bool>> = (0..nv)
        .map(|j| {
            let v = VarId(j as u32);
            if let Some(Some(b)) = closure.get(j) {
                Some(*b)
            } else if solver.reduced_cost(v, false) > *theta {
                Some(true)
            } else if solver.reduced_cost(v, true) > *theta {
                Some(false)
            } else {
                None
            }
        })
        .collect();
    st.fixed_vars = fixed.iter().filter(|f| f.is_some()).count();
    st.free_vars = nv - st.fixed_vars;

    writeln!(
        out,
        "\\ oracle LP: theta={} bound={}",
        theta,
        solver.lower_bound()
    )?;
    writeln!(out, "Minimize")?;
    writeln!(out, " obj:")?;
    writeln!(out, "Subject To")?;
    let mut line = String::new();
    for index in 0..solver.num_constraints() {
        let c = solver.constraint_id(index);
        if is_box_row(solver, c) {
            continue;
        }
        let (rhs, eq) = solver.constraint_metadata(c);
        let tight = !eq && solver.dual_multiplier(c) > *theta;
        let mut residual = rhs as i128;
        let mut lo = 0i128;
        let mut hi = 0i128;
        line.clear();
        let mut terms = 0usize;
        for t in 0..solver.constraint_num_terms(c) {
            let (v, a) = solver.constraint_term(c, t);
            if a == 0 {
                continue;
            }
            match fixed[v.0 as usize] {
                Some(true) => residual -= a as i128,
                Some(false) => {}
                None => {
                    use std::fmt::Write;
                    let _ = write!(
                        line,
                        " {} {} x{}",
                        if a < 0 { "-" } else { "+" },
                        a.unsigned_abs(),
                        v.0
                    );
                    if a > 0 {
                        hi += a as i128;
                    } else {
                        lo += a as i128;
                    }
                    terms += 1;
                }
            }
        }
        // Rows the free columns cannot violate constrain nothing.
        let satisfied = if eq || tight {
            lo == residual && hi == residual
        } else {
            lo >= residual
        };
        let violated = if eq || tight {
            residual < lo || residual > hi
        } else {
            hi < residual
        };
        if violated {
            st.violated_rows += 1;
            if residual < lo {
                st.over_satisfied_rows += 1;
            }
            if drop_violated {
                continue;
            }
        }
        if terms == 0 || (satisfied && !violated) {
            if !violated {
                st.dropped_rows += 1;
                continue;
            }
            line.push_str(" + 0 x0");
        }
        st.rows += 1;
        st.nonzeros += terms;
        if eq {
            st.eq_rows += 1;
        } else if tight {
            st.tight_rows += 1;
        }
        // The row's length in the model, before the fixings shortened it.
        writeln!(out, "\\ terms {}", solver.constraint_num_terms(c))?;
        // A tight inequality is named `t`, so that a reader can tell it from
        // an equality of the model.
        writeln!(
            out,
            " {}{}:{} {} {}",
            if tight { 't' } else { 'c' },
            c.0,
            line,
            if eq || tight { "=" } else { ">=" },
            residual
        )?;
    }
    writeln!(out, "Bounds")?;
    for (j, f) in fixed.iter().enumerate() {
        if f.is_none() {
            writeln!(out, " 0 <= x{j} <= 1")?;
        }
    }
    writeln!(out, "End")?;
    Ok(st)
}

fn to_f64(r: &Rational) -> f64 {
    *r.numer() as f64 / *r.denom() as f64
}

/// Write the LP reduced by the crisp closure, with its objective rewritten in
/// terms of the current dual: every inequality `a x >= b` becomes
/// `a x - s = b` with a slack `s >= 0` costing its multiplier `y`, and a free
/// column costs `rc1 - rc0`. By dual feasibility this objective plus the
/// constant `bound + Σ rc0` equals the original one on every feasible point,
/// so the optimum is unchanged; the constant is written as the objective's
/// offset. Coefficients are rounded to `f64`. Rows are named `c<public id>`,
/// columns `x<index>` and slacks `s<public id>`. Returns the constant.
fn write_reformulated_lp(solver: &Solver, out: &mut impl std::io::Write) -> std::io::Result<f64> {
    use std::fmt::Write as _;
    use vac_lp::model::VarId;

    let nv = solver.num_variables();
    let closure = solver.crisp_closure();
    let fixed = |j: usize| closure.get(j).copied().flatten();
    let mut constant = to_f64(&solver.lower_bound());
    let mut obj = String::new();
    for j in 0..nv {
        if fixed(j).is_some() {
            continue;
        }
        let v = VarId(j as u32);
        let rc0 = to_f64(&solver.reduced_cost(v, false));
        let rc1 = to_f64(&solver.reduced_cost(v, true));
        constant += rc0;
        let coeff = rc1 - rc0;
        if coeff != 0.0 {
            let _ = write!(
                obj,
                " {} {:e} x{j}",
                if coeff < 0.0 { "-" } else { "+" },
                coeff.abs()
            );
        }
    }
    let mut rows = String::new();
    for index in 0..solver.num_constraints() {
        let c = solver.constraint_id(index);
        if is_box_row(solver, c) {
            continue;
        }
        let (rhs, eq) = solver.constraint_metadata(c);
        let mut residual = rhs as i128;
        let mut line = String::new();
        for t in 0..solver.constraint_num_terms(c) {
            let (v, a) = solver.constraint_term(c, t);
            match fixed(v.0 as usize) {
                Some(true) => residual -= a as i128,
                Some(false) => {}
                None if a != 0 => {
                    let _ = write!(
                        line,
                        " {} {} x{}",
                        if a < 0 { "-" } else { "+" },
                        a.unsigned_abs(),
                        v.0
                    );
                }
                None => {}
            }
        }
        if !eq {
            let _ = write!(line, " - s{}", c.0);
            let y = to_f64(&solver.dual_multiplier(c));
            if y != 0.0 {
                let _ = write!(obj, " + {y:e} s{}", c.0);
            }
        } else if line.is_empty() {
            if residual == 0 {
                continue;
            }
            line.push_str(" 0 x0");
        }
        let _ = writeln!(rows, " c{}:{line} = {residual}", c.0);
    }
    writeln!(
        out,
        "\\ reformulated LP: bound={} constant={constant:e}",
        solver.lower_bound()
    )?;
    writeln!(out, "Minimize")?;
    writeln!(
        out,
        " obj:{obj} {} {:e}",
        if constant < 0.0 { "-" } else { "+" },
        constant.abs()
    )?;
    writeln!(out, "Subject To")?;
    out.write_all(rows.as_bytes())?;
    writeln!(out, "Bounds")?;
    for j in 0..nv {
        if fixed(j).is_none() {
            writeln!(out, " 0 <= x{j} <= 1")?;
        }
    }
    writeln!(out, "End")?;
    Ok(constant)
}

/// Write the 0/1 program the solve leaves: the original objective, every
/// model row (box rows omitted), every learned row still in the model (named
/// `l<public id>`), and the root fixings of the crisp closure as fixed
/// bounds. Every column is declared binary. Without an upper bound the
/// closure holds only bound-consistency inferences, so the integer optimum is
/// unchanged. With `user_cuts`, the learned rows go in a `User Cuts`
/// section instead of `Subject To`, except the rows defining a column a solve
/// added, which are part of the model and stay in `Subject To` (and are
/// written whatever `tight_cuts_only` says). Returns (model rows, learned rows
/// written, live learned rows, fixed columns).
fn write_mip(
    solver: &Solver,
    comment: &str,
    tight_cuts_only: bool,
    user_cuts: bool,
    out: &mut impl std::io::Write,
) -> std::io::Result<(usize, usize, usize, usize)> {
    use vac_lp::model::{ConstraintId, VarId};

    let nv = solver.num_variables();
    let write_row = |out: &mut dyn std::io::Write, name: String, c: ConstraintId| {
        let (rhs, eq) = solver.constraint_metadata(c);
        write!(out, " {name}:")?;
        let mut any = false;
        for t in 0..solver.constraint_num_terms(c) {
            let (v, a) = solver.constraint_term(c, t);
            if a == 0 {
                continue;
            }
            assert!((v.0 as usize) < nv, "row {} cites an internal column", c.0);
            write!(
                out,
                " {} {} x{}",
                if a < 0 { "-" } else { "+" },
                a.unsigned_abs(),
                v.0
            )?;
            any = true;
        }
        if !any {
            write!(out, " 0 x0")?;
        }
        writeln!(out, " {} {rhs}", if eq { "=" } else { ">=" })
    };
    writeln!(out, "\\ {comment}")?;
    writeln!(out, "Minimize")?;
    write!(out, " obj:")?;
    for j in 0..nv {
        let c = solver.objective_coefficient(VarId(j as u32));
        if c != 0 {
            write!(
                out,
                " {} {} x{j}",
                if c < 0 { "-" } else { "+" },
                c.unsigned_abs()
            )?;
        }
    }
    writeln!(out)?;
    writeln!(out, "Subject To")?;
    let mut rows = 0;
    for index in 0..solver.num_constraints() {
        let c = solver.constraint_id(index);
        if is_box_row(solver, c) {
            continue;
        }
        write_row(out, format!("c{}", c.0), c)?;
        rows += 1;
    }
    // The rows defining a column a solve added are part of the model: without
    // them the column is free. They go with the model rows, whatever their
    // multiplier.
    let live = solver.live_learned_rows();
    let (definitions, cuts): (Vec<_>, Vec<_>) = live
        .iter()
        .copied()
        .partition(|&c| solver.defined_column(c).is_some());
    for &c in &definitions {
        write_row(out, format!("l{}", c.0), c)?;
    }
    // A learned row with a zero multiplier contributes nothing to the bound.
    let learned: Vec<_> = cuts
        .into_iter()
        .filter(|&c| !tight_cuts_only || solver.dual_multiplier(c) != Rational::from(0))
        .collect();
    if user_cuts && !learned.is_empty() {
        // SCIP's LP reader looks one token past a row's right-hand side before
        // creating the row, so a section header there makes the row before it
        // a user cut (not checked, not in the LP). That row is this vacuous one.
        writeln!(out, " guard: + 1 x0 >= 0")?;
        writeln!(out, "User Cuts")?;
    }
    for &c in &learned {
        write_row(out, format!("l{}", c.0), c)?;
    }
    writeln!(out, "Bounds")?;
    let closure = solver.crisp_closure();
    let mut fixed = 0;
    for j in 0..nv {
        match closure.get(j).copied().flatten() {
            Some(value) => {
                writeln!(out, " x{j} = {}", u8::from(value))?;
                fixed += 1;
            }
            None => writeln!(out, " 0 <= x{j} <= 1")?,
        }
    }
    writeln!(out, "Binaries")?;
    for j in 0..nv {
        writeln!(out, " x{j}")?;
    }
    writeln!(out, "End")?;
    Ok((rows, definitions.len() + learned.len(), live.len(), fixed))
}

/// Write the final dual: one `c<public id> <multiplier>` line per row (box
/// rows omitted), one `l<public id> <multiplier>` line per live learned row
/// (named as `--write-mip` names it), then `x<index> <rc0> <rc1> <fixed>` per
/// column, where `fixed` is `-`, `0` or `1` from the crisp closure.
fn write_dual(solver: &Solver, out: &mut impl std::io::Write) -> std::io::Result<()> {
    use vac_lp::model::VarId;

    writeln!(out, "bound {}", solver.lower_bound())?;
    for index in 0..solver.num_constraints() {
        let c = solver.constraint_id(index);
        if is_box_row(solver, c) {
            continue;
        }
        writeln!(out, "c{} {}", c.0, solver.dual_multiplier(c))?;
    }
    for c in solver.live_learned_rows() {
        writeln!(out, "l{} {}", c.0, solver.dual_multiplier(c))?;
    }
    let closure = solver.crisp_closure();
    for j in 0..solver.num_variables() {
        let v = VarId(j as u32);
        let f = match closure.get(j) {
            Some(Some(true)) => "1",
            Some(Some(false)) => "0",
            _ => "-",
        };
        writeln!(
            out,
            "x{} {} {} {}",
            j,
            solver.reduced_cost(v, false),
            solver.reduced_cost(v, true),
            f
        )?;
    }
    Ok(())
}

/// Open the proof stream: write the `.opb` and start the `.pbp`.
fn open_proof_stream(
    solver: &mut Solver,
    opb_path: &str,
    pbp_path: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;

    let mut opb = std::io::BufWriter::new(std::fs::File::create(opb_path)?);
    let pbp = std::io::BufWriter::new(std::fs::File::create(pbp_path)?);
    solver.stream_proof(&mut opb, Box::new(pbp))?;
    opb.flush()?;
    Ok(())
}

/// Finish the streamed proof; on failure remove both files, which do not make
/// a proof.
fn finish_proof_stream(
    solver: &mut Solver,
    opb_path: &str,
    pbp_path: &str,
) -> Result<vac_lp::vac::ProofSummary, Box<dyn std::error::Error>> {
    solver.finish_proof().map_err(|e| {
        let _ = std::fs::remove_file(opb_path);
        let _ = std::fs::remove_file(pbp_path);
        e.into()
    })
}

fn emit_proof_files(
    solver: &Solver,
    opb_path: &str,
    pbp_path: &str,
) -> Result<vac_lp::vac::ProofSummary, Box<dyn std::error::Error>> {
    use std::io::Write;

    let mut opb = std::io::BufWriter::new(std::fs::File::create(opb_path)?);
    let mut pbp = std::io::BufWriter::new(std::fs::File::create(pbp_path)?);
    match solver.write_prooflog(&mut opb, &mut pbp) {
        Ok(summary) => {
            opb.flush()?;
            pbp.flush()?;
            Ok(summary)
        }
        Err(e) => {
            // The emitter may have written a partial `.pbp` before failing
            // (or a `.opb` with no matching proof); don't leave a half-written
            // proof on disk.
            drop(opb);
            drop(pbp);
            let _ = std::fs::remove_file(opb_path);
            let _ = std::fs::remove_file(pbp_path);
            Err(e.into())
        }
    }
}

struct ModelStats {
    non_bound_constraints: usize,
    objective_distinct: usize,
    objective_min: i64,
    objective_max: i64,
    constraint_min: Option<i64>,
    constraint_max: Option<i64>,
}

fn compute_model_stats(model: &vac_lp::model::Model) -> Option<ModelStats> {
    let objective_min = *model.obj.iter().min()?;
    let objective_max = *model.obj.iter().max()?;
    let objective_distinct = model.obj.iter().copied().collect::<BTreeSet<_>>().len();

    let mut non_bound_constraints = 0usize;
    let mut constraint_min: Option<i64> = None;
    let mut constraint_max: Option<i64> = None;

    for i in 0..model.num_constraints {
        let c_id = vac_lp::model::ConstraintId(i as u32);
        if model.matrix.is_equality(c_id) {
            non_bound_constraints += 1;
        } else {
            let row: Vec<_> = model.matrix.row(c_id).collect();
            let is_bound_row =
                row.len() == 1 && matches!((row[0].1, model.matrix.rhs(c_id)), (1, 0) | (-1, -1));
            if is_bound_row {
                continue;
            }
            non_bound_constraints += 1;
        }

        for (_, coeff) in model.matrix.row(c_id) {
            constraint_min = Some(constraint_min.map_or(coeff, |v| v.min(coeff)));
            constraint_max = Some(constraint_max.map_or(coeff, |v| v.max(coeff)));
        }
    }

    Some(ModelStats {
        non_bound_constraints,
        objective_distinct,
        objective_min,
        objective_max,
        constraint_min,
        constraint_max,
    })
}

fn main() {
    let args: Vec<String> = env::args().collect();

    let mut input_file: Option<String> = None;
    let mut tick_budget: u64 = u64::MAX;
    let mut time_limit: Option<f64> = None;
    let mut upper_bound: Option<Rational> = None;
    let mut output_format = OutputFormat::Text;
    let mut quiet = false;
    let mut verbose = false;
    let mut trace_path: Option<String> = None;
    let mut direction_log_path: Option<String> = None;
    let mut oracle_log_path: Option<String> = None;
    let mut bound_log_path: Option<String> = None;
    let mut verify_dual_each_iteration = false;
    let mut pure_lp = false;
    let mut knapsack_propagation = false;
    let mut cut_mode = vac_lp::cuts::CutMode::Off;
    let mut linear_cuts = true;
    let mut cut_minimize = vac_lp::cuts::ClauseMinimization::Step;
    let mut learned_last = true;
    let mut replay = true;
    let mut retract = true;
    let mut quiet_rows = true;
    let mut table_propagation = true;
    let mut watched_clauses = true;
    let mut nested_rows = Some(DetectLimits::default());
    let mut binary_tables = true;
    let mut table_explanation = TableExplanation::default();
    let mut derived_tables = true;
    let mut table_bitsets = true;
    let mut theta_buckets = true;
    let mut fold_min: Option<usize> = None;
    let mut test_columns: u32 = 0;
    let mut iteration_budget: Option<u64> = None;
    let mut slack_literals = true;
    let mut persistent_chain_blocks = false;
    let mut queue_seed: Option<u64> = Some(vac_lp::vac::DEFAULT_QUEUE_SEED);
    let mut queue_random_pick = false;
    let mut queue_adaptive = false;
    let mut queue_vary_on_stall = true;
    // Directions from the restricted LP at fixpoints and stalls
    // (`--oracle-*`, `--learn-lsq`; labels in `OracleOptions`).
    let mut oracle = vac_lp::vac::OracleOptions::default();
    let mut perturb_tries: u32 = 0;
    let mut foic_opts = vac_lp::vac::FoicOptions::default();
    let mut perturb_mode = vac_lp::vac::PerturbMode::Random;
    let mut perturb_loss_ppm: u32 = 1000;
    let mut perturb_grid: u32 = 10;
    let mut perturb_level: Option<u32> = None;
    let mut perturb_average = false;
    let mut debug_output_enabled = false;
    let mut print_solution = false;
    let mut print_non01_vars = false;
    let mut clamp = false;
    let mut refine_max_exp: Option<u32> = None;
    let mut step_rule = vac_lp::ept::StepRule::Near;
    let mut step_random_power = 2u32;
    let mut prooflog = false;
    let mut proof_stored = false;
    let mut proof_opb: Option<String> = None;
    let mut proof_pbp: Option<String> = None;
    let mut write_lp_path: Option<String> = None;
    // Options the default configuration does not use are labelled
    // (ablation, experimental, tooling) where they are defined: the option
    // structs in `vac::options`, `TableOptions`, `DetectLimits`, `StepRule`.
    // The CLI-only ones are labelled here.
    //
    // Experimental, off by default: the WCSP file's upper bound. docs/NOTEBOOK.md,
    // "Bound consistency and F∅IC to a joint fixpoint": identical bounds on
    // every CFN instance that loads.
    let mut wcsp_ub = false;
    // Tooling: the Farkas oracle LP at the fixpoint and the dual it reads
    // (`--write-oracle-lp`, `--oracle-theta`, `--oracle-drop-violated`,
    // `--write-dual`). docs/NOTEBOOK.md, "The Farkas oracle LP at the fixpoint".
    let mut oracle_lp_path: Option<String> = None;
    let mut oracle_theta = Rational::from(0);
    let mut dual_path: Option<String> = None;
    let mut oracle_drop_violated = false;
    let mut reformulated_lp_path: Option<String> = None;
    // Tooling: the model with the learned rows for a MIP solver (`--write-mip`,
    // `--mip-cuts`, `--mip-user-cuts`). docs/NOTEBOOK.md, "vac-lp as a preprocessor
    // for HiGHS and SCIP": rejected as a use, kept for the experiment.
    let mut mip_path: Option<String> = None;
    let mut mip_tight_cuts = false;
    let mut mip_user_cuts = false;
    let mut tolerance: Option<Rational> = None;
    let mut theta_divisor: Option<i64> = None;
    let mut restart = vac_lp::vac::DEFAULT_RESTART;
    let mut restart_min_gain: Option<Rational> = None;
    let mut restart_budget: Option<u32> = None;
    let mut restart_max_ratio: Option<Option<u32>> = None;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--time-limit" => {
                i += 1;
                match args.get(i).and_then(|s| s.parse::<f64>().ok()) {
                    Some(s) if s > 0.0 => time_limit = Some(s),
                    _ => {
                        eprintln!("error: --time-limit requires a positive number of seconds");
                        process::exit(1);
                    }
                }
            }
            "--tick-budget" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --tick-budget requires a value");
                    process::exit(1);
                }
                match args[i].parse::<u64>() {
                    Ok(0) => tick_budget = u64::MAX,
                    Ok(n) => tick_budget = n,
                    Err(_) => {
                        eprintln!("error: invalid tick budget: {}", args[i]);
                        process::exit(1);
                    }
                }
            }
            "--upper-bound" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --upper-bound requires a value");
                    process::exit(1);
                }
                match args[i].parse::<i64>() {
                    Ok(n) => upper_bound = Some(Rational::from(n)),
                    Err(_) => {
                        eprintln!("error: invalid upper bound: {}", args[i]);
                        process::exit(1);
                    }
                }
            }
            "--output-format" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --output-format requires a value");
                    process::exit(1);
                }
                output_format = match args[i].as_str() {
                    "text" => OutputFormat::Text,
                    "json" => OutputFormat::Json,
                    fmt => {
                        eprintln!("error: unknown output format: {}", fmt);
                        process::exit(1);
                    }
                };
            }
            "--verify-dual" => {
                verify_dual_each_iteration = true;
            }
            "--iteration-budget" => {
                i += 1;
                match args.get(i).map(|a| a.parse::<u64>()) {
                    Some(Ok(n)) => iteration_budget = Some(n),
                    _ => {
                        eprintln!("error: --iteration-budget requires a count");
                        process::exit(1);
                    }
                }
            }
            "--test-columns" => {
                i += 1;
                match args.get(i).map(|a| a.parse::<u32>()) {
                    Some(Ok(n)) => test_columns = n,
                    _ => {
                        eprintln!("error: --test-columns requires a count");
                        process::exit(1);
                    }
                }
            }
            "--no-verify-dual" => {
                verify_dual_each_iteration = false;
            }
            "--pure-lp" => {
                pure_lp = true;
            }
            "--knapsack" => {
                knapsack_propagation = true;
            }
            "--no-knapsack" => {
                knapsack_propagation = false;
            }
            "--no-replay" => {
                replay = false;
            }
            "--retract" => {
                retract = true;
            }
            "--no-retract" => {
                retract = false;
            }
            "--no-quiet-rows" => {
                quiet_rows = false;
            }
            "--watched-clauses" => {
                watched_clauses = true;
            }
            "--no-watched-clauses" => {
                watched_clauses = false;
            }
            "--no-tables" => {
                table_propagation = false;
            }
            "--no-nested-rows" => {
                nested_rows = None;
            }
            "--count-near-nesting" => {
                if let Some(limits) = nested_rows.as_mut() {
                    limits.count_near = true;
                }
            }
            "--nested-defer" => {
                if let Some(limits) = nested_rows.as_mut() {
                    limits.defer_root = true;
                }
            }
            "--near-nesting" => {
                i += 1;
                let Some(m) = args.get(i).and_then(|v| v.parse::<usize>().ok()) else {
                    eprintln!("error: --near-nesting requires a count of literals");
                    std::process::exit(1);
                };
                if let Some(limits) = nested_rows.as_mut() {
                    limits.near_missing = m;
                }
            }
            "--learn-cuts" => cut_mode = vac_lp::cuts::CutMode::Restart,
            "--no-linear-cuts" => linear_cuts = false,
            "--slack-literals" => slack_literals = true,
            "--no-slack-literals" => slack_literals = false,
            "--persistent-chain-blocks" => persistent_chain_blocks = true,
            "--cut-minimize" => {
                i += 1;
                let Some(when) = args.get(i).and_then(|m| m.parse().ok()) else {
                    eprintln!("error: --cut-minimize requires off, final, step, or step-reasons");
                    process::exit(1);
                };
                cut_minimize = when;
            }
            "--learned-rows-first" => learned_last = false,
            "--cut-mode" => {
                i += 1;
                let Some(mode) = args.get(i).and_then(|m| m.parse().ok()) else {
                    eprintln!("error: --cut-mode requires off, restart, retry, level or always");
                    process::exit(1);
                };
                cut_mode = mode;
            }
            "--fixpoint-nesting-equivalent" => {
                if let Some(limits) = nested_rows.as_mut() {
                    limits.fixpoint_equivalent = true;
                }
            }
            "--merge-equivalent" => {
                if let Some(limits) = nested_rows.as_mut() {
                    limits.merge_equivalent = true;
                }
            }
            "--fixpoint-nesting" => {
                i += 1;
                let Some(p) = args.get(i).and_then(|v| v.parse::<u64>().ok()) else {
                    eprintln!("error: --fixpoint-nesting requires a percentage of the ticks");
                    std::process::exit(1);
                };
                if let Some(limits) = nested_rows.as_mut() {
                    limits.fixpoint_percent = p;
                }
            }
            "--fixpoint-free" => {
                i += 1;
                let Some(n) = args.get(i).and_then(|v| v.parse::<u64>().ok()) else {
                    eprintln!("error: --fixpoint-free requires a count");
                    std::process::exit(1);
                };
                if let Some(limits) = nested_rows.as_mut() {
                    limits.fixpoint_free = n;
                }
            }
            "--fixpoint-progress" => {
                i += 1;
                let Some(n) = args.get(i).and_then(|v| v.parse::<u64>().ok()) else {
                    eprintln!("error: --fixpoint-progress requires thousandths");
                    std::process::exit(1);
                };
                if let Some(limits) = nested_rows.as_mut() {
                    limits.fixpoint_progress = n;
                }
            }
            "--fixpoint-cap" | "--fixpoint-cap-growth" => {
                let flag = args[i].clone();
                i += 1;
                let Some(n) = args.get(i).and_then(|v| v.parse::<u64>().ok()) else {
                    eprintln!("error: {flag} requires a count");
                    std::process::exit(1);
                };
                if let Some(limits) = nested_rows.as_mut() {
                    if flag == "--fixpoint-cap" {
                        limits.fixpoint_cap = n;
                    } else {
                        limits.fixpoint_cap_growth = n;
                    }
                }
            }
            "--no-binary-tables" => {
                binary_tables = false;
            }
            "--table-cover" => {
                table_explanation = TableExplanation::Cover;
            }
            "--no-table-bitsets" => {
                table_bitsets = false;
            }
            "--no-theta-buckets" => {
                theta_buckets = false;
            }
            "--no-derived-tables" => {
                derived_tables = false;
            }
            "--queue-seed" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --queue-seed requires a value");
                    process::exit(1);
                }
                match args[i].parse::<u64>() {
                    Ok(n) => queue_seed = Some(n),
                    Err(_) => {
                        eprintln!("error: invalid queue seed: {}", args[i]);
                        process::exit(1);
                    }
                }
            }
            "--queue-random-pick" => {
                queue_random_pick = true;
            }
            "--queue-adaptive" => {
                queue_adaptive = true;
            }
            "--no-queue-seed" => {
                queue_seed = None;
            }
            "--queue-vary-on-stall" => {
                queue_vary_on_stall = true;
            }
            "--no-queue-vary-on-stall" => {
                queue_vary_on_stall = false;
            }
            "--foic-rounds" => {
                i += 1;
                let Some(n) = args.get(i).and_then(|a| a.parse::<u32>().ok()) else {
                    eprintln!("error: --foic-rounds requires a non-negative integer");
                    process::exit(1);
                };
                foic_opts.max_rounds = Some(n);
            }
            "--no-foic-skip-costless" => {
                foic_opts.skip_costless = false;
            }
            "--perturb-on-stall"
            | "--perturb-loss-ppm"
            | "--perturb-grid"
            | "--perturb-each-level" => {
                let flag = args[i].clone();
                i += 1;
                let Some(n) = args.get(i).and_then(|a| a.parse::<u32>().ok()) else {
                    eprintln!("error: {flag} requires a non-negative integer");
                    process::exit(1);
                };
                match flag.as_str() {
                    "--perturb-on-stall" => perturb_tries = n,
                    "--perturb-loss-ppm" => perturb_loss_ppm = n,
                    "--perturb-each-level" => perturb_level = Some(n),
                    _ => perturb_grid = n,
                }
            }
            "--step-random-power" => {
                i += 1;
                match args.get(i).and_then(|s| s.parse::<u32>().ok()) {
                    Some(n) if n >= 1 => step_random_power = n,
                    _ => {
                        eprintln!("error: --step-random-power requires a positive integer");
                        process::exit(1);
                    }
                }
            }
            "--step-rule" => {
                i += 1;
                step_rule = match args.get(i).map(String::as_str) {
                    Some("near") => vac_lp::ept::StepRule::Near,
                    Some("interior") => vac_lp::ept::StepRule::Interior,
                    Some("first") => vac_lp::ept::StepRule::First,
                    Some("interior-directions") => vac_lp::ept::StepRule::InteriorDirections,
                    Some("interior-rows") => vac_lp::ept::StepRule::InteriorRows,
                    Some("random") => vac_lp::ept::StepRule::Random,
                    Some("far") => vac_lp::ept::StepRule::Far,
                    _ => {
                        eprintln!(
                            "error: --step-rule requires near, interior, first, far or random"
                        );
                        process::exit(1);
                    }
                };
            }
            "--perturb-average" => perturb_average = true,
            "--perturb-mode" => {
                i += 1;
                perturb_mode = match args.get(i).map(String::as_str) {
                    Some("random") => vac_lp::vac::PerturbMode::Random,
                    Some("round") => vac_lp::vac::PerturbMode::Round,
                    Some("both") => vac_lp::vac::PerturbMode::Both,
                    _ => {
                        eprintln!("error: --perturb-mode requires random, round or both");
                        process::exit(1);
                    }
                };
            }
            "--fold-min" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --fold-min requires a value");
                    process::exit(1);
                }
                // 0 disables the constraint fold behind the wall (maps to
                // usize::MAX = never fold); N sets the geometric refold floor.
                match args[i].parse::<usize>() {
                    Ok(0) => fold_min = Some(usize::MAX),
                    Ok(n) => fold_min = Some(n),
                    Err(_) => {
                        eprintln!("error: invalid fold-min: {}", args[i]);
                        process::exit(1);
                    }
                }
            }
            "-q" | "--quiet" => {
                quiet = true;
            }
            "--verb" => {
                verbose = true;
            }
            "--debug" => {
                debug_output_enabled = true;
            }
            "--no-debug" => {
                debug_output_enabled = false;
            }
            "--print-solution" => {
                print_solution = true;
            }
            "--print-non01-vars" => {
                print_non01_vars = true;
            }
            "--clamp" => {
                clamp = true;
            }
            "--refine-max-exp" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --refine-max-exp requires a value");
                    process::exit(1);
                }
                match args[i].parse::<u32>() {
                    Ok(n) => refine_max_exp = Some(n),
                    Err(_) => {
                        eprintln!("error: invalid refine-max-exp: {}", args[i]);
                        process::exit(1);
                    }
                }
            }
            "--direction-log" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --direction-log requires a path");
                    process::exit(1);
                }
                direction_log_path = Some(args[i].clone());
            }
            "--oracle-log" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --oracle-log requires a path");
                    process::exit(1);
                }
                oracle_log_path = Some(args[i].clone());
            }
            "--bound-log" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --bound-log requires a path");
                    process::exit(1);
                }
                bound_log_path = Some(args[i].clone());
            }
            "--trace" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --trace requires a path");
                    process::exit(1);
                }
                trace_path = Some(args[i].clone());
            }
            "--proof-stored" => {
                prooflog = true;
                proof_stored = true;
            }
            "--prooflog" => {
                prooflog = true;
            }
            "--write-lp" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --write-lp requires a path");
                    process::exit(1);
                }
                write_lp_path = Some(args[i].clone());
            }
            "--wcsp-ub" => {
                wcsp_ub = true;
            }
            "--write-oracle-lp" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --write-oracle-lp requires a path");
                    process::exit(1);
                }
                oracle_lp_path = Some(args[i].clone());
            }
            "--write-mip" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --write-mip requires a path");
                    process::exit(1);
                }
                mip_path = Some(args[i].clone());
            }
            "--mip-cuts" => {
                i += 1;
                mip_tight_cuts = match args.get(i).map(String::as_str) {
                    Some("all") => false,
                    Some("tight") => true,
                    _ => {
                        eprintln!("error: --mip-cuts takes all or tight");
                        process::exit(1);
                    }
                };
            }
            "--mip-user-cuts" => mip_user_cuts = true,
            "--write-reformulated-lp" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --write-reformulated-lp requires a path");
                    process::exit(1);
                }
                reformulated_lp_path = Some(args[i].clone());
            }
            "--tolerance" => {
                i += 1;
                match args.get(i).and_then(|a| a.parse::<Rational>().ok()) {
                    Some(t) if t > Rational::from(0) => tolerance = Some(t),
                    _ => {
                        eprintln!("error: --tolerance requires a positive rational");
                        process::exit(1);
                    }
                }
            }
            "--theta-divisor" => {
                i += 1;
                match args.get(i).and_then(|a| a.parse::<i64>().ok()) {
                    Some(d) if d >= 2 => theta_divisor = Some(d),
                    _ => {
                        eprintln!("error: --theta-divisor requires an integer >= 2");
                        process::exit(1);
                    }
                }
            }
            "--no-restart" => restart = None,
            "--restart-min-gain" => {
                i += 1;
                match args.get(i).and_then(|a| a.parse::<Rational>().ok()) {
                    Some(g) if g >= Rational::from(0) => restart_min_gain = Some(g),
                    _ => {
                        eprintln!("error: --restart-min-gain requires a non-negative rational");
                        process::exit(1);
                    }
                }
            }
            "--restart-budget" => {
                i += 1;
                match args.get(i).and_then(|a| a.parse::<u32>().ok()) {
                    Some(p) => restart_budget = Some(p),
                    _ => {
                        eprintln!("error: --restart-budget requires a percentage (integer)");
                        process::exit(1);
                    }
                }
            }
            "--restart-max-ratio" => {
                i += 1;
                match args.get(i).and_then(|a| a.parse::<u32>().ok()) {
                    Some(0) => restart_max_ratio = Some(None),
                    Some(k) => restart_max_ratio = Some(Some(k)),
                    _ => {
                        eprintln!("error: --restart-max-ratio requires an integer (0 for no cap)");
                        process::exit(1);
                    }
                }
            }
            "--oracle-theta" => {
                i += 1;
                match args.get(i).and_then(|a| a.parse::<Rational>().ok()) {
                    Some(t) if t >= Rational::from(0) => oracle_theta = t,
                    _ => {
                        eprintln!("error: --oracle-theta requires a nonnegative rational");
                        process::exit(1);
                    }
                }
            }
            "--oracle-directions" => {
                oracle.enabled = true;
            }
            "--learn-lsq" => {
                // Learning with the least-squares direction at stalls: the
                // flags below, set here so that a later one overrides them.
                cut_mode = vac_lp::cuts::CutMode::Always;
                oracle.enabled = true;
                oracle.backend = vac_lp::vac::OracleBackend::LeastSquares;
                oracle.at_fixpoints = false;
                oracle.stall_tries = 20;
                oracle.lsq_stop = Some((30, Rational::from(-10)));
                oracle.lsq_stop_first = Some(Rational::from(-100));
            }
            "--oracle-backend" => {
                i += 1;
                oracle.backend = match args.get(i).map(String::as_str) {
                    Some("highs") => vac_lp::vac::OracleBackend::Highs,
                    Some("least-squares") => vac_lp::vac::OracleBackend::LeastSquares,
                    _ => {
                        eprintln!("error: --oracle-backend requires highs or least-squares");
                        process::exit(1);
                    }
                };
            }
            "--oracle-lsq-passes" => {
                i += 1;
                match args.get(i).and_then(|a| a.parse::<u32>().ok()) {
                    Some(n) if n > 0 => oracle.lsq_passes = n,
                    _ => {
                        eprintln!("error: --oracle-lsq-passes requires a positive count");
                        process::exit(1);
                    }
                }
            }
            "--oracle-no-fixpoints" => oracle.at_fixpoints = false,
            "--oracle-at-stall" => {
                i += 1;
                match args.get(i).and_then(|a| a.parse::<u32>().ok()) {
                    Some(n) => oracle.stall_tries = n,
                    None => {
                        eprintln!("error: --oracle-at-stall requires a count");
                        process::exit(1);
                    }
                }
            }
            "--oracle-lsq-max-passes" => {
                i += 1;
                match args.get(i).and_then(|a| a.parse::<u32>().ok()) {
                    Some(n) if n > 0 => oracle.lsq_max_passes = n,
                    _ => {
                        eprintln!("error: --oracle-lsq-max-passes requires a positive count");
                        process::exit(1);
                    }
                }
            }
            "--oracle-lsq-unscaled" => oracle.lsq_row_scale = false,
            "--oracle-lsq-cold" => oracle.lsq_warm = false,
            "--oracle-skip-identical" => oracle.skip_identical = true,
            "--oracle-ladder-resume" => oracle.ladder_resume = true,
            "--oracle-lsq-stop" => {
                i += 1;
                let v = args.get(i).and_then(|a| {
                    let (p, t) = a.split_once(',')?;
                    Some((p.parse::<u32>().ok()?, t.parse::<f64>().ok()?))
                });
                match v {
                    Some((p, t)) if p > 0 && t.is_finite() && t.abs() < 1e9 => {
                        oracle.lsq_stop = Some((p, millis(t)))
                    }
                    _ => {
                        eprintln!("error: --oracle-lsq-stop requires <passes>,<q>");
                        process::exit(1);
                    }
                }
            }
            "--no-oracle-lsq-stop" => {
                oracle.lsq_stop = None;
                oracle.lsq_stop_first = None;
            }
            "--oracle-lsq-stop-first" => {
                i += 1;
                match args.get(i).and_then(|a| a.parse::<f64>().ok()) {
                    Some(t) if t.is_finite() && t.abs() < 1e9 => {
                        oracle.lsq_stop_first = Some(millis(t))
                    }
                    _ => {
                        eprintln!("error: --oracle-lsq-stop-first requires a threshold");
                        process::exit(1);
                    }
                }
            }
            "--oracle-lsq-extend" => {
                i += 1;
                let v = args.get(i).and_then(|a| {
                    let (t, k) = a.split_once(',')?;
                    Some((t.parse::<f64>().ok()?, k.parse::<u32>().ok()?))
                });
                match v {
                    Some((t, k)) if t.is_finite() && t.abs() < 1e9 => {
                        oracle.lsq_extend = Some((millis(t), k))
                    }
                    _ => {
                        eprintln!("error: --oracle-lsq-extend requires <q>,<batches>");
                        process::exit(1);
                    }
                }
            }
            "--oracle-min-theta" => {
                i += 1;
                match args.get(i).and_then(|a| a.parse::<Rational>().ok()) {
                    Some(t) if t >= Rational::from(0) => oracle.min_theta = t,
                    _ => {
                        eprintln!("error: --oracle-min-theta requires a nonnegative rational");
                        process::exit(1);
                    }
                }
            }
            "--oracle-budget" => {
                i += 1;
                oracle.budget = match args.get(i).map(String::as_str) {
                    Some("none") => None,
                    Some(q) => match q.parse::<Rational>().ok() {
                        Some(q) if q >= Rational::from(0) => Some(q),
                        _ => {
                            eprintln!(
                                "error: --oracle-budget requires a nonnegative rational or none"
                            );
                            process::exit(1);
                        }
                    },
                    None => {
                        eprintln!("error: --oracle-budget requires a nonnegative rational or none");
                        process::exit(1);
                    }
                };
            }
            "--oracle-call-log" => {
                i += 1;
                let Some(path) = args.get(i) else {
                    eprintln!("error: --oracle-call-log requires a path");
                    process::exit(1);
                };
                #[cfg(feature = "highs")]
                if let Err(e) = vac_lp::highs::set_call_log(path) {
                    eprintln!("error: --oracle-call-log {path}: {e}");
                    process::exit(1);
                }
                #[cfg(not(feature = "highs"))]
                let _ = path;
            }
            "--oracle-certificate" => {
                i += 1;
                oracle.certificate = match args.get(i).map(String::as_str) {
                    Some("ray") => vac_lp::vac::OracleCertificate::Ray,
                    Some("l1") => vac_lp::vac::OracleCertificate::LeastL1,
                    Some("iis") => vac_lp::vac::OracleCertificate::Irreducible,
                    _ => {
                        eprintln!("error: --oracle-certificate requires ray, l1 or iis");
                        process::exit(1);
                    }
                };
            }
            "--oracle-max-calls" => {
                i += 1;
                match args.get(i).and_then(|a| a.parse::<u32>().ok()) {
                    Some(n) => oracle.max_calls = n,
                    None => {
                        eprintln!("error: --oracle-max-calls requires a count");
                        process::exit(1);
                    }
                }
            }
            "--oracle-drop-violated" => {
                oracle_drop_violated = true;
            }
            "--write-dual" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --write-dual requires a path");
                    process::exit(1);
                }
                dual_path = Some(args[i].clone());
            }
            "--proof-opb" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --proof-opb requires a path");
                    process::exit(1);
                }
                prooflog = true;
                proof_opb = Some(args[i].clone());
            }
            "--proof-pbp" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("error: --proof-pbp requires a path");
                    process::exit(1);
                }
                prooflog = true;
                proof_pbp = Some(args[i].clone());
            }
            "--version" => {
                // Names the backend, not just the version: the two produce
                // different bounds and tick counts from the same source, and a
                // binary's path does not say which one built it.
                println!(
                    "vac-lp {} ({} backend)",
                    env!("CARGO_PKG_VERSION"),
                    vac_lp::scalar::BACKEND_NAME
                );
                return;
            }
            arg if arg.starts_with('-') => {
                eprintln!("error: unknown option: {}", arg);
                process::exit(1);
            }
            path => {
                if input_file.is_some() {
                    eprintln!("error: multiple input files specified");
                    process::exit(1);
                }
                input_file = Some(path.to_string());
            }
        }
        i += 1;
    }

    let input_path = match input_file {
        Some(p) => p,
        None => {
            eprintln!("Usage: vac-lp [OPTIONS] <input.{{lp,mps,wcsp}}[.gz|.xz]>");
            eprintln!("Options:");
            eprintln!("  --tick-budget <N>     Tick budget (0 = unlimited)");
            eprintln!(
                "  --time-limit <s>      Also stop after s seconds of wall-clock time (not deterministic)"
            );
            eprintln!("  --upper-bound <N>     Upper bound for reduced-cost fixing");
            eprintln!(
                "  --knapsack            Run the knapsack LP step of propagation (off by default)"
            );
            eprintln!("  --no-knapsack         Propagate bound consistency only (the default)");
            eprintln!(
                "  --no-replay           Do not replay the previous iteration's productive propagations"
            );
            eprintln!(
                "  --no-retract          Roll back to the seeds and replay after every step, not retract"
            );
            eprintln!("  --no-quiet-rows       Schedule every row every pass, quiet or not");
            eprintln!(
                "  --queue-seed <n>      Seed of the varied queue order, shuffled within each level (default 1)"
            );
            eprintln!("  --no-queue-seed       Keep the default queue order in every pass");
            eprintln!(
                "  --perturb-on-stall <k> Where the restarts end, perturb the best dual solution and run again, k times"
            );
            eprintln!(
                "  --perturb-mode <m>    random (halve multipliers in random order), round (to a 2^-b grid) or both"
            );
            eprintln!(
                "  --perturb-loss-ppm <n> The random move stops at a loss of n ppm of the bound (default 1000)"
            );
            eprintln!("  --perturb-grid <b>    The rounding move's grid, 2^-b (default 10)");
            eprintln!(
                "  --perturb-each-level <p> At the end of every theta level, the random move by at most theta,"
            );
            eprintln!("                        up to a loss of p% of theta");
            eprintln!(
                "  --perturb-average     From the second stall on, move to the midpoint of the dual reached"
            );
            eprintln!("                        and the best other one instead of perturbing");
            eprintln!(
                "  --no-queue-vary-on-stall  Vary the queue order in every pass, not only once the restarts stall"
            );
            eprintln!(
                "  --queue-random-pick   In the varied order, pop a random row of the lowest level each time"
            );
            eprintln!(
                "  --queue-adaptive      Choose the default or the varied order each pass, by bound per tick"
            );
            eprintln!(
                "  --no-watched-clauses  Propagate clauses by running sums, not two watched literals"
            );
            eprintln!(
                "  --no-tables           Propagate a .wcsp file's marginalization rows row by row"
            );
            eprintln!(
                "  --no-binary-tables    Propagate binary tables with the general table algorithm"
            );
            eprintln!("  --no-nested-rows      Do not propagate rows derived from nested supports");
            eprintln!(
                "  --count-near-nesting  Also count row pairs one or two literals short of nesting"
            );
            eprintln!(
                "  --near-nesting <m>    Also derive rows from pairs up to m literals short of nesting"
            );
            eprintln!(
                "  --merge-equivalent    Also merge rows modulo the equivalences of exact two-literal rows"
            );
            eprintln!(
                "  --fixpoint-nesting-equivalent  With --fixpoint-nesting, nest modulo those equivalences"
            );
            eprintln!(
                "  --learn-cuts          Learn cutting planes from conflicts with no LP direction (= --cut-mode restart)"
            );
            eprintln!(
                "  --cut-mode <m>        When to learn cutting planes: off, restart, retry, level or always"
            );
            eprintln!(
                "  --learn-lsq           Learning with the least-squares direction at stalls: --cut-mode"
            );
            eprintln!(
                "                        always --oracle-directions --oracle-backend least-squares"
            );
            eprintln!(
                "                        --oracle-no-fixpoints --oracle-at-stall 20 --oracle-lsq-stop 30,-10"
            );
            eprintln!(
                "                        --oracle-lsq-stop-first -100 (later flags override)"
            );
            eprintln!(
                "  --no-linear-cuts      Do not learn a cutting plane whose derivation rounds nothing"
            );
            eprintln!(
                "  --cut-minimize <when> In cutting-plane analysis, minimize a clausal resolvent: off, final (the last), step (each), or step-reasons (each, along recorded reasons only); default step"
            );
            eprintln!(
                "  --no-slack-literals   In cutting-plane analysis, do not replace a slack term under a virtual bound by a literal on the slack (on by default)"
            );
            eprintln!(
                "  --persistent-chain-blocks  With --slack-literals, keep a blocked chain of literals blocked for the rest of the solve (experimental)"
            );
            eprintln!(
                "  --learned-rows-first  Propagate learned rows before the model's rows (by default they follow them, except the row just learned)"
            );
            eprintln!(
                "  --fixpoint-nesting <p> Also detect exact nestings at fixpoints above the root, within p% of the ticks"
            );
            eprintln!(
                "  --fixpoint-free <n>   ... plus n times the cost of the first such detection, until one finds no new row (default 4)"
            );
            eprintln!(
                "  --fixpoint-progress <n> ... past those, only while the bound's relative gain since the last detection is n/1000 of the ticks' relative growth (default 5, 0 off)"
            );
            eprintln!(
                "  --fixpoint-cap <n>    Reduce the rows found at fixpoints to the most active half past n (default 100, 0 never)"
            );
            eprintln!(
                "  --fixpoint-cap-growth <n> Raise that cap by n at each reduction (default 15)"
            );
            eprintln!(
                "  --table-cover         Explain a table's removed value by a cover of its tuples"
            );
            eprintln!(
                "  --no-derived-tables   Fix tuples to 0 above the root in tables of arity >= 3"
            );
            eprintln!("  --no-table-bitsets    Test the supports of binary tables tuple by tuple");
            eprintln!("  --no-theta-buckets    Read every column when theta is lowered");
            eprintln!(
                "  --pure-lp             Solve the raw LP relaxation: no rc-fixing, no BC-forcing"
            );
            eprintln!(
                "  --verify-dual         Verify the dual after every iteration (needs --pure-lp)"
            );
            eprintln!("  --no-verify-dual      Disable dual verification (default)");
            eprintln!(
                "  --iteration-budget <n> Tooling: stop, as the tick budget does, after n VAC iterations"
            );
            eprintln!(
                "  --test-columns <n>    Test: add up to n slack-threshold columns during the run (cut modes)"
            );
            eprintln!("  --output-format <fmt> text (default) or json");
            eprintln!("  -q, --quiet           Only output the bound value");
            eprintln!("  --verb                Print one line per VAC/F0IC iteration");
            eprintln!("  --debug               Enable solver debug output");
            eprintln!("  --no-debug            Disable solver debug output (default)");
            eprintln!("  --print-solution      Print duals, reduced costs, and fixed literals");
            eprintln!("  --print-non01-vars    Print variables whose bounds were normalized");
            eprintln!(
                "  --clamp               Add missing bounds and restrict wider bounds to [0,1]"
            );
            eprintln!(
                "  --refine-max-exp <N>  Dyadic finest-step exponent cap E (default 30; no effect"
            );
            eprintln!("                        on the exact rational backend)");
            eprintln!(
                "  --step-rule <R>       near (default): the optimum nearest the current dual;"
            );
            eprintln!("                        interior: the midpoint of a bounded flat optimum;");
            eprintln!("                        first: the first breakpoint of a direction;");
            eprintln!("                        far: the far end of a bounded flat optimum;");
            eprintln!(
                "                        random: a draw between the first breakpoint and the"
            );
            eprintln!("                        far end of the optimum (rows as interior)");
            eprintln!(
                "  --step-random-power <N>  Lean of --step-rule random toward the far end: the"
            );
            eprintln!("                        largest of N uniform draws (default 2)");
            eprintln!(
                "  --prooflog            Write ./<stem>.opb and ./<stem>.pbp (VeriPB proof of"
            );
            eprintln!("                        the lower bound, certifying rc-fixings)");
            eprintln!("  --proof-opb <path>    Override the .opb output path (implies --prooflog)");
            eprintln!(
                "  --proof-stored        Tooling: keep the proof's facts and write it after the \
                 solve, as the API's write_prooflog does (implies --prooflog)"
            );
            eprintln!("  --proof-pbp <path>    Override the .pbp output path (implies --prooflog)");
            eprintln!(
                "  --write-lp <path>     Write the model being solved in .lp format, then solve"
            );
            eprintln!(
                "  --wcsp-ub             Use a .wcsp file's upper bound for reduced-cost fixing"
            );
            eprintln!("  --write-oracle-lp <path>  After solving, write the feasibility LP whose");
            eprintln!("                        infeasibility would give an improving direction");
            eprintln!(
                "  --oracle-theta <q>    Reduced costs and multipliers above q are nonzero (default 0)"
            );
            eprintln!(
                "  --oracle-directions   At each theta level's fixpoint, solve the restricted"
            );
            eprintln!("                        LP and step along its Farkas certificate");
            eprintln!("                        (experimental; the highs backend needs the");
            eprintln!("                        feature `highs`, and HiGHS's work is priced by");
            eprintln!("                        a guess, so ticks are not a realistic CPU-time");
            eprintln!("                        proxy)");
            eprintln!("  --oracle-backend highs|least-squares  What solves the restricted LP:");
            eprintln!("                        HiGHS's dual simplex (default) or box least");
            eprintln!("                        squares by coordinate descent (no LP solver)");
            eprintln!(
                "  --oracle-at-stall <n> Where the restarts end, before any perturbation, try"
            );
            eprintln!("                        the oracle at thresholds halving from the largest");
            eprintln!("                        reduced cost; at most n stalls (default 0)");
            eprintln!("  --oracle-no-fixpoints No oracle call at a level's fixpoint");
            eprintln!("                        (default 0: only at a level's fixpoint)");
            eprintln!(
                "  --oracle-lsq-passes <n>  Least squares: passes before the first try (default 100)"
            );
            eprintln!(
                "  --oracle-lsq-max-passes <n>  Least squares: passes per call, doubling after"
            );
            eprintln!("                        each try that is not a certificate (default 100)");
            eprintln!("  --oracle-lsq-unscaled  Least squares: no 1/|a_i| row weights (ablation)");
            eprintln!("  --oracle-lsq-cold     Least squares: start each call afresh (ablation)");
            eprintln!(
                "  --oracle-skip-identical  Experimental: skip a stall-ladder rung whose problem is"
            );
            eprintln!("                        the last call's");
            eprintln!(
                "  --oracle-ladder-resume  Experimental: start a stall ladder at twice the threshold"
            );
            eprintln!("                        where the last one found a direction");
            eprintln!(
                "  --oracle-lsq-stop <p>,<q>  Experimental: stop a least-squares call at pass p"
            );
            eprintln!("                        when its distance bound ratio is below q");
            eprintln!(
                "  --oracle-lsq-stop-first <q>  Experimental: --oracle-lsq-stop's threshold until a"
            );
            eprintln!("                        stall ladder has found a direction");
            eprintln!("  --no-oracle-lsq-stop  Ablation: neither stop (both set by --learn-lsq)");
            eprintln!(
                "  --oracle-lsq-extend <q>,<k>  Experimental: up to k more least-squares batches at"
            );
            eprintln!(
                "                        the same threshold when the ratio ends above q, rising"
            );
            eprintln!("  --oracle-min-theta <q>  Only at theta >= q (default 2^-10)");
            eprintln!("  --oracle-max-calls <n>  At most n LPs per solve (default 1000)");
            eprintln!(
                "  --oracle-budget <q>|none  Oracle ticks at most q times the rest (default 100)"
            );
            eprintln!("  --oracle-call-log <path>  Tooling: one line per LP handed to HiGHS, with");
            eprintln!("                        its size, iterations and wall time (for pricing)");
            eprintln!("  --oracle-certificate ray|l1|iis  The oracle's direction: the simplex ray");
            eprintln!("                        (default), a least-L1 certificate, or the");
            eprintln!("                        certificate of an irreducible infeasible subset");
            eprintln!("  --tolerance <q>       Convergence tolerance (default 2^-20)");
            eprintln!("  --theta-divisor <d>   Factor theta falls by between levels (default 2;");
            eprintln!(
                "                        powers of two keep it exact with the dyadic backend)"
            );
            eprintln!("  --no-restart          Run the theta schedule once");
            eprintln!(
                "  --restart-min-gain <q>  Rerun the theta schedule from the top after a run"
            );
            eprintln!(
                "                        that raised the bound by more than q (default: the tolerance)"
            );
            eprintln!(
                "  --restart-budget <p>  Abandon a restarted run that has used p% of the ticks"
            );
            eprintln!(
                "                        spent before it without raising the bound (default 30)"
            );
            eprintln!(
                "  --restart-max-ratio <k>  End the restarts at k times the ticks of the first"
            );
            eprintln!("                        run (default 5, 0 for no cap)");
            eprintln!(
                "  --write-reformulated-lp <path>  After solving, write the LP with its objective"
            );
            eprintln!(
                "                        rewritten by the dual: slack and reduced-cost terms"
            );
            eprintln!(
                "  --write-dual <path>   After solving, write row multipliers and reduced costs"
            );
            eprintln!(
                "  --bound-log <path>    Write the bound against time: a line at the start, the first pass,"
            );
            eprintln!("                        each time the ticks grow 5%, and at the end");
            eprintln!(
                "  --write-mip <path>    After solving, write the model, the learned rows and the"
            );
            eprintln!("                        root fixings as a 0/1 program in .lp format");
            eprintln!(
                "  --mip-cuts all|tight  Learned rows --write-mip writes: all live ones (default),"
            );
            eprintln!(
                "                        or only those with a nonzero multiplier in the final dual"
            );
            eprintln!(
                "  --mip-user-cuts       --write-mip puts the learned rows in a User Cuts section"
            );
            process::exit(1);
        }
    };

    // Read and parse input file.
    let parse_scope = vac_lp::trace::SpanGuard::new("read_and_parse");
    if verbose {
        eprintln!("reading {input_path} ...");
    }
    let content = match read_lp_file(&input_path) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: cannot read {}: {}", input_path, e);
            process::exit(1);
        }
    };

    let (model, lp_warnings, polytope) = if is_wcsp_path(&input_path) {
        let encoded = parse_wcsp(&content).and_then(|wcsp| {
            encode_local_polytope(&wcsp, EncodeOptions::default())
                .map(|(model, polytope)| (model, polytope, wcsp))
        });
        match encoded {
            Ok((model, polytope, wcsp)) => {
                if !quiet && matches!(output_format, OutputFormat::Text) {
                    println!(
                        "WCSP: name={} vars={} cost_functions={} linear={} \
                         value_indicators={} tuple_indicators={} offset={} top={}",
                        wcsp.name,
                        wcsp.domain_sizes.len(),
                        wcsp.functions.len(),
                        wcsp.linear.len(),
                        polytope.value_vars.iter().map(Vec::len).sum::<usize>(),
                        polytope.num_tuple_vars(),
                        polytope.objective_offset,
                        polytope.top,
                    );
                }
                (model, ParseWarnings::default(), Some(polytope))
            }
            Err(e) => {
                eprintln!("parse error: {}", e);
                process::exit(1);
            }
        }
    } else {
        let format = detect_input_format(&input_path);
        match parse_cli_input(&content, format, clamp) {
            Ok((model, warnings)) => (model, warnings, None),
            Err(e) => {
                eprintln!("parse error: {}", e);
                process::exit(1);
            }
        }
    };
    // The bound the solver reports is for the model's objective; a weighted
    // CSP's arity-0 costs sit outside it.
    let objective_offset = Rational::from(polytope.as_ref().map_or(0, |p| p.objective_offset));

    if let Some(path) = &write_lp_path {
        let comment: Vec<String> = polytope
            .iter()
            .map(|p| format!("objective offset: {}", p.objective_offset))
            .collect();
        let written = std::fs::File::create(path).and_then(|file| {
            let mut out = std::io::BufWriter::new(file);
            write_lp(&model, &comment, &mut out)?;
            std::io::Write::flush(&mut out)
        });
        if let Err(e) = written {
            eprintln!("error: cannot write {}: {}", path, e);
            process::exit(1);
        }
    }

    // The parsed model and warnings own their data; the raw file text is not
    // needed during the solve. Release it now so it does not sit resident
    // through solving (~115 MB on the largest corpus instance).
    drop(content);

    let lp_warning = lp_warnings.render(print_non01_vars);
    if !lp_warning.is_empty() && !quiet {
        eprintln!("warning: {}", lp_warning);
    }

    let num_constraints = model.num_constraints;
    let num_vars = model.num_vars;
    let model_stats = compute_model_stats(&model);

    if matches!(output_format, OutputFormat::Text) && !quiet {
        // First line of every text run: which backend produced everything
        // below. Bounds, trajectories and tick counts all differ between the
        // two, so a saved log without this is not interpretable.
        println!("Backend: {}", vac_lp::scalar::BACKEND_NAME);
        if let Some(stats) = &model_stats {
            match (stats.constraint_min, stats.constraint_max) {
                (Some(constraint_min), Some(constraint_max)) => println!(
                    "Problem: vars={} constraints={} obj_coeffs={} obj_min={} obj_max={} constr_min={} constr_max={}",
                    num_vars,
                    stats.non_bound_constraints,
                    stats.objective_distinct,
                    stats.objective_min,
                    stats.objective_max,
                    constraint_min,
                    constraint_max,
                ),
                _ => println!(
                    "Problem: vars={} constraints={} obj_coeffs={} obj_min={} obj_max={} constr_min=n/a constr_max=n/a",
                    num_vars,
                    stats.non_bound_constraints,
                    stats.objective_distinct,
                    stats.objective_min,
                    stats.objective_max,
                ),
            }
        } else {
            println!("Problem: vars={} constraints=0 obj_coeffs=0", num_vars);
        }
    }

    drop(parse_scope);
    // Build solver from model.
    let mut solver = {
        vac_lp::trace_scope!("solver_build");
        Solver::from_model_with_budget(model, tick_budget)
    };
    #[cfg(feature = "mem-profile")]
    solver.memprof_notes();
    solver.set_verify_dual_each_iteration(verify_dual_each_iteration);
    solver.set_test_columns(test_columns);
    solver.set_iteration_budget(iteration_budget);
    solver.set_slack_literals(slack_literals);
    solver.set_persistent_chain_blocks(persistent_chain_blocks);
    solver.set_pure_lp(pure_lp);
    solver.set_knapsack_propagation(knapsack_propagation);
    solver.set_cut_mode(cut_mode);
    solver.set_learn_linear_cuts(linear_cuts);
    solver.set_cut_minimize(cut_minimize);
    solver.set_time_limit(time_limit.map(std::time::Duration::from_secs_f64));
    solver.set_learned_rows_last(learned_last);
    solver.set_replay(replay);
    solver.set_retract(retract);
    solver.set_quiet_rows(quiet_rows);
    if (queue_random_pick || queue_adaptive) && queue_seed.is_none() {
        eprintln!("error: --queue-random-pick and --queue-adaptive need a queue seed");
        process::exit(1);
    }
    solver.set_queue_seed(queue_seed);
    solver.set_queue_random_pick(queue_random_pick);
    solver.set_queue_adaptive(queue_adaptive);
    solver.set_queue_vary_on_stall(queue_vary_on_stall);
    if oracle.enabled
        && oracle.backend == vac_lp::vac::OracleBackend::Highs
        && !cfg!(feature = "highs")
    {
        eprintln!(
            "error: --oracle-directions with the highs backend needs a build with the feature `highs`"
        );
        process::exit(1);
    }
    solver.set_oracle(oracle);
    solver.set_foic(foic_opts);
    solver.set_perturb((perturb_tries > 0 || perturb_level.is_some()).then_some(
        vac_lp::vac::PerturbOptions {
            tries: perturb_tries,
            mode: perturb_mode,
            loss_ppm: perturb_loss_ppm,
            grid_bits: perturb_grid,
            seed: queue_seed.unwrap_or(vac_lp::vac::DEFAULT_QUEUE_SEED),
            level_loss_pct: perturb_level,
            average: perturb_average,
        },
    ));
    solver.set_table_propagation(table_propagation);
    solver.set_watched_clauses(watched_clauses);
    solver.set_nested_rows(nested_rows);
    solver.set_binary_tables(binary_tables);
    solver.set_table_explanation(table_explanation);
    solver.set_derived_tables(derived_tables);
    solver.set_table_bitsets(table_bitsets);
    solver.set_theta_buckets(theta_buckets);
    if let Some(p) = &polytope {
        for table in &p.tables {
            if let Err(e) = solver.declare_table_group(&table.marginal_rows) {
                eprintln!("error: cost function {}: {e}", table.function);
                process::exit(1);
            }
        }
    }
    if let Some(fm) = fold_min {
        solver.set_fold_min(fm);
    }
    if wcsp_ub && upper_bound.is_none() {
        match &polytope {
            // Every solution costs less than `top`, so the model's objective
            // stays below `top - offset`.
            Some(p) => upper_bound = Some(Rational::from(p.top) - objective_offset),
            None => {
                eprintln!("error: --wcsp-ub needs a .wcsp input");
                process::exit(1);
            }
        }
    }
    if let Some(ub) = upper_bound {
        solver.set_upper_bound(ub);
    }
    if let Some(t) = tolerance {
        solver.set_tolerance(t);
    }
    if let Some(d) = theta_divisor {
        solver.set_theta_divisor(d);
    }
    if let Some(r) = restart.as_mut() {
        r.min_gain = restart_min_gain.or(r.min_gain);
        r.budget_percent = restart_budget.unwrap_or(r.budget_percent);
        r.max_ratio = restart_max_ratio.unwrap_or(r.max_ratio);
    }
    if restart != vac_lp::vac::DEFAULT_RESTART {
        solver.set_restart(restart);
    }
    if prooflog {
        if proof_stored {
            solver.set_collect_certificate(true);
        }
        // The proof certifies the bound this binary prints, offset included.
        solver.set_objective_offset(polytope.as_ref().map_or(0, |p| p.objective_offset));
    }

    if let Some(ref p) = oracle_log_path
        && let Err(e) = vac_lp::oracle_log::set_output(std::path::Path::new(p))
    {
        eprintln!("error: cannot write {p}: {e}");
        process::exit(1);
    }
    if let Some(ref p) = direction_log_path
        && let Err(e) = vac_lp::direction_log::set_output(std::path::Path::new(p))
    {
        eprintln!("error: cannot write {p}: {e}");
        process::exit(1);
    }
    if let Some(ref p) = trace_path {
        vac_lp::trace::set_trace_output(std::path::PathBuf::from(p));
    }

    set_debug_output_enabled(debug_output_enabled);

    if let Some(e) = refine_max_exp {
        vac_lp::ept::set_refine_max_exp(e);
    }
    vac_lp::ept::set_step_rule(step_rule);
    vac_lp::ept::set_step_random(
        queue_seed.unwrap_or(vac_lp::vac::DEFAULT_QUEUE_SEED),
        step_random_power,
    );

    // The bound against time, for anytime plots: "time_secs ticks bound",
    // a line at the start and at the first event, then each time the ticks (summed over
    // restarts) reach 1.05 times those of the last line, and at the end.
    let mut bound_log = bound_log_path
        .as_ref()
        .map(|p| match std::fs::File::create(p) {
            Ok(f) => {
                let mut w = std::io::BufWriter::new(f);
                let _ = writeln!(w, "# time_secs\tticks\tbound");
                BoundLog {
                    out: w,
                    error: None,
                    ticks: 0,
                    next: 0,
                    offset: objective_offset,
                }
            }
            Err(e) => {
                eprintln!("error: cannot write {p}: {e}");
                process::exit(1);
            }
        });
    if let Some(log) = bound_log.as_mut() {
        // The bound before any work: with every multiplier zero, the sum of
        // the negative objective coefficients.
        log.write(0.0, &solver.lower_bound());
        log.next = 0;
    }
    // The proof files. Streamed (the default), the `.opb` and the `.pbp`
    // header are written now and the `.pbp` grows as the solve goes.
    let proof_paths = prooflog.then(|| {
        let stem = std::path::Path::new(&input_path)
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "proof".to_string());
        (
            proof_opb.clone().unwrap_or_else(|| format!("{stem}.opb")),
            proof_pbp.clone().unwrap_or_else(|| format!("{stem}.pbp")),
        )
    });
    if let Some((opb_path, pbp_path)) = proof_paths.as_ref().filter(|_| !proof_stored)
        && let Err(e) = open_proof_stream(&mut solver, opb_path, pbp_path)
    {
        eprintln!("prooflog: error: {e}");
        let _ = std::fs::remove_file(opb_path);
        let _ = std::fs::remove_file(pbp_path);
        process::exit(1);
    }
    let mut iter_num = 0u64;
    let solve_start = std::time::Instant::now();
    let result = if verbose || bound_log.is_some() {
        solver.solve_verbose(|info| {
            if let Some(log) = bound_log.as_mut() {
                log.ticks += info.ticks_delta;
                if log.ticks >= log.next {
                    log.write(solve_start.elapsed().as_secs_f64(), &info.bound);
                }
            }
            if !verbose {
                return;
            }
            iter_num += 1;
            let phase = match info.phase {
                IterPhase::Foic => "f0ic",
                IterPhase::FoicStep => "frow",
                IterPhase::VacStep => "step",
                IterPhase::Vac => "vac ",
                IterPhase::Oracle | IterPhase::OracleStall => {
                    // One line per oracle call: where it was asked, at what
                    // threshold, whether it found a direction and its cost.
                    eprintln!(
                        "orcl {:4}  {:<8} theta={:<12} ({})  direction={:<3}  \
                         ticks={:>10}  Δticks={:>10}  time={:.3}s",
                        iter_num,
                        if info.phase == IterPhase::OracleStall {
                            "stall"
                        } else {
                            "fixpoint"
                        },
                        info.theta,
                        format_rational_decimal(&info.theta),
                        if info.direction { "yes" } else { "no" },
                        info.ticks,
                        info.ticks_delta,
                        solve_start.elapsed().as_secs_f64(),
                    );
                    return;
                }
            };
            let bound_dec = format_rational_decimal(&info.bound);
            let theta_dec = format_rational_decimal(&info.theta);
            eprintln!(
                "{phase} {:4}  bound={:<12} ({})  theta={:<12} ({})  \
                 Δbound={:<12}  ticks={:>10}  Δticks={:>10}  fixed={:>6}  time={:.3}s",
                iter_num,
                info.bound,
                bound_dec,
                info.theta,
                theta_dec,
                info.bound_delta,
                info.ticks,
                info.ticks_delta,
                info.num_fixed_literals,
                solve_start.elapsed().as_secs_f64(),
            );
        })
    } else {
        solver.solve()
    };
    if let Some(mut log) = bound_log {
        // The final bound, at the solve's own elapsed time.
        let end = solver.lower_bound();
        log.ticks = solver.ticks_elapsed();
        log.write(solver.stats().elapsed.as_secs_f64(), &end);
        if let Some(e) = log.error.take().or_else(|| log.out.flush().err()) {
            eprintln!("error: writing the bound log: {e}");
            process::exit(1);
        }
    }

    if oracle_log_path.is_some()
        && let Err(e) = vac_lp::oracle_log::finish()
    {
        eprintln!("error: writing the oracle log: {e}");
        process::exit(1);
    }
    if direction_log_path.is_some()
        && let Err(e) = vac_lp::direction_log::finish()
    {
        eprintln!("error: writing the direction log: {e}");
        process::exit(1);
    }
    if let Some(ref p) = trace_path {
        let n = vac_lp::trace::finish_trace();
        if !quiet {
            eprintln!("trace: {} events written to {}", n, p);
        }
    }

    if let Some((opb_path, pbp_path)) = proof_paths {
        let written = if proof_stored {
            emit_proof_files(&solver, &opb_path, &pbp_path)
        } else {
            finish_proof_stream(&mut solver, &opb_path, &pbp_path)
        };
        match written {
            Ok(summary) => {
                if !quiet {
                    eprintln!("prooflog: wrote {opb_path} and {pbp_path}");
                    if summary.infeasible {
                        eprintln!(
                            "prooflog: instance is infeasible; wrote a refutation \
                             (a bound-consistency conflict replayed by rup)"
                        );
                    }
                    if summary.used_unchecked_axiom {
                        eprintln!(
                            "prooflog: warning: the upper bound is taken as an UNCHECKED \
                             assumption; the .pbp certifies only the lower bound (VeriPB will \
                             report unchecked assumptions)"
                        );
                    }
                }
            }
            Err(e) => {
                eprintln!("prooflog: error: {e}");
                process::exit(1);
            }
        }
    }

    if let Some(path) = &oracle_lp_path {
        let written = std::fs::File::create(path).and_then(|file| {
            let mut out = std::io::BufWriter::new(file);
            let stats = write_oracle_lp(&solver, &oracle_theta, oracle_drop_violated, &mut out)?;
            std::io::Write::flush(&mut out)?;
            Ok(stats)
        });
        match written {
            Ok(st) => eprintln!(
                "oracle-lp: free_vars={} fixed_vars={} rows={} tight_rows={} \
                 eq_rows={} dropped_rows={} violated_rows={} over_satisfied_rows={} nonzeros={}",
                st.free_vars,
                st.fixed_vars,
                st.rows,
                st.tight_rows,
                st.eq_rows,
                st.dropped_rows,
                st.violated_rows,
                st.over_satisfied_rows,
                st.nonzeros
            ),
            Err(e) => {
                eprintln!("error: cannot write {}: {}", path, e);
                process::exit(1);
            }
        }
    }
    if let Some(path) = &mip_path {
        let comment = format!(
            "vac-lp bound {} (offset included), objective offset {}",
            solver.lower_bound() + objective_offset,
            objective_offset
        );
        let written = std::fs::File::create(path).and_then(|file| {
            let mut out = std::io::BufWriter::new(file);
            let st = write_mip(&solver, &comment, mip_tight_cuts, mip_user_cuts, &mut out)?;
            std::io::Write::flush(&mut out)?;
            Ok(st)
        });
        match written {
            Ok((rows, cuts, live, fixed)) => {
                eprintln!(
                    "mip: rows={rows} learned_rows={cuts} live_learned={live} fixed_vars={fixed}"
                )
            }
            Err(e) => {
                eprintln!("error: cannot write {}: {}", path, e);
                process::exit(1);
            }
        }
    }
    if let Some(path) = &reformulated_lp_path {
        let written = std::fs::File::create(path).and_then(|file| {
            let mut out = std::io::BufWriter::new(file);
            let constant = write_reformulated_lp(&solver, &mut out)?;
            std::io::Write::flush(&mut out)?;
            Ok(constant)
        });
        match written {
            Ok(constant) => eprintln!("reformulated-lp: constant={constant:e}"),
            Err(e) => {
                eprintln!("error: cannot write {}: {}", path, e);
                process::exit(1);
            }
        }
    }
    if let Some(path) = &dual_path {
        let written = std::fs::File::create(path).and_then(|file| {
            let mut out = std::io::BufWriter::new(file);
            write_dual(&solver, &mut out)?;
            std::io::Write::flush(&mut out)
        });
        if let Err(e) = written {
            eprintln!("error: cannot write {}: {}", path, e);
            process::exit(1);
        }
    }

    let stop_str = match &result {
        SolveResult::VACConsistent => "VAC-consistent",
        SolveResult::Infeasible => "infeasible",
        SolveResult::BudgetExhausted if solver.time_limit_reached() => "time-limit",
        SolveResult::BudgetExhausted => "budget-exhausted",
        SolveResult::InvalidModel => "invalid-model",
    };

    let bound = add_rounding_down(solver.lower_bound(), objective_offset);
    let ticks = solver.ticks_elapsed();
    let stats = solver.stats();

    match output_format {
        OutputFormat::Text => {
            if quiet {
                println!("{}", bound);
            } else {
                println!(
                    "Lower bound: {} ({})",
                    bound,
                    format_rational_decimal(&bound)
                );
                println!("Ticks: {}", ticks);
                println!("Stop reason: {}", stop_str);
                println!("#theta levels: {}", stats.theta_levels);
                println!(
                    "Restarts: {} ({} abandoned{}), last run ended: {}",
                    stats.restarts,
                    stats.abandoned_restarts,
                    if stats.restart_capped { ", capped" } else { "" },
                    stats.last_run_end.as_str()
                );
                let n = &stats.nested;
                println!(
                    "Nested rows: pairs={} rows={} heads={} detections={} (skipped {}){} forcings={} conflicts={}",
                    n.pairs,
                    n.combinations,
                    n.heads,
                    n.detections,
                    n.skipped_detections,
                    if n.budget_exhausted { " (budget)" } else { "" },
                    n.forcings,
                    n.conflicts
                );
                if n.equiv_short_rows > 0 {
                    println!(
                        "Equivalences: short rows={} rebuilds={} classes={} rows={} contradictions={} forcings={} conflicts={}",
                        n.equiv_short_rows,
                        n.equiv_rebuilds,
                        n.equiv_classes,
                        n.equiv_rows,
                        n.equiv_contradictions,
                        n.equiv_forcings,
                        n.equiv_conflicts
                    );
                }
                if n.fixpoint_detections > 0 {
                    println!(
                        "Fixpoint nesting: detections={} (productive {}, capped {}, skipped {}, stalled {}) rows={} (reductions {}, removed {}, unused {}, kept {}) forcings={} conflicts={} ticks={}",
                        n.fixpoint_detections,
                        n.fixpoint_productive,
                        n.fixpoint_capped,
                        n.fixpoint_skipped,
                        n.fixpoint_stalled,
                        n.fixpoint_rows,
                        n.fixpoint_reductions,
                        n.fixpoint_removed,
                        n.fixpoint_unused,
                        n.fixpoint_kept,
                        n.fixpoint_forcings,
                        n.fixpoint_conflicts,
                        n.fixpoint_ticks
                    );
                }
                if n.near_one + n.near_two + n.near_pairs > 0 {
                    println!(
                        "Near nesting: one={} two={} chained={}{}",
                        n.near_one,
                        n.near_two,
                        n.near_pairs,
                        if n.near_budget_exhausted {
                            " (budget)"
                        } else {
                            ""
                        }
                    );
                }
                println!(
                    "VAC iterations: {} ({} successful, {} blocked, {} discarded)",
                    stats.conflict_analyses,
                    stats.ept_steps,
                    stats.blocked_epts,
                    stats.discarded_directions
                );
                if stats.learned_rows > 0 {
                    println!("Learned rows: {}", stats.learned_rows);
                }
                let o = &stats.oracle;
                if o.calls > 0 || o.stall_ladders > 0 {
                    println!(
                        "Oracle: calls={} directions={} no_direction={} steps={} ticks={} ({:.1}% of the run) stall_ladders={} rungs={} lsq_passes={} identical_skips={} lsq_stops={} lsq_extensions={}",
                        o.calls,
                        o.directions,
                        o.no_direction,
                        o.steps,
                        o.ticks,
                        100.0 * o.ticks as f64 / solver.ticks_elapsed().max(1) as f64,
                        o.stall_ladders,
                        o.stall_rungs,
                        o.lsq_passes,
                        o.identical_skips,
                        o.lsq_stops,
                        o.lsq_extensions
                    );
                }
                if stats.literal_family_blocks > 0 {
                    println!("Literal chains blocked: {}", stats.literal_family_blocks);
                }
                if stats.learning_stalls > 0 {
                    println!("Learning stalls: {}", stats.learning_stalls);
                }
                if stats.columns_added > 0 {
                    println!("Columns added: {}", stats.columns_added);
                }
                if stats.cut_unresolved > 0 || stats.cut_literal_substitutions > 0 {
                    println!(
                        "Cut reasons: {} unresolved ({} under a virtual bound), {} slack terms replaced by literals",
                        stats.cut_unresolved,
                        stats.cut_unresolved_virtual,
                        stats.cut_literal_substitutions
                    );
                    if stats.cut_slack_expansions + stats.cut_slack_reductions > 0 {
                        println!(
                            "Cut reasons: {} slack terms replaced by their definitions, {} cancelled with the reasons of their bounds",
                            stats.cut_slack_expansions, stats.cut_slack_reductions
                        );
                    }
                }
                if stats.columns_added > 0 && stats.cut_literal_substitutions > 0 {
                    println!("Slack literals: {} ordering rows", stats.ordering_rows);
                }
                let s = &stats.slack_rows;
                if s.rows > 0 {
                    println!(
                        "Slack forms: rows={} violated={} conflicts={} forcings={} slack_bounds={} implied={}",
                        s.rows, s.violated, s.conflicts, s.forcings, s.bounds, s.implied
                    );
                }
                let r = &stats.retract;
                if r.eligible > 0 && (r.passes > 0 || r.fallbacks > 0) {
                    println!(
                        "Retract: eligible={} passes={} fallbacks={} (closure={} rebuild={} family={} le_all={} other={} cost={}) kept={} retracted={}",
                        r.eligible,
                        r.passes,
                        r.fallbacks,
                        r.fallback_closure,
                        r.fallback_rebuild,
                        r.fallback_family,
                        r.fallback_le_all,
                        r.fallback_other,
                        r.fallback_cost,
                        r.kept,
                        r.retracted
                    );
                }
                let w = &stats.clauses;
                if w.clauses > 0 {
                    println!(
                        "Watched clauses: clauses={} visits={} moves={} forcings={} conflicts={} base_visits={} le_clauses={} le_checks={} le_forcings={} le_conflicts={} released={} root_satisfied={} root_false_lits={} root_inert={} inert_revived={}",
                        w.clauses,
                        w.visits,
                        w.moves,
                        w.forcings,
                        w.conflicts,
                        w.base_visits,
                        w.le_clauses,
                        w.le_checks,
                        w.le_forcings,
                        w.le_conflicts,
                        w.released,
                        w.root_satisfied,
                        w.root_false_lits,
                        w.root_inert,
                        w.inert_revived
                    );
                }
                println!(
                    "Conflict diagnostics: resolutions={} rounded={} selected_directions={} direction_vars={} direction_rows={}",
                    stats.conflict_resolutions,
                    stats.conflict_rounded_resolutions,
                    stats.conflict_selected_directions,
                    stats.conflict_direction_vars,
                    stats.conflict_direction_rows,
                );
                {
                    let c = stats.candidates;
                    println!(
                        "Direction candidates: pre_wins={} (both_pre={} pre_only={}) resolvent_wins={} (both={} only={}) unresolved={} neither={}",
                        c.pre_resolution_wins(),
                        c.both_pre,
                        c.pre_only,
                        c.both_resolvent + c.resolvent_only,
                        c.both_resolvent,
                        c.resolvent_only,
                        c.unresolved,
                        c.neither,
                    );
                }
                println!("Time: {:.3}s", stats.elapsed.as_secs_f64());
                {
                    let pct = |n: usize, d: usize| {
                        if d == 0 {
                            0.0
                        } else {
                            100.0 * n as f64 / d as f64
                        }
                    };
                    let step_pct = if stats.ept_steps == 0 {
                        0.0
                    } else {
                        100.0 * stats.nondyadic_steps as f64 / stats.ept_steps as f64
                    };
                    println!(
                        "Dyadic study: non-dyadic steps {}/{} ({:.2}%), rc {}/{} ({:.2}%), slacks {}/{} ({:.2}%), bound dyadic: {}, bound roundings: {}",
                        stats.nondyadic_steps,
                        stats.ept_steps,
                        step_pct,
                        stats.nondyadic_rc,
                        stats.total_rc,
                        pct(stats.nondyadic_rc, stats.total_rc),
                        stats.nondyadic_slacks,
                        stats.total_slacks,
                        pct(stats.nondyadic_slacks, stats.total_slacks),
                        stats.bound_is_dyadic,
                        stats.bound_roundings,
                    );
                }
                if matches!(result, SolveResult::VACConsistent) {
                    if stats.blocked_vars_at_stop == 0 && stats.blocked_constraints_at_stop == 0 {
                        println!("Blocked at stop: none");
                    } else {
                        println!(
                            "Blocked at stop: vars={} constraints={}",
                            stats.blocked_vars_at_stop, stats.blocked_constraints_at_stop
                        );
                    }
                }

                if print_solution {
                    println!();
                    println!("Dual solution:");
                    for i in 0..num_constraints {
                        let c_id = vac_lp::model::ConstraintId(i as u32);
                        println!("  constraint {}: {}", i, solver.dual_multiplier(c_id));
                    }

                    println!();
                    println!("Reduced costs:");
                    for j in 0..num_vars {
                        let v = vac_lp::model::VarId(j as u32);
                        println!(
                            "  x{}: rc[0]={} rc[1]={}",
                            j,
                            solver.reduced_cost(v, false),
                            solver.reduced_cost(v, true)
                        );
                    }

                    let fixed = solver.fixed_literals();
                    if !fixed.is_empty() {
                        println!();
                        println!("Fixed literals ({}):", fixed.len());
                        for &(v, val) in fixed {
                            println!("  x{} = {}", v.0, val as u8);
                        }
                    }
                }
            }
        }
        OutputFormat::Json => {
            let json = JsonOutputContext {
                solver: &solver,
                stop_str,
                bound,
                ticks,
                stats,
                num_constraints,
                num_vars,
                print_solution,
            };
            print_json(&json);
        }
    }
    #[cfg(feature = "highs")]
    vac_lp::highs::flush_call_log();
    #[cfg(feature = "mem-profile")]
    {
        solver.memprof_notes();
        vac_lp::memprof::report();
    }
}

struct JsonOutputContext<'a> {
    solver: &'a Solver,
    stop_str: &'a str,
    bound: Rational,
    ticks: u64,
    stats: SolveStats,
    num_constraints: usize,
    num_vars: usize,
    print_solution: bool,
}

fn print_json(ctx: &JsonOutputContext<'_>) {
    let mut fields = vec![
        // The backend belongs with the numbers it produced: a bound, a tick
        // count and a stop reason mean different things under the two, and a
        // stored JSON record without it cannot be compared to another.
        format!("\"backend\":\"{}\"", vac_lp::scalar::BACKEND_NAME),
        format!(
            "\"lower_bound\":{{\"num\":{},\"den\":{}}}",
            ctx.bound.numer(),
            ctx.bound.denom()
        ),
        format!(
            "\"lower_bound_decimal\":\"{}\"",
            format_rational_decimal(&ctx.bound)
        ),
        format!("\"ticks\":{}", ctx.ticks),
        format!("\"stop_reason\":\"{}\"", ctx.stop_str),
        format!("\"theta_levels\":{}", ctx.stats.theta_levels),
        format!("\"tolerance_stops\":{}", ctx.stats.tolerance_stops),
        format!("\"queue_varied_passes\":{}", ctx.stats.queue_varied_passes),
        format!(
            "\"flat\":{{{}}}",
            vac_lp::flat_probe::NAMES
                .iter()
                .zip(vac_lp::flat_probe::take())
                .map(|(n, c)| format!("\"{n}\":{c}"))
                .collect::<Vec<_>>()
                .join(",")
        ),
        format!(
            "\"queue_default_passes\":{}",
            ctx.stats.queue_default_passes
        ),
        format!(
            "\"queue_stall_switches\":{}",
            ctx.stats.queue_stall_switches
        ),
        format!("\"perturbations\":{}", ctx.stats.perturbations),
        format!("\"perturb_rows\":{}", ctx.stats.perturb_rows),
        format!("\"perturb_new_best\":{}", ctx.stats.perturb_new_best),
        format!("\"perturb_restored\":{}", ctx.stats.perturb_restored),
        format!("\"perturb_averages\":{}", ctx.stats.perturb_averages),
        format!("\"level_perturbations\":{}", ctx.stats.level_perturbations),
        format!("\"restarts\":{}", ctx.stats.restarts),
        format!("\"earned_runs\":{}", ctx.stats.earned_runs),
        format!("\"abandoned_restarts\":{}", ctx.stats.abandoned_restarts),
        format!("\"restart_capped\":{}", ctx.stats.restart_capped),
        format!("\"last_run_end\":\"{}\"", ctx.stats.last_run_end.as_str()),
        format!(
            "\"nested\":{{\"pairs\":{},\"rows\":{},\"heads\":{},\"detections\":{},\"skipped_detections\":{},\"budget_exhausted\":{},\"near_one\":{},\"near_two\":{},\"near_pairs\":{},\"near_budget_exhausted\":{},\"forcings\":{},\"conflicts\":{},\"fixpoint_detections\":{},\"fixpoint_productive\":{},\"fixpoint_capped\":{},\"fixpoint_skipped\":{},\"fixpoint_stalled\":{},\"fixpoint_rows\":{},\"fixpoint_reductions\":{},\"fixpoint_removed\":{},\"fixpoint_unused\":{},\"fixpoint_kept\":{},\"fixpoint_equiv_rows\":{},\"fixpoint_equiv_failed\":{},\"fixpoint_forcings\":{},\"fixpoint_conflicts\":{},\"fixpoint_ticks\":{},\"root_ticks\":{},\"equiv_short_rows\":{},\"equiv_rebuilds\":{},\"equiv_classes\":{},\"equiv_rows\":{},\"equiv_contradictions\":{},\"equiv_forcings\":{},\"equiv_conflicts\":{}}}",
            ctx.stats.nested.pairs,
            ctx.stats.nested.combinations,
            ctx.stats.nested.heads,
            ctx.stats.nested.detections,
            ctx.stats.nested.skipped_detections,
            ctx.stats.nested.budget_exhausted,
            ctx.stats.nested.near_one,
            ctx.stats.nested.near_two,
            ctx.stats.nested.near_pairs,
            ctx.stats.nested.near_budget_exhausted,
            ctx.stats.nested.forcings,
            ctx.stats.nested.conflicts,
            ctx.stats.nested.fixpoint_detections,
            ctx.stats.nested.fixpoint_productive,
            ctx.stats.nested.fixpoint_capped,
            ctx.stats.nested.fixpoint_skipped,
            ctx.stats.nested.fixpoint_stalled,
            ctx.stats.nested.fixpoint_rows,
            ctx.stats.nested.fixpoint_reductions,
            ctx.stats.nested.fixpoint_removed,
            ctx.stats.nested.fixpoint_unused,
            ctx.stats.nested.fixpoint_kept,
            ctx.stats.nested.fixpoint_equiv_rows,
            ctx.stats.nested.fixpoint_equiv_failed,
            ctx.stats.nested.fixpoint_forcings,
            ctx.stats.nested.fixpoint_conflicts,
            ctx.stats.nested.fixpoint_ticks,
            ctx.stats.nested.root_ticks,
            ctx.stats.nested.equiv_short_rows,
            ctx.stats.nested.equiv_rebuilds,
            ctx.stats.nested.equiv_classes,
            ctx.stats.nested.equiv_rows,
            ctx.stats.nested.equiv_contradictions,
            ctx.stats.nested.equiv_forcings,
            ctx.stats.nested.equiv_conflicts
        ),
        format!("\"vac_iterations\":{}", ctx.stats.conflict_analyses),
        format!("\"learned_rows\":{}", ctx.stats.learned_rows),
        format!("\"columns_added\":{}", ctx.stats.columns_added),
        format!("\"learned_kinds\":{:?}", ctx.stats.learned_kinds),
        format!("\"learned_shapes\":{:?}", ctx.stats.learned_shapes),
        format!(
            "\"learned_shape_literals\":{:?}",
            ctx.stats.learned_shape_literals
        ),
        format!(
            "\"slack_rows\":[{},{},{},{},{},{}]",
            ctx.stats.slack_rows.rows,
            ctx.stats.slack_rows.violated,
            ctx.stats.slack_rows.conflicts,
            ctx.stats.slack_rows.forcings,
            ctx.stats.slack_rows.bounds,
            ctx.stats.slack_rows.implied
        ),
        {
            let r = &ctx.stats.retract;
            format!(
                "\"retract\":[{},{},{},{},{},{},{},{},{},{},{}]",
                r.eligible,
                r.passes,
                r.fallbacks,
                r.fallback_closure,
                r.fallback_rebuild,
                r.fallback_family,
                r.fallback_le_all,
                r.fallback_other,
                r.kept,
                r.retracted,
                r.fallback_cost
            )
        },
        {
            let w = &ctx.stats.clauses;
            format!(
                "\"watched_clauses\":[{},{},{},{},{},{},{},{},{},{},{},{},{},{},{}]",
                w.clauses,
                w.visits,
                w.moves,
                w.forcings,
                w.conflicts,
                w.base_visits,
                w.le_clauses,
                w.le_checks,
                w.le_forcings,
                w.le_conflicts,
                w.released,
                w.root_satisfied,
                w.root_false_lits,
                w.root_inert,
                w.inert_revived
            )
        },
        {
            let o = &ctx.stats.oracle;
            format!(
                "\"oracle\":{{\"calls\":{},\"feasible\":{},\"infeasible\":{},\"unknown\":{},\"no_direction\":{},\"directions\":{},\"steps\":{},\"discarded\":{},\"abandoned\":{},\"simplex_iterations\":{},\"lp_entries\":{},\"simplex_work\":{},\"refined\":{},\"refine_fallback\":{},\"ticks\":{},\"budget_skips\":{},\"budget_stops\":{},\"ray_rows\":{:?},\"ray_lowers\":{},\"ray_equalities\":{},\"lsq_passes\":{},\"lsq_work\":{},\"lsq_retries\":{},\"identical_skips\":{},\"lsq_stops\":{},\"lsq_extensions\":{},\"stall_ladders\":{},\"stall_rungs\":{},\"stall_steps\":{}}}",
                o.calls,
                o.feasible,
                o.infeasible,
                o.unknown,
                o.no_direction,
                o.directions,
                o.steps,
                o.discarded,
                o.abandoned,
                o.simplex_iterations,
                o.lp_entries,
                o.simplex_work,
                o.refined,
                o.refine_fallback,
                o.ticks,
                o.budget_skips,
                o.budget_stops,
                o.ray_rows,
                o.ray_lowers,
                o.ray_equalities,
                o.lsq_passes,
                o.lsq_work,
                o.lsq_retries,
                o.identical_skips,
                o.lsq_stops,
                o.lsq_extensions,
                o.stall_ladders,
                o.stall_rungs,
                o.stall_steps
            )
        },
        format!(
            "\"conflicts_on_learned\":[{},{}]",
            ctx.stats.conflicts_on_new_row, ctx.stats.conflicts_on_old_row
        ),
        format!(
            "\"learned_reasons\":[{},{}]",
            ctx.stats.learned_reasons_lp, ctx.stats.learned_reasons_cuts
        ),
        format!(
            "\"cut_minimized_literals\":{}",
            ctx.stats.cut_minimized_literals
        ),
        format!("\"cut_lost_conflicts\":{}", ctx.stats.cut_lost_conflicts),
        format!("\"cut_unresolved\":{}", ctx.stats.cut_unresolved),
        format!("\"learning_stalls\":{}", ctx.stats.learning_stalls),
        format!(
            "\"literal_family_blocks\":{}",
            ctx.stats.literal_family_blocks
        ),
        format!(
            "\"cut_unresolved_virtual\":{}",
            ctx.stats.cut_unresolved_virtual
        ),
        format!(
            "\"cut_unresolved_causes\":{:?}",
            ctx.stats.cut_unresolved_causes
        ),
        format!(
            "\"cut_literal_substitutions\":{},\"cut_slack_expansions\":{},\"cut_slack_reductions\":{}",
            ctx.stats.cut_literal_substitutions,
            ctx.stats.cut_slack_expansions,
            ctx.stats.cut_slack_reductions
        ),
        format!("\"ordering_rows\":{}", ctx.stats.ordering_rows),
        format!(
            "\"cut_explained_prepared\":{}",
            ctx.stats.cut_explained_prepared
        ),
        format!(
            "\"cut_explained_unchanged\":{}",
            ctx.stats.cut_explained_unchanged
        ),
        format!(
            "\"cut_implicit_resolved\":{}",
            ctx.stats.cut_implicit_resolved
        ),
        format!(
            "\"table_observed_tuples\":{}",
            ctx.stats.table_observed_tuples
        ),
        format!(
            "\"table_observed_fixed\":{}",
            ctx.stats.table_observed_fixed
        ),
        format!("\"table_observed_ones\":{}", ctx.stats.table_observed_ones),
        format!("\"vac_successful_iterations\":{}", ctx.stats.ept_steps),
        format!("\"time_secs\":{:.6}", ctx.stats.elapsed.as_secs_f64()),
        format!("\"blocked_epts\":{}", ctx.stats.blocked_epts),
        format!(
            "\"discarded_directions\":{}",
            ctx.stats.discarded_directions
        ),
        format!(
            "\"conflict_resolutions\":{}",
            ctx.stats.conflict_resolutions
        ),
        format!(
            "\"conflict_rounded_resolutions\":{}",
            ctx.stats.conflict_rounded_resolutions
        ),
        format!(
            "\"conflict_selected_directions\":{}",
            ctx.stats.conflict_selected_directions
        ),
        format!(
            "\"conflict_direction_vars\":{}",
            ctx.stats.conflict_direction_vars
        ),
        format!(
            "\"conflict_direction_rows\":{}",
            ctx.stats.conflict_direction_rows
        ),
        format!(
            "\"candidates\":{{\"both_pre\":{},\"both_resolvent\":{},\"pre_only\":{},\"resolvent_only\":{},\"unresolved\":{},\"neither\":{}}}",
            ctx.stats.candidates.both_pre,
            ctx.stats.candidates.both_resolvent,
            ctx.stats.candidates.pre_only,
            ctx.stats.candidates.resolvent_only,
            ctx.stats.candidates.unresolved,
            ctx.stats.candidates.neither,
        ),
        format!("\"foic_passes\":{}", ctx.stats.foic_passes),
        format!("\"root_closure_rounds\":{}", ctx.stats.root_closure_rounds),
        format!("\"replay_attempts\":{}", ctx.stats.replay_attempts),
        format!("\"replay_calls\":{}", ctx.stats.replay_calls),
        format!(
            "\"replay_productive_calls\":{}",
            ctx.stats.replay_productive_calls
        ),
        format!(
            "\"replay_unproductive_calls\":{}",
            ctx.stats.replay_unproductive_calls
        ),
        format!(
            "\"replay_longest_unproductive_streak\":{}",
            ctx.stats.replay_longest_unproductive_streak
        ),
        format!(
            "\"replay_reproduced_batches\":{}",
            ctx.stats.replay_reproduced_batches
        ),
        format!(
            "\"replay_reproduced_literals\":{}",
            ctx.stats.replay_reproduced_literals
        ),
        format!(
            "\"replay_extra_literals\":{}",
            ctx.stats.replay_extra_literals
        ),
        format!("\"replay_failures\":{}", ctx.stats.replay_failures),
        format!("\"replay_conflicts\":{}", ctx.stats.replay_conflicts),
        format!(
            "\"ordinary_propagator_calls\":{}",
            ctx.stats.ordinary_propagator_calls
        ),
        format!(
            "\"blocked_vars_at_stop\":{}",
            ctx.stats.blocked_vars_at_stop
        ),
        format!(
            "\"blocked_constraints_at_stop\":{}",
            ctx.stats.blocked_constraints_at_stop
        ),
    ];
    if ctx.print_solution {
        let dual: Vec<String> = (0..ctx.num_constraints)
            .map(|i| {
                let c_id = vac_lp::model::ConstraintId(i as u32);
                let m = ctx.solver.dual_multiplier(c_id);
                format!("{{\"num\":{},\"den\":{}}}", m.numer(), m.denom())
            })
            .collect();
        let rc_list: Vec<String> = (0..ctx.num_vars)
            .map(|j| {
                let v = vac_lp::model::VarId(j as u32);
                let rc0 = ctx.solver.reduced_cost(v, false);
                let rc1 = ctx.solver.reduced_cost(v, true);
                format!(
                    "{{\"rc0\":{{\"num\":{},\"den\":{}}},\"rc1\":{{\"num\":{},\"den\":{}}}}}",
                    rc0.numer(),
                    rc0.denom(),
                    rc1.numer(),
                    rc1.denom()
                )
            })
            .collect();
        let fixed_list: Vec<String> = ctx
            .solver
            .fixed_literals()
            .iter()
            .map(|&(v, val)| format!("{{\"var\":{},\"val\":{}}}", v.0, val as u8))
            .collect();
        fields.push(format!("\"dual\":[{}]", dual.join(",")));
        fields.push(format!("\"reduced_costs\":[{}]", rc_list.join(",")));
        fields.push(format!("\"fixed_literals\":[{}]", fixed_list.join(",")));
    }
    println!("{{{}}}", fields.join(","));
}

#[derive(Clone, Copy)]
enum OutputFormat {
    Text,
    Json,
}

/// `t` to the nearest thousandth, as a rational (option thresholds).
fn millis(t: f64) -> Rational {
    Rational::new((t * 1000.0).round() as i64, 1000)
}
