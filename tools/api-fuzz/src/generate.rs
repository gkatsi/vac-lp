use vac_lp::api_trace::{IdRef, TraceRecord, TraceTerm};

use crate::{ApiProgram, ModelState};

#[derive(Debug, Clone, Copy)]
pub struct GenerateConfig {
    pub max_actions: usize,
    pub max_variables: usize,
    pub max_terms: usize,
    pub max_decomposition: u32,
    pub budget: u64,
}

impl Default for GenerateConfig {
    fn default() -> Self {
        Self {
            max_actions: 32,
            max_variables: 8,
            max_terms: 4,
            max_decomposition: 6,
            budget: u64::MAX,
        }
    }
}

/// Below this many actions a program is not worth executing — the model is
/// still empty — so a spent decision source is asked for a few more rather than
/// ending generation. The choices it answers with are arbitrary, not invalid.
const MIN_ACTIONS: usize = 4;

/// Generate a deterministic, structurally valid, witness-backed action trace.
pub fn generate(seed: u64, config: GenerateConfig) -> ApiProgram {
    generate_with(&mut SplitMix64::new(seed), config)
}

/// Decode a byte slice into a program, for the coverage-guided frontend.
///
/// Every slice decodes, including an empty one: bytes that run out are answered
/// as zeroes and end generation. Rejecting an input would spend a mutation for
/// no coverage, which is the one thing a libFuzzer target must not do.
pub fn generate_from_bytes(bytes: &[u8], config: GenerateConfig) -> ApiProgram {
    generate_with(&mut ByteChoices::new(bytes), config)
}

/// Generate from an arbitrary decision source. Both frontends share this, so
/// they share the state model, the action weights, and the validity guarantee.
pub fn generate_with(choices: &mut dyn Choices, config: GenerateConfig) -> ApiProgram {
    let mut state = ModelState::default();
    // An unconstrained configured budget means "choose one", so that some
    // programs exhaust their budget and resume across later solves.
    let budget = if config.budget == u64::MAX {
        [u64::MAX, u64::MAX, u64::MAX, u64::MAX, 500, 5_000][choices.index(6)]
    } else {
        config.budget
    };
    let mut program = ApiProgram::empty(budget);
    let collect = TraceRecord::SetCollectCertificate { enabled: true };
    state.apply(&collect).expect("certificate action is valid");
    program.push(collect);

    let floor = MIN_ACTIONS.min(config.max_actions);
    while program.actions().len() < config.max_actions
        && (!choices.spent() || program.actions().len() < floor)
    {
        for action in choose_action(choices, &state, config) {
            state
                .apply(&action)
                .expect("generator emitted invalid action");
            program.push(action);
        }
    }
    if !matches!(program.actions().last(), Some(TraceRecord::Solve)) {
        program.push(TraceRecord::Solve);
    }
    program
}

