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
#include <cstdio>
#include <string>

using namespace vac_lp;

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

    uint32_t x0 = solver->add_variable(1);
    uint32_t x1 = solver->add_variable(1);
    uint32_t x2 = solver->add_variable(1);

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

    uint32_t x0 = solver->add_variable(1);
    uint32_t x1 = solver->add_variable(1);
    uint32_t x2 = solver->add_variable(1);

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

    uint32_t x0 = solver->add_variable(2);
    uint32_t x1 = solver->add_variable(3);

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
    uint32_t x0 = solver->add_variable(1);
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

int main() {
    test_worked_example();
    test_two_constraints();
    test_equality_constraint();
    test_accessors();
    std::printf("All C++ tests passed.\n");
    return 0;
}
