use std::fmt;
use std::path::Path;
use std::process::Command;

use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::Zero;
use vac_lp::model::ConstraintId;
use vac_lp::rational::Rational;
use vac_lp::solver::Solver;
use vac_lp::vac::ProofSummary;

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
    Unavailable {
        error: String,
    },
}

/// Whether the proof checker can be invoked at all. Tests and campaigns that
/// require certified solves are skipped when it is absent.
pub fn proof_checker_available(veripb: &Path) -> bool {
    Command::new(veripb)
        .arg("--help")
        .output()
        .is_ok_and(|output| output.status.success())
}

/// Whether a checker run reports the proof as established.
///
/// The checker concludes with `s VERIFIED ...` for a derivation it checked
/// outright and `s UNDER ASSERTIONS ...` for one that rests on an unchecked
/// axiom. The emitter reports whether it wrote such an axiom, and the two must
/// agree: an `UNDER ASSERTIONS` verdict on a derivation that declares no axiom
/// means the bound rests on an assumption the fuzzer never sanctioned, which is
/// a finding rather than a pass. `s VERIFIED` is accepted either way, since
/// checkers before the conclusion split report it in both cases.
fn proof_accepted(output: &str, used_unchecked_axiom: bool) -> bool {
    output.contains("s VERIFIED") || (used_unchecked_axiom && output.contains("s UNDER ASSERTIONS"))
}

pub fn verify_proof(veripb: &Path, opb: &[u8], pbp: &[u8], summary: &ProofSummary) -> ProofCheck {
    let directory = match tempfile::tempdir() {
        Ok(directory) => directory,
        Err(error) => {
            return ProofCheck::Unavailable {
                error: error.to_string(),
            };
        }
    };
    let opb_path = directory.path().join("instance.opb");
    let pbp_path = directory.path().join("proof.pbp");
    if let Err(error) = std::fs::write(&opb_path, opb).and_then(|()| std::fs::write(&pbp_path, pbp))
    {
        return ProofCheck::Unavailable {
            error: error.to_string(),
        };
    }
    let output = match Command::new(veripb).arg(&opb_path).arg(&pbp_path).output() {
        Ok(output) => output,
        Err(error) => {
            return ProofCheck::Unavailable {
                error: error.to_string(),
            };
        }
    };
    let combined = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if output.status.success() && proof_accepted(&combined, summary.used_unchecked_axiom) {
        ProofCheck::Verified {
            used_unchecked_axiom: summary.used_unchecked_axiom,
            lower_bound: summary.lower_bound.clone(),
            infeasible: summary.infeasible,
        }
    } else {
        ProofCheck::Rejected { output: combined }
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
