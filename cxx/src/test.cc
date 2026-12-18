// C++ test program for the vac-lp FFI bridge (§11.2).
//
// Build instructions (after `cargo build`):
//
//   CXX_INCLUDE=$(cargo metadata --no-deps --format-version 1 | \
//       python3 -c "import json,sys; d=json.load(sys.stdin); \
//       print(d['target_directory'] + '/cxxbridge/include')")
//   RUST_INCLUDE=$(cargo metadata --no-deps --format-version 1 | \
//       python3 -c "import json,sys; d=json.load(sys.stdin); \
//       print(d['target_directory'] + '/cxxbridge')")
//   TARGET=$(cargo metadata --no-deps --format-version 1 | \
//       python3 -c "import json,sys; d=json.load(sys.stdin); \
//       print(d['target_directory'])")
//
//   g++ -std=c++17 -I$CXX_INCLUDE \
//       cxx/src/test.cc \
//       $TARGET/debug/libvac_lp.a \
//       -lpthread -ldl -o vac_lp_test
//   ./vac_lp_test

#include "vac-lp/src/ffi.rs.h"
#include "vac-lp/proof_tracer.h"
#include <algorithm>
#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <fstream>
#include <map>
#include <memory>
#include <numeric>
#include <set>
#include <string>
#include <vector>

using namespace vac_lp;

static uint32_t add_var(vac_lp::Solver& solver, int64_t objective) {
    uint32_t var = solver.add_variable(objective);
    uint32_t vars[] = {var};
    int64_t lower[] = {1};
    int64_t upper[] = {-1};
    solver.add_constraint(rust::Slice<const uint32_t>(vars, 1),
                          rust::Slice<const int64_t>(lower, 1), 0, false);
    solver.add_constraint(rust::Slice<const uint32_t>(vars, 1),
                          rust::Slice<const int64_t>(upper, 1), -1, false);
    return var;
}

// Helper: assert a rational equals n/d.
static void assert_rational(::RationalFfi r, long long n, long long d,
                            const char* label) {
    // Cross-multiply to compare: r.num * d == n * r.den
    if (r.num * d != n * r.den) {
        std::fprintf(stderr, "FAIL [%s]: expected %lld/%lld, got %lld/%lld\n",
                     label, n, d, (long long)r.num, (long long)r.den);
        std::abort();
    }
}

// ── Test 1: worked example (§2.9) ───────────────────────────────────────────
// x1 + x2 + x3 >= 1, obj = x1 + x2 + x3. Expected lower bound = 1.
static void test_worked_example() {
    Config cfg;
    cfg.tick_budget = UINT64_MAX;
    cfg.trace_path  = std::string{};

    auto solver = new_solver(cfg);

    uint32_t x0 = add_var(*solver, 1);
    uint32_t x1 = add_var(*solver, 1);
    uint32_t x2 = add_var(*solver, 1);

    uint32_t vars[]   = {x0, x1, x2};
    int64_t  coeffs[] = {1, 1, 1};
    solver->add_constraint(
        rust::Slice<const uint32_t>(vars, 3),
        rust::Slice<const int64_t>(coeffs, 3),
        1, false);

    SolveResult res = solver->solve();
    assert(res.stop_reason == SolveStatus::VACConsistent && "expected VACConsistent");
    RationalFfi lb{res.lower_bound_num, res.lower_bound_den};
    assert_rational(lb, 1, 1, "worked_example lb");

    std::printf("PASS test_worked_example\n");
}

// ── Test 2: two-constraint instance ─────────────────────────────────────────
// x0+x1>=1, x1+x2>=1. Lower bound >= 1.
static void test_two_constraints() {
    Config cfg;
    cfg.tick_budget = UINT64_MAX;
    cfg.trace_path  = std::string{};

    auto solver = new_solver(cfg);

    uint32_t x0 = add_var(*solver, 1);
    uint32_t x1 = add_var(*solver, 1);
    uint32_t x2 = add_var(*solver, 1);

    {
        uint32_t vars[]   = {x0, x1};
        int64_t  coeffs[] = {1, 1};
        solver->add_constraint(
            rust::Slice<const uint32_t>(vars, 2),
            rust::Slice<const int64_t>(coeffs, 2),
            1, false);
    }
    {
        uint32_t vars[]   = {x1, x2};
        int64_t  coeffs[] = {1, 1};
        solver->add_constraint(
            rust::Slice<const uint32_t>(vars, 2),
            rust::Slice<const int64_t>(coeffs, 2),
            1, false);
    }

    SolveResult res = solver->solve();
    assert(res.stop_reason == SolveStatus::VACConsistent);
    // lower bound >= 1 (each constraint contributes at least 1).
    assert(res.lower_bound_num * 1 >= res.lower_bound_den);

    std::printf("PASS test_two_constraints\n");
}

