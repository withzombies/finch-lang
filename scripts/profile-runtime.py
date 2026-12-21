#!/usr/bin/env python3
"""Count Linux syscalls or macOS library calls, syscalls and Mach traps."""

import argparse
from contextlib import suppress
import errno
import json
import os
from pathlib import Path
import platform
import pty
import select
import shutil
import signal
import subprocess
import tempfile
import time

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
    "io": ("file", "reader", "socket", "udp", "process", "pipes"),
}
MODES = [case for suite in SUITES.values() for case in suite]

PROBES = r"""
dtrace:::BEGIN { printf("attached\n"); }
pid$target:libsystem_kernel.dylib:*:entry { @calls[probefunc] = count(); }
dtrace:::END { printa("calls %s %@d\n", @calls); }
"""

# Kernel providers observe the whole machine unless each probe filters its
# target. Keep the same process boundary as the default pid provider.
KERNEL_PROBES = r"""
dtrace:::BEGIN { printf("attached\n"); }
syscall:::entry /pid == $target/ { @calls[probefunc] = count(); }
mach_trap:::entry /pid == $target/ { @mach[probefunc] = count(); }
dtrace:::END {
    printa("calls %s %@d\n", @calls);
    printa("calls mach:%s %@d\n", @mach);
}
"""


def check_output(mode, output):
    if output.strip() != f"ok {mode}".encode():
        raise RuntimeError(f"{mode} failed to validate its result: {output!r}")


def stop_group(child):
    if child.poll() is None:
        with suppress(ProcessLookupError):
            os.killpg(child.pid, signal.SIGKILL)


def run_checked(command, mode):
    # Every test has a fixed exit condition, including the cases designed
    # to detect a missing wake. Reap our own process group on timeout.
    with subprocess.Popen(
        command, stdout=subprocess.PIPE, start_new_session=True, env={**os.environ, "LC_ALL": "C"}
    ) as child:
        try:
            output, _ = child.communicate(timeout=60)
        except subprocess.TimeoutExpired as error:
            raise TimeoutError(f"{mode} did not finish within 60 seconds") from error
        finally:
            stop_group(child)
        if child.returncode:
            raise RuntimeError(f"{mode} exited with status {child.returncode}")
        check_output(mode, output)


def linux_trace(command, folder, epoll):
    report = folder / "summary"
    tracer = ["strace", "-f", "-qq", "-c", "-S", "calls", "-o", report]
    if epoll:
        # Exercise the production fallback, including setup and teardown.
        tracer.extend(["-e", f"inject=io_uring_setup:error={epoll}"])
    run_checked([*tracer, *command], command[1])
    counts = {}
    for line in report.read_text().splitlines():
        # %time, seconds, usecs/call, calls, optional errors, syscall
        fields = line.split()
        if len(fields) >= 5 and fields[3].isdigit() and fields[-1] != "total":
            counts[fields[-1]] = int(fields[3])
    return counts


def delayed_registration(command):
    # The reactor can finish a 3 ms timer while the registering thread is
    # still returning from its eventfd write. Delay the return, not delivery.
    print(f"Checking {command[1]} with delayed timer registration", flush=True)
    tracer = [
        "strace", "-f", "-qq", "-o", os.devnull,
        "-e", "trace=write", "-e", "inject=write:delay_exit=12ms",
    ]
    run_checked([*tracer, *command], command[1])


def drain(fd, timeout):
    if not select.select([fd], [], [], timeout)[0]:
        return b""
    try:
        return os.read(fd, 8192)
    except OSError as error:
        if error.errno == errno.EIO:  # The tracer closed its PTY.
            return b""
        raise


