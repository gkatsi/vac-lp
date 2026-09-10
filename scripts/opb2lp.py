#!/usr/bin/env python3
"""Convert a normalized OPB (pseudo-Boolean) instance to the LP subset vac-lp reads.

OPB terms are `[+-]c x<i>` or `[+-]c ~x<i>`; a negated literal ~x is substituted
as (1 - x), i.e. the coefficient is negated and subtracted from the right-hand
side. Non-linear terms (a product of several literals in one term) are rejected:
vac-lp has no linearization. Instances whose coefficients or right-hand sides do
not fit comfortably in 64-bit arithmetic are rejected as well.
"""
import lzma
import re
import sys
from pathlib import Path

LIMIT = 1 << 62  # reject anything that could overflow i64 downstream


class Reject(Exception):
    pass


TERM_RE = re.compile(r"([+-]?\d+)((?:\s+~?x\d+)+)")
LIT_RE = re.compile(r"(~?)x(\d+)")


def parse_terms(body):
    """Yield (coeff, varname) pairs, folding negated literals into the constant."""
    terms = []
    offset = 0
    pos = 0
    for m in TERM_RE.finditer(body):
        if body[pos:m.start()].strip():
            raise Reject("unparsed text: %r" % body[pos:m.start()].strip()[:40])
        pos = m.end()
        lits = LIT_RE.findall(m.group(2))
        if len(lits) != 1:
            raise Reject("non-linear term (%d literals)" % len(lits))
        coeff = int(m.group(1))
        if abs(coeff) >= LIMIT:
            raise Reject("coefficient out of range")
        neg, idx = lits[0]
        if neg:
            offset += coeff
            coeff = -coeff
        terms.append((coeff, "x" + idx))
    if body[pos:].strip():
        raise Reject("unparsed text: %r" % body[pos:].strip()[:40])
    return terms, offset


def merge(terms):
    """Collapse repeated variables; vac-lp rejects a row that names one twice."""
    acc = {}
    order = []
    for c, v in terms:
        if v not in acc:
            acc[v] = 0
            order.append(v)
        acc[v] += c
    return [(acc[v], v) for v in order if acc[v] != 0]


def fmt(terms):
    return " ".join("%+d %s" % (c, v) for c, v in terms)


def convert(src, out):
    """Stream the OPB at `src` into LP text on the file object `out`."""
    obj = None
    seen = []
    seen_set = set()
    nrows = 0
    rows = []          # buffered until the objective is known and written

    def note(vs):
        for _, v in vs:
            if v not in seen_set:
                seen_set.add(v)
                seen.append(v)

    for line in lines(src):
        line = line.strip()
        if not line or line.startswith("*"):
            continue
        if line.startswith("max:"):
            raise Reject("maximization objective")
        if line.startswith("min:"):
            terms, _ = parse_terms(line[4:].rstrip(";"))
            obj = merge(terms)
            note(obj)
            out.write("Minimize\n obj: " + fmt(obj) + "\nSubject To\n")
            for r in rows:
                out.write(r)
            rows = None
            continue
        line = line.rstrip(";").strip()
        m = re.search(r"(>=|<=|=)\s*([+-]?\d+)\s*$", line)
        if not m:
            raise Reject("no relational operator: %r" % line[:40])
        op, rhs = m.group(1), int(m.group(2))
        terms, offset = parse_terms(line[:m.start()])
        rhs -= offset
        if abs(rhs) >= LIMIT:
            raise Reject("right-hand side out of range")
        terms = merge(terms)
        if not terms:
            continue
        note(terms)
        row = " c%d: %s %s %d\n" % (nrows, fmt(terms), op, rhs)
        nrows += 1
        if rows is None:
            out.write(row)
        else:
            rows.append(row)

    if obj is None:
        raise Reject("decision instance (no objective)")
    if nrows == 0:
        raise Reject("no constraints")

    out.write("Bounds\n")
    for v in seen:
        out.write(" 0 <= %s <= 1\n" % v)
    out.write("Binary\n")
    for i in range(0, len(seen), 20):
        out.write(" " + " ".join(seen[i:i + 20]) + "\n")
    out.write("End\n")


def lines(path):
    if str(path).endswith(".xz"):
        return lzma.open(path, "rt")
    return open(path, "rt")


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
