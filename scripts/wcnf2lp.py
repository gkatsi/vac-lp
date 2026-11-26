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
import os
import shutil
import sys
import tempfile

LIMIT = 1 << 62


class Reject(Exception):
    pass


def lines(path):
    return lzma.open(path, "rt") if str(path).endswith(".xz") else open(path, "rt")


def convert(src, out, tmpdir=None):
    """Write the LP of `src` to `out` in one pass over the input.

    The objective comes first in the LP but is known only at the end, so the
    rows and the relaxation variables' objective terms go to temporary files
    and are copied after it: memory holds only the objective coefficients of
    the original variables (from unit soft clauses), not the clauses.
    """
    xobj = {}         # original variable index -> objective coefficient
    nrows = 0
    nrelax = 0
    maxvar = 0

    with tempfile.TemporaryFile("w+t", dir=tmpdir) as rows, \
            tempfile.TemporaryFile("w+t", dir=tmpdir) as robj:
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

            # A repeated literal would become a coefficient of 2, a weaker LP
            # than the clause it repeats; a clause with both x and -x always
            # holds.
            try:
                lits = sorted(set(int(lit) for lit in lits), key=abs)
            except ValueError:
                raise Reject("bad literal in %r" % line[:40])
            if 0 in lits:
                raise Reject("zero literal")
            if len({abs(v) for v in lits}) < len(lits):
                continue

            rhs = 1
            for v in lits:
                if v < 0:
                    rhs -= 1
                    if -v > maxvar:
                        maxvar = -v
                elif v > maxvar:
                    maxvar = v
            terms = " ".join("-1 x%d" % -v if v < 0 else "+1 x%d" % v for v in lits)

            if w is None:
                pass
            elif len(lits) == 1 and lits[0] < 0:
                # `w -x`: pay w exactly when x is 1.
                xobj[-lits[0]] = xobj.get(-lits[0], 0) + w
                continue
            else:
                nrelax += 1
                robj.write(" +%d r%d" % (w, nrelax))
                terms += " +1 r%d" % nrelax
            rows.write(" c%d: %s >= %d\n" % (nrows, terms, rhs))
            nrows += 1

        if not xobj and not nrelax:
            raise Reject("no soft clauses (decision instance)")
        if not nrows:
            raise Reject("no hard clauses")

        out.write("Minimize\n obj:")
        out.write("".join(" +%d x%d" % (xobj[j], j) for j in sorted(xobj)))
        robj.seek(0)
        shutil.copyfileobj(robj, out, 1 << 20)
        out.write("\nSubject To\n")
        rows.seek(0)
        shutil.copyfileobj(rows, out, 1 << 20)

    def names():
        for i in range(1, maxvar + 1):
            yield "x%d" % i
        for i in range(1, nrelax + 1):
            yield "r%d" % i

    out.write("Bounds\n")
    for v in names():
        out.write(" 0 <= %s <= 1\n" % v)
    out.write("Binary\n")
    chunk = []
    for v in names():
        chunk.append(v)
        if len(chunk) == 20:
            out.write(" " + " ".join(chunk) + "\n")
            chunk = []
    if chunk:
        out.write(" " + " ".join(chunk) + "\n")
    out.write("End\n")


def main():
    src, dst = sys.argv[1], sys.argv[2]
    try:
        with lzma.open(dst, "wt", preset=1) as f:
            convert(src, f, os.path.dirname(os.path.abspath(dst)))
    except Reject as e:
        print("SKIP\t%s\t%s" % (src, e), file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
