// C++/FFI incremental-program driver for the API fuzzer (docs/FUZZING.md §3.2, §10.3).
//
// Unlike the file-based `driver.cc`, this driver replays a sequence of
// incremental API calls through the cxx bridge — the same history the Rust
// fuzzer drives in-process — and prints one canonical, caller-visible
// observation signature per solve. The fuzzer compares those signatures against
// a native Rust reference run of the same history, so any divergence in the
// caller-visible contract across the FFI boundary is caught (§5.7 extended to
// the C++ interface). It reads a compact whitespace-tokenized command stream
// rather than NDJSON so the C++ side needs no JSON parser and stays robust.
//
// Command stream (one command per line; the fuzzer's `ffi_check` writes it):
//   budget <u64>                                   solver tick budget (first line)
//   cert   <0|1>                                   set_collect_certificate
//   var    <i64 obj>                               add_variable
//   con    <i64 rhs> <0|1 eq> <n> <v c>...         add_constraint (n terms)
//   mod    <pubidx> <i64 rhs> <0|1 eq> <n> <v c>...  modify_constraint
//   dec    <pubidx> <u32 n>                        decompose_slack
//   tab    <k> <n_1>...<n_k> <pubidx>...           declare_table_group (k positions)
//   ub     <i64 num> <i64 den>                     set_upper_bound
//   ubi    <i64 num> <i64 den> <n> <v>...          set_upper_bound_with_incumbent
//   solve                                          solve
//
// Constraints are referenced by public insertion index (`pubidx`), the order in
// which `con` commands ran, exactly as the Rust executor tracks them. Every
// command after `budget` is one action; the 1-based action counter is reported
// on error so it lines up with the fuzzer's action index.
//
// Output (stdout), one line each:
//   S status=<s>;lb=<n>/<d>;ticks=<t>;vars=<nv>;cons=<nc>;fixed=<..>;events=<..>
//   E <action_index> <message>        an FFI call threw (API misuse)
//   ffi: pass solves=<k>              final verdict (run_isolated vocabulary)
//   ffi: fail <KIND>: <message>       driver-level failure

#include "vac-lp/src/ffi.rs.h"

#include <cstdint>
#include <cstdio>
#include <exception>
#include <fstream>
#include <sstream>
#include <string>
#include <vector>

using namespace vac_lp;

namespace {

// The SolveStatus discriminants, matching the `#[repr(u8)]` on the bridge enum
// so the Rust reference and this driver format identical status codes.
int status_code(SolveStatus status) {
    switch (status) {
    case SolveStatus::VACConsistent:
        return 0;
    case SolveStatus::BudgetExhausted:
        return 1;
    case SolveStatus::Infeasible:
        return 4;
    case SolveStatus::InvalidModel:
        return 5;
    }
    return -1;
}

// One caller-visible observation signature for a completed solve. Every field is
// read from the same bridge accessors the file driver uses, and formatted
// byte-for-byte the way the Rust reference does, so the two are compared as
// plain strings.
std::string solve_signature(const Solver& solver, const SolveResult& result) {
    std::ostringstream out;
    out << "status=" << status_code(result.stop_reason) << ";lb="
        << static_cast<long long>(result.lower_bound_num) << "/"
        << static_cast<long long>(result.lower_bound_den) << ";ticks="
        << static_cast<unsigned long long>(result.ticks_used) << ";vars="
        << solver.num_variables() << ";cons=" << solver.num_constraints()
        << ";fixed=";
    const size_t fixed = solver.num_fixed_literals();
    for (size_t i = 0; i < fixed; ++i) {
        const Fixing fixing = solver.fixed_literal(i);
        if (i != 0)
            out << ",";
        out << fixing.var << ":" << (fixing.value ? 1 : 0);
    }
    out << ";events=";
    const size_t events = solver.num_events();
    for (size_t i = 0; i < events; ++i) {
        const FixingEvent event = solver.event(i);
        if (i != 0)
            out << ",";
        out << event.var << ":" << (event.value ? 1 : 0) << ":"
            << static_cast<int>(event.kind == FixingKind::ReducedCost ? 1 : 0)
            << ":" << event.group << ":" << event.unit_row;
    }
    return out.str();
}

// A parsed command line: the leading keyword plus the remaining tokens.
struct Command {
    std::string keyword;
    std::istringstream rest;
};

template <typename T>
bool read(std::istringstream& in, T& value) {
    return static_cast<bool>(in >> value);
}

// Read `n` (variable, coefficient) pairs into parallel slices.
bool read_terms(std::istringstream& in, uint32_t count, std::vector<uint32_t>& vars,
                std::vector<int64_t>& coeffs) {
    vars.clear();
    coeffs.clear();
    for (uint32_t i = 0; i < count; ++i) {
        uint32_t var;
        int64_t coeff;
        if (!read(in, var) || !read(in, coeff))
            return false;
        vars.push_back(var);
        coeffs.push_back(coeff);
    }
    return true;
}

} // namespace

