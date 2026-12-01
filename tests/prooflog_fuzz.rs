//! Randomized sweep over small 0/1 instances, looking for proof-log gaps.
//!
//! It is `#[ignore]`d (not run in CI); run it explicitly to hunt for proof-log
//! defects on the reduced-cost-fixing / BC-forcing path — a proof veripb rejects
//! (`veripb_fail`), a missing-provenance self-check, or a solve/emit panic.
//!
//! ```text
//! VACLP_FUZZ_COUNT=200000 VACLP_FUZZ_SEED=1 \
//!     cargo test --release --test prooflog_fuzz -- --ignored --nocapture
//! ```
//!
//! Classification per instance (mixed-sign objective + arbitrary `>=` / `=`
//! constraints, the proof-log's supported scope):
//!
//! * `ok` — a lower-bound proof was emitted; with `VACLP_FUZZ_VERIPB=1` it is
//!   veripb-checked, and a rejected proof is reclassified `veripb_fail`.
//! * `refuted` — the solver proved infeasibility; a refutation is emitted and
//!   veripb-checked like any other emitted proof. A bound-consistency conflict
//!   yields a `rup` contradiction; an elementary-projection (LP/Farkas) conflict
//!   yields a single Farkas `pol`.
//! * `infeasible` — an elementary-projection conflict whose Farkas ray was not
//!   captured, so `write_prooflog` declines (`ProofLogError::Infeasible`). With
//!   certificate collection on this should not occur; it is a provenance gap, not
//!   an inherent limitation.
//! * `other` — any other `write_prooflog` error, e.g. a `SelfCheckFailed`
//!   provenance invariant (a missing derived unit or ub axiom).
//! * `panic` / `timeout` — a solve-or-emit panic, or an instance that exceeds the
//!   per-instance wall-clock budget.
//!
//! Instances get a random upper bound about half the time (see `gen_instance`),
//! which drives the reduced-cost-fixing path and — with an aggressive
//! `set_fold_min(1)` in `build` — the permanent constraint fold behind the wall
//! (§2.2). In debug builds the per-pass `assert_consistent` shadow check then
//! stress-tests the folded slack across every random ub instance.
//!
//! Set `VACLP_FUZZ_FAIL=1` to panic on the first flagged instance (so it can be
//! wired into a bisect / CI gate).

use vac_lp::rational::r;
use vac_lp::solver::{ProofLogError, Solver};

