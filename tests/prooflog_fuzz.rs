//! Randomized sweep over small 0/1 instances, looking for proof-log gaps.
//!
//! It is `#[ignore]`d (not run in CI); run it explicitly to hunt for proof-log
//! certification gaps on the reduced-cost-fixing / BC-forcing path. The open one
//! it still turns up: an rc-fixing group whose stored dual is a dual of the LP
//! *reduced* by the already-fixed variables, so the emitter cannot reconstruct a
//! valid full-problem certificate for the fixing from it.
//!
//! ```text
//! VACLP_FUZZ_COUNT=200000 VACLP_FUZZ_SEED=1 \
//!     cargo test --release --test prooflog_fuzz -- --ignored --nocapture
//! ```
//!
//! Classification per instance (non-negative objective + arbitrary `>=` / `=`
//! constraints, the proof-log's supported scope):
//!
//! * `Ok` — the converged dual reconstructs δ_∅; a lower-bound proof is emitted.
//! * `refuted` — the solver proved infeasibility by bound consistency; a `rup`
//!   refutation is emitted and (with `VACLP_FUZZ_VERIPB=1`) veripb-checked like
//!   any other emitted proof.
//! * `infeasible` — the solver proved infeasibility by an elementary-projection
//!   (LP/Farkas) step, which RUP cannot replay, so `write_prooflog` declines
//!   (`ProofLogError::Infeasible`). Not a gap — the whole `BoundNotCertifiable`
//!   residue turned out to be these.
//!
//! Instances now get a random upper bound about half the time (see
//! `gen_instance`), which drives the reduced-cost-fixing path and — with an
//! aggressive `set_fold_min(1)` in `build` — the permanent constraint fold behind
//! the wall (§2.2). In debug builds the per-pass `assert_consistent` shadow check
//! then stress-tests the folded slack across every random ub instance. Note the
//! ub path can legitimately hit the known prooflog gaps (`BoundNotCertifiable`
//! from banked BC-forcing bounds, or a `SelfCheckFailed`/panic when an rc-fixing
//! group's reduced-LP dual cannot certify the fixing over the full problem) —
//! those are prooflog-emitter limitations independent of the fold (they
//! reproduce identically with folding disabled).
//! * `BoundNotCertifiable` — δ_∅ banked bound the converged dual cannot
//!   reconstruct. Each one is printed as a ready-to-paste repro.
//! * `Unsupported` / other — outside scope; skipped.
//!
//! Set `VACLP_FUZZ_FAIL=1` to panic on the first `BoundNotCertifiable` (so it
//! can be wired into a bisect / CI gate once the general case is handled).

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
    Some(out.status.success() && combined.contains("VERIFIED"))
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
    let obj: Vec<i64> = (0..nv).map(|_| rng.range(0, 3)).collect(); // non-negative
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
    let vars: Vec<_> = obj.iter().map(|&c| s.add_variable(c)).collect();
    for (terms, rhs, is_eq) in constraints {
        let mapped: Vec<_> = terms.iter().map(|&(j, a)| (vars[j], a)).collect();
        s.add_constraint(&mapped, *rhs, *is_eq);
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

    let (
        mut ok,
        mut refuted,
        mut infeasible,
        mut not_certifiable,
        mut unsupported,
        mut other,
        mut panics,
        mut timeouts,
    ) = (0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64, 0u64);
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
                    Err(ProofLogError::BoundNotCertifiable {
                        reported,
                        certifiable,
                    }) => (
                        "not_certifiable",
                        format!("reported={reported}, certifiable={certifiable}"),
                    ),
                    Err(ProofLogError::Unsupported(_)) => ("unsupported", String::new()),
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
            "unsupported" => unsupported += 1,
            tag => {
                match tag {
                    "not_certifiable" => not_certifiable += 1,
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
         infeasible={infeasible} not_certifiable={not_certifiable} \
         unsupported={unsupported} other={other} panics={panics} timeouts={timeouts}"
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
