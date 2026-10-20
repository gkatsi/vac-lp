#!/usr/bin/env python3
"""Shrink an LP file while a test command still accepts it (delta debugging).

    lp_minimize.py [options] IN.lp[.xz] OUT.lp -- COMMAND [ARGS...]

COMMAND is run on each candidate; `{}` in its arguments is replaced by the
candidate's path, or the path is appended when no argument contains `{}`. A
candidate is kept when COMMAND exits 0 within --timeout seconds, so the test
is any shell predicate. Wrap anything longer than one command in `sh -c`:

    # a debug assertion still fires
    lp_minimize.py big.lp small.lp -- sh -c \\
        'target/debug/vac-lp --clamp {} 2>&1 | grep -q "was quiet but deduced"'
    # two builds still disagree on the bound
    lp_minimize.py big.lp small.lp -- sh -c \\
        'test "$(A --clamp {} | grep "^Lower bound")" != "$(B --clamp {} | grep "^Lower bound")"'

The input must be accepted as it is (checked first). Passes, repeated until
none shrinks the instance further:

  1. delete rows, in chunks that halve down to single rows (ddmin);
  2. delete terms from rows, moving a term's largest contribution onto the
     right-hand side so a `>=` row is not made easier to satisfy at random;
  3. shrink row coefficients and right-hand sides towards 1 and 0;
  4. shrink objective coefficients towards 1;
  5. with --drop-columns, delete columns that are in no row.

Columns in no row are kept by default: removing one renumbers the columns
after it, and vac-lp's trajectory (row and column order, ties) often depends on
that, so the failure can disappear for no reason related to it. Row names and
order are kept for the same reason; a deleted row leaves the others' positions
shifted, which is unavoidable.

The best candidate so far is written to OUT after every improvement, so an
interrupted run keeps its progress. Reads the LP subset vac-lp writes and
reads: one objective, `name: terms op rhs` rows (a row may span lines),
Bounds, Binary/Generals, End. Integer coefficients only.
"""
import argparse
import lzma
import os
import re
import subprocess
import sys
import tempfile

TERM = re.compile(r"([+-]?)\s*(\d*)\s*([A-Za-z_][\w.\[\]#]*)")
REL = re.compile(r"(<=|>=|=<|=>|=|<|>)\s*([+-]?\d+)\s*$")


class Lp:
    def __init__(self):
        self.sense = "Minimize"
        self.obj_name = None
        self.obj = []          # [(coef, var)]
        self.rows = []         # [(name or None, [(coef, var)], op, rhs)]
        self.bounds = []       # lines
        self.ints = []         # (header, [names])
        self.columns = []      # every column, in order of first appearance

    def text(self, keep_columns):
        used = {v for _, t, _, _ in self.rows for _, v in t}
        cols = [v for v in self.columns if keep_columns or v in used]
        live = set(cols)
        obj = [(c, v) for c, v in self.obj if v in live]
        out = [self.sense]
        prefix = f" {self.obj_name}:" if self.obj_name else ""
        out.append(prefix + " " + (terms(obj) if obj else f"0 {cols[0]}" if cols else "0"))
        out.append("Subject To")
        for name, t, op, rhs in self.rows:
            out.append(f" {name + ': ' if name else ''}{terms(t)} {op} {rhs}")
        bounds = [b for b in self.bounds if bound_var(b) in live]
        if bounds:
            out.append("Bounds")
            out += bounds
        for header, names in self.ints:
            names = [n for n in names if n in live]
            if names:
                out.append(header)
                out.append(" " + " ".join(names))
        out.append("End")
        return "\n".join(out) + "\n"


def terms(t):
    return " ".join(f"{'+' if c >= 0 else '-'}{abs(c)} {v}" for c, v in t)


def bound_var(line):
    m = re.search(r"[A-Za-z_][\w.\[\]#]*", re.sub(r"(?i)\b(inf|infinity|free)\b", "", line))
    return m.group(0) if m else None


def parse_terms(s):
    out = []
    for sign, num, var in TERM.findall(s):
        c = int(num) if num else 1
        out.append((-c if sign == "-" else c, var))
    return out