/// Deterministic xorshift64* RNG — no external dependency, fully reproducible
/// from the seed so any flagged instance can be replayed.
struct Rng(u64);
impl Rng {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    /// Uniform in `[lo, hi]`.
    fn range(&mut self, lo: i64, hi: i64) -> i64 {
        let span = (hi - lo + 1) as u64;
        lo + (self.next_u64() % span) as i64
    }
    fn chance(&mut self, num: u64, den: u64) -> bool {
        self.next_u64() % den < num
    }
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Run `veripb` on an emitted proof; `Some(true)` = VERIFIED, `Some(false)` =
/// rejected, `None` = veripb unavailable or errored. Gated behind
/// `VACLP_FUZZ_VERIPB=1` in the sweep (spawning a checker per instance is slow).
fn veripb_ok(opb: &[u8], pbp: &[u8]) -> Option<bool> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let uniq = format!(
        "{}_{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let dir = std::env::temp_dir();
    let op = dir.join(format!("vaclp_fuzz_{uniq}.opb"));
    let pp = dir.join(format!("vaclp_fuzz_{uniq}.pbp"));
    std::fs::File::create(&op).ok()?.write_all(opb).ok()?;
    std::fs::File::create(&pp).ok()?.write_all(pbp).ok()?;
    let out = std::process::Command::new("veripb")
        .arg(&op)
        .arg(&pp)
        .output();
    let _ = std::fs::remove_file(&op);
    let _ = std::fs::remove_file(&pp);
    let out = out.ok()?;
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    // The conclusion is `s VERIFIED ...` for a derivation checked outright and
    // `s UNDER ASSERTIONS ...` for one resting on an unchecked axiom, so the
    // latter is accepted only for a proof that actually carries an `a` line.
    let used_axiom = String::from_utf8_lossy(pbp).contains("\na ");
    Some(
        out.status.success()
            && (combined.contains("s VERIFIED")
                || (used_axiom && combined.contains("s UNDER ASSERTIONS"))),
    )
}

/// A single constraint: `(terms, rhs, is_equality)` with `terms` a list of
/// `(var index, coeff)` pairs.
type Constraint = (Vec<(usize, i64)>, i64, bool);
/// One random instance: `(objective, constraints, upper_bound)` so a flagged case
/// can be printed and replayed verbatim. The optional upper bound drives the
/// reduced-cost-fixing path (and hence the permanent constraint fold behind the
/// wall); when set, emitted lower-bound proofs certify the rc-fixings.
type Instance = (Vec<i64>, Vec<Constraint>, Option<i64>);

fn gen_instance(rng: &mut Rng) -> Instance {
    let nv = rng.range(2, 5) as usize;
    let nc = rng.range(1, 4) as usize;
    // Mixed-sign objective: negative columns exercise the proof's complement
    // handling (the final `pol` prices `~x_k` for a negative `d·obj_k`).
    let obj: Vec<i64> = (0..nv).map(|_| rng.range(-2, 3)).collect();
    let mut constraints = Vec::new();
    for _ in 0..nc {
        let mut terms = Vec::new();
        for j in 0..nv {
            if rng.chance(3, 5) {
                let coeff = rng.range(-2, 2);
                if coeff != 0 {
                    terms.push((j, coeff));
                }
            }
        }
        if terms.is_empty() {
            let j = rng.range(0, nv as i64 - 1) as usize;
            terms.push((j, 1));
        }
        let rhs = rng.range(-1, 2);
        let is_eq = rng.chance(2, 5);
        constraints.push((terms, rhs, is_eq));
    }
    // Roughly half the instances get an upper bound, drawn around the objective
    // sum so it lands near enough to the optimum to trigger rc-fixing (and
    // sometimes prune). This exercises the folded rc-fixing path; a loose or
    // over-tight bound is fine (it just lands in a different classification).
    let ub = if rng.chance(1, 2) {
        let obj_sum: i64 = obj.iter().filter(|&&c| c > 0).sum();
        Some(rng.range(1, (obj_sum + 1).max(2)))
    } else {
        None
    };
    (obj, constraints, ub)
}

fn build(obj: &[i64], constraints: &[Constraint], ub: Option<i64>) -> Solver {
    let mut s = Solver::new();
    let vars: Vec<_> = obj
        .iter()
        .map(|&objective| {
            let var = s.add_variable(objective).unwrap();
            s.add_constraint(&[(var, 1)], 0, false).unwrap();
            s.add_constraint(&[(var, -1)], -1, false).unwrap();
            var
        })
        .collect();
    for (terms, rhs, is_eq) in constraints {
        let mapped: Vec<_> = terms.iter().map(|&(j, a)| (vars[j], a)).collect();
        s.add_constraint(&mapped, *rhs, *is_eq).unwrap();
    }
    if let Some(ub) = ub {
        s.set_upper_bound(r(ub));
    }
    // Fold maximally aggressively (refold on every closure growth) so these small
    // instances actually exercise the permanent constraint fold behind the wall:
    // with the default floor (64) a 2–5 variable closure would never fold. In
    // debug builds the per-pass `assert_consistent` shadow check then stress-tests
    // the folded slack across every random ub instance. The bound is unaffected.
    s.set_fold_min(1);
    s.set_collect_certificate(true);
    s
}

fn render(obj: &[i64], constraints: &[Constraint], ub: Option<i64>) -> String {
    let mut out = String::new();
    out.push_str(&format!("    let obj = {obj:?};\n"));
    out.push_str(&format!("    let ub = {ub:?};\n"));
    for (terms, rhs, is_eq) in constraints {
        out.push_str(&format!(
            "    // {terms:?} {} {rhs}\n",
            if *is_eq { "=" } else { ">=" }
        ));
    }
    out
}

/// Directory failing instances are copied to. Override with `VACLP_FUZZ_DUMP_DIR`;
/// defaults to a per-seed dir under the system temp dir. `None` if it can't be
/// created (dumping is then skipped, the sweep still runs).
fn dump_dir(seed: u64) -> Option<std::path::PathBuf> {
    let dir = std::env::var("VACLP_FUZZ_DUMP_DIR").map_or_else(
        |_| std::env::temp_dir().join(format!("vaclp_fuzz_fails_seed{seed}")),
        std::path::PathBuf::from,
    );
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// Write one failing instance as a ready-to-replay repro (the `build`/`render`
/// form plus a tag and any error/proof detail) to `dir/<tag>_<idx>.txt`.
fn dump_failure(
    dir: &std::path::Path,
    tag: &str,
    idx: u64,
    obj: &[i64],
    constraints: &[Constraint],
    ub: Option<i64>,
    detail: &str,
) {
    let path = dir.join(format!("{tag}_{idx:06}.txt"));
    let body = format!(
        "// fuzz failure: {tag} (instance #{idx})\n// {detail}\n{}",
        render(obj, constraints, ub)
    );
    let _ = std::fs::write(path, body);
}

#[test]
#[ignore = "long-running randomized sweep; run explicitly to hunt proof-log gaps"]
fn prooflog_fuzz_sweep() {
    let seed = env_u64("VACLP_FUZZ_SEED", 1).max(1);
    let count = env_u64("VACLP_FUZZ_COUNT", 20_000);
    let fail_fast = env_u64("VACLP_FUZZ_FAIL", 0) != 0;
    // Optional: verify each emitted proof with `veripb` (slow — one checker
    // process per instance). A rejected proof is reclassified `veripb_fail`.
    let verify = env_u64("VACLP_FUZZ_VERIPB", 0) != 0;
    // Per-instance wall-clock budget. A few instances (e.g. the denominator
    // explosion on the rc-fixing path) can spin effectively forever; without a
    // cap one bad draw wedges the whole sweep. Override with `VACLP_FUZZ_TIMEOUT_MS`.
    let timeout = std::time::Duration::from_millis(env_u64("VACLP_FUZZ_TIMEOUT_MS", 2_000));
    let mut rng = Rng(seed);
    let dir = dump_dir(seed);

    let (mut ok, mut refuted, mut infeasible, mut other, mut panics, mut timeouts) =
        (0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
    let mut first_repro: Option<String> = None;

    // Catch emitter panics (e.g. the `pol` self-check) so a single bad instance
    // is recorded and the sweep continues rather than aborting. Silence the
    // default panic hook's per-panic backtrace spam — each failure is captured
    // and written out instead.
    std::panic::set_hook(Box::new(|_| {}));

    for idx in 0..count {
        let (obj, constraints, ub) = gen_instance(&mut rng);
        // Run the classify work in a worker thread and wait on it with a
        // timeout: solve()/write_prooflog() are not cancellable, so a wedged
        // instance can only be abandoned. On timeout we detach (leak) the still-
        // running thread, record `timeout`, and move on — these are rare, so the
        // leaked worker is an acceptable cost for keeping the sweep alive.
        let (tx, rx) = std::sync::mpsc::channel();
        let (obj_t, cons_t) = (obj.clone(), constraints.clone());
        std::thread::spawn(move || {
            // Classify inside `catch_unwind`; return an owned `(tag, detail)` so
            // a panic surfaces as `Err` rather than tearing down the worker.
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut s = build(&obj_t, &cons_t, ub);
                s.solve();
                let mut opb = Vec::new();
                let mut pbp = Vec::new();
                let (tag, detail): (&str, String) = match s.write_prooflog(&mut opb, &mut pbp) {
                    Ok(summary) if summary.infeasible => ("refuted", String::new()),
                    Ok(_) => ("ok", String::new()),
                    Err(ProofLogError::Infeasible) => ("infeasible", String::new()),
                    Err(e) => ("other", format!("{e:?}")),
                };
                // Optional end-to-end check: any emitted proof (lower bound or
                // refutation) that veripb *rejects* is a real failure.
                if verify && matches!(tag, "ok" | "refuted") && veripb_ok(&opb, &pbp) == Some(false)
                {
                    return ("veripb_fail", format!("{tag}: veripb rejected"));
                }
                (tag, detail)
            }));
            let classified = match outcome {
                Ok((tag, detail)) => (tag.to_string(), detail),
                Err(_) => ("panic".to_string(), "emitter panicked".to_string()),
            };
            // Receiver may be gone (we timed out and moved on); ignore the error.
            let _ = tx.send(classified);
        });

        let (tag, detail) = match rx.recv_timeout(timeout) {
            Ok(classified) => classified,
            Err(_) => (
                "timeout".to_string(),
                format!("exceeded {} ms", timeout.as_millis()),
            ),
        };

        match tag.as_str() {
            "ok" => ok += 1,
            "refuted" => refuted += 1,
            "infeasible" => infeasible += 1,
            tag => {
                match tag {
                    "panic" => panics += 1,
                    "timeout" => timeouts += 1,
                    _ => other += 1,
                }
                if let Some(dir) = &dir {
                    dump_failure(dir, tag, idx, &obj, &constraints, ub, &detail);
                }
                let repro = format!("{tag}: {detail}\n{}", render(&obj, &constraints, ub));
                eprintln!("{repro}");
                if first_repro.is_none() {
                    first_repro = Some(repro);
                }
            }
        }
    }