/// The next action, or the few actions of one table (see [`table_actions`]).
fn choose_action(
    rng: &mut dyn Choices,
    state: &ModelState,
    config: GenerateConfig,
) -> Vec<TraceRecord> {
    if state.variables.len() < 2 {
        return vec![add_variable(rng, state)];
    }

    // Growing the model after a solve has reduced-cost-fixed is a supported
    // use, and generated objective coefficients are non-negative, which is what
    // keeps the retained fixings valid.
    let can_add_var = state.variables.len() < config.max_variables;
    let modifiable: Vec<_> = state
        .rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.decomposition.is_none())
        .map(|(index, _)| index)
        .collect();
    let decomposable: Vec<_> = state
        .rows
        .iter()
        .enumerate()
        .filter_map(|(index, row)| {
            let structurally_eligible =
                !row.equality && row.decomposition.is_none() && !row.is_ignored_box();
            let max_slack = (row
                .terms
                .iter()
                .map(|(_, coefficient)| (*coefficient).max(0))
                .sum::<i64>()
                - row.rhs)
                .max(0) as u32;
            (structurally_eligible
                && max_slack <= config.max_decomposition
                && state.variables.len() + (2 * max_slack.max(1) - 1) as usize
                    <= config.max_variables)
                .then_some((index, max_slack.max(1)))
        })
        .collect();

    let mut choices = Vec::new();
    if can_add_var {
        choices.extend([0; 8]);
    }
    choices.extend([1; 24]);
    if !modifiable.is_empty() {
        choices.extend([2; 18]);
    }
    if !decomposable.is_empty() {
        choices.extend([3; 8]);
    }
    let witness_objective = state.witness_objective().unwrap_or_default();
    let cutoff_lane = !state.pure_lp && state.witness_is_feasible();
    // Room left for a cutoff the witness still beats.
    let tightenable = state
        .upper_bound
        .is_none_or(|bound| bound > witness_objective + 1);
    if cutoff_lane && tightenable {
        choices.extend([4; 8]);
    }
    // The witness itself as the cutoff, which is the only cutoff it justifies.
    // Once installed it is terminal: nothing later moves the witness objective,
    // so there is no second solution to name.
    if cutoff_lane && state.incumbent.is_none() {
        choices.extend([10; 6]);
    }
    choices.extend([5; 28]);
    if !state.pure_lp && state.can_enter_pure_lp() {
        choices.extend([6; 3]);
    }
    choices.extend([7; 3]);
    choices.extend([8; 3]);
    choices.extend([9; 3]);
    choices.extend([12; 3]);
    choices.extend([13; 3]);
    choices.extend([14; 3]);
    // A table needs at least two new tuple indicators. The incumbent lane is
    // left out: the solver extends the incumbent over new columns with 0, and
    // a table's marginalization rows can need a 1 there.
    if state.incumbent.is_none() && state.variables.len() + 2 <= config.max_variables {
        choices.extend([11; 6]);
    }

    let choice = choices[rng.index(choices.len())];
    if choice == 11 {
        return table_actions(rng, state, config);
    }
    vec![match choice {
        0 => add_variable(rng, state),
        1 => add_constraint(rng, state, config),
        2 => {
            let id = modifiable[rng.index(modifiable.len())];
            let (terms, rhs, equality) = random_row(rng, state, config);
            TraceRecord::ModifyConstraint {
                constraint: IdRef::Alias(format!("c{id}")),
                terms,
                rhs,
                equality,
            }
        }
        3 => {
            let (id, n) = decomposable[rng.index(decomposable.len())];
            let first = state.variables.len() as u32;
            TraceRecord::DecomposeSlack {
                constraint: IdRef::Alias(format!("c{id}")),
                n,
                order_vars: (first..first + n).collect(),
                excess_vars: (first + n..first + 2 * n - 1).collect(),
                order_aliases: Vec::new(),
                excess_aliases: Vec::new(),
            }
        }
        4 => {
            // Tighten in monotone steps toward the witness objective so a
            // program can install several successively stronger cutoffs. None
            // of them is justified by a solution, so the proof declares each as
            // an assumption — the shape a binary search over the optimum has.
            let floor = witness_objective + 1;
            let value = match state.upper_bound {
                Some(bound) => floor.max(bound - 1 - rng.index((bound - floor) as usize) as i64),
                None => floor + rng.index(4) as i64,
            };
            TraceRecord::SetUpperBound {
                value: value.to_string(),
                incumbent: None,
            }
        }
        5 => TraceRecord::Solve,
        6 => TraceRecord::SetPureLp { enabled: true },
        7 => TraceRecord::SetFoldMin {
            value: [0, 1, 2, usize::MAX][rng.index(4)],
        },
        // Powers of two only: the tolerance is compared against exact scalars,
        // and a coarse one is the interesting case (it stops the loop early,
        // which must still leave a valid lower bound). Nothing below the
        // default, which would spend the campaign's budget chasing increments
        // the bound does not need.
        8 => TraceRecord::SetTolerance {
            value: format!("1/{}", 1u64 << [1, 4, 10, 20][rng.index(4)]),
        },
        // Arm the solver's own per-iteration exact-dual re-check for the solves
        // that follow, so the campaign exercises the certificate (including
        // derived fixing rows) after every EPT step and F∅IC pass, not only at
        // termination. The default is off, so `true` is the state-changing case.
        9 => TraceRecord::SetVerifyDualEachIteration { enabled: true },
        // Name the witness as the solution the cutoff comes from. The proof
        // then logs it and VeriPB derives `obj <= ub - 1` rather than taking it
        // on trust, which is the shape a client with an incumbent has.
        10 => TraceRecord::SetUpperBound {
            value: witness_objective.to_string(),
            incumbent: Some(witness_true_variables(state)),
        },
        // Off, or on with a minimum gain at the tolerance or coarser, a tick
        // budget from none (abandon a restart at its first non-gaining pass)
        // to generous, and a cap from the first run's ticks to none.
        12 => TraceRecord::SetRestart {
            enabled: rng.index(3) != 0,
            min_gain: [None, Some("1/16"), Some("1")][rng.index(3)].map(str::to_owned),
            budget_percent: [0, 30, 100][rng.index(3)],
            max_ratio: [None, Some(1), Some(5)][rng.index(3)],
        },
        // Powers of two keep theta exact in the dyadic backend; 10 is the one
        // that is not, where the schedule falls back to the reduced-cost jump.
        13 => TraceRecord::SetThetaDivisor {
            value: [2, 4, 8, 10][rng.index(4)],
        },
        // The step is off by default, so `true` is the state-changing case;
        // `false` switches it off again for the solves that follow.
        14 => TraceRecord::SetKnapsackPropagation {
            enabled: rng.index(4) != 0,
        },
        _ => unreachable!(),
    }]
}