def parse(path):
    f = lzma.open(path, "rt") if path.endswith(".xz") else open(path)
    lp, section, pending, obj_lines = Lp(), None, "", []
    seen = set()

    def note(v):
        if v not in seen:
            seen.add(v)
            lp.columns.append(v)

    for raw in f:
        line = raw.strip()
        low = line.lower()
        if not line or line.startswith("\\"):
            continue
        if low.split()[0] in ("minimize", "maximize"):
            lp.sense, section = line.split()[0], "obj"
        elif low.startswith("subject to") or low == "st" or low.startswith("st "):
            section = "rows"
        elif low.split()[0] == "bounds":
            section = "bounds"
        elif low.split()[0] in ("binary", "binaries", "general", "generals"):
            lp.ints.append((line.split()[0], []))
            section = "ints"
        elif low == "end":
            break
        elif section == "obj":
            obj_lines.append(line)
        elif section == "rows":
            pending = (pending + " " + line).strip()
            m = REL.search(pending)
            if m:
                body = pending[:m.start()]
                name = None
                if ":" in body:
                    name, body = (x.strip() for x in body.split(":", 1))
                t = parse_terms(body)
                for _, v in t:
                    note(v)
                lp.rows.append((name, t, m.group(1), int(m.group(2))))
                pending = ""
        elif section == "bounds":
            lp.bounds.append(" " + line)
            if bound_var(line):
                note(bound_var(line))
        elif section == "ints":
            lp.ints[-1][1].extend(line.split())
    obj = " ".join(obj_lines)
    if ":" in obj:
        lp.obj_name, obj = (x.strip() for x in obj.split(":", 1))
    lp.obj = [(c, v) for c, v in parse_terms(obj) if c != 0]
    # Column order as vac-lp sees it: objective first, then rows.
    lp.columns = list(dict.fromkeys([v for _, v in lp.obj] + lp.columns))
    if pending:
        sys.exit(f"unterminated row: {pending[:80]}")
    return lp


class Tester:
    def __init__(self, cmd, timeout, out, keep_columns, workdir):
        self.cmd, self.timeout, self.out, self.keep = cmd, timeout, out, keep_columns
        self.path = os.path.join(workdir, "candidate.lp")
        self.trials = 0

    def __call__(self, lp):
        self.trials += 1
        with open(self.path, "w") as f:
            f.write(lp.text(self.keep))
        args = [a.replace("{}", self.path) for a in self.cmd]
        if not any("{}" in a for a in self.cmd):
            args.append(self.path)
        try:
            ok = subprocess.run(args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                timeout=self.timeout).returncode == 0
        except subprocess.TimeoutExpired:
            ok = False
        if ok:
            with open(self.out, "w") as f:
                f.write(lp.text(self.keep))
        return ok


def with_rows(lp, rows):
    new = Lp()
    new.__dict__.update(lp.__dict__)
    new.rows = rows
    return new


def with_obj(lp, obj):
    new = with_rows(lp, lp.rows)
    new.obj = obj
    return new


