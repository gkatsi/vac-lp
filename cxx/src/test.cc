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
#include <cassert>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <fstream>
#include <numeric>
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
    if (argc == 2)
        test_fixture_duals(argv[1]);
    std::printf("All C++ tests passed.\n");
    return 0;
}
