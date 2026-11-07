#!/usr/bin/env bash
# End-to-end check of the Farkas oracle (`--oracle-directions`, feature
# `highs`): solve a few regression instances with the oracle on and a proof
# log, check every proof with VeriPB, and require that the oracle took at
# least one step, so a silently idle oracle fails too. Then pin the oracle's
# exact bounds on the regression instances (instances/regression/expected-oracle.tsv),
# so a weaker bound fails as well.
#   scripts/oracle_smoke.sh BINARY       (veripb on PATH; LFS instances pulled)
set -euo pipefail
bin=$1
"$bin" --version | grep -q dyadic || { echo "expected the dyadic backend: $bin" >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
total_steps=0
for inst in instances/regression/n3div36.lp.xz instances/regression/pb06-30-30-4.5.lp.xz; do
  "$bin" --oracle-directions --tick-budget 3000000000 --output-format json \
    --proof-opb "$work/p.opb" --proof-pbp "$work/p.pbp" "$inst" >"$work/out.json"
  oracle=$(grep -o '"oracle":{[^}]*}' "$work/out.json")
  steps=$(grep -o '"steps":[0-9]*' <<<"$oracle" | cut -d: -f2)
  bound=$(grep -o '"lower_bound_decimal":"[^"]*"' "$work/out.json" | cut -d'"' -f4)
  verdict=$(veripb "$work/p.opb" "$work/p.pbp" 2>&1 | grep '^s ' || true)
  echo "$(basename "$inst"): bound $bound, oracle steps $steps, veripb: $verdict"
  [[ $verdict == "s VERIFIED"* ]] || { echo "VeriPB did not verify the proof" >&2; exit 1; }
  total_steps=$((total_steps + steps))
done
((total_steps > 0)) || { echo "the oracle took no step on any instance" >&2; exit 1; }
VAC_LP_BIN=$bin MANIFEST=instances/regression/expected-oracle.tsv ./scripts/regression.sh