int main(int argc, char** argv) {
    if (argc != 2) {
        std::fprintf(stderr, "usage: vac-lp-api-ffi PROGRAM\n");
        return 2;
    }
    std::ifstream input(argv[1]);
    if (!input) {
        std::printf("ffi: fail DriverInput: cannot open %s\n", argv[1]);
        return 1;
    }

    std::string line;
    if (!std::getline(input, line)) {
        std::printf("ffi: fail DriverInput: empty program\n");
        return 1;
    }
    uint64_t budget = 0;
    {
        std::istringstream header(line);
        std::string keyword;
        if (!(header >> keyword) || keyword != "budget" || !(header >> budget)) {
            std::printf("ffi: fail DriverInput: expected a budget header\n");
            return 1;
        }
    }

    Config config;
    config.tick_budget = budget;
    config.trace_path = std::string{};

    try {
        auto solver = new_solver(config);
        std::vector<uint32_t> public_ids;
        std::vector<uint32_t> vars;
        std::vector<int64_t> coeffs;
        size_t solves = 0;
        // The header consumed action 0; the first command is action 1, matching
        // the fuzzer's 1-based action index.
        size_t action_index = 0;

        while (std::getline(input, line)) {
            std::istringstream in(line);
            std::string keyword;
            if (!(in >> keyword))
                continue; // blank line
            ++action_index;

            try {
                if (keyword == "cert") {
                    int enabled;
                    if (!read(in, enabled))
                        throw std::runtime_error("cert needs a flag");
                    solver->set_collect_certificate(enabled != 0);
                } else if (keyword == "var") {
                    int64_t objective;
                    if (!read(in, objective))
                        throw std::runtime_error("var needs an objective");
                    solver->add_variable(objective);
                } else if (keyword == "con") {
                    int64_t rhs;
                    int eq;
                    uint32_t n;
                    if (!read(in, rhs) || !read(in, eq) || !read(in, n) ||
                        !read_terms(in, n, vars, coeffs))
                        throw std::runtime_error("malformed con");
                    const uint32_t id = solver->add_constraint(
                        rust::Slice<const uint32_t>(vars.data(), vars.size()),
                        rust::Slice<const int64_t>(coeffs.data(), coeffs.size()), rhs,
                        eq != 0);
                    public_ids.push_back(id);
                } else if (keyword == "mod") {
                    size_t pubidx;
                    int64_t rhs;
                    int eq;
                    uint32_t n;
                    if (!read(in, pubidx) || !read(in, rhs) || !read(in, eq) ||
                        !read(in, n) || !read_terms(in, n, vars, coeffs))
                        throw std::runtime_error("malformed mod");
                    if (pubidx >= public_ids.size())
                        throw std::runtime_error("mod references an unknown constraint");
                    solver->modify_constraint(
                        public_ids[pubidx],
                        rust::Slice<const uint32_t>(vars.data(), vars.size()),
                        rust::Slice<const int64_t>(coeffs.data(), coeffs.size()), rhs,
                        eq != 0);
                } else if (keyword == "dec") {
                    size_t pubidx;
                    uint32_t n;
                    if (!read(in, pubidx) || !read(in, n))
                        throw std::runtime_error("malformed dec");
                    if (pubidx >= public_ids.size())
                        throw std::runtime_error("dec references an unknown constraint");
                    solver->decompose_slack(public_ids[pubidx], n);
                } else if (keyword == "tab") {
                    size_t positions;
                    if (!read(in, positions))
                        throw std::runtime_error("malformed tab");
                    std::vector<uint32_t> sizes(positions);
                    size_t total = 0;
                    for (auto& size : sizes) {
                        if (!read(in, size))
                            throw std::runtime_error("malformed tab sizes");
                        total += size;
                    }
                    std::vector<uint32_t> rows(total);
                    for (auto& row : rows) {
                        size_t pubidx;
                        if (!read(in, pubidx))
                            throw std::runtime_error("malformed tab rows");
                        if (pubidx >= public_ids.size())
                            throw std::runtime_error("tab references an unknown constraint");
                        row = public_ids[pubidx];
                    }
                    solver->declare_table_group(
                        rust::Slice<const uint32_t>(rows.data(), rows.size()),
                        rust::Slice<const uint32_t>(sizes.data(), sizes.size()));
                } else if (keyword == "ub") {
                    int64_t num, den;
                    if (!read(in, num) || !read(in, den))
                        throw std::runtime_error("malformed ub");
                    solver->set_upper_bound(num, den);
                } else if (keyword == "ubi") {
                    int64_t num, den;
                    size_t n;
                    if (!read(in, num) || !read(in, den) || !read(in, n))
                        throw std::runtime_error("malformed ubi");
                    std::vector<uint32_t> incumbent(n);
                    for (size_t i = 0; i < n; ++i)
                        if (!read(in, incumbent[i]))
                            throw std::runtime_error("malformed ubi incumbent");
                    solver->set_upper_bound_with_incumbent(
                        num, den, rust::Slice<const uint32_t>(incumbent.data(), incumbent.size()));
                } else if (keyword == "solve") {
                    const SolveResult result = solver->solve();
                    std::printf("S %s\n", solve_signature(*solver, result).c_str());
                    ++solves;
                } else {
                    throw std::runtime_error("unknown command: " + keyword);
                }
            } catch (const std::exception& error) {
                // An API-misuse rejection is a caller-visible outcome, not a
                // driver failure: report which action threw and stop, the way
                // the reference run stops at the matching native error.
                std::printf("E %zu %s\n", action_index, error.what());
                std::printf("ffi: pass solves=%zu\n", solves);
                return 0;
            }
        }

        std::printf("ffi: pass solves=%zu\n", solves);
        return 0;
    } catch (const std::exception& error) {
        std::printf("ffi: fail DriverError: %s\n", error.what());
        return 1;
    }
}
