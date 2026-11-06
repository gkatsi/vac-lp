//! What a campaign has exercised, in the vocabulary of the action state machine
//! (§4) rather than of source lines.
//!
//! Source-code coverage answers "which lines ran". This answers the different
//! question docs/FUZZING.md §12 stage 5 asks to track separately: which *actions* the
//! generator has emitted, and which model *state class* it emitted them from. A
//! campaign can reach deep into the solver and still never modify a row after
//! decomposing it, or never tighten an upper bound once one is installed — gaps
//! a line counter cannot see, because the line that adds a constraint is the
//! same line whether or not an upper bound is already in place.
//!
//! The state class is deliberately coarse. It is not the solver's state, which
//! has no finite quotient worth enumerating; it is a handful of caller-visible
//! model properties the generator branches on — how many variables exist,
//! whether any rows do, whether an upper bound is installed, whether pure-LP is
//! engaged, and whether a solve has happened yet. A `(class, action)` pair is
//! one transition of the §4 machine, and the count of distinct pairs seen is a
//! progress measure for the generator that is independent of source coverage.

use std::collections::BTreeSet;
use std::fmt;

use vac_lp::api_trace::TraceRecord;

use crate::{ApiProgram, ModelState};

/// One input action of the state machine, without its payload. This is the
/// coverage unit: the campaign asks whether *some* `ModifyConstraint` was
/// generated, not which row it touched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ActionKind {
    AddVariable,
    AddConstraint,
    ModifyConstraint,
    DecomposeSlack,
    DeclareTableGroup,
    SetUpperBound,
    SetPureLp,
    SetFoldMin,
    SetTolerance,
    SetThetaDivisor,
    SetKnapsackPropagation,
    SetRestart,
    SetVerifyDual,
    SetCollectCertificate,
    Solve,
}

impl ActionKind {
    /// Every action a program can carry, in a stable order. The denominator of
    /// action coverage, so a kind the generator never emits shows up as a gap
    /// rather than being silently absent.
    pub const ALL: [ActionKind; 15] = [
        ActionKind::AddVariable,
        ActionKind::AddConstraint,
        ActionKind::ModifyConstraint,
        ActionKind::DecomposeSlack,
        ActionKind::DeclareTableGroup,
        ActionKind::SetUpperBound,
        ActionKind::SetPureLp,
        ActionKind::SetFoldMin,
        ActionKind::SetTolerance,
        ActionKind::SetThetaDivisor,
        ActionKind::SetKnapsackPropagation,
        ActionKind::SetRestart,
        ActionKind::SetVerifyDual,
        ActionKind::SetCollectCertificate,
        ActionKind::Solve,
    ];

    pub fn name(self) -> &'static str {
        match self {
            ActionKind::AddVariable => "AddVariable",
            ActionKind::AddConstraint => "AddConstraint",
            ActionKind::ModifyConstraint => "ModifyConstraint",
            ActionKind::DecomposeSlack => "DecomposeSlack",
            ActionKind::DeclareTableGroup => "DeclareTableGroup",
            ActionKind::SetUpperBound => "SetUpperBound",
            ActionKind::SetPureLp => "SetPureLp",
            ActionKind::SetFoldMin => "SetFoldMin",
            ActionKind::SetTolerance => "SetTolerance",
            ActionKind::SetThetaDivisor => "SetThetaDivisor",
            ActionKind::SetKnapsackPropagation => "SetKnapsackPropagation",
            ActionKind::SetRestart => "SetRestart",
            ActionKind::SetVerifyDual => "SetVerifyDual",
            ActionKind::SetCollectCertificate => "SetCollectCertificate",
            ActionKind::Solve => "Solve",
        }
    }

    /// The kind of an action record, or `None` for the two records that are not
    /// input actions: the header, and an observation (which an input program
    /// never carries, but a captured trace does).
    pub fn of(record: &TraceRecord) -> Option<Self> {
        Some(match record {
            TraceRecord::AddVariable { .. } => ActionKind::AddVariable,
            TraceRecord::AddConstraint { .. } => ActionKind::AddConstraint,
            TraceRecord::ModifyConstraint { .. } => ActionKind::ModifyConstraint,
            TraceRecord::DecomposeSlack { .. } => ActionKind::DecomposeSlack,
            TraceRecord::DeclareTableGroup { .. } => ActionKind::DeclareTableGroup,
            TraceRecord::SetUpperBound { .. } => ActionKind::SetUpperBound,
            TraceRecord::SetPureLp { .. } => ActionKind::SetPureLp,
            TraceRecord::SetFoldMin { .. } => ActionKind::SetFoldMin,
            TraceRecord::SetTolerance { .. } => ActionKind::SetTolerance,
            TraceRecord::SetThetaDivisor { .. } => ActionKind::SetThetaDivisor,
            TraceRecord::SetKnapsackPropagation { .. } => ActionKind::SetKnapsackPropagation,
            TraceRecord::SetRestart { .. } => ActionKind::SetRestart,
            TraceRecord::SetVerifyDualEachIteration { .. } => ActionKind::SetVerifyDual,
            TraceRecord::SetCollectCertificate { .. } => ActionKind::SetCollectCertificate,
            TraceRecord::Solve => ActionKind::Solve,
            TraceRecord::Header { .. } | TraceRecord::ObserveSolve { .. } => return None,
        })
    }
}

