#!/usr/bin/env python3
"""Count Linux syscalls or macOS library calls, syscalls and Mach traps."""

import argparse
from contextlib import nullcontext
import json
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile

# -I omits the script directory. Load only the sibling trace helpers.
sys.path.insert(0, str(Path(__file__).resolve().parent))
from runtime_traces import delayed_registration, linux_trace, mac_trace, run_checked
from runtime_traces import remote
from runtime_traces.host_lock import macos_run
from runtime_traces.stacks import SIZES, check_stacks, linux_stacks


ROOT = Path(__file__).resolve().parents[1]
PACKAGE = ROOT / "stress/rust_callbacks/profile"
SUITES = {
    "workers": ("tasks", "stacks", "tails", "forks", "actor", "sleep", "signals"),
    "scopes": (
        "skipped",
        "cancel",
        "shared",
        "mailbox",
        "permits",
        "slots",
        "mixed",
        "sibling",
        "loop",
        "race",
        "timeouts",
        "late",
        "groupcancel",
        "prefix",
    ),
    "futures": ("direct", "ready", "wake", "external", "timer", "group"),
    "pool": ("slow", "blocking", "pool", "rustfile"),
    "io": ("file", "reader", "socket", "udp", "rearm", "process", "pipes"),
}
DEFAULT_MODES = [case for suite in SUITES.values() for case in suite]
# Keep large memory and trace captures opt-in.
SUITES["bursts"] = (
    "stop500", "stop5000", "repeat5000", "joins128", "joins5000", "joins4x", "mixed256", "mixed4096"
)
MODES = [*DEFAULT_MODES, *SUITES["bursts"]]


def build(args):
    if args.executable:
        return args.executable.resolve(strict=True)
    finch = args.finch.resolve(strict=True)
    runtime = args.runtime_lib or finch.with_name("libfinch_rt.a")
    subprocess.run(
        [
            finch,
            "build",
            "--manifest-path",
            PACKAGE / "finch.toml",
            "--release",
            "--runtime-lib",
            runtime.resolve(strict=True),
        ],
        check=True,
        timeout=300,
    )
    return PACKAGE / "target/release/runtime_profile"


def report_table(results, modes):
    columns = ["idle", *modes]
    rows = sorted(set().union(*(results[m] for m in columns)))
    print(f"{'Operation':<30}" + "".join(f"{m:>11}" for m in columns))
    for op in rows:
        print(f"{op:<30}" + "".join(f"{results[m].get(op, 0):>11,}" for m in columns))


def check_backend(results, backend, injected=None):
    """Confirm what ran, including worker-local rings used for filesystem calls."""
    failures = []
    for mode, counts in results.items():
        setup = counts.get("io_uring_setup", 0)
        entries = counts.get("io_uring_enter", 0)
        if backend == "io_uring":
            if not (setup and entries):
                failures.append(f"{mode} did not exercise io_uring")
            continue
        if injected:
            if not setup or entries:
                failures.append(f"{mode} did not take the epoll fallback after {injected}")
        elif any(n for name, n in counts.items() if name.startswith("io_uring_")):
            failures.append(f"{mode} used io_uring in the epoll-only build")
        if not counts.get("epoll_create1") or not counts.get("epoll_ctl"):
            failures.append(f"{mode} did not set up epoll")
        # One registration is the eventfd used to wake the scheduler. A
        # ready socket alone may complete without visiting the reactor.
        if mode == "rearm":
            if counts.get("epoll_ctl", 0) <= results["idle"].get("epoll_ctl", 0):
                failures.append("rearm did not register a descriptor beyond the idle eventfd")
            if not any(counts.get(key) for key in ("epoll_wait", "epoll_pwait", "epoll_pwait2")):
                failures.append("rearm did not wait in epoll")
    if failures:
        raise RuntimeError("\n".join(failures))


