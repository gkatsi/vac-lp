#!/usr/bin/env python3
"""Rewrite an LP file written by SoPlex (RoundingSat's RS_DUMP_LP dumps) into
the integer LP form vac-lp reads: SoPlex prints integral coefficients as floats
(`2.0`, `1e+06`) and `infinity` for unbounded sides.

    rsdump2lp.py < lp-4-int.lp > lp-4-int.i.lp

Exits non-zero on a non-integral coefficient. Large values still need
vac-lp --clamp.
"""
import re
import sys

NUMBER = re.compile(
    r"(?<![A-Za-z_\d.])[-+]?\d+\.\d+(?:e[-+]?\d+)?|(?<![A-Za-z_\d.])[-+]?\d+e[-+]?\d+"
)


def integral(match):
    v = float(match.group(0))
    if v != int(v):
        sys.exit("non-integral %s" % match.group(0))
    return str(int(v))


for line in sys.stdin:
    sys.stdout.write(NUMBER.sub(integral, line.replace("infinity", "inf")))
