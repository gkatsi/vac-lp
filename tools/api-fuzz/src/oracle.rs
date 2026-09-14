use std::fmt;

use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::Zero;
use vac_lp::model::ConstraintId;
use vac_lp::rational::Rational;
use vac_lp::solver::Solver;
#[cfg(feature = "checker")]
use vac_lp::vac::ProofSummary;
#[cfg(feature = "checker")]
use veripb::{Bound, CheckerConfig, FormulaFormat, IncrementalChecker};

use crate::ModelState;

struct DualRow {
    terms: Vec<(u32, i64)>,
    rhs: i64,
    multiplier: BigRational,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProofCheck {
    Verified {
        used_unchecked_axiom: bool,
        lower_bound: BigInt,
        infeasible: bool,
    },
    Rejected {
        output: String,
    },
}

#[cfg(feature = "checker")]
/// Whether the proof declares an unchecked axiom (VeriPB rule `a`).
///
/// The emitter reports the same thing in [`ProofSummary::used_unchecked_axiom`],
/// and the two must agree: a proof that rests on an axiom the emitter does not
/// declare is a bound the fuzzer never sanctioned. The checker settles this in
/// its own `s UNDER ASSERTIONS` verdict but does not expose the flag behind it,
/// so the reading is taken from the emitted proof, whose grammar is ours: the
/// emitter writes exactly one rule that begins with `a`.
fn declares_axiom(pbp: &[u8]) -> bool {
    pbp.split(|byte| *byte == b'\n')
        .any(|line| line.first() == Some(&b'a'))
}

#[cfg(feature = "checker")]
/// Check a proof of the bound a solve reported, in this process.
///
/// The checker runs as a library rather than as a child process: a generated
/// program's proof checks in tens of microseconds, where spawning `veripb`
/// costs milliseconds of exec() before it reads a byte. That is what lets every
/// solve be certified instead of only the last one of a program.
pub fn verify_proof(opb: &[u8], pbp: &[u8], summary: &ProofSummary) -> ProofCheck {
    if declares_axiom(pbp) != summary.used_unchecked_axiom {
        return ProofCheck::Rejected {
            output: format!(
                "emitter reported used_unchecked_axiom={} for a proof that {} one",
                summary.used_unchecked_axiom,
                if summary.used_unchecked_axiom {
                    "writes no"
                } else {
                    "writes"
                }
            ),
        };
    }
    let config = CheckerConfig::default();
    let mut checker = match IncrementalChecker::from_bytes(opb, FormulaFormat::OPB, &config) {
        Ok(checker) => checker,
        Err(error) => {
            return ProofCheck::Rejected {
                output: format!("the emitted OPB did not load: {error}"),
            };
        }
    };
    if let Err(error) = checker.feed(pbp) {
        return ProofCheck::Rejected {
            output: error.to_string(),
        };
    }
    if let Err(error) = checker.finalize() {
        return ProofCheck::Rejected {
            output: error.to_string(),
        };
    }
    let Some(conclusion) = checker.verified_conclusion() else {
        return ProofCheck::Rejected {
            output: "the proof ended without a checked conclusion".to_owned(),
        };
    };
    // The conclusion the emitter writes is `BOUNDS <lb> INF`, or `BOUNDS INF
    // INF` for an unconditional refutation. Requiring the checked bound to be
    // the bound the solver claimed is stronger than reading a verdict line:
    // a proof that checks for a *different* bound certifies nothing about the
    // solve that produced it.
    match &conclusion.lower_bound {
        Some(Bound::Bounded(checked)) => {
            let checked: BigInt = checked
                .to_string()
                .parse()
                .expect("a checked bound is an integer");
            if checked != summary.lower_bound {
                return ProofCheck::Rejected {
                    output: format!(
                        "the proof checks for lower bound {checked}, the solve claimed {}",
                        summary.lower_bound
                    ),
                };
            }
        }
        Some(Bound::Unbounded) if summary.infeasible => {}
        bound => {
            return ProofCheck::Rejected {
                output: format!(
                    "conclusion lower bound {bound:?} does not match a claim of {}",
                    summary.lower_bound
                ),
            };
        }
    }
    ProofCheck::Verified {
        used_unchecked_axiom: summary.used_unchecked_axiom,
        lower_bound: summary.lower_bound.clone(),
        infeasible: summary.infeasible,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DualValidationError(String);

impl DualValidationError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for DualValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for DualValidationError {}

/// Validate the complete pure-LP dual in unbounded exact arithmetic.
///
/// The certificate is the public row multipliers together with the column
/// prices reconstructed from them, checked against the reported bound. A
/// `[0, 1]` variable's column price `c_j - Σ_i y_i A_ij` is dual-feasible at
/// either sign — the box is two-sided — so it needs no sign check and
/// contributes `min(price, 0)` to the dual objective.
///
/// We deliberately do not compare that reconstructed price to the solver's
/// exported `reduced_cost`. The solver carries the `[0, 1]` bounds as explicit
/// internal rows and lets their multipliers absorb the price, so `reduced_cost`
/// reports the residual *after* those rows — ~0 for a box-pinned variable —
/// while the price itself lives on internal box rows the public interface does
/// not export. The two disagreeing is dual degeneracy, not a bug; the bound
/// check below is what certifies the claim.
///
/// Decomposition chain rows are internal to `Solver`, and their free equality
/// multipliers cannot be recovered from the exported reduced costs — an excess
/// variable pinned at a box bound carries its dual price on an internal box row,
/// so its reduced cost reads zero while the chain multiplier is nonzero. The
/// solver exports the true values through `decomposition_chain_multipliers`.
pub fn validate_pure_lp_dual(
    solver: &Solver,
    model: &ModelState,
    public_constraint_ids: &[ConstraintId],
) -> Result<BigRational, DualValidationError> {
    if solver.num_variables() != model.variables.len() {
        return Err(DualValidationError::new(
            "solver/model variable count mismatch",
        ));
    }

    let mut rows = Vec::new();
    if public_constraint_ids.len() != model.rows.len() {
        return Err(DualValidationError::new(
            "solver/model public constraint count mismatch",
        ));
    }
    for (index, row) in model.rows.iter().enumerate() {
        let multiplier = to_big(&solver.dual_multiplier(public_constraint_ids[index]));
        if !row.equality && multiplier < BigRational::zero() {
            return Err(DualValidationError::new(format!(
                "negative inequality multiplier for row {index}: {multiplier}"
            )));
        }
        rows.push(DualRow {
            terms: row.terms.clone(),
            rhs: row.rhs,
            multiplier,
        });

        if let Some(decomposition) = &row.decomposition {
            let chain_multipliers =
                solver.decomposition_chain_multipliers(public_constraint_ids[index]);
            if chain_multipliers.len() != decomposition.excess_vars.len() {
                return Err(DualValidationError::new(format!(
                    "row {index}: solver reports {} chain multipliers for {} excess variables",
                    chain_multipliers.len(),
                    decomposition.excess_vars.len()
                )));
            }
            for ((&excess, order), multiplier) in decomposition
                .excess_vars
                .iter()
                .zip(decomposition.order_vars.windows(2))
                .zip(&chain_multipliers)
            {
                rows.push(DualRow {
                    terms: vec![(order[0], 1), (excess, -1), (order[1], -1)],
                    rhs: 0,
                    multiplier: to_big(multiplier),
                });
            }
        }
    }

    let mut residuals: Vec<_> = model
        .variables
        .iter()
        .map(|variable| BigRational::from_integer(BigInt::from(variable.objective)))
        .collect();
    let mut bound = BigRational::zero();
    for row in &rows {
        bound += &row.multiplier * BigInt::from(row.rhs);
        for &(var, coefficient) in &row.terms {
            residuals[var as usize] -= &row.multiplier * BigInt::from(coefficient);
        }
    }

    for residual in &residuals {
        if residual < &BigRational::zero() {
            bound += residual;
        }
    }

    let reported = to_big(&solver.lower_bound());
    if bound != reported {
        return Err(DualValidationError::new(format!(
            "dual objective mismatch: reconstructed {bound}, reported {reported}"
        )));
    }
    Ok(bound)
}

fn to_big(value: &Rational) -> BigRational {
    BigRational::new(BigInt::from(*value.numer()), BigInt::from(*value.denom()))
}