// ── Test 3: equality-constraint instance ────────────────────────────────────
// x0 + x1 = 1, obj = 2*x0 + 3*x1. Lower bound >= 2.
static void test_equality_constraint() {
    Config cfg;
    cfg.tick_budget = UINT64_MAX;
    cfg.trace_path  = std::string{};

    auto solver = new_solver(cfg);

    uint32_t x0 = add_var(*solver, 2);
    uint32_t x1 = add_var(*solver, 3);

    uint32_t vars[]   = {x0, x1};
    int64_t  coeffs[] = {1, 1};
    solver->add_constraint(
        rust::Slice<const uint32_t>(vars, 2),
        rust::Slice<const int64_t>(coeffs, 2),
        1, true);

    SolveResult res = solver->solve();
    assert(res.stop_reason == SolveStatus::VACConsistent);
    // lower bound should be >= 2 (at least one of x0,x1 must be 1).
    long long lb_times_1 = res.lower_bound_num * 1;
    long long two_times_den = 2 * res.lower_bound_den;
    assert(lb_times_1 >= two_times_den && "equality lb >= 2");

    std::printf("PASS test_equality_constraint\n");
}

// ── Test 4: accessor functions ───────────────────────────────────────────────
static void test_accessors() {
    Config cfg;
    cfg.tick_budget = UINT64_MAX;
    cfg.trace_path  = std::string{};

    auto solver = new_solver(cfg);
    uint32_t x0 = add_var(*solver, 1);
    uint32_t vars[] = {x0};
    int64_t  coeffs[] = {1};
    solver->add_constraint(
        rust::Slice<const uint32_t>(vars, 1),
        rust::Slice<const int64_t>(coeffs, 1),
        1, false);
    solver->solve();

    // lower_bound should match solve result
    RationalFfi lb = solver->lower_bound();
    assert(lb.den > 0);
    assert(lb.num >= 0);
    assert(solver->bound_is_exact());

    // reduced_cost denominators must be positive
    RationalFfi rc0 = solver->reduced_cost(x0, false);
    RationalFfi rc1 = solver->reduced_cost(x0, true);
    assert(rc0.den > 0);
    assert(rc1.den > 0);
    assert(rc0.num >= 0);
    assert(rc1.num >= 0);

    // dual_multiplier for inequality must be >= 0
    RationalFfi dm = solver->dual_multiplier(0);
    assert(dm.den > 0);
    assert(dm.num >= 0);

    // ticks_elapsed should be positive
    assert(solver->ticks_elapsed() > 0);

    // Fixing provenance is exposed as a typed enum.
    assert(solver->num_events() == 1);
    FixingEvent event = solver->event(0);
    assert(event.kind == FixingKind::BoundConsistency);

    std::printf("PASS test_accessors\n");
}

// ── Test 5: negative objective regression ──────────────────────────────────
// The incremental warm-start rebuild must not apply the complement-objective
// offset twice. The reported bound and exported dual both equal -1.
static void test_negative_objective_dual() {
    Config cfg;
    cfg.tick_budget = UINT64_MAX;
    cfg.trace_path = std::string{};

    auto solver = new_solver(cfg);
    add_var(*solver, -1);
    SolveResult res = solver->solve();
    assert(res.stop_reason == SolveStatus::VACConsistent);
    assert(res.lower_bound_num == -1 && res.lower_bound_den == 1);

    // Box rows report only their genuine slack dual (zero here); the client
    // completes the negative column slack on the upper row itself.
    RationalFfi upper = solver->dual_multiplier(1);
    assert(upper.num == 0 && upper.den == 1);

    std::printf("PASS test_negative_objective_dual\n");
}

