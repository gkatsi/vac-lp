#!/usr/bin/env python3
"""Run vac-lp on random small 0/1 LPs under several flag sets, and fail on
anything a debug assertion, a hang, or a brute-forced optimum can catch.

    random_debug.py --binary BIN [--binary BIN ...] [--seed N]
                    [--max-seconds S] [--runs N] [--failures DIR]
                    [--clausal | --tables]

Meant for a build with debug assertions and overflow checks (the
`release-debug` profile), on each backend:

    cargo build --profile release-debug -p vac-lp --bin vac-lp
    cargo build --profile release-debug --no-default-features \\
        --target-dir target/rational -p vac-lp --bin vac-lp
    scripts/random_debug.py --binary target/release-debug/vac-lp \\
        --binary target/rational/release-debug/vac-lp --max-seconds 600

The API fuzzer (tools/api-fuzz) drives the incremental interface but never
the command-line options, so this covers what it does not: cut modes, the
knapsack step, quiet rows, restarts, nested rows, a seeded queue order,
perturbation, the step rules, and an upper bound (reduced-cost fixing). Each
instance runs under every flag set in CONFIGS on every binary, each with a
tick budget (--ticks). A run fails when it

  - exits non-zero (a panic, a debug assertion, an overflow);
  - takes longer than --timeout seconds, which a run that charges its ticks
    cannot do inside the budget, so a loop that charges none (a timeout under
    VACLP_CHECK_EVERY_RUN in the first retry goes on to the second);
  - runs out of ticks on a feasible instance, again with ten times the
    budget, and again with SLOW_FACTOR (100) times the budget: a run that
    learns rows or takes steps without end;
  - reports a lower bound above the integer optimum, found by enumeration;
  - reports the instance infeasible when an assignment satisfies it.

Every run sets VACLP_CHECK_EVERY_RUN, so a debug build checks after each
propagator run, not only at the end of each pass, that no row is left with a
conflict or a forcing that propagation missed (`--no-check-every-run` keeps
the end-of-pass check only). Running out of ticks on an infeasible instance is
not a failure. Without an upper bound VAC cannot stop
on every infeasible LP: its propagation detects integer infeasibility, not LP
infeasibility, and where it cannot refute the instance the dual is unbounded
(as under --pure-lp, which skips the propagation at the root). The solver
stops once the bound passes the objective's range over the box, but a dual
can also approach a value below it and never get there. A bound below the optimum is not a failure either,
so this checks soundness only in
the direction enumeration can refute; certifying a bound is VeriPB's job
(`--prooflog`). Each failure is saved as DIR/<seed>-<i>.lp with a .txt
beside it holding the binary, the flags, and the tail of stderr; shrink it
with scripts/lp_minimize.py. Exits 1 when any run failed.

A run that runs out of ticks on a feasible instance but finishes under the
larger budget is *slow*, not failed: it is printed as SLOW, counted, and
saved as DIR/slow-<seed>-<i>.lp with a .txt naming the flags and the ticks it
took, and the exit status ignores it. The budget measures how long a run is
allowed to be, which these instances do not settle: some small models need
10^7 ticks or more of finite learning, more with --slack-literals, and
failing on them made the job red on runs nobody could fix (docs/DEBUGGING.md,
"Slow runs"). What stays a failure is a run that does not end. The first retry
(ten times the budget) runs as the first run did; the second runs without
VACLP_CHECK_EVERY_RUN, which charges no ticks but can make a run a hundred
times slower. Each retry has ten times the --timeout.

--tables generates small weighted CSPs instead (.wcsp, read as their local
polytope, with the cost functions declared as tables) and adds hard linear
constraints over their values (toulbar2's `knapsackp`), so the table
propagator runs beside general inequalities; TABLE_CONFIGS run on them too.
A failing .wcsp is not an LP file; shrink it with scripts/wcsp_minimize.py.
"""
import argparse
import itertools
import json
import os
import random
import subprocess
import sys
import time
from fractions import Fraction