def mac_trace(command, sudo, kernel=False):
    # Start only our own fixture and leave it blocked on stdin. A PTY lets
    # us see BEGIN immediately, even when the report is redirected to a file.
    with subprocess.Popen(
        [*command, "--attach"],
        stdin=subprocess.PIPE,
        start_new_session=True,
        stdout=subprocess.PIPE,
    ) as child:
        master, slave = pty.openpty()
        try:
            if (
                not select.select([child.stdout], [], [], 15)[0]
                or child.stdout.readline() != b"ready\n"
            ):
                raise RuntimeError("Finch did not reach the attachment point")
            prefix = ["/usr/bin/sudo", "-n"] if sudo else []
            tracer = [
                *prefix,
                "/usr/sbin/dtrace",
                "-q",
                "-x",
                "switchrate=20hz",
                "-n",
                KERNEL_PROBES if kernel else PROBES,
                "-p",
                str(child.pid),
            ]
            trace = subprocess.Popen(tracer, stdout=slave, stderr=subprocess.STDOUT)
            os.close(slave)
            slave = None
            try:
                report = bytearray()
                deadline = time.monotonic() + 20
                while b"attached" not in report.splitlines():
                    report.extend(drain(master, 0.2))
                    if trace.poll() is not None or time.monotonic() > deadline:
                        raise RuntimeError(
                            "DTrace failed to attach\n" + report.decode(errors="replace")
                        )
                output, _ = child.communicate(b"go\n", timeout=60)
                deadline = time.monotonic() + 15
                while trace.poll() is None:
                    report.extend(drain(master, 0.2))
                    if time.monotonic() > deadline:
                        raise TimeoutError("DTrace did not exit with the child")
                while chunk := drain(master, 0):
                    report.extend(chunk)
                dropped = any(
                    b"drop" in line.lower()
                    for line in report.splitlines()
                    if not line.startswith(b"calls ")
                )
                if child.returncode or trace.returncode or dropped:
                    raise RuntimeError(
                        f"{command[1]} failed during DTrace\n" + report.decode(errors="replace")
                    )
                check_output(command[1], output)
                counts = {
                    symbol: int(value)
                    for line in report.decode().splitlines()
                    if line.startswith("calls ")
                    for _, symbol, value in [line.split()]
                }
                # The program always writes its checked answer and exits.
                # A restricted host can otherwise produce a partial trace
                # that passes every upper bound.
                if kernel and not (counts.get("write") and counts.get("exit")):
                    raise RuntimeError(f"{command[1]} has an incomplete kernel trace")
                return counts
            finally:
                stop_group(child)
                if trace.poll() is None:
                    trace.wait(timeout=15)
        finally:
            stop_group(child)
            if slave is not None:
                os.close(slave)
            os.close(master)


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
    limit(("shared", "slots"), reactor, 96)
    if epoll:
        for mode, counts in results.items():
            expected = ("io_uring_setup", "epoll_create1", "epoll_ctl")
            if not all(counts.get(name, 0) for name in expected) or counts.get("io_uring_enter"):
                failures.append(f"{mode} did not take the epoll fallback after {epoll}")
    if not linux:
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
        else "DTrace syscalls and Mach traps after attachment in the Finch process"
        if args.kernel
        else "DTrace libsystem_kernel entries after attachment in the Finch process"
    )
    if args.epoll:
        kind += f" with io_uring_setup returning {args.epoll}"
    print(f"{platform.system()} {platform.machine()} · {kind}")
    selection = set(args.case or SUITES.get(args.suite, MODES))
    results = {}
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
            else mac_trace(command, args.sudo, args.kernel)
        )
        if not counts:
            raise RuntimeError(f"{mode} recorded no events")
        results[mode] = counts
        if linux and args.check and not args.epoll and mode in ("late", "groupcancel"):
            delayed_registration(command)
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
            "system": platform.system(),
            "machine": platform.machine(),
            "kernel": platform.release(),
            "measurement": kind,
            "counts": results,
        }
        args.json.write_text(json.dumps(data, indent=2, sort_keys=True) + "\n")
    if args.check:
        check_counts(results, linux, args.epoll)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--finch", type=Path, default=ROOT / "target/release/finch")
    parser.add_argument("--runtime-lib", type=Path)
    parser.add_argument("--executable", type=Path, help="use an already built runtime_profile")
    selection = parser.add_mutually_exclusive_group()
    selection.add_argument("--suite", choices=SUITES, help="one suite, plus the idle baseline")
    selection.add_argument("--case", choices=MODES, action="append", help="repeat to combine cases")
    parser.add_argument("--no-trace", action="store_true", help="validate results without a tracer")
    parser.add_argument("--repeat", type=int, default=1, help="run each --no-trace case N times")
    parser.add_argument("--check", action="store_true", help="check for excessive call counts")
    parser.add_argument(
        "--epoll",
        choices=("ENOSYS", "EPERM"),
        help="Linux only, make strace return this error from io_uring_setup to exercise epoll",
    )
    parser.add_argument("--json", type=Path, help="write the full per-case counts")
    parser.add_argument(
        "--kernel", action="store_true", help="macOS only, count syscalls and Mach traps via DTrace"
    )
    parser.add_argument(
        "--sudo", action="store_true", help="macOS only, run just DTrace via sudo -n"
    )
    args = parser.parse_args()
    if args.repeat < 1 or (args.repeat != 1 and not args.no_trace):
        parser.error("--repeat requires --no-trace and a positive count")
    if args.no_trace and (args.check or args.json or args.sudo):
        parser.error("--check, --json and --sudo all require tracing")
    if args.epoll and (args.no_trace or platform.system() != "Linux"):
        parser.error("--epoll requires tracing on Linux")
    if args.kernel and (args.no_trace or platform.system() != "Darwin"):
        parser.error("--kernel requires tracing on macOS")
    if platform.system() == "Linux":
        if args.sudo:
            parser.error("run strace as the same user as the Finch program")
        if not args.no_trace and not shutil.which("strace"):
            parser.error("install strace to profile on Linux")
    elif platform.system() != "Darwin":
        parser.error("this profiler supports macOS and Linux")
    elif os.geteuid() == 0:
        parser.error("run as a normal user, optionally with --sudo for DTrace")
    with tempfile.TemporaryDirectory() as folder:
        profile(args, Path(folder))


if __name__ == "__main__":
    main()
