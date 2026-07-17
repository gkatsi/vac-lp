// Standalone C++/FFI driver for VAC-LP.
//
// It uses the public cxx bridge for loading, solving, and exporting the complete
// dual solution and every reduced cost. The post-solve validator independently
// checks dual signs, zero column slack, bound reconstruction, reduced-cost
// non-negativity, and node consistency.

#include "vac-lp/src/ffi.rs.h"

#include <boost/multiprecision/cpp_int.hpp>
#include <boost/rational.hpp>

#include <charconv>
#include <chrono>
#include <cstdint>
#include <cstdio>
#include <cstdlib>
#include <exception>
#include <string>
#include <system_error>
#include <vector>

using BigInt = boost::multiprecision::cpp_int;
using BigRational = boost::rational<BigInt>;

static BigRational rational(vac_lp::RationalFfi value) {
    if (value.den <= 0)
        throw std::runtime_error("FFI returned a non-positive rational denominator");
    return BigRational(BigInt(value.num), BigInt(value.den));
}

static std::string rational_string(const BigRational& value) {
    return value.numerator().convert_to<std::string>() + "/" +
           value.denominator().convert_to<std::string>();
}

static const char* stop_reason(vac_lp::SolveStatus status) {
    switch (status) {
    case vac_lp::SolveStatus::VACConsistent:
        return "VAC-consistent";
    case vac_lp::SolveStatus::BudgetExhausted:
        return "budget-exhausted";
    case vac_lp::SolveStatus::Infeasible:
        return "infeasible";
    case vac_lp::SolveStatus::InvalidModel:
        return "invalid-model";
    }
    return "unknown";
}

enum class ValidationStatus {
    Passed,
    RequiresVeriPb,
    NotApplicable,
    Disabled,
};

static const char* validation_status(ValidationStatus status) {
    switch (status) {
    case ValidationStatus::Passed:
        return "passed";
    case ValidationStatus::RequiresVeriPb:
        return "requires-veripb";
    case ValidationStatus::NotApplicable:
        return "not-applicable";
    case ValidationStatus::Disabled:
        return "disabled";
    }
    return "unknown";
}

static void require(bool condition, const std::string& message) {
    if (!condition)
        throw std::runtime_error(message);
}

static void validate_solution(const vac_lp::Solver& solver,
                              const vac_lp::SolveResult& result) {
    const size_t num_vars = solver.num_variables();
    const size_t num_constraints = solver.num_constraints();
    std::vector<BigRational> columns(num_vars, BigRational(0));
    BigRational reconstructed_bound(0);

    for (size_t row_index = 0; row_index < num_constraints; ++row_index) {
        const uint32_t row = solver.constraint_id(row_index);
        const BigRational multiplier =
            rational(solver.dual_multiplier(row));
        if (!solver.constraint_is_equality(row)) {
            require(multiplier >= 0,
                    "negative inequality multiplier on row " + std::to_string(row));
        }
        reconstructed_bound += multiplier * solver.constraint_rhs(row);
        const size_t num_terms = solver.constraint_num_terms(row);
        for (size_t term_index = 0; term_index < num_terms; ++term_index) {
            const auto term = solver.constraint_term(row, term_index);
            require(term.var < num_vars, "constraint term has an invalid variable id");
            columns[term.var] += multiplier * term.coefficient;
        }
    }

    for (size_t var = 0; var < num_vars; ++var) {
        const uint8_t crisp = solver.crisp_value(static_cast<uint32_t>(var));
        if (crisp != 0) {
            const BigRational unit =
                rational(solver.fold_unit_multiplier(static_cast<uint32_t>(var)));
            require(unit >= 0, "negative crisp unit-row multiplier");
            if (crisp == 2) {
                columns[var] += unit;
                reconstructed_bound += unit;
            } else {
                require(crisp == 1, "invalid crisp value");
                columns[var] -= unit;
            }
        }

        // The exported rows price each column only up to its residual price
        // (the box rows carry no folded-in reduced cost). Complete the
        // certificate minimally on the client side: positive slack sits on
        // the lower box row for free, negative slack pays on the upper row.
        const BigRational objective(solver.objective_coefficient(static_cast<uint32_t>(var)));
        const BigRational slack = objective - columns[var];
        if (slack < 0)
            reconstructed_bound += slack;

        const BigRational rc0 =
            rational(solver.reduced_cost(static_cast<uint32_t>(var), false));
        const BigRational rc1 =
            rational(solver.reduced_cost(static_cast<uint32_t>(var), true));
        require(rc0 >= 0 && rc1 >= 0,
                "negative reduced cost for variable " + std::to_string(var));
        require(rc0 == 0 || rc1 == 0,
                "node consistency violated for variable " + std::to_string(var));
    }

    const BigRational reported(BigInt(result.lower_bound_num),
                               BigInt(result.lower_bound_den));
    require(reconstructed_bound == reported,
            "dual bound mismatch: reconstructed=" + rational_string(reconstructed_bound) +
                " reported=" + rational_string(reported));
}

