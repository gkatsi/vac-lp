#!/usr/bin/env bash
# End-to-end check of the Farkas oracle (`--oracle-directions`): solve a few
# regression instances with the oracle on and a proof log, check every proof
# with VeriPB, and require that the oracle took at least one step, so a
# silently idle oracle fails too. Then pin the oracle's exact bounds on the
# regression instances, so a weaker bound fails as well.
#   scripts/oracle_smoke.sh BINARY [highs|least-squares]
#     highs (default)  the HiGHS backend (binary built with feature `highs`);
#                      bounds in instances/regression/expected-oracle.tsv
#     least-squares    the least-squares backend at fixpoints, and
#                      --learn-lsq (learning with it at stalls); any dyadic
#                      build; bounds in instances/regression/expected-lsq.tsv
#   (veripb on PATH; LFS instances pulled)
set -euo pipefail
bin=$1
backend=${2:-highs}
"$bin" --version | grep -q dyadic || { echo "expected the dyadic backend: $bin" >&2; exit 1; }
case $backend in
  highs)
    configs=("--oracle-directions")
    instances=(n3div36 pb06-30-30-4.5)
    manifest=instances/regression/expected-oracle.tsv ;;
  least-squares)
    configs=("--oracle-directions --oracle-backend least-squares" "--learn-lsq")
    instances=(n3div36 pb06-30-30-4.5 domset-mw19-18 pebbling-layeredfan-down-r10)
    manifest=instances/regression/expected-lsq.tsv ;;
  *) echo "unknown backend: $backend (highs or least-squares)" >&2; exit 1 ;;
esac
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
for config in "${configs[@]}"; do
  read -r -a flags <<<"$config"
  total_steps=0
  for name in "${instances[@]}"; do
    inst=instances/regression/$name.lp.xz
    "$bin" "${flags[@]}" --tick-budget 3000000000 --output-format json \
      --proof-opb "$work/p.opb" --proof-pbp "$work/p.pbp" "$inst" >"$work/out.json"
    oracle=$(grep -o '"oracle":{[^}]*}' "$work/out.json")
    steps=$(grep -o '"steps":[0-9]*' <<<"$oracle" | cut -d: -f2)
    bound=$(grep -o '"lower_bound_decimal":"[^"]*"' "$work/out.json" | cut -d'"' -f4)
    # The proof must conclude the solver's bound rounded up: VeriPB exits 0
    # and states exactly that lower bound (a proof that concludes nothing, or
    # a truncated one, also prints `s VERIFIED ...`).
    num=$(grep -o '"lower_bound":{"num":-\?[0-9]*' "$work/out.json" | grep -o -- '-\?[0-9]*$')
    den=$(grep -o '"lower_bound":{[^}]*"den":[0-9]*' "$work/out.json" | grep -o '[0-9]*$')
    ceil=$((num / den)); ((num % den != 0 && num > 0)) && ceil=$((ceil + 1))
    status=0
    out=$(veripb "$work/p.opb" "$work/p.pbp" 2>&1) || status=$?
    verdict=$(grep '^s ' <<<"$out" || true)
    echo "$name [$config]: bound $bound, oracle steps $steps, veripb (exit $status): $verdict"
    [[ $status == 0 && $verdict == "s VERIFIED BOUNDS $ceil <= obj <= "* ]] ||
      { echo "VeriPB did not verify the bound $ceil" >&2; exit 1; }
    total_steps=$((total_steps + steps))
  done
  ((total_steps > 0)) || { echo "the oracle took no step on any instance [$config]" >&2; exit 1; }
done
VAC_LP_BIN=$bin MANIFEST=$manifest ./scripts/regression.sh