def delete_rows(lp, test):
    n = 2
    while len(lp.rows) >= 1:
        chunk = max(1, len(lp.rows) // n)
        for k in range(0, len(lp.rows), chunk):
            cand = with_rows(lp, lp.rows[:k] + lp.rows[k + chunk:])
            if cand.rows and test(cand):
                lp = cand
                n = max(n - 1, 2)
                break
        else:
            if chunk == 1:
                return lp
            n = min(len(lp.rows), 2 * n)
    return lp


def rhs_without(op, rhs, c):
    # Fix the deleted literal at the value that helps the row most, so a
    # `>=` row keeps requiring what the remaining terms must still supply.
    if op in (">=", "=>", ">"):
        return rhs - max(c, 0)
    if op in ("<=", "=<", "<"):
        return rhs - min(c, 0)
    return rhs


def delete_terms(lp, test):
    for k in range(len(lp.rows)):
        m = 0
        while k < len(lp.rows) and m < len(lp.rows[k][1]) and len(lp.rows[k][1]) > 1:
            name, t, op, rhs = lp.rows[k]
            c, _ = t[m]
            row = (name, t[:m] + t[m + 1:], op, rhs_without(op, rhs, c))
            cand = with_rows(lp, lp.rows[:k] + [row] + lp.rows[k + 1:])
            if test(cand):
                lp = cand
            else:
                m += 1
    return lp


def smaller(x):
    """Candidate replacements for an integer, nearest the target first."""
    if x == 0:
        return []
    s = 1 if x > 0 else -1
    out = [s] if abs(x) > 1 else []
    if abs(x) > 2:
        out.append(s * (abs(x) // 2))
    if abs(x) > 1:
        out.append(x - s)
    return out


def shrink_rows(lp, test):
    for k in range(len(lp.rows)):
        for m in range(len(lp.rows[k][1]) + 1):
            while True:
                name, t, op, rhs = lp.rows[k]
                cur = rhs if m == len(t) else t[m][0]
                cands = ([0] if m == len(t) and rhs != 0 else []) + smaller(cur)
                for x in cands:
                    if m == len(t):
                        row = (name, t, op, x)
                    else:
                        row = (name, t[:m] + [(x, t[m][1])] + t[m + 1:], op, rhs)
                    cand = with_rows(lp, lp.rows[:k] + [row] + lp.rows[k + 1:])
                    if test(cand):
                        lp = cand
                        break
                else:
                    break
    return lp


def shrink_objective(lp, test):
    for m in range(len(lp.obj)):
        while True:
            c, v = lp.obj[m]
            for x in smaller(c):
                cand = with_obj(lp, lp.obj[:m] + [(x, v)] + lp.obj[m + 1:])
                if test(cand):
                    lp = cand
                    break
            else:
                break
    return lp


def size(lp, keep):
    return (len(lp.rows), sum(len(t) for _, t, _, _ in lp.rows),
            sum(abs(c) for _, t, _, _ in lp.rows for c, _ in t) + sum(abs(r) for *_, r in lp.rows),
            sum(abs(c) for c, _ in lp.obj), 0 if keep else len(lp.columns))


def main():
    argv = sys.argv[1:]
    if "--" not in argv:
        sys.exit(__doc__)
    i = argv.index("--")
    ap = argparse.ArgumentParser(description="Shrink an LP file while COMMAND accepts it.")
    ap.add_argument("input")
    ap.add_argument("output")
    ap.add_argument("--timeout", type=float, default=60, help="seconds per trial (default 60)")
    ap.add_argument("--drop-columns", action="store_true",
                    help="also delete columns in no row (renumbers the columns)")
    ap.add_argument("--no-coefficients", action="store_true",
                    help="skip the coefficient and right-hand-side passes")
    opts = ap.parse_args(argv[:i])
    cmd = argv[i + 1:]
    if not cmd:
        sys.exit("no COMMAND after --")
    lp = parse(opts.input)
    keep = not opts.drop_columns
    with tempfile.TemporaryDirectory(dir=os.path.dirname(os.path.abspath(opts.output))) as work:
        test = Tester(cmd, opts.timeout, opts.output, keep, work)
        if not test(lp):
            sys.exit("the input itself is not accepted by COMMAND (as rewritten by this script)")
        passes = [delete_rows, delete_terms]
        if not opts.no_coefficients:
            passes += [shrink_rows, shrink_objective]
        while True:
            before = size(lp, keep)
            for p in passes:
                lp = p(lp, test)
                print(f"{p.__name__}: {len(lp.rows)} rows, "
                      f"{sum(len(t) for _, t, _, _ in lp.rows)} terms ({test.trials} trials)",
                      file=sys.stderr, flush=True)
            if size(lp, keep) == before:
                break
    with open(opts.output, "w") as f:
        f.write(lp.text(keep))
    print(f"wrote {opts.output}: {len(lp.rows)} rows, {test.trials} trials", file=sys.stderr)


if __name__ == "__main__":
    main()
