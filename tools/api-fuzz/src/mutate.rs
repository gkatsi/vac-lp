use vac_lp::api_trace::TraceRecord;

use crate::minimize::repair_actions;
use crate::{ApiProgram, ModelState};

/// Apply one deterministic structured mutation while retaining a valid action
/// program. If no attempted mutation is valid, return the seed unchanged.
pub fn mutate(program: &ApiProgram, seed: u64) -> ApiProgram {
    let mut actions: Vec<_> = program
        .actions()
        .iter()
        .filter(|record| !matches!(record, TraceRecord::ObserveSolve { .. }))
        .cloned()
        .collect();
    if actions.is_empty() {
        return program.clone();
    }
    let start = (mix(seed) % actions.len() as u64) as usize;
    for offset in 0..actions.len() {
        let index = (start + offset) % actions.len();
        let mut trial = actions.clone();
        match &mut trial[index] {
            TraceRecord::AddVariable { objective, .. } => *objective = objective.saturating_add(1),
            TraceRecord::AddConstraint { rhs, .. } | TraceRecord::ModifyConstraint { rhs, .. } => {
                *rhs = rhs.saturating_sub(1)
            }
            TraceRecord::SetFoldMin { value } => *value = if *value == 0 { usize::MAX } else { 0 },
            TraceRecord::Solve => trial.insert(index, TraceRecord::Solve),
            _ => continue,
        }
        trial = repair_actions(&trial);
        if valid(&trial) {
            let mut records = vec![program.records()[0].clone()];
            records.extend(trial);
            return ApiProgram::from_records(records).expect("mutation preserves the header");
        }
    }
    actions = repair_actions(&actions);
    let mut records = vec![program.records()[0].clone()];
    records.extend(actions);
    ApiProgram::from_records(records).expect("repair preserves the header")
}

fn valid(actions: &[TraceRecord]) -> bool {
    let mut model = ModelState::default();
    for action in actions {
        if model.apply(action).is_err() {
            return false;
        }
    }
    model.witness_is_feasible()
}

fn mix(mut value: u64) -> u64 {
    value ^= value >> 30;
    value = value.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value ^= value >> 27;
    value = value.wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GenerateConfig, generate};

    #[test]
    fn mutations_remain_model_valid() {
        let seed = generate(19, GenerateConfig::default());
        for mutation_seed in 0..100 {
            let mutated = mutate(&seed, mutation_seed);
            assert!(valid(mutated.actions()));
        }
    }
}
