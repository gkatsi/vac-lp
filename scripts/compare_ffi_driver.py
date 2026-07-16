#!/usr/bin/env python3
"""Compare the Rust CLI and retained C++/FFI driver on the project corpora.

The instance set is exactly the union of instances/regression/expected.tsv and
the paths in instances/miplib-2017-interesting.csv. Each pair must return the
same bound, stop reason, and tick count; the FFI driver must also report that its
independent dual/reduced-cost validation passed.
"""

from __future__ import annotations

import argparse
import csv
import json
import math
import os
import statistics
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path


ROOT = Path(__file__).resolve().parents[1]


@dataclass(frozen=True)
class Instance:
    corpus: str
    name: str
    path: Path


def instances() -> list[Instance]:
    selected: list[Instance] = []
    manifest = ROOT / "instances/regression/expected.tsv"
    for line in manifest.read_text().splitlines():
        if not line or line.startswith("#"):
            continue
        filename = line.split("\t", 1)[0]
        selected.append(
            Instance("regression", filename, ROOT / "instances/regression" / filename)
        )

    with (ROOT / "instances/miplib-2017-interesting.csv").open(newline="") as stream:
        for row in csv.DictReader(stream):
            selected.append(Instance("miplib", row["instance"], ROOT / row["path"]))
    return selected


def run(command: list[str], timeout: float) -> tuple[dict[str, object], float]:
    start = time.perf_counter()
    completed = subprocess.run(
        command,
        cwd=ROOT,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=timeout,
        check=False,
    )
    elapsed = time.perf_counter() - start
    if completed.returncode != 0:
        raise RuntimeError(
            f"command failed ({completed.returncode}): {' '.join(command)}\n"
            f"stdout:\n{completed.stdout}\nstderr:\n{completed.stderr}"
        )
    try:
        return json.loads(completed.stdout), elapsed
    except json.JSONDecodeError as error:
        raise RuntimeError(
            f"invalid JSON from {' '.join(command)}: {completed.stdout!r}"
        ) from error


def rational(output: dict[str, object]) -> tuple[int, int]:
    value = output["lower_bound"]
    assert isinstance(value, dict)
    return int(value["num"]), int(value["den"])


def geometric_mean(values: list[float]) -> float:
    positive = [value for value in values if value > 0]
    return math.exp(sum(math.log(value) for value in positive) / len(positive))


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--rust-bin", type=Path, default=ROOT / "target/release/vac-lp")
    parser.add_argument(
        "--ffi-bin", type=Path, default=ROOT / "target/release/vac-lp-ffi"
    )
    parser.add_argument("--repetitions", type=int, default=3)
    parser.add_argument(
        "--timeout", type=float, default=float(os.environ.get("PERF_TIMEOUT", "900"))
    )
    parser.add_argument("--require-all", action="store_true")
    args = parser.parse_args()

    selected = instances()
    missing = [instance for instance in selected if not instance.path.is_file()]
    if missing:
        print(f"missing {len(missing)} of {len(selected)} selected instances", file=sys.stderr)
        for instance in missing:
            print(f"  {instance.path.relative_to(ROOT)}", file=sys.stderr)
        if args.require_all:
            return 2
    selected = [instance for instance in selected if instance.path.is_file()]
    if not selected:
        print("no selected instances are available", file=sys.stderr)
        return 2

    writer = csv.writer(sys.stdout, delimiter="\t", lineterminator="\n")
    writer.writerow(
        [
            "corpus",
            "instance",
            "variables",
            "constraints",
            "rust_solve_s",
            "ffi_solve_s",
            "ffi_load_s",
            "ffi_validate_s",
            "rust_wall_s",
            "ffi_wall_s",
            "solve_ratio_ffi_over_rust",
            "wall_ratio_ffi_over_rust",
        ]
    )

    solve_ratios: list[float] = []
    wall_ratios: list[float] = []
    for number, instance in enumerate(selected, 1):
        rust_samples: list[tuple[dict[str, object], float]] = []
        ffi_samples: list[tuple[dict[str, object], float]] = []
        rust_command = [
            str(args.rust_bin),
            "--clamp",
            "--output-format",
            "json",
            str(instance.path),
        ]
        ffi_command = [str(args.ffi_bin), "--clamp", str(instance.path)]
        for repetition in range(args.repetitions):
            commands = (
                ((rust_command, rust_samples), (ffi_command, ffi_samples))
                if repetition % 2 == 0
                else ((ffi_command, ffi_samples), (rust_command, rust_samples))
            )
            for command, samples in commands:
                samples.append(run(command, args.timeout))

        rust_output = rust_samples[-1][0]
        ffi_output = ffi_samples[-1][0]
        if (
            rational(rust_output) != rational(ffi_output)
            or rust_output["stop_reason"] != ffi_output["stop_reason"]
            or int(rust_output["ticks"]) != int(ffi_output["ticks"])
        ):
            raise RuntimeError(f"driver result mismatch on {instance.name}")
        expected_validation = {
            "VAC-consistent": "passed",
            "budget-exhausted": "passed",
            "infeasible": "requires-veripb",
            "invalid-model": "not-applicable",
        }[str(ffi_output["stop_reason"])]
        if ffi_output.get("validation_status") != expected_validation:
            raise RuntimeError(
                f"unexpected FFI validation status on {instance.name}: "
                f"expected {expected_validation!r}, got "
                f"{ffi_output.get('validation_status')!r}"
            )

        rust_solve = statistics.median(
            float(output["time_secs"]) for output, _ in rust_samples
        )
        ffi_solve = statistics.median(
            float(output["solve_secs"]) for output, _ in ffi_samples
        )
        ffi_load = statistics.median(
            float(output["load_secs"]) for output, _ in ffi_samples
        )
        ffi_validate = statistics.median(
            float(output["validation_secs"]) for output, _ in ffi_samples
        )
        rust_wall = statistics.median(wall for _, wall in rust_samples)
        ffi_wall = statistics.median(wall for _, wall in ffi_samples)
        solve_ratio = ffi_solve / rust_solve if rust_solve else float("nan")
        wall_ratio = ffi_wall / rust_wall if rust_wall else float("nan")
        solve_ratios.append(solve_ratio)
        wall_ratios.append(wall_ratio)
        writer.writerow(
            [
                instance.corpus,
                instance.name,
                ffi_output["variables"],
                ffi_output["constraints"],
                f"{rust_solve:.9f}",
                f"{ffi_solve:.9f}",
                f"{ffi_load:.9f}",
                f"{ffi_validate:.9f}",
                f"{rust_wall:.9f}",
                f"{ffi_wall:.9f}",
                f"{solve_ratio:.6f}",
                f"{wall_ratio:.6f}",
            ]
        )
        print(f"[{number}/{len(selected)}] {instance.name}", file=sys.stderr)

    print(
        f"geometric mean FFI/Rust: solve={geometric_mean(solve_ratios):.6f}, "
        f"wall={geometric_mean(wall_ratios):.6f}",
        file=sys.stderr,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