CONFIGS = [
    [],
    ["--cut-mode", "always"],
    ["--cut-mode", "retry"],
    ["--cut-mode", "restart"],
    ["--cut-mode", "always", "--knapsack"],
    ["--knapsack"],
    ["--no-quiet-rows"],
    ["--no-restart"],
    ["--no-nested-rows"],
    ["--no-queue-seed"],
    ["--queue-seed", "2", "--no-queue-vary-on-stall"],
    ["--queue-random-pick"],
    ["--perturb-on-stall", "3"],
    ["--perturb-on-stall", "3", "--perturb-mode", "both", "--perturb-grid", "2"],
    ["--perturb-on-stall", "3", "--perturb-mode", "both", "--cut-mode", "always"],
    ["--queue-random-pick", "--no-queue-vary-on-stall"],
    ["--queue-adaptive"],
    ["--pure-lp", "--verify-dual"],
    ["--step-rule", "interior"],
    ["--no-watched-clauses"],
    ["--no-watched-clauses", "--cut-mode", "always", "--step-rule", "interior"],
    ["--perturb-each-level", "100"],
    ["--perturb-on-stall", "6", "--perturb-average"],
    ["--perturb-on-stall", "6", "--perturb-mode", "both", "--perturb-average", "--cut-mode", "always"],
    # Minimization `step` and slack literals are the defaults; their ablations.
    ["--cut-mode", "always", "--cut-minimize", "off"],
    ["--cut-mode", "always", "--no-slack-literals"],
    ["--cut-mode", "always", "--cut-minimize", "off", "--no-slack-literals"],
    ["--cut-mode", "retry", "--cut-minimize", "final"],
    ["--perturb-on-stall", "3", "--perturb-mode", "both", "--cut-mode", "always", "--no-slack-literals"],
    ["--pure-lp", "--verify-dual", "--perturb-on-stall", "6", "--perturb-average"],
    ["--perturb-each-level", "400", "--step-rule", "interior", "--cut-mode", "always"],
    ["--step-rule", "first"],
    ["--step-rule", "interior", "--cut-mode", "always", "--knapsack"],
    ["--pure-lp", "--verify-dual", "--step-rule", "interior"],
    ["--step-rule", "random"],
    ["--step-rule", "random", "--step-random-power", "1", "--cut-mode", "always", "--knapsack"],
    ["--pure-lp", "--verify-dual", "--step-rule", "random"],
    # UB is replaced by the optimum plus one, which leaves the optimum
    # strictly better than the incumbent: reduced-cost fixing runs, and a
    # bound above the optimum or an infeasible verdict is still wrong.
    ["--upper-bound", "UB"],
    ["--upper-bound", "UB", "--no-watched-clauses"],
    ["--upper-bound", "UB", "--step-rule", "interior"],
    ["--upper-bound", "UB", "--step-rule", "random", "--perturb-on-stall", "3"],
    ["--upper-bound", "UB", "--perturb-each-level", "100"],
    ["--upper-bound", "UB", "--perturb-on-stall", "6", "--perturb-mode", "both", "--perturb-average"],
    ["--upper-bound", "UB", "--perturb-on-stall", "3", "--perturb-mode", "both"],
    ["--upper-bound", "UB", "--perturb-on-stall", "3", "--perturb-mode", "both", "--perturb-grid", "2"],
]

# Run on --tables instances besides CONFIGS.
TABLE_CONFIGS = [
    ["--no-tables"],
    ["--no-tables", "--cut-mode", "always"],
    ["--no-binary-tables"],
    ["--table-cover"],
    ["--table-cover", "--cut-mode", "always"],
    ["--no-table-bitsets"],
    ["--no-derived-tables"],
    ["--no-derived-tables", "--cut-mode", "always"],
]