def check_counts(results, linux, epoll):
    """Catch scaling regressions with ample room for scheduler and loader noise."""
    failures = []

    def limit(modes, names, ceiling):
        for mode in modes:
            if mode not in results:
                continue
            delta = sum(max(0, results[mode].get(k, 0) - results["idle"].get(k, 0)) for k in names)
            if delta > ceiling:
                failures.append(f"{mode} added {delta} {names} calls, expected at most {ceiling}")

    # A fresh runtime already creates its workers. The Rust fixture
    # intentionally creates one helper thread in the external case.
    threads = ("clone", "clone3") if linux else ("__bsdthread_create", "bsdthread_create")
    limit(("direct", "ready", "wake", "group", "timer", "external", "skipped"), threads, 4)
    limit(
        (
            "cancel",
            "shared",
            "race",
            "sibling",
            "loop",
            "timeouts",
            "prefix",
            "late",
            "groupcancel",
            "actor",
            "mailbox",
            "permits",
            "slots",
        ),
        threads,
        8,
    )
    limit(("mixed", "pipes", "process"), threads, 12)
    limit(SUITES["bursts"], threads, 8)
    limit(("blocking", "pool", "rustfile"), threads, 12)
    # 2,000 sequential tasks and 128 repeated descents should reuse stacks.
    limit(("tasks", "stacks", "tails", "direct", "ready", "wake", "skipped"), ("mmap",), 96)
    # One forwarded result needs one child. A binary tree needs both
    # answers, but a shared pool should keep the work bounded.
    limit(("tails", "forks"), threads, 4)
    limit(("forks",), ("mmap",), 384)
    # Each round joins its children before the next. A large stream limit
    # cannot justify creating 128 workers for a window of two.
    limit(("race", "sibling", "prefix", "timeouts", "late", "groupcancel"), ("mmap",), 96)
    limit(("cancel", "mailbox"), ("mmap",), 160)
    limit(("shared", "slots"), ("mmap",), 384)
    limit(("permits",), ("mmap",), 512)
    limit(("file", "reader"), ("read", "pread64", "pread", "readv"), 64)
    # A complete loopback line needs a peek and a consume. Leave headroom
    # for partial receives, scheduling differences and wrapper calls.
    limit(("socket",), ("recvfrom", "__recvfrom", "recvmsg", "read"), 12_288)
    limit(("sleep", "timer"), ("clock_nanosleep", "__semwait_signal"), 32)
    reactor = ("io_uring_enter", "epoll_wait", "epoll_pwait", "epoll_pwait2", "kevent")
    limit(("sleep", "timer", "skipped"), ("futex", "__psynch_cvwait", "psynch_cvwait"), 256)
    limit(("sleep", "timer"), reactor, 14)
    limit(("skipped", "prefix"), reactor, 24)
    # Four waves of 64 sleepers share one deadline queue. A cancelled
    # sleeper must not need its own kernel timer registration and removal.
    limit(("shared", "slots", "joins128", "joins5000", "joins4x"), reactor, 96)
    if epoll:
        check_backend(results, "epoll", epoll)
    if not linux:
        if results["idle"].get("fixture:exec"):
            if any(name.startswith("child:") for name in results["idle"]):
                failures.append("idle trace included a process outside the fixture")
            if "process" in results and not results["process"].get("child:read"):
                failures.append("the process trace missed the echo child's reads")
        # A single kqueue wait covers all outstanding deadlines. Even if
        # the earliest deadline changes, retiring a timer needs no syscall.
        limit(("timeouts",), ("kevent",), 384)
        limit(("groupcancel",), ("kevent",), 512)
    if failures:
        raise RuntimeError("\n".join(failures))
    print("Runtime trace checks passed.")


def profile(args, folder):
    exe = build(args)
    shared = folder / "shared"
    shared.write_bytes(b"x" * 16_383 + "🪶".encode() + b"\n\ncr\r\n\xff\nremaining\r")
    small = folder / "small"
    small.write_bytes(b"value\n" * 2_048)
    linux = platform.system() == "Linux"
    kind = (
        "functional checks"
        if args.no_trace
        else "strace syscalls including startup and children"
        if linux
        else "DTrace syscalls and Mach traps from exec including child processes"
        if args.from_exec
        else "DTrace syscalls and Mach traps after attachment in the Finch process"
        if args.kernel
        else "DTrace libsystem_kernel entries after attachment in the Finch process"
    )
    if args.epoll:
        kind += f" with io_uring_setup returning {args.epoll}"
    print(f"{platform.system()} {platform.machine()} · {kind}")
    selection = selected_modes(args)
    results = {}
    races = {}
    for mode in ["idle", *(m for m in MODES if m in selection)]:
        command = [exe, mode, small if mode in ("reader", "rustfile") else shared]
        print(f"Checking {mode}", flush=True)
        if args.no_trace:
            for _ in range(args.repeat):
                run_checked(command, mode)
            continue
        counts = (
            linux_trace(command, folder, args.epoll)
            if linux
            else mac_trace(command, args.sudo, args.kernel, from_exec=args.from_exec,
                           stack_sizes=SIZES if args.stack_check else None)
        )
        if not counts:
            raise RuntimeError(f"{mode} recorded no events")
        if args.stack_check and linux:
            counts.update(linux_stacks(command, args.epoll))
        results[mode] = counts
        if mode in ("late", "groupcancel"):
            if linux and args.check and not args.epoll:
                delayed_registration(command)
            elif args.timer_race:
                print(f"Checking {mode} with delayed Rust timer registration", flush=True)
                races[mode] = mac_trace(command, args.sudo, timer_race=True)
    if args.no_trace:
        print(f"Passed {len(selection) + 1} workloads × {args.repeat} run(s).")
        return
    for group, suite in SUITES.items():
        modes = [m for m in suite if m in selection]
        if modes:
            print(f"\n{group}")
            report_table(results, modes)
    if args.json:
        data = {
            "executable_sha256": remote.digest(exe),
            "system": platform.system(),
            "machine": platform.machine(),
            "kernel": platform.release(),
            "measurement": kind,
            "counts": results,
        }
        if args.stack_check:
            data["stack_sizes"] = SIZES
        if args.expect_backend:
            data["expected_backend"] = args.expect_backend
        if races:
            data["timer_race"] = races
        args.json.write_text(json.dumps(data, indent=2, sort_keys=True) + "\n")
    if args.expect_backend:
        check_backend(results, args.expect_backend)
    if args.check:
        check_counts(results, linux, args.epoll)
    if args.stack_check:
        check_stacks(results, linux)
    for mode, observed in races.items():
        if observed != {"before-return": 1, "completed": 1, "delayed": 1}:
            raise RuntimeError(f"{mode} did not observe completion before registration returned: {observed}")
        print(f"{mode} observed the timer callback complete before registration returned.")