impl fmt::Display for ActionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// How many variables the model has, bucketed to the distinctions the generator
/// actually branches on: it forces `AddVariable` below two, and treats every
/// larger model alike.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Extent {
    None,
    One,
    Several,
}

impl Extent {
    fn of(count: usize) -> Self {
        match count {
            0 => Extent::None,
            1 => Extent::One,
            _ => Extent::Several,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Extent::None => "0",
            Extent::One => "1",
            Extent::Several => "2+",
        }
    }
}

/// Whether a cutoff is installed, and whether a logged solution justifies it.
///
/// The two bounded cases are different states of the machine, not one: under a
/// justified cutoff the proof carries a checked `soli` and the harness's own
/// witness oracles go quiet, while under a bare one the proof rests on an
/// unchecked axiom and those oracles are all that stands behind the bound. An
/// action emitted from one says nothing about the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Cutoff {
    None,
    Bare,
    Justified,
}

impl Cutoff {
    fn of(state: &ModelState) -> Self {
        match (state.upper_bound, &state.incumbent) {
            (None, _) => Cutoff::None,
            (Some(_), None) => Cutoff::Bare,
            (Some(_), Some(_)) => Cutoff::Justified,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Cutoff::None => "n",
            Cutoff::Bare => "bare",
            Cutoff::Justified => "soli",
        }
    }
}

/// A coarse equivalence class of the caller-visible model, holding just the
/// features the action weights in `generate.rs` depend on. Two models in the
/// same class offer the generator the same menu of legal actions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct StateClass {
    variables: Extent,
    has_rows: bool,
    cutoff: Cutoff,
    pure_lp: bool,
    solved: bool,
}

impl StateClass {
    pub fn of(state: &ModelState) -> Self {
        Self {
            variables: Extent::of(state.variables.len()),
            has_rows: !state.rows.is_empty(),
            cutoff: Cutoff::of(state),
            pure_lp: state.pure_lp,
            solved: state.solves != 0,
        }
    }
}

impl fmt::Display for StateClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let flag = |on: bool| if on { 'y' } else { 'n' };
        write!(
            f,
            "vars={} rows={} ub={} lp={} solved={}",
            self.variables.label(),
            flag(self.has_rows),
            self.cutoff.label(),
            flag(self.pure_lp),
            flag(self.solved),
        )
    }
}

/// The distinct actions and state transitions a campaign has generated.
///
/// Both are sets, so feeding the same program twice — a base program and an
/// alternative history that reaches the same actions, or one program under two
/// backends — never inflates the totals. What grows the count is a genuinely new
/// action or a new class it was emitted from.
#[derive(Default)]
pub struct Coverage {
    actions: BTreeSet<ActionKind>,
    transitions: BTreeSet<(StateClass, ActionKind)>,
}

impl Coverage {
    /// Walk one program's actions through a fresh model mirror, recording each
    /// action kind and the `(class, action)` transition it took. The mirror is
    /// the same one the executor trusts, so this classifies the state the action
    /// was actually applied to. A program that fails to apply partway — a
    /// mutated seed the generator did not produce — contributes what it reached
    /// and stops, rather than classifying against a stale state.
    pub fn observe(&mut self, program: &ApiProgram) {
        let mut state = ModelState::default();
        for record in program.actions() {
            let Some(kind) = ActionKind::of(record) else {
                continue;
            };
            self.actions.insert(kind);
            self.transitions.insert((StateClass::of(&state), kind));
            if state.apply(record).is_err() {
                break;
            }
        }
    }

    pub fn actions_covered(&self) -> usize {
        self.actions.len()
    }

    pub fn transitions_covered(&self) -> usize {
        self.transitions.len()
    }