    let _ = std::panic::take_hook();
    eprintln!(
        "fuzz seed={seed} count={count}: ok={ok} refuted={refuted} \
         infeasible={infeasible} other={other} \
         panics={panics} timeouts={timeouts}"
    );
    if let Some(dir) = &dir
        && first_repro.is_some()
    {
        eprintln!("failing instances written under {}", dir.display());
    }
    if fail_fast && let Some(repro) = first_repro {
        panic!("found a failing instance:\n{repro}");
    }
}

/// A literal's definition (A) `a·x − t·ℓ ≥ b`, as `(a, b, t)`.
type Definition = (Vec<(u32, i64)>, i64, i64);

/// The definitions (A) of the live literals on the slacks of rows over the
/// first `n` columns: a row `a·x − t·ℓ ≥ b` followed by its (B), `−a·x +
/// u·ℓ ≥ b'` over the same `ℓ`. A learned row with one literal in it is not
/// one. Rows identify slacks by their content, so a content that two live
/// rows have (a learned row may restate a model row) is left out: each has
/// a slack of its own.
fn literal_definitions(s: &Solver, n: usize) -> Vec<Definition> {
    // Each live learned row over the first `n` columns and one more, `ℓ`:
    // `(a, ℓ, its coefficient, b)`.
    let shape = |c| {
        let mut rest = Vec::new();
        let mut added = Vec::new();
        for i in 0..s.constraint_num_terms(c) {
            let (v, a) = s.constraint_term(c, i);
            if (v.0 as usize) < n {
                rest.push((v.0, a));
            } else {
                added.push((v.0, a));
            }
        }
        rest.sort();
        match added[..] {
            [(l, a)] => Some((rest, l, a, s.constraint_metadata(c).0)),
            _ => None,
        }
    };
    let live = s.live_learned_rows();
    // The model and learned rows over the first `n` columns only, by content.
    let mut contents = std::collections::HashMap::new();
    let model = (0..s.num_constraints()).map(|i| s.constraint_id(i));
    for c in model.chain(live.iter().copied()) {
        let terms: Vec<_> = (0..s.constraint_num_terms(c))
            .map(|i| s.constraint_term(c, i))
            .collect();
        if !terms.is_empty() && terms.iter().all(|&(v, _)| (v.0 as usize) < n) {
            let mut terms: Vec<_> = terms.into_iter().map(|(v, a)| (v.0, a)).collect();
            terms.sort();
            *contents
                .entry((terms, s.constraint_metadata(c).0))
                .or_insert(0) += 1;
        }
    }
    let mut found = Vec::new();
    for (k, &c) in live.iter().enumerate() {
        let Some((rest, l, a, b)) = shape(c) else {
            continue;
        };
        if contents.get(&(rest.clone(), b)).is_some_and(|&m| m > 1) {
            continue;
        }
        let Some(&next) = live.get(k + 1) else {
            continue;
        };
        if a >= 0 || next.0 != c.0 + 1 {
            continue;
        }
        let Some((other, m, u, _)) = shape(next) else {
            continue;
        };
        let negated: Vec<_> = rest.iter().map(|&(v, x)| (v, -x)).collect();
        if m == l && u > 0 && other == negated {
            found.push((rest, b, -a));
        }
    }
    found
}