/// The actions that add one cost function in the local polytope encoding and
/// declare its marginalization rows as a table: tuple indicators for a random
/// set of tuples over binary domains (arity 1 or 2), one marginalization row
/// per scope position and value, and sometimes a normalization row per
/// position. Value indicators are existing variables where the witness allows
/// it — exactly one of a position's two true, and not already in this
/// table — and new variables otherwise. The witness sets the tuple indicator
/// of the tuple its value indicators select, so every row stays satisfied.
fn table_actions(
    rng: &mut dyn Choices,
    state: &ModelState,
    config: GenerateConfig,
) -> Vec<TraceRecord> {
    let witness = state
        .witness
        .as_ref()
        .expect("generated programs plant one");
    let excluded = if state.pure_lp {
        state.excess_variables()
    } else {
        Default::default()
    };
    let room = config.max_variables - state.variables.len();
    let arity = if room >= 4 { 1 + rng.index(2) } else { 1 };
    let mut actions = Vec::new();
    let mut next_var = state.variables.len() as u32;
    let mut used: Vec<u32> = Vec::new();
    // Under a cutoff, a variable the witness sets must not raise its objective.
    let objective = |rng: &mut dyn Choices, set: bool| {
        if set && state.upper_bound.is_some() {
            0
        } else {
            objective_coefficient(rng)
        }
    };
    // value_vars[k][a], and the witness value of each position.
    let mut value_vars = Vec::new();
    let mut witness_tuple = Vec::new();
    for _ in 0..arity {
        let candidates: Vec<u32> = (0..state.variables.len() as u32)
            .filter(|var| !excluded.contains(var) && !used.contains(var))
            .collect();
        let reuse = candidates.len() >= 2 && rng.index(2) == 0;
        let pair = reuse
            .then(|| {
                let a = candidates[rng.index(candidates.len())];
                let b = candidates[rng.index(candidates.len())];
                (a != b && witness[a as usize] != witness[b as usize]).then_some([a, b])
            })
            .flatten();
        let (pair, value) = match pair {
            Some(pair) => (pair, usize::from(witness[pair[1] as usize])),
            // Two new value indicators, and room for the witness tuple.
            None if (next_var as usize - state.variables.len()) + 3 <= room => {
                let value = rng.index(2);
                for a in 0..2 {
                    let set = a == value;
                    actions.push(TraceRecord::AddVariable {
                        objective: objective(rng, set),
                        result: next_var + a as u32,
                        alias: None,
                        witness: Some(set),
                    });
                }
                next_var += 2;
                ([next_var - 2, next_var - 1], value)
            }
            // No room for new value indicators.
            None => return vec![TraceRecord::Solve],
        };
        used.extend(pair);
        value_vars.push(pair);
        witness_tuple.push(value);
    }
    let mut rows = state.rows.len();
    for pair in &value_vars {
        if rng.index(2) == 0 {
            actions.push(TraceRecord::AddConstraint {
                terms: pair
                    .iter()
                    .map(|&var| TraceTerm {
                        var: IdRef::Id(var),
                        coefficient: 1,
                    })
                    .collect(),
                rhs: 1,
                equality: true,
                result: None,
                alias: Some(format!("c{rows}")),
            });
            rows += 1;
        }
    }
    // Tuples in index order; the witness tuple always, the rest at random,
    // within the variables left.
    let free = config.max_variables - next_var as usize;
    let witness_index = witness_tuple
        .iter()
        .fold(0, |index, &value| 2 * index + value);
    let mut tuples = Vec::new();
    for index in 0..1usize << arity {
        if index == witness_index || (tuples.len() + 1 < free && rng.index(3) != 0) {
            tuples.push(index);
        }
    }
    let mut tuple_vars = Vec::new();
    for &index in &tuples {
        let set = index == witness_index;
        actions.push(TraceRecord::AddVariable {
            objective: objective(rng, set),
            result: next_var,
            alias: None,
            witness: Some(set),
        });
        tuple_vars.push(next_var);
        next_var += 1;
    }
    let mut positions = Vec::new();
    for (k, pair) in value_vars.iter().enumerate() {
        let mut position = Vec::new();
        for (a, &value_var) in pair.iter().enumerate() {
            let mut terms: Vec<TraceTerm> = tuples
                .iter()
                .zip(&tuple_vars)
                .filter(|&(&index, _)| (index >> (arity - 1 - k)) & 1 == a)
                .map(|(_, &var)| TraceTerm {
                    var: IdRef::Id(var),
                    coefficient: 1,
                })
                .collect();
            terms.push(TraceTerm {
                var: IdRef::Id(value_var),
                coefficient: -1,
            });
            actions.push(TraceRecord::AddConstraint {
                terms,
                rhs: 0,
                equality: true,
                result: None,
                alias: Some(format!("c{rows}")),
            });
            position.push(IdRef::Alias(format!("c{rows}")));
            rows += 1;
        }
        positions.push(position);
    }
    actions.push(TraceRecord::DeclareTableGroup { positions });
    actions
}