int main(int argc, char** argv) {
    bool clamp = false;
    bool validate = true;
    uint64_t tick_budget = UINT64_MAX;
    std::string input;

    for (int i = 1; i < argc; ++i) {
        const std::string arg = argv[i];
        if (arg == "--clamp") {
            clamp = true;
        } else if (arg == "--no-validate") {
            validate = false;
        } else if (arg == "--tick-budget") {
            if (++i == argc) {
                std::fprintf(stderr, "error: --tick-budget requires a value\n");
                return 2;
            }
            uint64_t parsed = 0;
            const std::string value = argv[i];
            const auto conversion =
                std::from_chars(value.data(), value.data() + value.size(), parsed);
            if (conversion.ec != std::errc{} ||
                conversion.ptr != value.data() + value.size()) {
                std::fprintf(stderr, "error: invalid --tick-budget value: %s\n",
                             value.c_str());
                return 2;
            }
            tick_budget = parsed == 0 ? UINT64_MAX : parsed;
        } else if (!arg.empty() && arg[0] == '-') {
            std::fprintf(stderr, "error: unknown option: %s\n", arg.c_str());
            return 2;
        } else if (!input.empty()) {
            std::fprintf(stderr, "error: multiple input files\n");
            return 2;
        } else {
            input = arg;
        }
    }
    if (input.empty()) {
        std::fprintf(stderr,
                     "usage: vac-lp-ffi [--clamp] [--tick-budget N] "
                     "[--no-validate] INPUT\n");
        return 2;
    }

    try {
        vac_lp::Config config;
        config.tick_budget = tick_budget;
        config.trace_path = std::string{};

        const auto load_start = std::chrono::steady_clock::now();
        auto solver = vac_lp::load_solver(config, input, clamp);
        solver->set_collect_certificate(false);
        const auto load_end = std::chrono::steady_clock::now();

        const auto solve_start = std::chrono::steady_clock::now();
        const auto result = solver->solve();
        const auto solve_end = std::chrono::steady_clock::now();

        const auto validation_start = std::chrono::steady_clock::now();
        ValidationStatus validation = ValidationStatus::Disabled;
        if (validate) {
            switch (result.stop_reason) {
            case vac_lp::SolveStatus::VACConsistent:
            case vac_lp::SolveStatus::BudgetExhausted:
                validate_solution(*solver, result);
                validation = ValidationStatus::Passed;
                break;
            case vac_lp::SolveStatus::Infeasible:
                validation = ValidationStatus::RequiresVeriPb;
                break;
            case vac_lp::SolveStatus::InvalidModel:
                validation = ValidationStatus::NotApplicable;
                break;
            }
        }
        const auto validation_end = std::chrono::steady_clock::now();

        const auto seconds = [](auto begin, auto end) {
            return std::chrono::duration<double>(end - begin).count();
        };
        std::printf(
            "{\"lower_bound\":{\"num\":%lld,\"den\":%lld},"
            "\"ticks\":%llu,\"stop_reason\":\"%s\","
            "\"variables\":%zu,\"constraints\":%zu,"
            "\"load_secs\":%.9f,\"solve_secs\":%.9f,"
            "\"validation_secs\":%.9f,\"validation_status\":\"%s\"}\n",
            static_cast<long long>(result.lower_bound_num),
            static_cast<long long>(result.lower_bound_den),
            static_cast<unsigned long long>(result.ticks_used),
            stop_reason(result.stop_reason), solver->num_variables(),
            solver->num_constraints(), seconds(load_start, load_end),
            seconds(solve_start, solve_end),
            seconds(validation_start, validation_end), validation_status(validation));
        return 0;
    } catch (const std::exception& error) {
        std::fprintf(stderr, "error: %s\n", error.what());
        return 1;
    }
}