/// The least objective over the 0/1 points of `rows`, or `None`.
fn enumerate_optimum(obj: &[i64], rows: &[Constraint]) -> Option<i64> {
    (0..1u32 << obj.len())
        .filter(|&m| {
            rows.iter().all(|(terms, rhs, eq)| {
                let lhs: i64 = terms
                    .iter()
                    .filter(|&&(j, _)| m >> j & 1 == 1)
                    .map(|&(_, a)| a)
                    .sum();
                if *eq { lhs == *rhs } else { lhs >= *rhs }
            })
        })
        .map(|m| {
            (0..obj.len())
                .filter(|&j| m >> j & 1 == 1)
                .map(|j| obj[j])
                .sum()
        })
        .min()
}

fn gen_row(rng: &mut Rng, nv: usize) -> Constraint {
    let mut terms = Vec::new();
    for j in 0..nv {
        if rng.chance(1, 2) {
            let a = rng.range(-5, 6);
            if a != 0 {
                terms.push((j, a));
            }
        }
    }
    if terms.len() < 2 {
        terms = vec![(0, 2), (nv - 1, 3)];
    }
    let positive: i64 = terms.iter().map(|&(_, a)| a.max(0)).sum();
    (terms, rng.range(-1, positive.max(1)), false)
}

/// A change between two solves: a row added, or model row `k` replaced.
#[derive(Debug, Clone)]
enum Edit {
    Add(Constraint),
    Modify(usize, Constraint),
}

