#!/usr/bin/env python3
"""Convert a MaxSAT-evaluation WCNF (2022+ format) to the LP subset vac-lp reads.

Hard clauses (`h l1 ... lk 0`) become `Σ lits >= 1`, a negative literal `-x`
contributing `-1 x` and lowering the right-hand side by one. Soft clauses
(`w l1 ... lk 0`) are relaxed: a fresh variable r carries the weight in the
objective and the row becomes `Σ lits + r >= 1`. A unit soft clause on a
negative literal needs no relaxation variable — paying w when x is true is just
`w x` in the objective — so the common MaxSAT shape adds no columns.

The result has a non-negative objective and no constant term, so its optimum is
the LP relaxation of the instance's MaxSAT optimum.
"""
import lzma
import sys

LIMIT = 1 << 62


class Reject(Exception):
    pass


def lines(path):
    return lzma.open(path, "rt") if str(path).endswith(".xz") else open(path, "rt")


def convert(src, out):
    obj = {}          # variable name -> objective coefficient
    rows = []
    nrelax = 0
    maxvar = 0

    for line in lines(src):
        if not line or line[0] == "c":
            continue
        f = line.split()
        if not f:
            continue
        if f[-1] != "0":
            raise Reject("clause does not end in 0: %r" % line[:40])
        if f[0] == "h":
            w, lits = None, f[1:-1]
        else:
            try:
                w = int(f[0])
            except ValueError:
                raise Reject("bad weight: %r" % f[0])
            if w <= 0 or w >= LIMIT:
                raise Reject("weight out of range: %d" % w)
            lits = f[1:-1]
        if not lits:
            raise Reject("empty clause")

        # A repeated literal would become a coefficient of 2, a weaker LP than
        # the clause it repeats; a clause with both x and -x always holds.
        try:
            lits = sorted(set(int(lit) for lit in lits), key=abs)
        except ValueError:
            raise Reject("bad literal in %r" % line[:40])
        if 0 in lits:
            raise Reject("zero literal")
        if len({abs(v) for v in lits}) < len(lits):
            continue

        terms, rhs = [], 1
        for v in lits:
            a = abs(v)
            maxvar = max(maxvar, a)
            if v < 0:
                terms.append((-1, "x%d" % a))
                rhs -= 1
            else:
                terms.append((1, "x%d" % a))

        if w is None:
            rows.append((terms, rhs))
        elif len(terms) == 1 and terms[0][0] == -1:
            # `w -x`: pay w exactly when x is 1.
            obj[terms[0][1]] = obj.get(terms[0][1], 0) + w
        else:
            nrelax += 1
            r = "r%d" % nrelax
            obj[r] = obj.get(r, 0) + w
            rows.append((terms + [(1, r)], rhs))

    if not obj:
        raise Reject("no soft clauses (decision instance)")
    if not rows:
        raise Reject("no hard clauses")

    names = ["x%d" % i for i in range(1, maxvar + 1)] + ["r%d" % i for i in range(1, nrelax + 1)]

    out.write("Minimize\n obj: " + " ".join("+%d %s" % (obj[v], v) for v in names if v in obj) + "\n")
    out.write("Subject To\n")
    for i, (terms, rhs) in enumerate(rows):
        out.write(" c%d: %s >= %d\n" % (i, " ".join("%+d %s" % t for t in terms), rhs))
    out.write("Bounds\n")
    for v in names:
        out.write(" 0 <= %s <= 1\n" % v)
    out.write("Binary\n")
    for i in range(0, len(names), 20):
        out.write(" " + " ".join(names[i:i + 20]) + "\n")
    out.write("End\n")


def main():
    src, dst = sys.argv[1], sys.argv[2]
    try:
        with lzma.open(dst, "wt", preset=1) as f:
            convert(src, f)
    except Reject as e:
        print("SKIP\t%s\t%s" % (src, e), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
