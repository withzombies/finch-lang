#!/usr/bin/env python3
"""Check that independent tasks do not slow each other down.

stress/parallel_scaling.finch repeats the same work in one task and in eight.
Except for the workloads in SHARED, nothing is shared, so the time should stay close to that of one task while
there is a core for each. A much larger ratio means that the runtime or the
library keeps state that all tasks touch. Each workload counts with its best
round, so that other programs on the machine do not decide the result.

On Linux a second check runs stress/actor_mutex_values.finch in turn on one
CPU and on two. Two of its tasks yield in a loop, and each yield may start a
search for unreachable actors. If the search can keep the other tasks from a
mutex, the program does the same work but searches far more often. That
happens only in some runs, so all of them count. The CPU time is compared and
not the elapsed time, because other programs can stretch the latter.
"""

import argparse
import os
from pathlib import Path
import resource
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
TASKS = 8
# All tasks read the same collection. Shown, but without a limit so far.
SHARED = {"one-map", "one-cache"}
RUNS = 30
SEARCH_LIMIT = 3.5


def build(finchc, runtime, source, program):
    subprocess.run(
        [finchc, "build", ROOT / "stress" / source, "--release", "--runtime-lib", runtime, "-o", program],
        check=True,
        stdout=subprocess.DEVNULL,
    )


def cpu_seconds(program, cpus):
    before = resource.getrusage(resource.RUSAGE_CHILDREN)
    subprocess.run([program], check=True, stdout=subprocess.DEVNULL, timeout=120,
                   preexec_fn=lambda: os.sched_setaffinity(0, cpus))
    after = resource.getrusage(resource.RUSAGE_CHILDREN)
    return after.ru_utime + after.ru_stime - before.ru_utime - before.ru_stime


def searches_leave_mutexes_alone(program):
    cpus = sorted(os.sched_getaffinity(0))[:2]
    if len(cpus) < 2:
        print("skipped: the search check needs two CPUs")
        return True
    one, two = [], []
    for _ in range(RUNS):
        one.append(cpu_seconds(program, cpus[:1]))
        two.append(cpu_seconds(program, cpus))
    ratio = sum(two) / sum(one)
    print(f"actor search: {sum(one):.1f} s of CPU time on one CPU, {sum(two):.1f} s on two, "
          f"longest run {max(two):.1f} s, ratio {ratio:.1f}x")
    if ratio > SEARCH_LIMIT:
        print("the search for unreachable actors holds up tasks that need a mutex", file=sys.stderr)
    return ratio <= SEARCH_LIMIT


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--finchc", type=Path, default=ROOT / "target/release/finchc")
    parser.add_argument("--runtime-lib", type=Path)
    parser.add_argument("--rounds", type=int, default=5)
    parser.add_argument("--limit", type=float, default=4.0, help="largest accepted ratio")
    args = parser.parse_args()

    finchc = args.finchc.resolve(strict=True)
    runtime = (args.runtime_lib or finchc.with_name("libfinch_rt.a")).resolve(strict=True)
    alone = True
    if sys.platform == "linux":
        with tempfile.TemporaryDirectory() as work:
            search = Path(work) / "search"
            build(finchc, runtime, "actor_mutex_values.finch", search)
            alone = searches_leave_mutexes_alone(search)

    cores = os.cpu_count() or 1
    if cores < TASKS:
        print(f"skipped: {TASKS} tasks need {TASKS} cores, this machine has {cores}")
        return not alone

    best = {}
    with tempfile.TemporaryDirectory() as work:
        program = Path(work) / "scaling"
        build(finchc, runtime, "parallel_scaling.finch", program)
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
    return bool(slow) or not alone


if __name__ == "__main__":
    sys.exit(main())