def selected_modes(args):
    return set(args.case or SUITES.get(args.suite, DEFAULT_MODES))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--finch", type=Path, default=ROOT / "target/release/finch")
    parser.add_argument("--runtime-lib", type=Path)
    parser.add_argument("--executable", type=Path, help="use an already built runtime_profile")
    parser.add_argument("--ssh", help="run --executable and the tracing scripts on this SSH host")
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--suite", choices=SUITES, help="one suite, plus the idle baseline")
    selection.add_argument("--case", choices=MODES, action="append", help="repeat to combine cases")
    parser.add_argument("--no-trace", action="store_true", help="validate results without a tracer")
    parser.add_argument("--repeat", type=int, default=1, help="run each --no-trace case N times")
    parser.add_argument("--check", action="store_true", help="check for excessive call counts")
    backend = parser.add_mutually_exclusive_group()
    backend.add_argument(
        "--epoll",
        choices=("ENOSYS", "EPERM"),
        help="Linux only, make strace return this error from io_uring_setup to exercise epoll",
    )
    backend.add_argument(
        "--expect-backend", choices=("epoll", "io_uring"),
        help="verify the Linux backend without injecting errors (epoll requires zero ring syscalls)",
    )
    parser.add_argument("--json", type=Path, help="write the full per-case counts")
    parser.add_argument(
        "--stack-check", action="store_true",
        help="check guarded mappings and releases (Linux or macOS with --kernel)",
    )
    parser.add_argument(
        "--timer-race", action="store_true",
        help="macOS only, use DTrace -w to pause one Rust timer return for 12 ms in late/groupcancel",
    )
    parser.add_argument(
        "--kernel", action="store_true", help="macOS only, count syscalls and Mach traps via DTrace"
    )
    parser.add_argument(
        "--from-exec", action="store_true", help="with --kernel, capture Finch startup and child processes"
    )
    parser.add_argument(
        "--sudo", action="store_true", help="macOS only, run just DTrace via sudo -n"
    )
    args = parser.parse_args()
    if args.from_exec and not args.kernel:
        parser.error("--from-exec requires --kernel")
    if args.repeat < 1 or (args.repeat != 1 and not args.no_trace):
        parser.error("--repeat requires --no-trace and a positive count")
    tracing = (args.check, args.json, args.sudo, args.kernel, args.stack_check,
               args.timer_race, args.epoll, args.expect_backend)
    if args.no_trace and any(tracing):
        parser.error("--no-trace only supports functional checks")
    if args.ssh:
        if not args.executable or not args.executable.is_file():
            parser.error("--ssh requires a local --executable built for the destination")
        remote.run(args)
        return
    if (args.epoll or args.expect_backend) and platform.system() != "Linux":
        parser.error("--epoll and --expect-backend require tracing on Linux")
    if args.kernel and platform.system() != "Darwin":
        parser.error("--kernel requires tracing on macOS")
    if args.stack_check and platform.system() != "Linux" and not args.kernel:
        parser.error("--stack-check requires strace or --kernel")
    if args.timer_race and (
        platform.system() != "Darwin" or not selected_modes(args).intersection(("late", "groupcancel"))
    ):
        parser.error("--timer-race requires a macOS trace including late or groupcancel")
    if platform.system() == "Linux":
        if args.sudo:
            parser.error("run strace as the same user as the Finch program")
        if not args.no_trace and not shutil.which("strace"):
            parser.error("install strace to profile on Linux")
    elif platform.system() != "Darwin":
        parser.error("this profiler supports macOS and Linux")
    elif os.geteuid() == 0:
        parser.error("run as a normal user, optionally with --sudo for DTrace")
    # For --ssh this runs on the destination, before launching any probe.
    guard = nullcontext() if args.no_trace else macos_run(tracing=True)
    with guard, tempfile.TemporaryDirectory() as folder:
        profile(args, Path(folder))


if __name__ == "__main__":
    main()