    /// The action kinds no program has generated, in `ActionKind::ALL` order.
    /// An empty result means every action of the state machine was exercised.
    pub fn uncovered_actions(&self) -> Vec<ActionKind> {
        ActionKind::ALL
            .into_iter()
            .filter(|kind| !self.actions.contains(kind))
            .collect()
    }

    /// One `class -> action` line per distinct transition, for a full dump under
    /// `--coverage`. Ordered by class then action, so two runs of one campaign
    /// print the same report.
    pub fn transition_lines(&self) -> Vec<String> {
        self.transitions
            .iter()
            .map(|(class, action)| format!("{class} -> {action}"))
            .collect()
    }

    /// The one-line campaign summary: how many of the action kinds were reached,
    /// how many distinct transitions, and which actions were missed.
    pub fn summary(&self) -> String {
        let uncovered = self.uncovered_actions();
        let mut line = format!(
            "covered {}/{} action kind(s) over {} state transition(s)",
            self.actions_covered(),
            ActionKind::ALL.len(),
            self.transitions_covered(),
        );
        if !uncovered.is_empty() {
            let names: Vec<_> = uncovered.iter().map(|kind| kind.name()).collect();
            line.push_str(&format!("; never generated: {}", names.join(", ")));
        }
        line
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GenerateConfig, generate};

    /// Coverage is a union: a program observed twice moves neither count.
    #[test]
    fn observing_is_idempotent() {
        let program = generate(1, GenerateConfig::default());
        let mut coverage = Coverage::default();
        coverage.observe(&program);
        let actions = coverage.actions_covered();
        let transitions = coverage.transitions_covered();
        assert!(actions > 0 && transitions > 0);
        coverage.observe(&program);
        assert_eq!(coverage.actions_covered(), actions);
        assert_eq!(coverage.transitions_covered(), transitions);
    }

    /// A modest sweep exercises most of the action menu and several classes, and
    /// the summary names whatever it missed rather than hiding the gap.
    #[test]
    fn a_sweep_covers_the_common_actions() {
        let mut coverage = Coverage::default();
        for seed in 0..200 {
            coverage.observe(&generate(seed, GenerateConfig::default()));
        }
        // Every program opens with certificate collection and closes on a solve,
        // and two variables come before anything else, so these are guaranteed.
        assert!(coverage.actions_covered() >= 6, "{}", coverage.summary());
        assert!(coverage.transitions_covered() >= 6);

        // The report is deterministic: the same programs in the same order
        // reconstruct exactly the same transition list.
        let mut again = Coverage::default();
        for seed in 0..200 {
            again.observe(&generate(seed, GenerateConfig::default()));
        }
        assert_eq!(coverage.transition_lines(), again.transition_lines());
    }

    /// A cutoff a logged solution justifies and a bare one are different
    /// classes, so an action generated under each counts as two transitions.
    /// They differ in what certifies the bound, which is the distinction the
    /// campaign report would otherwise hide behind a single `ub=y`.
    #[test]
    fn the_two_cutoff_lanes_are_distinct_classes() {
        let mut bare = ModelState::default();
        let mut justified = ModelState::default();
        for state in [&mut bare, &mut justified] {
            state
                .apply(&TraceRecord::AddVariable {
                    objective: 1,
                    result: 0,
                    alias: None,
                    witness: Some(true),
                })
                .unwrap();
        }
        bare.apply(&TraceRecord::SetUpperBound {
            value: "4".to_owned(),
            incumbent: None,
        })
        .unwrap();
        justified
            .apply(&TraceRecord::SetUpperBound {
                value: "1".to_owned(),
                incumbent: Some(vec![0]),
            })
            .unwrap();

        let unbounded = StateClass::of(&ModelState::default());
        let bare = StateClass::of(&bare);
        let justified = StateClass::of(&justified);
        assert_ne!(bare, justified);
        assert_ne!(unbounded, bare);
        assert!(format!("{bare}").contains("ub=bare"));
        assert!(format!("{justified}").contains("ub=soli"));
    }

    /// The header and observations are not input actions and never count.
    #[test]
    fn non_actions_have_no_kind() {
        use vac_lp::api_trace::{FORMAT_NAME, FORMAT_VERSION, TraceSetup};
        assert_eq!(ActionKind::of(&TraceRecord::Solve), Some(ActionKind::Solve));
        let header = TraceRecord::Header {
            format: FORMAT_NAME.to_owned(),
            version: FORMAT_VERSION,
            setup: TraceSetup::Empty { budget: 0 },
            variable_aliases: Default::default(),
            constraint_aliases: Default::default(),
        };
        assert!(ActionKind::of(&header).is_none());
    }
}
