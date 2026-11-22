# Debugging: random tests and minimizing a failing instance


To shrink an LP file that shows a bug (a panic, an assertion, two builds or two
flags disagreeing on the bound), use `scripts/lp_minimize.py`. It is a delta
debugger driven by any shell predicate. It deletes rows and terms and shrinks
coefficients while the predicate keeps exiting 0:

```bash
scripts/lp_minimize.py --timeout 10 big.lp small.lp -- sh -c \
    'test "$(target/release/vac-lp {} | grep "^Lower bound")" != \
          "$(target/release/vac-lp --no-quiet-rows {} | grep "^Lower bound")"'
```

The predicate should check that the bug is still there, not merely that the run
fails: a bare `! vac-lp {}` happily shrinks a soundness bug down to a parse
error. Columns that are in no row are kept unless you pass `--drop-columns`,
since renumbering them often changes the trajectory. See the script's docstring
for the details. `tools/api-fuzz --minimize` is the counterpart for API-call
programs the fuzzer found; it does not take LP files.

`scripts/random_debug.py` generates random small 0/1 LPs and runs builds with
the `release-debug` profile (debug assertions and overflow checks at release
speed) under every cut mode and propagation switch. It fails on a panic, a hang,
or a bound above the enumerated optimum. The scheduled `random-debug` CI job
runs it on both backends (`target/release-debug`,
`target/rational/release-debug`); its failures are inputs for
`lp_minimize.py`. With `--tables` it generates small weighted CSPs with linear
constraints instead (`.wcsp`, tables beside inequalities), run by the
scheduled `random-debug-tables` job; `scripts/wcsp_minimize.py` shrinks
those, with the same command-line form as `lp_minimize.py`.