def generate(rng):
    """A random instance: (objective, rows), rows as (terms, op, rhs)."""
    nv = rng.randint(3, 12)
    wide = rng.random() < 0.3  # larger coefficients reach knapsack and cuts
    obj = [rng.choice([0] + list(range(1, 10)) * 3 + list(range(-5, 0))) for _ in range(nv)]
    rows = []
    for _ in range(rng.randint(1, 8)):
        k = rng.randint(2, min(nv, 6))
        vs = rng.sample(range(nv), k)
        top = 20 if wide else 3
        cs = [rng.choice([1, 1, 2, rng.randint(1, top)]) * (1 if rng.random() < 0.8 else -1)
              for _ in vs]
        lo = sum(min(c, 0) for c in cs)
        hi = sum(max(c, 0) for c in cs)
        op = rng.choices([">=", "<=", "="], weights=[6, 2, 1])[0]
        rhs = rng.randint(lo, hi)
        if op == ">=" and rhs == lo:
            rhs = min(hi, lo + 1)
        rows.append((list(zip(cs, vs)), op, rhs))
    return obj, rows


def generate_clausal(rng):
    """A random instance made mostly of clauses (unit coefficients, degree 1
    once negated literals are counted), with a few general rows beside them."""
    nv = rng.randint(3, 12)
    obj = [rng.choice([0] + list(range(1, 10)) * 3 + list(range(-5, 0))) for _ in range(nv)]
    rows = []
    for _ in range(rng.randint(2, 12)):
        k = rng.randint(1, min(nv, 5))
        vs = rng.sample(range(nv), k)
        if rng.random() < 0.8:
            cs = [1 if rng.random() < 0.6 else -1 for _ in vs]
            rows.append((list(zip(cs, vs)), ">=", 1 - sum(c < 0 for c in cs)))
        else:
            cs = [rng.choice([1, 2, 3]) * (1 if rng.random() < 0.8 else -1) for _ in vs]
            lo = sum(min(c, 0) for c in cs)
            hi = sum(max(c, 0) for c in cs)
            op = rng.choices([">=", "<=", "="], weights=[6, 2, 1])[0]
            rows.append((list(zip(cs, vs)), op, rng.randint(lo, hi)))
    return obj, rows


def generate_tables(rng):
    """A random weighted CSP with hard linear constraints: (text, optimum),
    the optimum None when no assignment is allowed."""
    top = 1000
    n = rng.randint(2, 5)
    dom = [rng.randint(2, 3) for _ in range(n)]
    cost = lambda: top if rng.random() < 0.08 else rng.randint(0, 9)
    functions = []  # (scope, {tuple: cost})
    for v in range(n):
        if rng.random() < 0.5:
            functions.append(([v], {(a,): cost() for a in range(dom[v])}))
    for _ in range(rng.randint(1, 4)):
        scope = rng.sample(range(n), 3 if n >= 3 and rng.random() < 0.25 else 2)
        tuples = itertools.product(*(range(dom[v]) for v in scope))
        functions.append((scope, {t: cost() for t in tuples}))
    linear = []  # ({(v, a): weight}, capacity)
    for _ in range(rng.randint(1, 4)):
        weights = {}
        for v in rng.sample(range(n), rng.randint(1, min(n, 4))):
            for a in rng.sample(range(dom[v]), rng.randint(1, dom[v] - 1)):
                weights[(v, a)] = rng.choice([-3, -2, -1, 1, 1, 2, 3, 4])
        vs = sorted({v for v, _ in weights})
        lo = sum(min([0] + [w for (u, _), w in weights.items() if u == v]) for v in vs)
        hi = sum(max([0] + [w for (u, _), w in weights.items() if u == v]) for v in vs)
        linear.append((weights, rng.randint(lo + 1, hi) if hi > lo else hi))

    lines = [f"random {n} {max(dom)} {len(functions) + len(linear)} {top}",
             " ".join(map(str, dom))]
    for scope, table in functions:
        lines.append(f"{len(scope)} {' '.join(map(str, scope))} 0 {len(table)}")
        lines += [" ".join(map(str, t)) + f" {c}" for t, c in table.items()]
    for weights, capacity in linear:
        vs = sorted({v for v, _ in weights})
        per_var = [[(a, w) for (u, a), w in sorted(weights.items()) if u == v] for v in vs]
        params = " ".join(f"{len(p)} " + " ".join(f"{a} {w}" for a, w in p) for p in per_var)
        lines.append(f"{len(vs)} {' '.join(map(str, vs))} -1 knapsackp {capacity} {params} 0 0 0")

    best = None
    for x in itertools.product(*(range(d) for d in dom)):
        total = sum(table[tuple(x[v] for v in scope)] for scope, table in functions)
        if total >= top:
            continue
        if all(sum(w for (v, a), w in weights.items() if x[v] == a) >= capacity
               for weights, capacity in linear):
            best = total if best is None else min(best, total)
    return "\n".join(lines) + "\n", best