/// What one instance of [`slack_literals_across_solves`] found.
#[derive(Default)]
struct Across {
    /// Whether its first solve defined a literal (else it stops there).
    defining: bool,
    solves: u64,
    /// Solves that began with literals from an earlier solve.
    kept: u64,
    /// Later solves that added columns.
    added_later: u64,
    /// Changes after which fewer literals were defined.
    retired: u64,
    /// Solves in which integer analysis stopped learning (`LEARN_STALL_ROWS`).
    stalled: u64,
    /// Reason terms replaced by their slack's definition.
    expansions: u64,
    /// Reason terms cancelled with the reason of their bound.
    reductions: u64,
    /// Proofs VeriPB checked, and proofs it could not be run on.
    checked: u64,
    unchecked: u64,
    failure: Option<String>,
}

/// Solve `rows` with `--slack-literals`, then once after each of `edits`.
fn run_across(
    obj: &[i64],
    mut rows: Vec<Constraint>,
    edits: &[Edit],
    verify: bool,
    ticks: u64,
) -> Across {
    use vac_lp::cuts::CutMode;
    let nv = obj.len();
    let mut out = Across::default();
    // The budget is shared by the solves; they need far less of it, so the
    // solve that spends it is one that does not end.
    let mut s = Solver::with_budget(ticks);
    let x: Vec<_> = obj.iter().map(|&c| s.add_variable(c).unwrap()).collect();
    let map = |t: &[(usize, i64)]| -> Vec<_> { t.iter().map(|&(j, a)| (x[j], a)).collect() };
    let mut ids: Vec<_> = rows
        .iter()
        .map(|(t, b, eq)| s.add_constraint(&map(t), *b, *eq).unwrap())
        .collect();
    s.set_cut_mode(CutMode::Always);
    s.set_slack_literals(true);
    // The ablation of pricing (OPEN_THREADS.md, "Slack terms in
    // cutting-planes analysis: fewer special cases", step 1).
    s.set_persistent_chain_blocks(std::env::var_os("VACLP_FUZZ_PERSISTENT_CHAIN_BLOCKS").is_some());
    s.set_collect_certificate(true);
    let mut after = 0;
    for round in 0..=edits.len() {
        if round > 0 {
            match &edits[round - 1] {
                Edit::Add(row) => {
                    ids.push(s.add_constraint(&map(&row.0), row.1, false).unwrap());
                    rows.push(row.clone());
                }
                Edit::Modify(k, row) => {
                    s.modify_constraint(ids[*k], &map(&row.0), row.1, false)
                        .unwrap();
                    rows[*k] = row.clone();
                }
            }
        }
        let before = literal_definitions(&s, nv).len();
        if before < after {
            out.retired += 1;
        }
        let result = s.solve();
        out.solves += 1;
        out.stalled += u64::from(s.stats().learning_stalls > 0);
        out.expansions += s.stats().cut_slack_expansions;
        out.reductions += s.stats().cut_slack_reductions;
        if result == vac_lp::solver::SolveResult::BudgetExhausted {
            out.failure = Some(format!("round {round}: budget of {ticks} ticks exhausted"));
            return out;
        }
        if round > 0 && before > 0 {
            out.kept += 1;
        }
        if round > 0 && s.stats().columns_added > 0 {
            out.added_later += 1;
        }
        let mut found = literal_definitions(&s, nv);
        let n = found.len();
        after = n;
        found.sort();
        found.dedup();
        if found.len() != n {
            out.failure = Some(format!("round {round}: two literals at one threshold"));
            return out;
        }
        if let Some(opt) = enumerate_optimum(obj, &rows)
            && s.lower_bound() > r(opt)
        {
            out.failure = Some(format!(
                "round {round}: bound {} above {opt}",
                s.lower_bound()
            ));
            return out;
        }
        // An instance whose first solve defines no literal is the CLI's case:
        // the proof fuzz covers it.
        if round == 0 {
            if n == 0 {
                return out;
            }
            out.defining = true;
        }
        if verify {
            let (mut opb, mut pbp) = (Vec::new(), Vec::new());
            if s.write_prooflog(&mut opb, &mut pbp).is_ok() {
                match veripb_ok(&opb, &pbp) {
                    Some(true) => out.checked += 1,
                    Some(false) => {
                        out.failure = Some(format!("round {round}: veripb rejected"));
                        return out;
                    }
                    None => out.unchecked += 1,
                }
            }
        }
    }
    out
}

