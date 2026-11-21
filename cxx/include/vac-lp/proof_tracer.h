// Proof tracing across the C++ bridge (docs/VERIPB.md, "Proof tracing").
//
// Derive from `vac_lp::ProofTracer` and pass an instance to
// `Solver::connect_proof_tracer` to be told of each row the solver learns,
// with its derivation from rows the caller knows, and of each learned row
// removed. Compile with `-I<vac-lp>/cxx/include`.
//
// A learned row `Σ a_j x_j >= rhs` (`terms`, `row.rhs`) takes the public
// constraint id `row.id`; `dual_multiplier(row.id)` reads its multiplier after
// a solve. It follows by cutting planes:
//
//   learned = sat?( sat?([conflict row])  +  Σ_s times_s · step_s ) / divisor
//   step_s  = sat?( ( base_s · sat?(row_s)  +  Σ multiplier · literal ) / pivot_s )
//
// where each division rounds up (VeriPB `d`), `sat?` is saturation (VeriPB
// `s`) when the matching flag is set (`saturate_conflict` and `saturate` in
// `row`, `saturate_row` and `saturate` in the step), a row is its `>=` side or, when
// `le_side`, an equality's `<=` side, and the literal axioms of step `s` are
// `axioms[axioms_begin, axioms_end)`: `x_var >= 0` when `positive`, else
// `~x_var >= 0`. A `RowRefFfi` with `chain_index == UINT32_MAX` cites
// constraint `constraint`; otherwise it cites that chain equality of the
// decomposed row `constraint`. A step with `base == 0` and no axioms is
// omitted from the sum.
//
// A derivation that reads a row's slack `s = a·x − b` as an integer variable
// (`row.slacks`) is not described by the fields above. `row.veripb` holds
// every derivation as VeriPB lines, one constraint each, consecutive: a cited
// row is written `@c` (its `>=` side), `@c<` (an equality's `<=` side) or
// `@c#k` (chain equality `k` of the decomposed row `c`), to be replaced by its
// id in the caller's proof; the lines refer to each other by relative ids, and
// the constraint's id is the last line's. A slack is written in binary over
// fresh variables `s<c>b<k>`, introduced by the lines of an unstated
// constraint that defines it (`red`).
//
// With a cut mode other than `restart`, the analysis resolves step by step and
// reports every intermediate constraint, in order, each citing the one before.
// Only the last of a chain is a row of the model; the others are kept for the
// proof only and their `dual_multiplier` is 0. Such an intermediate constraint
// is not stated (`row.stated` is false, `terms` is empty): it is what its
// derivation derives, and the constraint accessors read it as `0 >= 0`.
//
// The methods are called from inside `solve()` and from the call that removes
// the rows (`modify_constraint`, `decompose_slack`). An exception thrown by one
// is caught at the bridge: the tracer is disconnected and `solve()` goes on;
// `proof_tracer_error()` then returns its message.
#pragma once

#include <cstdint>

#include "rust/cxx.h"

namespace vac_lp {

struct LearnedRowFfi;
struct LinearTermFfi;
struct DerivationStepFfi;
struct LiteralAxiomFfi;

class ProofTracer {
public:
    virtual ~ProofTracer() = default;
    virtual void learned(const LearnedRowFfi& row,
                         rust::Slice<const LinearTermFfi> terms,
                         rust::Slice<const DerivationStepFfi> steps,
                         rust::Slice<const LiteralAxiomFfi> axioms) = 0;
    virtual void deleted(uint32_t id) { (void)id; }
    // A column the solver added (a literal x{var+1} defined by learned rows).
    // It is told before the first learned row that mentions the column.
    virtual void variable_added(uint32_t var) { (void)var; }
};

}  // namespace vac_lp