def write_lp(obj, rows):
    nv = len(obj)
    term = lambda c, j: f"{'+' if c >= 0 else '-'} {abs(c)} x{j}"
    s = "Minimize\n obj: " + " ".join(term(c, j) for j, c in enumerate(obj)) + "\n"
    s += "Subject To\n"
    for i, (t, op, rhs) in enumerate(rows):
        s += f" c{i}: " + " ".join(term(c, j) for c, j in t) + f" {op} {rhs}\n"
    s += "Bounds\n" + "".join(f" 0 <= x{j} <= 1\n" for j in range(nv)) + "End\n"
    return s


def optimum(obj, rows):
    """The integer optimum, or None when no 0/1 assignment is feasible."""
    best = None
    for x in itertools.product((0, 1), repeat=len(obj)):
        ok = True
        for t, op, rhs in rows:
            lhs = sum(c * x[j] for c, j in t)
            if (op == ">=" and lhs < rhs) or (op == "<=" and lhs > rhs) or (op == "=" and lhs != rhs):
                ok = False
                break
        if ok:
            v = sum(c * xj for c, xj in zip(obj, x))
            best = v if best is None else min(best, v)
    return best


# The retry budgets of a run that runs out of ticks on a feasible instance:
# CHECKED_FACTOR with the environment unchanged, then SLOW_FACTOR without
# VACLP_CHECK_EVERY_RUN.
CHECKED_FACTOR = 10
SLOW_FACTOR = 100