/// `--slack-literals` over several solves of one model, with a row added or a
/// model row changed between them: the literals stay across solves, so a later
/// solve must not define a second literal at a threshold of a slack that has
/// one, each bound stays at most the enumerated optimum, and each proof
/// checks (`VACLP_FUZZ_VERIPB=1`). The CLI solves once and the API fuzzer
/// sets no cut mode, so this is the only sweep that reaches a literal from an
/// earlier solve. An instance whose first solve defines no literal stops
/// there. One whose solves spend `VACLP_FUZZ_TICKS` (10^8; they need
/// about 10^5) is a failure, and so is one that runs past
/// `VACLP_FUZZ_TIMEOUT_MS`, a loop that charges no ticks. A
/// failure prints the model and its changes. `VACLP_FUZZ_STEP_RULE=interior`
/// takes the steps by the interior rule.
///
/// ```text
/// VACLP_FUZZ_COUNT=100000 VACLP_FUZZ_VERIPB=1 \
///     cargo test --profile release-debug --test prooflog_fuzz \
///     slack_literals_across_solves -- --ignored --nocapture
/// ```
#[test]
#[ignore = "long-running randomized sweep; run explicitly"]
fn slack_literals_across_solves() {
    let seed = env_u64("VACLP_FUZZ_SEED", 1).max(1);
    let count = env_u64("VACLP_FUZZ_COUNT", 2_000);
    let verify = env_u64("VACLP_FUZZ_VERIPB", 0) != 0;
    let ticks = env_u64("VACLP_FUZZ_TICKS", 100_000_000);
    let timeout = std::time::Duration::from_millis(env_u64("VACLP_FUZZ_TIMEOUT_MS", 20_000));
    // The step rule is process-global; the solves run one at a time.
    if std::env::var("VACLP_FUZZ_STEP_RULE").as_deref() == Ok("interior") {
        vac_lp::ept::set_step_rule(vac_lp::ept::StepRule::Interior);
    }
    let mut rng = Rng(seed);
    let mut total = Across::default();
    let (mut defining, mut failures) = (0u64, 0u64);
    std::panic::set_hook(Box::new(|_| {}));
    for idx in 0..count {
        let nv = rng.range(6, 10) as usize;
        let obj: Vec<i64> = (0..nv).map(|_| rng.range(-2, 9)).collect();
        let rows: Vec<Constraint> = (0..rng.range(3, 6))
            .map(|_| gen_row(&mut rng, nv))
            .collect();
        let mut n = rows.len();
        let edits: Vec<Edit> = (0..rng.range(1, 4))
            .map(|_| {
                if rng.chance(1, 2) {
                    n += 1;
                    Edit::Add(gen_row(&mut rng, nv))
                } else {
                    let k = rng.range(0, n as i64 - 1) as usize;
                    Edit::Modify(k, gen_row(&mut rng, nv))
                }
            })
            .collect();
        let (tx, rx) = std::sync::mpsc::channel();
        let (o, r_, e) = (obj.clone(), rows.clone(), edits.clone());
        std::thread::spawn(move || {
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_across(&o, r_, &e, verify, ticks)
            }));
            let _ = tx.send(outcome.unwrap_or_else(|_| Across {
                failure: Some("panic".to_string()),
                ..Across::default()
            }));
        });
        // A wedged solve cannot be cancelled: its thread is left behind.
        let found = rx.recv_timeout(timeout).unwrap_or_else(|_| Across {
            failure: Some(format!("timeout after {} ms", timeout.as_millis())),
            ..Across::default()
        });
        defining += u64::from(found.defining);
        total.solves += found.solves;
        total.kept += found.kept;
        total.added_later += found.added_later;
        total.retired += found.retired;
        total.stalled += found.stalled;
        total.expansions += found.expansions;
        total.reductions += found.reductions;
        total.checked += found.checked;
        total.unchecked += found.unchecked;
        if let Some(what) = found.failure {
            failures += 1;
            eprintln!(
                "FAIL #{idx} (seed {seed}): {what}\n    obj {obj:?}\n    rows {rows:?}\n    \
                 edits {edits:?}"
            );
        }
    }
    let _ = std::panic::take_hook();
    eprintln!(
        "seed={seed} count={count}: {defining} defining literals, {} solves, {} with \
         literals from an earlier solve, {} adding columns after the first, {} edits \
         retiring literals, {} stopping learning, {} slack terms expanded, {} reduced, {} proofs checked, {} not checked, \
         {failures} failures",
        total.solves,
        total.kept,
        total.added_later,
        total.retired,
        total.stalled,
        total.expansions,
        total.reductions,
        total.checked,
        total.unchecked
    );
    assert_eq!(failures, 0);
}

