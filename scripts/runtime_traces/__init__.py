"""Run a Finch fixture unprivileged and validate its reply under either tracer."""
from contextlib import suppress
import errno
import os
from pathlib import Path
import pty
import select
import signal
import subprocess
import sys
import time

HERE = Path(__file__).resolve().parent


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


# DTrace -c would also elevate the fixture under sudo. Keep the paused
# launcher alive until its child exits, since -p can detach at exec.
LAUNCHER = """
import os, sys
print('ready', flush=True)
if input() != 'go':
    sys.exit(1)
sys.exit(os.spawnv(os.P_WAIT, sys.argv[1], sys.argv[1:]))
"""


def finish_tracer(trace, mode):
    # The normal path already waited for the trace. On an attachment or
    # fixture failure, keep the original exception even if cleanup times out.
    if trace.poll() is not None:
        return
    with suppress(ProcessLookupError, PermissionError):
        trace.send_signal(signal.SIGINT)
    try:
        trace.wait(timeout=5)
    except subprocess.TimeoutExpired:
        print(f"{mode}: tracer process {trace.pid} did not exit. Check the host before retrying.",
              file=sys.stderr)


def mac_trace(command, sudo, kernel=False, *, timer_race=False, stack_sizes=None, from_exec=False):
    if timer_race:
        # Restrict -w to our one bounded, opt-in timing experiment.
        program = "timer-race.d"
    elif from_exec:
        program = "from-exec.d"
    else:
        program = "kernel.d" if kernel else "library.d"
    probes = (HERE / program).read_text()
    if stack_sizes:
        probes += (HERE / "stacks.d").read_text().replace(
            "FIXTURE", "(fixture && pid == fixture)" if from_exec else "(pid == $target)"
        )
        for key, size in stack_sizes.items():
            probes = probes.replace(key, str(size))
    # Start only our own fixture and leave it blocked on stdin. A PTY lets
    # us see BEGIN immediately, even when the report is redirected to a file.
    launch = [sys.executable, "-I", "-c", LAUNCHER, *command] if from_exec else [*command, "--attach"]
    with subprocess.Popen(
        launch,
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
                *(["-w"] if timer_race else []),
                "-n",
                probes,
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
                    status = trace.poll()
                    if status is not None or time.monotonic() > deadline:
                        cause = "timed out" if status is None else f"exited with status {status}"
                        raise RuntimeError(
                            f"{command[1]}: DTrace {cause} before the workload started\n"
                            + report.decode(errors="replace")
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
                    any(word in line.lower() for word in (b"drop", b"error on enabled probe"))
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
                if from_exec and counts.get("fixture:exec") != 1:
                    raise RuntimeError(f"{command[1]} missed the fixture's exec")
                if kernel and not timer_race and not (counts.get("write") and counts.get("exit")):
                    raise RuntimeError(f"{command[1]} has an incomplete kernel trace: {counts}")
                return counts
            finally:
                stop_group(child)
                finish_tracer(trace, command[1])
        finally:
            stop_group(child)
            if slave is not None:
                os.close(slave)
            os.close(master)