static void test_api_trace() {
    Config cfg;
    cfg.tick_budget = UINT64_MAX;
    cfg.trace_path = std::string{};
    auto solver = new_solver(cfg);
    const std::string path = "/tmp/vac_lp_cxx_api_trace.ndjson";
    std::remove(path.c_str());

    solver->enable_api_trace(path);
    uint32_t x = solver->add_variable(1);
    uint32_t vars[] = {x};
    int64_t coefficients[] = {1};
    solver->add_constraint(rust::Slice<const uint32_t>(vars, 1),
                           rust::Slice<const int64_t>(coefficients, 1), 1,
                           false);
    solver->solve();
    solver->finish_api_trace();

    std::ifstream trace(path);
    assert(trace.peek() != std::ifstream::traits_type::eof());
    trace.close();
    std::remove(path.c_str());
    std::printf("PASS test_api_trace\n");
}

struct TestRational {
    __int128 num = 0;
    __int128 den = 1;
};

static unsigned __int128 abs128(__int128 value) {
    return value < 0 ? -static_cast<unsigned __int128>(value)
                     : static_cast<unsigned __int128>(value);
}

static unsigned __int128 gcd128(unsigned __int128 a, unsigned __int128 b) {
    while (b != 0) {
        unsigned __int128 next = a % b;
        a = b;
        b = next;
    }
    return a;
}

static TestRational normalized(TestRational value) {
    assert(value.den != 0);
    if (value.den < 0) {
        value.num = -value.num;
        value.den = -value.den;
    }
    unsigned __int128 divisor = gcd128(abs128(value.num), abs128(value.den));
    if (divisor != 0) {
        value.num /= static_cast<__int128>(divisor);
        value.den /= static_cast<__int128>(divisor);
    }
    return value;
}

static TestRational as_test_rational(RationalFfi value) {
    assert(value.den > 0);
    return {value.num, value.den};
}

static TestRational add(TestRational lhs, TestRational rhs) {
    return normalized({lhs.num * rhs.den + rhs.num * lhs.den,
                       lhs.den * rhs.den});
}

static TestRational multiply(TestRational value, int64_t factor) {
    return normalized({value.num * factor, value.den});
}

static bool equals(TestRational lhs, RationalFfi rhs) {
    return lhs.num * rhs.den == static_cast<__int128>(rhs.num) * lhs.den;
}

