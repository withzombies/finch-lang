#!/usr/bin/env python3
"""Measure the process cost of parked Finch tasks, before and after gzip."""

import argparse
from pathlib import Path
import statistics
import subprocess
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / "stress/stdlib/parked_tasks.finch"


def sample(pid):
    """Both macOS and Linux ps report resident and virtual sizes in KiB."""
    values = subprocess.check_output(
        ["ps", "-p", str(pid), "-o", "rss=,vsz="], text=True, timeout=5
    )
    rss, vsz = values.split()
    return int(rss), int(vsz)


def parked(exe, count, mode):
    with tempfile.TemporaryDirectory() as temp:
        ready = Path(temp) / "ready"
        with subprocess.Popen(
            [exe, str(count), mode, ready], stdout=subprocess.PIPE, text=True
        ) as task:
            try:
                deadline = time.monotonic() + 60
                while not ready.exists():
                    if task.poll() is not None:
                        raise RuntimeError(f"{mode} exited before parking ({task.returncode})")
                    if time.monotonic() > deadline:
                        raise TimeoutError(f"{mode} failed to park {count} tasks")
                    time.sleep(0.01)
                # The last child announces itself just before waiting on the gate.
                sizes = []
                for _ in range(5):
                    time.sleep(0.04)
                    sizes.append(sample(task.pid))
                ready.with_suffix(".done").touch()
                out, _ = task.communicate(timeout=60)
            finally:
                if task.poll() is None:
                    task.kill()
                    task.wait()
            if task.returncode != 0 or out.strip() != f"done {count}":
                raise RuntimeError(f"{mode} failed to resume all {count} tasks ({task.returncode})")
            return tuple(map(statistics.median, zip(*sizes)))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--compiler", type=Path, default=ROOT / "target/release/finchc")
    parser.add_argument("--runtime-lib", type=Path)
    parser.add_argument("--tasks", type=int, default=1536)
    args = parser.parse_args()
    if args.tasks <= 0:
        parser.error("--tasks must be a positive count")
    runtime = args.runtime_lib or args.compiler.with_name("libfinch_rt.a")
    with tempfile.TemporaryDirectory() as temp:
        exe = Path(temp) / "parked"
        subprocess.run([
            args.compiler, "build", SOURCE, "--release", "--no-cache",
            "--runtime-lib", runtime, "-o", exe,
        ], check=True, timeout=180)
        print("Workload   Tasks     RSS KiB     VSZ KiB   RSS/task KiB   VSZ/task KiB")
        for mode in ("light", "gzip"):
            baseline = parked(exe, 0, mode)
            print(f"{mode:<9} {0:>6} {baseline[0]:>11} {baseline[1]:>11}")
            rss, vsz = parked(exe, args.tasks, mode)
            print(f"{mode:<9} {args.tasks:>6} {rss:>11} {vsz:>11}"
                  f" {(rss - baseline[0]) / args.tasks:>14.1f}"
                  f" {(vsz - baseline[1]) / args.tasks:>14.1f}")


if __name__ == "__main__":
    main()