/// The variables the planted witness assigns 1, which is how a trace names it.
fn witness_true_variables(state: &ModelState) -> Vec<u32> {
    state
        .witness
        .iter()
        .flatten()
        .enumerate()
        .filter(|&(_, value)| *value)
        .map(|(var, _)| var as u32)
        .collect()
}

fn add_variable(rng: &mut dyn Choices, state: &ModelState) -> TraceRecord {
    let objective = objective_coefficient(rng);
    // Plant this variable's value in the witness assignment the model is kept
    // satisfiable around, leaving the witness below any cutoff already
    // installed — and at it, unchanged, once a cutoff rests on the witness.
    let witness = match (state.witness_objective(), state.upper_bound) {
        (None, _) => None,
        (Some(objective_so_far), Some(cutoff)) => {
            Some(rng.index(2) == 0 && objective_so_far + objective < cutoff)
        }
        (Some(_), None) => Some(rng.index(2) == 0),
    };
    TraceRecord::AddVariable {
        objective,
        result: state.variables.len() as u32,
        alias: None,
        witness,
    }
}

/// The proof-certified lane keeps objective coefficients non-negative to avoid
/// tangling with the `NegativeObjectiveAfterFixing` incremental-misuse rule
/// (see `state.rs`); negative-objective proofs are exercised end-to-end with
/// VeriPB by the dedicated `tests/prooflog_fuzz.rs` sweep instead.
fn objective_coefficient(rng: &mut dyn Choices) -> i64 {
    coefficient(rng).abs()
}

/// Mostly small values with a deliberate tail of moderate and power-of-two
/// magnitudes, per the coefficient families in docs/FUZZING.md.
fn coefficient(rng: &mut dyn Choices) -> i64 {
    let magnitude = match rng.index(100) {
        0..70 => rng.range_i64(1, 3),
        70..90 => rng.range_i64(1, 32),
        90..98 => 1i64 << rng.index(13),
        _ => (1i64 << (10 + rng.index(11))) + rng.range_i64(-1, 1),
    };
    if rng.index(2) == 0 {
        magnitude
    } else {
        -magnitude
    }
}

fn add_constraint(
    rng: &mut dyn Choices,
    state: &ModelState,
    config: GenerateConfig,
) -> TraceRecord {
    let (terms, rhs, equality) = random_row(rng, state, config);
    TraceRecord::AddConstraint {
        terms,
        rhs,
        equality,
        result: None,
        alias: Some(format!("c{}", state.rows.len())),
    }
}