// The Rust harness parses every repository fixture and writes this deliberately
// tiny interchange format. This function builds each model through the C++ FFI
// and reconstructs the final bound from the multipliers returned across it.
static void test_fixture_duals(const char* fixture_manifest) {
    std::ifstream input(fixture_manifest);
    assert(input && "failed to open generated fixture manifest");

    size_t num_instances = 0;
    input >> num_instances;
    for (size_t instance = 0; instance < num_instances; ++instance) {
        std::string name;
        size_t num_vars = 0;
        size_t num_rows = 0;
        input >> name >> num_vars >> num_rows;

        Config cfg;
        cfg.tick_budget = UINT64_MAX;
        cfg.trace_path = std::string{};
        auto solver = new_solver(cfg);
        struct PublicRow {
            uint32_t id;
            int64_t rhs;
            std::vector<uint32_t> vars;
            std::vector<int64_t> coeffs;
        };
        std::vector<PublicRow> public_rows;
        std::vector<int64_t> objectives(num_vars, 0);

        for (size_t var = 0; var < num_vars; ++var) {
            input >> objectives[var];
            assert(add_var(*solver, objectives[var]) == var);
            public_rows.push_back({static_cast<uint32_t>(2 * var), 0,
                                   {static_cast<uint32_t>(var)}, {1}});
            public_rows.push_back({static_cast<uint32_t>(2 * var + 1), -1,
                                   {static_cast<uint32_t>(var)}, {-1}});
        }

        for (size_t row = 0; row < num_rows; ++row) {
            int equality = 0;
            int64_t rhs = 0;
            size_t num_terms = 0;
            input >> equality >> rhs >> num_terms;
            std::vector<uint32_t> vars(num_terms);
            std::vector<int64_t> coeffs(num_terms);
            for (size_t term = 0; term < num_terms; ++term)
                input >> vars[term] >> coeffs[term];
            uint32_t public_id = solver->add_constraint(
                rust::Slice<const uint32_t>(vars.data(), vars.size()),
                rust::Slice<const int64_t>(coeffs.data(), coeffs.size()), rhs,
                equality != 0);
            public_rows.push_back(
                {public_id, rhs, std::move(vars), std::move(coeffs)});
        }
        assert(input && "malformed generated fixture manifest");

        SolveResult result = solver->solve();
        if (result.stop_reason == SolveStatus::Infeasible)
            continue;

        // Σ y_i·b_i plus the crisp unit-row folds, then the client-side
        // minimal completion of each column's residual price: positive slack
        // sits on the lower box row for free, negative slack pays on the
        // upper row.
        TestRational reconstructed;
        std::vector<TestRational> priced(num_vars);
        for (const auto& row : public_rows) {
            TestRational multiplier =
                as_test_rational(solver->dual_multiplier(row.id));
            reconstructed = add(reconstructed, multiply(multiplier, row.rhs));
            for (size_t term = 0; term < row.vars.size(); ++term)
                priced[row.vars[term]] = add(
                    priced[row.vars[term]],
                    multiply(multiplier, row.coeffs[term]));
        }
        for (uint32_t var = 0; var < num_vars; ++var) {
            uint8_t crisp = solver->crisp_value(var);
            if (crisp == 0)
                continue;
            TestRational unit =
                as_test_rational(solver->fold_unit_multiplier(var));
            if (crisp == 2) {
                reconstructed = add(reconstructed, unit);
                priced[var] = add(priced[var], unit);
            } else {
                priced[var] = add(priced[var], multiply(unit, -1));
            }
        }
        for (uint32_t var = 0; var < num_vars; ++var) {
            TestRational slack =
                add({objectives[var], 1}, multiply(priced[var], -1));
            if (slack.num < 0)
                reconstructed = add(reconstructed, slack);
        }

        RationalFfi reported{result.lower_bound_num, result.lower_bound_den};
        if (!equals(reconstructed, reported)) {
            std::fprintf(stderr, "FAIL fixture dual mismatch: %s\n", name.c_str());
            std::abort();
        }
    }

    std::printf("PASS test_fixture_duals (%zu fixtures)\n", num_instances);
}

// ── Proof tracing: learned rows and their derivations ──────────────────────

// A constraint `Σ coeff·x >= rhs` over variables, for replaying a derivation.
struct Linear {
    std::map<uint32_t, int64_t> coeff;
    int64_t rhs = 0;

    void add(const Linear& other, int64_t times) {
        for (auto [var, a] : other.coeff) coeff[var] += times * a;
        rhs += times * other.rhs;
    }
    static int64_t ceil_div(int64_t a, int64_t d) {
        return a >= 0 ? (a + d - 1) / d : -((-a) / d);
    }
    // VeriPB's `d`: divide the literal-normalized form, rounding up.
    void divide(int64_t d) {
        int64_t norm_rhs = rhs, shift = 0;
        for (auto& [var, a] : coeff) {
            if (a < 0) {
                norm_rhs -= a;
                int64_t b = ceil_div(-a, d);
                shift -= b;
                a = -b;
            } else {
                a = ceil_div(a, d);
            }
        }
        rhs = ceil_div(norm_rhs, d) + shift;
    }
    // VeriPB's `s`: cap each literal-normalized coefficient at the degree.
    void saturate() {
        int64_t degree = rhs;
        for (auto [var, a] : coeff)
            if (a < 0) degree -= a;
        if (degree <= 0) return;
        for (auto& [var, a] : coeff) {
            if (a > degree) {
                a = degree;
            } else if (-a > degree) {
                rhs += -a - degree;
                a = -degree;
            }
        }
    }
};

// What an unstated learned constraint derives, by id; one that reads a slack
// has no entry and is in `opaque`.
using Derived = std::map<uint32_t, Linear>;
using Opaque = std::set<uint32_t>;

