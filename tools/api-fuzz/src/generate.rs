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

/// Generate a deterministic, structurally valid, witness-backed action trace.
pub fn generate(seed: u64, config: GenerateConfig) -> ApiProgram {
    let mut rng = SplitMix64::new(seed);
    let mut state = ModelState::default();
    let mut program = ApiProgram::empty(config.budget);
    let collect = TraceRecord::SetCollectCertificate { enabled: true };
    state.apply(&collect).expect("certificate action is valid");
    program.push(collect);

    while program.actions().len() < config.max_actions {
        let action = choose_action(&mut rng, &state, config);
        state
            .apply(&action)
            .expect("generator emitted invalid action");
        program.push(action);
    }
    if !matches!(program.actions().last(), Some(TraceRecord::Solve)) {
        program.push(TraceRecord::Solve);
    }
    program
}

fn choose_action(rng: &mut SplitMix64, state: &ModelState, config: GenerateConfig) -> TraceRecord {
    if state.variables.len() < 2 {
        return add_variable(rng, state);
    }

    let can_add_var = state.variables.len() < config.max_variables
        && !(state.upper_bound.is_some() && state.solves != 0);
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
            let structurally_eligible = !row.equality && row.decomposition.is_none();
            let fixing_ledger_allows_variables = state.upper_bound.is_none() || state.solves == 0;
            let max_slack = (row
                .terms
                .iter()
                .map(|(_, coefficient)| (*coefficient).max(0))
                .sum::<i64>()
                - row.rhs)
                .max(0) as u32;
            (structurally_eligible
                && fixing_ledger_allows_variables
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
    if state.upper_bound.is_none() && !state.pure_lp && state.witness_is_feasible() {
        choices.extend([4; 8]);
    }
    choices.extend([5; 28]);
    if state.upper_bound.is_none() {
        choices.extend([6; 3]);
    }
    choices.extend([7; 3]);

    match choices[rng.index(choices.len())] {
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
        4 => TraceRecord::SetUpperBound {
            value: (state.witness_objective() + 1).to_string(),
        },
        5 => TraceRecord::Solve,
        6 => TraceRecord::SetPureLp {
            enabled: !state.pure_lp,
        },
        7 => TraceRecord::SetFoldMin {
            value: [0, 1, 2, usize::MAX][rng.index(4)],
        },
        _ => unreachable!(),
    }
}

fn add_variable(rng: &mut SplitMix64, state: &ModelState) -> TraceRecord {
    TraceRecord::AddVariable {
        objective: rng.range_i64(0, 7),
        result: state.variables.len() as u32,
        alias: None,
    }
}

fn add_constraint(rng: &mut SplitMix64, state: &ModelState, config: GenerateConfig) -> TraceRecord {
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
    rng: &mut SplitMix64,
    state: &ModelState,
    config: GenerateConfig,
) -> (Vec<TraceTerm>, i64, bool) {
    let upper = config.max_terms.min(state.variables.len()).max(2);
    let count = 2 + rng.index(upper - 1);
    let mut ids: Vec<u32> = (0..state.variables.len() as u32).collect();
    for index in 0..count {
        let other = index + rng.index(ids.len() - index);
        ids.swap(index, other);
    }
    ids.truncate(count);
    let terms: Vec<_> = ids
        .into_iter()
        .map(|var| TraceTerm {
            var: IdRef::Id(var),
            coefficient: loop {
                let coefficient = rng.range_i64(-3, 3);
                if coefficient != 0 {
                    break coefficient;
                }
            },
        })
        .collect();
    let lhs: i64 = terms
        .iter()
        .filter_map(|term| match term.var {
            IdRef::Id(var) if state.variables[var as usize].witness_value => Some(term.coefficient),
            _ => None,
        })
        .sum();
    let equality = rng.index(4) == 0;
    let rhs = if equality {
        lhs
    } else {
        lhs - rng.range_i64(0, 3)
    };
    (terms, rhs, equality)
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

    fn index(&mut self, length: usize) -> usize {
        (self.next() % length as u64) as usize
    }

    fn range_i64(&mut self, min: i64, max: i64) -> i64 {
        min + self.index((max - min + 1) as usize) as i64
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

    #[test]
    fn generated_programs_replay() {
        for seed in 0..100 {
            let program = generate(seed, GenerateConfig::default());
            let temporary = tempfile::NamedTempFile::new().unwrap();
            program.write_ndjson(temporary.path()).unwrap();
            vac_lp::api_trace::replay_file(temporary.path()).unwrap();
        }
    }
}