/// One solve, a model row decomposed (`decompose_slack`), and a second solve,
/// with cuts, an upper bound at the optimum and a certificate: the first
/// solve's fixings may cite learned rows the decomposition drops. Each proof
/// checks (`VACLP_FUZZ_VERIPB=1`). Half the instances use `--slack-literals`.
///
/// ```text
/// VACLP_FUZZ_COUNT=20000 VACLP_FUZZ_VERIPB=1 \
///     cargo test --profile release-debug --test prooflog_fuzz \
///     decompose_between_solves -- --ignored --nocapture
/// ```
#[test]
#[ignore = "long-running randomized sweep; run explicitly"]
fn decompose_between_solves() {
    use vac_lp::cuts::CutMode;
    let seed = env_u64("VACLP_FUZZ_SEED", 1).max(1);
    let count = env_u64("VACLP_FUZZ_COUNT", 2_000);
    let verify = env_u64("VACLP_FUZZ_VERIPB", 0) != 0;
    let mut rng = Rng(seed);
    let (mut decomposed, mut checked, mut failures) = (0u64, 0u64, 0u64);
    for idx in 0..count {
        let nv = rng.range(6, 10) as usize;
        let obj: Vec<i64> = (0..nv).map(|_| rng.range(-2, 9)).collect();
        let rows: Vec<Constraint> = (0..rng.range(3, 6))
            .map(|_| gen_row(&mut rng, nv))
            .collect();
        let Some(opt) = enumerate_optimum(&obj, &rows) else {
            continue;
        };
        let k = rng.range(0, rows.len() as i64 - 1) as usize;
        let literals = rng.chance(1, 2);
        let mut s = Solver::with_budget(100_000_000);
        let x: Vec<_> = obj.iter().map(|&c| s.add_variable(c).unwrap()).collect();
        let ids: Vec<_> = rows
            .iter()
            .map(|(t, b, eq)| {
                let t: Vec<_> = t.iter().map(|&(j, a)| (x[j], a)).collect();
                s.add_constraint(&t, *b, *eq).unwrap()
            })
            .collect();
        s.set_cut_mode(CutMode::Always);
        s.set_slack_literals(literals);
        s.set_collect_certificate(true);
        s.set_upper_bound(r(opt));
        let (terms, rhs, _) = &rows[k];
        let max_slack = terms.iter().map(|&(_, a)| a.max(0)).sum::<i64>() - rhs;
        let mut fail = None;
        for round in 0..2 {
            if round == 1 {
                if max_slack <= 0 || s.decompose_slack(ids[k], max_slack as u32).is_err() {
                    break;
                }
                decomposed += 1;
            }
            // The upper bound is the optimum, so no point is below it and the
            // bound may pass it: only the proof is checked.
            s.solve();
            if verify {
                let (mut opb, mut pbp) = (Vec::new(), Vec::new());
                if s.write_prooflog(&mut opb, &mut pbp).is_ok() {
                    match veripb_ok(&opb, &pbp) {
                        Some(true) => checked += 1,
                        Some(false) => {
                            fail = Some(format!("round {round}: veripb rejected"));
                            break;
                        }
                        None => {}
                    }
                }
            }
        }
        if let Some(what) = fail {
            failures += 1;
            eprintln!(
                "FAIL #{idx} (seed {seed}): {what}\n    obj {obj:?}\n    rows {rows:?}\n    \
                 decompose {k}, literals {literals}"
            );
        }
    }
    eprintln!(
        "seed={seed} count={count}: {decomposed} decomposed, {checked} proofs checked, \
         {failures} failures"
    );
    assert_eq!(failures, 0);
}