static Linear cited_row(const vac_lp::Solver& solver, const Derived& unstated,
                        const RowRefFfi& row) {
    assert(row.chain_index == UINT32_MAX);
    Linear out;
    if (auto it = unstated.find(row.constraint); it != unstated.end()) {
        assert(!row.le_side);
        return it->second;
    }
    int64_t sign = row.le_side ? -1 : 1;
    for (size_t k = 0; k < solver.constraint_num_terms(row.constraint); ++k) {
        LinearTermFfi t = solver.constraint_term(row.constraint, k);
        out.coeff[t.var] += sign * t.coefficient;
    }
    out.rhs = sign * solver.constraint_rhs(row.constraint);
    return out;
}

struct TracedRow {
    LearnedRowFfi row;
    std::vector<LinearTermFfi> terms;
    std::vector<DerivationStepFfi> steps;
    std::vector<LiteralAxiomFfi> axioms;
};

struct RecordingTracer : vac_lp::ProofTracer {
    std::vector<TracedRow>* learned_rows;
    std::vector<uint32_t>* deleted_rows;
    bool throw_on_delete = false;

    void learned(const LearnedRowFfi& row, rust::Slice<const LinearTermFfi> terms,
                 rust::Slice<const DerivationStepFfi> steps,
                 rust::Slice<const LiteralAxiomFfi> axioms) override {
        learned_rows->push_back({row, {terms.begin(), terms.end()},
                                 {steps.begin(), steps.end()},
                                 {axioms.begin(), axioms.end()}});
    }
    void deleted(uint32_t id) override {
        deleted_rows->push_back(id);
        if (throw_on_delete) throw std::runtime_error("tracer failed");
    }
};

// Replay a traced derivation; it must give the row the solver states. An
// unstated constraint is recorded as derived for the rows that cite it.
// A derivation that reads a slack is checked by VeriPB (tests/prooflog_tests.rs),
// not here: replaying it needs the slacks' binary encoding. Returns whether it
// was replayed.
static bool check_derivation(const vac_lp::Solver& solver, Derived& unstated,
                             Opaque& opaque, const TracedRow& t) {
    assert(!std::string(t.row.veripb).empty());
    bool cites_opaque = (t.row.has_conflict && opaque.count(t.row.conflict.constraint)) ||
                        std::any_of(t.steps.begin(), t.steps.end(), [&](const DerivationStepFfi& s) {
                            return s.base > 0 && opaque.count(s.row.constraint);
                        });
    if (t.row.slacks || cites_opaque) {
        if (!t.row.stated) opaque.insert(t.row.id);
        return false;
    }
    Linear derived;
    if (t.row.has_conflict) {
        derived.add(cited_row(solver, unstated, t.row.conflict), 1);
        if (t.row.saturate_conflict) derived.saturate();
    }
    for (const DerivationStepFfi& step : t.steps) {
        Linear s;
        if (step.base > 0) {
            Linear row = cited_row(solver, unstated, step.row);
            if (step.saturate_row) row.saturate();
            s.add(row, step.base);
        }
        for (uint32_t k = step.axioms_begin; k < step.axioms_end; ++k) {
            const LiteralAxiomFfi& ax = t.axioms[k];
            Linear lit;
            lit.coeff[ax.var] = ax.positive ? 1 : -1;
            lit.rhs = ax.positive ? 0 : -1;
            s.add(lit, ax.multiplier);
        }
        if (step.pivot > 1) s.divide(step.pivot);
        if (step.saturate) s.saturate();
        derived.add(s, step.times);
    }
    for (auto it = derived.coeff.begin(); it != derived.coeff.end();)
        it = it->second == 0 ? derived.coeff.erase(it) : std::next(it);
    if (t.row.saturate) derived.saturate();
    if (t.row.divisor > 1) derived.divide(t.row.divisor);
    if (!t.row.stated) {
        assert(t.terms.empty());
        unstated[t.row.id] = derived;
        return true;
    }
    Linear stated;
    for (const LinearTermFfi& term : t.terms) stated.coeff[term.var] += term.coefficient;
    stated.rhs = t.row.rhs;
    if (derived.coeff != stated.coeff || derived.rhs != stated.rhs) {
        std::fprintf(stderr, "FAIL [proof tracer]: derivation does not give the learned row\n");
        std::abort();
    }
    return true;
}

