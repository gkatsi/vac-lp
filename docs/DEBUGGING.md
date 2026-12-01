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

### Slow runs

A run that spends its tick budget (`--ticks`, 10^7) on a feasible instance
is run again with 10 times the budget, as before, and if it spends that too,
with 100 times. If it finishes in either, it is *slow*: printed as `SLOW`,
saved as `DIR/slow-<seed>-<i>` with the flags and the ticks it took, and not
counted as a failure. Only a run that spends 100 times the budget fails ("ran
out of … ticks on a feasible instance").

Why: the script checks soundness and termination, not speed, and the budget
does not separate a run that ends from one that does not. Small models can
need more than 10^7 ticks of finite learning. CI failure 616857-3125
(2026-12-01) took 4·10^7 ticks on HEAD and converged; with `--slack-literals`,
the comparison of the same 1 500 random WCSPs showed 19 runs over 10^7
against 4 without, all finishing under 10^8; the sweep
`slack_literals_across_solves` has solves of up to 2.7·10^7 ticks on ten
columns. With a retry at ten times the budget these fail on timing alone and
nobody can fix them; a factor of 100 leaves room, and a run that does not end
still fails. Slow runs are performance data: the saved instances are inputs
for "Long runs of steps of about θ" (OPEN_THREADS.md), not bugs.

The first retry keeps `VACLP_CHECK_EVERY_RUN`, so everything checked before
this change still is. The second runs without it, and checks only at the end
of each pass. The check charges no ticks (it is debug-only and outside every
charge point), so the run takes the same path either way; it costs wall time
only, up to a hundred times (seed 22, 22-193: 0.5 s against 71 s), and kept
on, it would turn a run of 10^9 ticks into hours, past the job's limit. Each
retry's timeout is ten times `--timeout`, so a loop that charges no ticks
still fails.

