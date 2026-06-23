//! Randomized sweep over small 0/1 instances, looking for proof-log gaps.
//!
//! This is the harness that turned up the single-variable BC-forcing bug fixed
//! by `materialize_forcing_multipliers`. It is `#[ignore]`d (not run in CI); run
//! it explicitly to hunt for the *multi-variable* forcing case the sweep does
//! not yet materialize:
//!
//! ```text
//! VACLP_FUZZ_COUNT=200000 VACLP_FUZZ_SEED=1 \
//!     cargo test --release --test prooflog_fuzz -- --ignored --nocapture
//! ```
//!
//! Classification per instance (non-negative objective + arbitrary `>=` / `=`
//! constraints, the proof-log's supported scope):
//!
//! * `Ok` — the converged dual reconstructs δ_∅; proof emitted.
//! * `BoundNotCertifiable` — δ_∅ banked bound the converged dual cannot
//!   reconstruct. After the single-variable fix this should only fire for
//!   *multi-variable* BC-forcing — the case we are hunting. Each one is printed
//!   as a ready-to-paste repro.
//! * `Unsupported` / other — outside scope; skipped.
//!
//! Set `VACLP_FUZZ_FAIL=1` to panic on the first `BoundNotCertifiable` (so it
//! can be wired into a bisect / CI gate once the general case is handled).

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

/// A single constraint: `(terms, rhs, is_equality)` with `terms` a list of
/// `(var index, coeff)` pairs.
type Constraint = (Vec<(usize, i64)>, i64, bool);
/// One random instance: `(objective, constraints)` so a flagged case can be
/// printed and replayed verbatim.
type Instance = (Vec<i64>, Vec<Constraint>);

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
    (obj, constraints)
}

fn build(obj: &[i64], constraints: &[Constraint]) -> Solver {
    let mut s = Solver::new();
    let vars: Vec<_> = obj.iter().map(|&c| s.add_variable(c)).collect();
    for (terms, rhs, is_eq) in constraints {
        let mapped: Vec<_> = terms.iter().map(|&(j, a)| (vars[j], a)).collect();
        s.add_constraint(&mapped, *rhs, *is_eq);
    }
    s.set_collect_certificate(true);
    s
}

fn render(obj: &[i64], constraints: &[Constraint]) -> String {
    let mut out = String::new();
    out.push_str(&format!("    let obj = {obj:?};\n"));
    for (terms, rhs, is_eq) in constraints {
        out.push_str(&format!(
            "    // {terms:?} {} {rhs}\n",
            if *is_eq { "=" } else { ">=" }
        ));
    }
    out
}

#[test]
#[ignore = "long-running randomized sweep; run explicitly to hunt proof-log gaps"]
fn prooflog_fuzz_sweep() {
    let seed = env_u64("VACLP_FUZZ_SEED", 1).max(1);
    let count = env_u64("VACLP_FUZZ_COUNT", 20_000);
    let fail_fast = env_u64("VACLP_FUZZ_FAIL", 0) != 0;
    let mut rng = Rng(seed);

    let (mut ok, mut not_certifiable, mut unsupported, mut other) = (0u64, 0u64, 0u64, 0u64);
    let mut first_repro: Option<String> = None;

    for _ in 0..count {
        let (obj, constraints) = gen_instance(&mut rng);
        let mut s = build(&obj, &constraints);
        s.solve();
        let mut opb = Vec::new();
        let mut pbp = Vec::new();
        match s.write_prooflog(&mut opb, &mut pbp) {
            Ok(_) => ok += 1,
            Err(ProofLogError::BoundNotCertifiable {
                reported,
                certifiable,
            }) => {
                not_certifiable += 1;
                let repro = format!(
                    "BoundNotCertifiable: reported={reported}, certifiable={certifiable}\n{}",
                    render(&obj, &constraints)
                );
                eprintln!("{repro}");
                if first_repro.is_none() {
                    first_repro = Some(repro);
                }
            }
            Err(ProofLogError::Unsupported(_)) => unsupported += 1,
            Err(_) => other += 1,
        }
    }

    eprintln!(
        "fuzz seed={seed} count={count}: ok={ok} not_certifiable={not_certifiable} \
         unsupported={unsupported} other={other}"
    );
    if fail_fast && let Some(repro) = first_repro {
        panic!("found a non-certifiable instance:\n{repro}");
    }
}
