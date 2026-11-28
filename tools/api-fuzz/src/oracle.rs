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

/// What a solve's proof must conclude, worked out from what the solve reported
/// and from the model mirror's account of the cutoff — never from the emitter's
/// [`ProofSummary`](vac_lp::vac::ProofSummary), which describes the conclusion the emitter chose to write
/// and so cannot say whether that was the right one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpectedConclusion {
    /// The certified lower bound, or `None` for an unconditional refutation
    /// (`BOUNDS INF INF`).
    pub lower_bound: Option<BigInt>,
    /// Whether the cutoff in force is justified by a solution the proof logs.
    pub logged_solution: bool,
}

impl ExpectedConclusion {
    /// The conclusion a solve must reach when it reported `bound`, or
    /// infeasibility, under the mirror's cutoff.
    ///
    /// A refutation certifies the cutoff when there is one — `obj <= ub - 1` is
    /// what it contradicts — and infeasibility outright when there is not.
    /// Otherwise the proof certifies `ceil(bound)`, except past a cutoff a
    /// logged solution justifies: there the solver's bound is conditional on
    /// the cutoff, the logged solution refutes anything above `ub`, and `ub` is
    /// the strongest claim that holds.
    pub fn of(infeasible: bool, bound: &Rational, model: &ModelState) -> Self {
        let logged_solution = model.upper_bound.is_some() && model.incumbent.is_some();
        let lower_bound = if infeasible {
            model.upper_bound.map(BigInt::from)
        } else {
            let claimed = crate::execute::ceil_rational(bound);
            Some(match model.upper_bound.filter(|_| logged_solution) {
                Some(cutoff) if claimed > BigInt::from(cutoff) => BigInt::from(cutoff),
                _ => claimed,
            })
        };
        Self {
            lower_bound,
            logged_solution,
        }
    }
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
///
/// The checked conclusion is held to `expected`, the claim the solve made. A
/// proof that checks for some other bound certifies nothing about that solve,
/// and the emitter's own summary cannot stand in for the claim: it reports the
/// conclusion the emitter wrote, right or wrong.
pub fn verify_proof(
    opb: &[u8],
    pbp: &[u8],
    summary: &ProofSummary,
    expected: &ExpectedConclusion,
) -> ProofCheck {
    if summary.logged_solution != expected.logged_solution {
        return ProofCheck::Rejected {
            output: format!(
                "emitter reported logged_solution={} where the program {} a solution for its cutoff",
                summary.logged_solution,
                if expected.logged_solution {
                    "supplied"
                } else {
                    "supplied no"
                }
            ),
        };
    }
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
    // the bound the solve claimed is stronger than reading a verdict line: a
    // proof that checks for a *different* bound certifies nothing about the
    // solve that produced it.
    let checked = match &conclusion.lower_bound {
        Some(Bound::Bounded(checked)) => Some(
            checked
                .to_string()
                .parse::<BigInt>()
                .expect("a checked bound is an integer"),
        ),
        Some(Bound::Unbounded) => None,
        None => {
            return ProofCheck::Rejected {
                output: "the checked conclusion carries no lower bound".to_owned(),
            };
        }
    };
    let show = |bound: &Option<BigInt>| match bound {
        Some(bound) => bound.to_string(),
        None => "INF".to_owned(),
    };
    if checked != expected.lower_bound {
        return ProofCheck::Rejected {
            output: format!(
                "the proof checks for lower bound {}, the solve claimed {}",
                show(&checked),
                show(&expected.lower_bound)
            ),
        };
    }
    // The summary is what a caller reads instead of the proof, so it must say
    // what the proof says.
    let reported = if summary.infeasible && checked.is_none() {
        None
    } else {
        Some(BigInt::from(summary.lower_bound))
    };
    if reported != checked {
        return ProofCheck::Rejected {
            output: format!(
                "the emitter summarized lower bound {} for a proof that checks for {}",
                show(&reported),
                show(&checked)
            ),
        };
    }
    ProofCheck::Verified {
        used_unchecked_axiom: summary.used_unchecked_axiom,
        lower_bound: BigInt::from(summary.lower_bound),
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

    // The dual proves `bound`. The reported bound is that value, or lies below
    // it when the solver rounded an update of the bound down.
    let reported = to_big(&solver.lower_bound());
    if bound < reported || (bound > reported && solver.bound_is_exact()) {
        return Err(DualValidationError::new(format!(
            "dual objective mismatch: reconstructed {bound}, reported {reported}"
        )));
    }
    Ok(bound)
}

fn to_big(value: &Rational) -> BigRational {
    BigRational::new(BigInt::from(*value.numer()), BigInt::from(*value.denom()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use vac_lp::api_trace::TraceRecord;

    fn model(actions: &[TraceRecord]) -> ModelState {
        let mut model = ModelState::default();
        for action in actions {
            model.apply(action).expect("a valid program");
        }
        model
    }

    fn variable(objective: i64, result: u32, witness: bool) -> TraceRecord {
        TraceRecord::AddVariable {
            objective,
            result,
            alias: None,
            witness: Some(witness),
        }
    }

    /// The expectation comes from the reported bound and the mirror's cutoff.
    /// Only a cutoff a logged solution justifies caps it.
    #[test]
    fn the_expected_conclusion_is_capped_only_by_a_justified_cutoff() {
        let past_the_cutoff = Rational::new(11, 2);

        let justified = model(&[
            variable(4, 0, true),
            TraceRecord::SetUpperBound {
                value: "4".to_owned(),
                incumbent: Some(vec![0]),
            },
        ]);
        assert_eq!(
            ExpectedConclusion::of(false, &past_the_cutoff, &justified),
            ExpectedConclusion {
                lower_bound: Some(BigInt::from(4)),
                logged_solution: true,
            }
        );

        let bare = model(&[
            variable(4, 0, false),
            TraceRecord::SetUpperBound {
                value: "5".to_owned(),
                incumbent: None,
            },
        ]);
        assert_eq!(
            ExpectedConclusion::of(false, &past_the_cutoff, &bare),
            ExpectedConclusion {
                lower_bound: Some(BigInt::from(6)),
                logged_solution: false,
            }
        );
        assert_eq!(
            ExpectedConclusion::of(true, &past_the_cutoff, &bare).lower_bound,
            Some(BigInt::from(5)),
            "a refutation under a cutoff certifies the cutoff"
        );
        assert_eq!(
            ExpectedConclusion::of(true, &Rational::from(0), &model(&[])).lower_bound,
            None,
            "and with no cutoff, infeasibility outright"
        );
    }

    /// A proof VeriPB accepts still fails the oracle when it certifies something
    /// other than what the solve claimed, or rests on a different cutoff.
    #[test]
    #[cfg(feature = "checker")]
    fn a_verified_proof_of_another_claim_is_rejected() {
        use vac_lp::api_trace::{IdRef, TraceTerm};

        let actions = [
            TraceRecord::SetCollectCertificate { enabled: true },
            variable(3, 0, true),
            TraceRecord::AddConstraint {
                terms: vec![TraceTerm {
                    var: IdRef::Id(0),
                    coefficient: 1,
                }],
                rhs: 1,
                equality: false,
                result: None,
                alias: Some("c0".to_owned()),
            },
        ];
        let mut solver = Solver::new();
        solver.set_collect_certificate(true);
        let x = solver.add_variable(3).unwrap();
        solver.add_constraint(&[(x, 1)], 1, false).unwrap();
        solver.solve();
        let mut opb = Vec::new();
        let mut pbp = Vec::new();
        let summary = solver.write_prooflog(&mut opb, &mut pbp).unwrap();

        let expected = ExpectedConclusion::of(false, &solver.lower_bound(), &model(&actions));
        assert_eq!(expected.lower_bound, Some(BigInt::from(3)));
        assert!(matches!(
            verify_proof(&opb, &pbp, &summary, &expected),
            ProofCheck::Verified { .. }
        ));

        let weaker = ExpectedConclusion {
            lower_bound: Some(BigInt::from(2)),
            ..expected.clone()
        };
        let ProofCheck::Rejected { output } = verify_proof(&opb, &pbp, &summary, &weaker) else {
            panic!("a proof of 3 does not certify a claim of 2");
        };
        assert!(output.contains("the solve claimed 2"), "{output}");

        let justified = ExpectedConclusion {
            logged_solution: true,
            ..expected
        };
        assert!(matches!(
            verify_proof(&opb, &pbp, &summary, &justified),
            ProofCheck::Rejected { .. }
        ));
    }
}