static void test_proof_tracer() {
    for (const char* mode : {"restart", "retry", "level", "always"}) {
        Config cfg;
        cfg.tick_budget = UINT64_MAX;
        cfg.trace_path = "";
        auto solver = new_solver(cfg);
        uint32_t r = solver->add_variable(2);
        uint32_t q = solver->add_variable(1);
        uint32_t vars[] = {r, q};
        int64_t ge[] = {4, 1};
        int64_t le[] = {-1, -1};
        uint32_t c0 = solver->add_constraint(rust::Slice<const uint32_t>(vars, 2),
                                             rust::Slice<const int64_t>(ge, 2), 1, false);
        solver->add_constraint(rust::Slice<const uint32_t>(vars, 2),
                               rust::Slice<const int64_t>(le, 2), -1, false);
        solver->set_cut_mode(mode);
        std::vector<TracedRow> learned_rows;
        std::vector<uint32_t> deleted_rows;
        auto tracer = std::make_unique<RecordingTracer>();
        tracer->learned_rows = &learned_rows;
        tracer->deleted_rows = &deleted_rows;
        tracer->throw_on_delete = true;
        solver->connect_proof_tracer(std::unique_ptr<vac_lp::ProofTracer>(std::move(tracer)));
        solver->solve();
        // The LP optimum is 1/2 and the integer optimum 1. The last step's
        // optimum is flat and the near step rule takes its end 1/3, which the
        // dyadic backend rounds: the bound stops 2^-29 short of 1.
        {
            RationalFfi lb = solver->lower_bound();
            __int128 num = lb.num, den = lb.den, tol = __int128(1) << 20;
            if (!(num * tol >= (tol - 1) * den && num <= den)) {
                std::fprintf(stderr, "FAIL [learned row passes the LP optimum]: got %lld/%lld\n",
                             (long long)lb.num, (long long)lb.den);
                std::abort();
            }
        }
        assert(!learned_rows.empty());
        Derived unstated;
        Opaque opaque;
        for (const TracedRow& t : learned_rows) check_derivation(*solver, unstated, opaque, t);
        RationalFfi m = solver->dual_multiplier(learned_rows.back().row.id);
        assert(m.num > 0);

        // Editing a model row removes the learned rows; the tracer's exception
        // is caught and reported.
        solver->modify_constraint(c0, rust::Slice<const uint32_t>(vars, 2),
                                  rust::Slice<const int64_t>(ge, 2), 1, false);
        assert(deleted_rows.size() == 1 && deleted_rows[0] == learned_rows[0].row.id);
        assert(std::string(solver->proof_tracer_error()) == "tracer failed");
    }
}

// ── API misuse crosses the bridge as a thrown exception ─────────────────────

static void test_api_misuse_throws() {
    rust::Box<Solver> solver = new_solver(Config{});
    uint32_t x = add_var(*solver, 1);

    // A constraint naming the same variable twice is API misuse; the solver
    // reports it, and cxx surfaces the Result::Err as a thrown exception rather
    // than a silently corrupt row.
    uint32_t vars[] = {x, x};
    int64_t coeffs[] = {1, 1};
    bool threw = false;
    try {
        solver->add_constraint(rust::Slice<const uint32_t>(vars, 2),
                               rust::Slice<const int64_t>(coeffs, 2), 1, false);
    } catch (const std::exception&) {
        // cxx surfaces a Result::Err as a std::exception (rust::Error).
        threw = true;
    }
    assert(threw && "repeated-term add_constraint must throw");

    std::printf("PASS test_api_misuse_throws\n");
}

int main(int argc, char** argv) {
    test_worked_example();
    test_two_constraints();
    test_equality_constraint();
    test_accessors();
    test_negative_objective_dual();
    test_api_trace();
    test_api_misuse_throws();
    test_proof_tracer();
    if (argc == 2)
        test_fixture_duals(argv[1]);
    std::printf("All C++ tests passed.\n");
    return 0;
}
