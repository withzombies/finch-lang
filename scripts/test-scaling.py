#!/usr/bin/env python3
"""Check that independent tasks do not slow each other down.

stress/parallel_scaling.finch repeats the same work in one task and in eight.
Except for the workloads in SHARED, nothing is shared, so the time should stay close to that of one task while
there is a core for each. A much larger ratio means that the runtime or the
library keeps state that all tasks touch. Each workload counts with its best
round, so that other programs on the machine do not decide the result.
"""

import argparse
import os
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
TASKS = 8
# All tasks read the same collection. Shown, but without a limit so far.
SHARED = {"one-map", "one-cache"}


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--finchc", type=Path, default=ROOT / "target/release/finchc")
    parser.add_argument("--runtime-lib", type=Path)
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--limit", type=float, default=4.0, help="largest accepted ratio")
    args = parser.parse_args()

    finchc = args.finchc.resolve(strict=True)
    runtime = args.runtime_lib or finchc.with_name("libfinch_rt.a")
    cores = os.cpu_count() or 1
    if cores < TASKS:
        print(f"skipped: {TASKS} tasks need {TASKS} cores, this machine has {cores}")
        return 0

    best = {}
    with tempfile.TemporaryDirectory() as work:
        program = Path(work) / "scaling"
        source = ROOT / "stress/parallel_scaling.finch"
        subprocess.run(
            [finchc, "build", source, "--release", "--runtime-lib", runtime.resolve(strict=True), "-o", program],
            check=True,
            stdout=subprocess.DEVNULL,
        )
        for _ in range(args.rounds):
            output = subprocess.run([program, "--times"], check=True, capture_output=True, text=True).stdout
            *lines, done = output.splitlines()
            if done != f"ok parallel_scaling tasks={TASKS}":
                sys.exit(f"unexpected last line: {done}")
            for line in lines:
                name, one, many = line.split()
                old = best.get(name, (int(one), int(many)))
                best[name] = (min(old[0], int(one)), min(old[1], int(many)))

    slow = []
    print(f"{'workload':14}{'1 task':>10}{f'{TASKS} tasks':>10}   ratio")
    for name, (one, many) in best.items():
        ratio = many / max(one, 1)
        print(f"{name:14}{one:7} us{many:7} us{ratio:7.1f}x")
        if ratio > args.limit and name not in SHARED:
            slow.append(name)
    if slow:
        print(f"these tasks wait for each other: {', '.join(slow)}", file=sys.stderr)
    return bool(slow)


if __name__ == "__main__":
    sys.exit(main())