/// A run that records its derivations for the proof follows the same
/// trajectory as one that does not: proof-only work is not charged
/// (docs/VERIPB.md). Under `--cut-minimize step`, each clause step's proof
/// record was charged the reason row's length, so a proof run stopped at a
/// different bound (2026-12-01, MaxSATQueriesinInterpretableClassifiers
/// heart_train_1_CNF_3_5 under `--learn-lsq --cut-minimize step`: 12.88 without
/// a proof, 20.82 with one).
#[test]
fn recording_derivations_charges_no_ticks() {
    use vac_lp::cuts::{ClauseMinimization, CutMode};
    let solve = |obj: &[i64], rows: &[Constraint], record: bool, literals: bool| {
        let mut s = Solver::with_budget(20_000_000);
        let x: Vec<_> = obj.iter().map(|&c| s.add_variable(c).unwrap()).collect();
        for (t, b, eq) in rows {
            let t: Vec<_> = t.iter().map(|&(j, a)| (x[j], a)).collect();
            s.add_constraint(&t, *b, *eq).unwrap();
        }
        s.set_cut_mode(CutMode::Always);
        s.set_cut_minimize(ClauseMinimization::Step);
        s.set_slack_literals(literals);
        s.set_collect_certificate(record);
        let result = s.solve();
        (
            result,
            s.lower_bound(),
            s.ticks_elapsed(),
            s.stats().learned_rows,
        )
    };
    let mut rng = Rng(20261201);
    let mut learned = 0;
    for idx in 0..400 {
        let nv = rng.range(6, 12) as usize;
        let obj: Vec<i64> = (0..nv).map(|_| rng.range(-2, 9)).collect();
        let rows: Vec<Constraint> = (0..rng.range(4, 10))
            .map(|_| gen_row(&mut rng, nv))
            .collect();
        let literals = idx % 2 == 1;
        let plain = solve(&obj, &rows, false, literals);
        let recorded = solve(&obj, &rows, true, literals);
        assert_eq!(plain, recorded, "instance {idx}: recording changed the run");
        learned += plain.3;
    }
    assert!(
        learned > 0,
        "the instances must learn rows to test anything"
    );
}
