use std::fmt;
use std::path::Path;
use std::process::Command;

use num_bigint::BigInt;
use num_rational::BigRational;
use num_traits::Zero;
use vac_lp::model::{ConstraintId, VarId};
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
/// Decomposition chain rows are internal to `Solver`. Their free equality
/// multipliers are reconstructed from the excess-variable residual prices:
/// each excess variable occurs only as `-e_k` in its chain, so `y_k = r_e_k`.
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
            for (&excess, order) in decomposition
                .excess_vars
                .iter()
                .zip(decomposition.order_vars.windows(2))
            {
                let multiplier = signed_reduced_cost(solver, excess);
                rows.push(DualRow {
                    terms: vec![(order[0], 1), (excess, -1), (order[1], -1)],
                    rhs: 0,
                    multiplier,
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

    for (index, residual) in residuals.iter().enumerate() {
        let exported = signed_reduced_cost(solver, index as u32);
        if residual != &exported {
            return Err(DualValidationError::new(format!(
                "column {index} residual mismatch: reconstructed {residual}, exported {exported}"
            )));
        }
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

fn signed_reduced_cost(solver: &Solver, var: u32) -> BigRational {
    let var = VarId(var);
    to_big(&solver.reduced_cost(var, true)) - to_big(&solver.reduced_cost(var, false))
}

fn to_big(value: &Rational) -> BigRational {
    BigRational::new(BigInt::from(*value.numer()), BigInt::from(*value.denom()))
}
