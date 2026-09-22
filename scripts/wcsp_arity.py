#!/usr/bin/env python3
"""Survey evalgm .wcsp instances: variables, max domain, cost functions by arity.

Emits one TSV line per instance:
  path  nvar  maxdom  nctr  n_ar1  n_ar2  n_ar3  n_ar4plus  n_special  bytes
"""
import lzma
import os
import sys


def tokens(path):
    op = lzma.open if path.endswith(".xz") else open
    with op(path, "rt", errors="replace") as fh:
        for line in fh:
            for tok in line.split():
                yield tok


def survey(path):
    it = tokens(path)
    name = next(it)
    nvar = int(next(it))
    maxdom = int(next(it))
    nctr = int(next(it))
    _ub = next(it)
    doms = [int(next(it)) for _ in range(nvar)]
    counts = {1: 0, 2: 0, 3: 0, "4+": 0, "special": 0}
    for _ in range(nctr):
        arity = int(next(it))
        if arity < 0:
            # shared/soft global function: -arity then vars then a keyword
            counts["special"] += 1
            return nvar, maxdom, nctr, counts, True
        for _ in range(arity):
            next(it)
        next(it)  # default cost
        ntup = int(next(it))
        if arity == 0:
            # arity-0 constraint: the "ntup" slot already consumed is the cost
            continue
        for _ in range(ntup * (arity + 1)):
            next(it)
        key = arity if arity <= 3 else "4+"
        counts[key] += 1
    return nvar, maxdom, nctr, counts, False


def main():
    root = sys.argv[1]
    out = sys.stdout
    for dirpath, _dirnames, filenames in os.walk(root):
        for fn in sorted(filenames):
            if not (fn.endswith(".wcsp") or fn.endswith(".wcsp.xz")):
                continue
            p = os.path.join(dirpath, fn)
            size = os.path.getsize(p)
            try:
                nvar, maxdom, nctr, c, trunc = survey(p)
            except Exception as e:  # noqa: BLE001
                out.write(f"{p}\tERR\t{type(e).__name__}: {e}\n")
                out.flush()
                continue
            out.write(
                f"{p}\t{nvar}\t{maxdom}\t{nctr}\t{c[1]}\t{c[2]}\t{c[3]}\t{c['4+']}"
                f"\t{c['special']}\t{size}\t{'TRUNC' if trunc else 'OK'}\n"
            )
            out.flush()


if __name__ == "__main__":
    main()