fn random_row(
    rng: &mut dyn Choices,
    state: &ModelState,
    config: GenerateConfig,
) -> (Vec<TraceTerm>, i64, bool) {
    let terms = random_terms(rng, state, config);
    let equality = rng.index(4) == 0;
    let rhs = right_hand_side(rng, state, &terms, equality);
    (terms, rhs, equality)
}

/// Rows are commonly two to five variables, with a tail of empty, singleton,
/// and zero-coefficient rows. Variables are never repeated within a row: the
/// solver stores a row as distinct sparse columns and requires combined terms.
fn random_terms(
    rng: &mut dyn Choices,
    state: &ModelState,
    config: GenerateConfig,
) -> Vec<TraceTerm> {
    let variables = state.variables.len();
    // While the exact LP-dual lane is active, keep decomposition excess
    // variables out of public rows so their chain multipliers stay recoverable.
    let excluded = if state.pure_lp {
        state.excess_variables()
    } else {
        Default::default()
    };
    let count = match rng.index(20) {
        0 => 0,
        1 | 2 => 1,
        _ => {
            let upper = config.max_terms.min(variables).max(2);
            2 + rng.index(upper - 1)
        }
    };
    let mut ids: Vec<u32> = (0..variables as u32)
        .filter(|var| !excluded.contains(var))
        .collect();
    let count = count.min(ids.len());
    for index in 0..count {
        let other = index + rng.index(ids.len() - index);
        ids.swap(index, other);
    }
    ids.truncate(count);
    let terms: Vec<_> = ids
        .into_iter()
        .map(|var| TraceTerm {
            var: IdRef::Id(var),
            coefficient: if rng.index(16) == 0 {
                0
            } else {
                coefficient(rng)
            },
        })
        .collect();
    terms
}

/// Concentrate right-hand sides on feasibility and propagation boundaries
/// while keeping the planted witness assignment satisfied.
fn right_hand_side(
    rng: &mut dyn Choices,
    state: &ModelState,
    terms: &[TraceTerm],
    equality: bool,
) -> i64 {
    let witness = state
        .witness
        .as_ref()
        .expect("generated programs plant one");
    let witness_activity: i64 = terms
        .iter()
        .filter_map(|term| match term.var {
            IdRef::Id(var) if witness[var as usize] => Some(term.coefficient),
            _ => None,
        })
        .sum();
    if equality {
        return witness_activity;
    }
    let lhs_min: i64 = terms
        .iter()
        .map(|term| term.coefficient.min(0))
        .sum::<i64>();
    let lhs_max: i64 = terms
        .iter()
        .map(|term| term.coefficient.max(0))
        .sum::<i64>();
    let candidates: Vec<i64> = [
        lhs_min - 1,
        lhs_min,
        lhs_min + 1,
        lhs_max - 1,
        lhs_max,
        lhs_max + 1,
        witness_activity,
        witness_activity - 1,
        witness_activity - rng.range_i64(0, 3),
    ]
    .into_iter()
    // An inequality row a x >= b is satisfied by the incumbent exactly when
    // b does not exceed its witness activity.
    .filter(|candidate| *candidate <= witness_activity)
    .collect();
    candidates[rng.index(candidates.len())]
}

/// Where a generated program's decisions come from.
///
/// The deterministic runner draws them from a seeded stream. The
/// coverage-guided frontend draws them from libFuzzer's byte slice, so that a
/// mutated byte is a changed decision and a truncated input is a shorter
/// program — which is what lets libFuzzer's own shrinking work on a program
/// rather than on a blob it cannot interpret.
pub trait Choices {
    /// A decision in `0..length`. `length` is always positive.
    fn index(&mut self, length: usize) -> usize;

    /// Whether the source has run out of decisions. A seeded stream never does.
    fn spent(&self) -> bool {
        false
    }

    fn range_i64(&mut self, min: i64, max: i64) -> i64 {
        min + self.index((max - min + 1) as usize) as i64
    }
}

#[derive(Debug, Clone, Copy)]
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }
}

impl Choices for SplitMix64 {
    fn index(&mut self, length: usize) -> usize {
        (self.next() % length as u64) as usize
    }
}

