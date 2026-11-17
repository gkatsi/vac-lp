#!/usr/bin/env python3
"""Shrink a random_debug.py --tables instance while a test command still
accepts it.

    wcsp_minimize.py [--timeout S] IN.wcsp OUT.wcsp -- COMMAND [ARGS...]

COMMAND is run on each candidate; `{}` in its arguments is replaced by the
candidate's path, or the path is appended when no argument contains `{}`. A
candidate is kept when COMMAND exits 0 within --timeout seconds. As with
lp_minimize.py, the test should check that the bug is still there, not merely
that the run fails:

    wcsp_minimize.py big.wcsp small.wcsp -- sh -c \\
        'VACLP_CHECK_EVERY_RUN=1 target/release-debug/vac-lp --step-rule interior {} \\
         2>&1 | grep -q "missed propagation"'

It reads only what random_debug.py --tables writes: tables with default cost
0, and `knapsackp` constraints with an empty delta-cost list. It keeps the
variables and their domains, and repeats single-step changes, taking the first
that the test accepts, until none is accepted:

  1. delete a cost function or a linear constraint;
  2. delete a tuple (its cost becomes the default, 0) or set its cost to 0;
  3. delete a weight from a linear constraint, or move its capacity one
     step towards 0.

Each candidate is written beside OUT, as OUT.try.wcsp (vac-lp reads the
format from the extension), and removed at the end.
"""
import argparse
import copy
import os
import subprocess
import sys


def parse(text):
    lines = text.split("\n")
    head = lines[0].split()
    dom = list(map(int, lines[1].split()))
    funcs, lins = [], []
    i = 2
    while i < len(lines) and lines[i].strip():
        p = lines[i].split()
        k = int(p[0])
        if "knapsackp" in p:
            q = p[1 + k + 2:]
            cap, q = int(q[0]), q[1:]
            weights = {}
            for v in map(int, p[1:1 + k]):
                m, q = int(q[0]), q[1:]
                for _ in range(m):
                    weights[(v, int(q[0]))] = int(q[1])
                    q = q[2:]
            lins.append([weights, cap])
            i += 1
        else:
            scope = list(map(int, p[1:1 + k]))
            if int(p[1 + k]) != 0:
                sys.exit("only tables with default cost 0 are supported")
            n = int(p[-1])
            table = {}
            for line in lines[i + 1:i + 1 + n]:
                a = list(map(int, line.split()))
                table[tuple(a[:-1])] = a[-1]
            funcs.append([scope, table])
            i += 1 + n
    return head[0], int(head[4]), dom, funcs, lins


def write(model, path):
    name, top, dom, funcs, lins = model
    lins = [(w, cap) for w, cap in lins if w]
    out = [f"{name} {len(dom)} {max(dom)} {len(funcs) + len(lins)} {top}",
           " ".join(map(str, dom))]
    for scope, table in funcs:
        out.append(f"{len(scope)} {' '.join(map(str, scope))} 0 {len(table)}")
        out += [" ".join(map(str, t)) + f" {c}" for t, c in table.items()]
    for weights, cap in lins:
        vs = sorted({v for v, _ in weights})
        per_var = [[(a, w) for (u, a), w in sorted(weights.items()) if u == v] for v in vs]
        params = " ".join(f"{len(p)} " + " ".join(f"{a} {w}" for a, w in p) for p in per_var)
        out.append(f"{len(vs)} {' '.join(map(str, vs))} -1 knapsackp {cap} {params} 0 0 0")
    with open(path, "w") as f:
        f.write("\n".join(out) + "\n")


def candidates(model):
    _, _, _, funcs, lins = model
    for fi in range(len(funcs)):
        yield ("delete function", fi)
    for li in range(len(lins)):
        yield ("delete linear", li)
    for fi, (_, table) in enumerate(funcs):
        for t, c in table.items():
            yield ("delete tuple", fi, t)
            if c != 0:
                yield ("zero cost", fi, t)
    for li, (weights, cap) in enumerate(lins):
        for key in weights:
            yield ("delete weight", li, key)
        if cap != 0:
            yield ("shrink capacity", li)


def apply(model, change):
    m = copy.deepcopy(model)
    funcs, lins = m[3], m[4]
    kind = change[0]
    if kind == "delete function":
        del funcs[change[1]]
    elif kind == "delete linear":
        del lins[change[1]]
    elif kind == "delete tuple":
        del funcs[change[1]][1][change[2]]
    elif kind == "zero cost":
        funcs[change[1]][1][change[2]] = 0
    elif kind == "delete weight":
        del lins[change[1]][0][change[2]]
    elif kind == "shrink capacity":
        cap = lins[change[1]][1]
        lins[change[1]][1] = cap - 1 if cap > 0 else cap + 1
    return m


def main():
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--timeout", type=float, default=10)
    ap.add_argument("input")
    ap.add_argument("output")
    ap.add_argument("command", nargs=argparse.REMAINDER)
    opts = ap.parse_args()
    command = opts.command[1:] if opts.command[:1] == ["--"] else opts.command
    if not command:
        ap.error("no test command")
    trial = opts.output + ".try.wcsp"
    if any("{}" in a for a in command):
        argv = [a.replace("{}", trial) for a in command]
    else:
        argv = command + [trial]

    def accepted(model):
        write(model, trial)
        try:
            return subprocess.run(argv, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                  timeout=opts.timeout).returncode == 0
        except subprocess.TimeoutExpired:
            return False

    with open(opts.input) as f:
        model = parse(f.read())
    if not accepted(model):
        sys.exit("the test command does not accept the input")
    steps = 0
    progress = True
    while progress:
        progress = False
        for change in candidates(model):
            candidate = apply(model, change)
            if accepted(candidate):
                model, progress = candidate, True
                steps += 1
                print(f"{steps}: {change[0]}", flush=True)
                break
    write(model, opts.output)
    os.remove(trial)
    print(f"{steps} changes; written to {opts.output}")


if __name__ == "__main__":
    main()