def check(binary, flags, path, opt, ticks, timeout, env, retry=2):
    """(None, "", ticks) when the run is fine, ("slow", "", ticks) when it
    finishes only under the retry budget, else a one-line description of the
    failure, the tail of stderr, and None."""
    cmd = [binary, "--quiet", "--output-format", "json", "--tick-budget", str(ticks),
           *flags, path]
    try:
        p = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout, env=env)
    except subprocess.TimeoutExpired:
        # The first retry keeps VACLP_CHECK_EVERY_RUN, which can make a long
        # run a hundred times slower: a timeout there is the check's, so the
        # last retry, without it, decides.
        if retry == 1 and "VACLP_CHECK_EVERY_RUN" in env:
            env = {k: v for k, v in env.items() if k != "VACLP_CHECK_EVERY_RUN"}
            return check(binary, flags, path, opt, ticks * SLOW_FACTOR // CHECKED_FACTOR,
                         timeout * 10, env, retry=0)
        return f"timeout after {timeout}s", "", None
    if p.returncode != 0:
        return f"exit {p.returncode}", p.stderr, None
    try:
        out = json.loads(p.stdout)
        lb = Fraction(out["lower_bound"]["num"], out["lower_bound"]["den"])
    except (ValueError, KeyError) as e:
        return f"unreadable output ({e})", p.stdout[-2000:] + p.stderr, None
    if out.get("stop_reason") == "infeasible":
        if opt is not None:
            return f"reported infeasible, optimum is {opt}", p.stderr, None
    elif opt is not None and lb > opt:
        return f"lower bound {lb} above the optimum {opt}", p.stderr, None
    if out.get("stop_reason") == "budget-exhausted" and opt is not None:
        # A slow run finishes under the larger budget; one that learns or
        # steps without end does not.
        if retry == 2:
            what, stderr, took = check(binary, flags, path, opt, ticks * CHECKED_FACTOR,
                                       timeout * 10, env, retry=1)
            return what or "slow", stderr, took
        if retry == 1:
            env = {k: v for k, v in env.items() if k != "VACLP_CHECK_EVERY_RUN"}
            return check(binary, flags, path, opt, ticks * SLOW_FACTOR // CHECKED_FACTOR,
                         timeout * 10, env, retry=0)
        return f"ran out of {ticks} ticks on a feasible instance", p.stderr, None
    return None, "", out.get("ticks")


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    ap.add_argument("--binary", action="append", required=True,
                    help="vac-lp binary to run (repeatable)")
    ap.add_argument("--seed", type=int, default=0)
    ap.add_argument("--runs", type=int, default=10**9, help="instances to generate")
    ap.add_argument("--max-seconds", type=float, default=600,
                    help="stop generating after this long (default 600)")
    ap.add_argument("--ticks", type=int, default=10**7,
                    help="tick budget per run (default 10^7, about a second)")
    ap.add_argument("--timeout", type=float, default=30, help="seconds per run (default 30)")
    ap.add_argument("--failures", default="target/random-debug-failures")
    ap.add_argument("--flags", default="",
                    help="extra flags appended to every configuration")
    kind = ap.add_mutually_exclusive_group()
    kind.add_argument("--clausal", action="store_true",
                      help="generate instances made mostly of clauses")
    kind.add_argument("--tables", action="store_true",
                      help="generate weighted CSPs with linear constraints")
    ap.add_argument("--no-check-every-run", action="store_true",
                    help="check for missed propagation at the end of each pass only")
    opts = ap.parse_args()
    env = dict(os.environ)
    if not opts.no_check_every_run:
        env["VACLP_CHECK_EVERY_RUN"] = "1"

    for b in opts.binary:
        v = subprocess.run([b, "--version"], capture_output=True, text=True).stdout.strip()
        print(f"{b}: {v}", flush=True)
    os.makedirs(opts.failures, exist_ok=True)
    rng = random.Random(opts.seed)
    ext = ".wcsp" if opts.tables else ".lp"
    configs = CONFIGS + TABLE_CONFIGS if opts.tables else CONFIGS
    path = os.path.join(opts.failures, f"current-{opts.seed}{ext}")
    start, failures, slow, runs, i = time.monotonic(), 0, 0, 0, 0
    while i < opts.runs and time.monotonic() - start < opts.max_seconds:
        if opts.tables:
            text, opt = generate_tables(rng)
        else:
            obj, rows = (generate_clausal if opts.clausal else generate)(rng)
            text, opt = write_lp(obj, rows), optimum(obj, rows)
        with open(path, "w") as f:
            f.write(text)
        for b in opts.binary:
            for flags in configs:
                if "UB" in flags:
                    if opt is None:
                        continue
                    flags = [str(opt + 1) if f == "UB" else f for f in flags]
                flags = list(flags) + opts.flags.split()
                runs += 1
                what, stderr, took = check(b, flags, path, opt, opts.ticks, opts.timeout, env)
                if what is None:
                    continue
                if what == "slow":
                    slow += 1
                    stem = os.path.join(opts.failures, f"slow-{opts.seed}-{i}")
                    with open(stem + ext, "w") as f:
                        f.write(text)
                    with open(stem + ".txt", "a") as f:
                        f.write(f"{b} {' '.join(flags)}: {took} ticks\n")
                    print(f"SLOW {stem}{ext}: {b} {' '.join(flags)}: {took} ticks", flush=True)
                    continue
                failures += 1
                stem = os.path.join(opts.failures, f"{opts.seed}-{i}")
                with open(stem + ext, "w") as f:
                    f.write(text)
                with open(stem + ".txt", "a") as f:
                    f.write(f"{b} {' '.join(flags)}: {what}\n{stderr[-3000:]}\n")
                print(f"FAIL {stem}{ext}: {b} {' '.join(flags)}: {what}", flush=True)
        i += 1
    os.remove(path)
    print(f"{i} instances, {runs} runs, {failures} failures, {slow} slow "
          f"in {time.monotonic() - start:.0f}s (seed {opts.seed})", flush=True)
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