/// Decisions read off a byte slice, one decision at a time.
///
/// A decision consumes only as many bytes as its range needs, so flipping a
/// byte usually changes one decision and leaves the rest of the program intact.
/// Past the end every decision reads as zero, which keeps decoding total: there
/// is no such thing as an input this rejects.
struct ByteChoices<'a> {
    bytes: &'a [u8],
    position: usize,
}

impl<'a> ByteChoices<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, position: 0 }
    }

    fn take(&mut self) -> u8 {
        let byte = self.bytes.get(self.position).copied().unwrap_or(0);
        self.position += 1;
        byte
    }
}

impl Choices for ByteChoices<'_> {
    fn index(&mut self, length: usize) -> usize {
        if length <= 1 {
            return 0;
        }
        let width = ((usize::BITS - (length - 1).leading_zeros()).div_ceil(8) as usize).min(8);
        let mut value = 0usize;
        for _ in 0..width {
            value = (value << 8) | self.take() as usize;
        }
        value % length
    }

    fn spent(&self) -> bool {
        self.position >= self.bytes.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generation_is_deterministic_and_model_valid() {
        let config = GenerateConfig::default();
        let first = generate(42, config);
        let second = generate(42, config);
        assert_eq!(first.to_ndjson().unwrap(), second.to_ndjson().unwrap());

        let mut state = ModelState::default();
        for action in first.actions() {
            state.apply(action).unwrap();
        }
        assert!(state.witness_is_feasible());
        assert!(state.solves > 0);
    }

    /// Generated programs must be structurally replayable. A solver panic is a
    /// solver finding that campaigns classify and shrink, not a generator
    /// defect, so it is captured rather than failing this test.
    #[test]
    fn generated_programs_replay() {
        for seed in 0..100 {
            let program = generate(seed, GenerateConfig::default());
            let temporary = tempfile::NamedTempFile::new().unwrap();
            program.write_ndjson(temporary.path()).unwrap();
            let path = temporary.path().to_owned();
            if let Ok(replay) =
                crate::execute::catch_panics(move || vac_lp::api_trace::replay_file(&path))
            {
                replay.unwrap_or_else(|error| panic!("seed {seed}: {error}"));
            }
        }
    }

    /// The contract the coverage-guided frontend rests on: *every* byte string
    /// decodes to a program the model accepts and the executor can run, so no
    /// mutation is ever wasted on a rejected input. The corpus here deliberately
    /// includes the degenerate ends — empty, all-zero, all-ones — because those
    /// are what a fuzzer starts from.
    #[test]
    fn every_byte_string_decodes_to_a_valid_program() {
        let config = GenerateConfig::default();
        let mut inputs: Vec<Vec<u8>> = vec![
            Vec::new(),
            vec![0],
            vec![0; 64],
            vec![0xff; 64],
            (0..=255u8).collect(),
        ];
        let mut rng = SplitMix64::new(7);
        for length in 1..48 {
            inputs.push((0..length).map(|_| rng.index(256) as u8).collect());
        }
        for bytes in &inputs {
            let program = generate_from_bytes(bytes, config);
            assert!(
                crate::program_is_valid(program.actions()),
                "{} byte(s) decoded to an invalid program",
                bytes.len()
            );
            assert!(
                program.actions().len() <= config.max_actions + 1,
                "{} byte(s) decoded to {} actions",
                bytes.len(),
                program.actions().len()
            );
            assert!(matches!(program.actions().last(), Some(TraceRecord::Solve)));
        }
    }

    /// A shorter input must decode to a program that is no longer, or
    /// libFuzzer's own shrinking would work against the decoder.
    #[test]
    fn decoding_is_deterministic_and_shorter_input_is_no_longer() {
        let config = GenerateConfig::default();
        let bytes: Vec<u8> = (0..200u32).map(|index| (index * 37 % 251) as u8).collect();
        let first = generate_from_bytes(&bytes, config);
        let second = generate_from_bytes(&bytes, config);
        assert_eq!(first.to_ndjson().unwrap(), second.to_ndjson().unwrap());

        let mut previous = 0;
        for length in [0, 1, 4, 16, 64, 200] {
            let actions = generate_from_bytes(&bytes[..length], config)
                .actions()
                .len();
            // Both may sit at the cap, where the closing solve can make one of
            // them one action longer than the other.
            assert!(
                actions >= previous.min(config.max_actions),
                "truncating to {length} byte(s) lengthened the program"
            );
            previous = actions;
        }
    }
}
