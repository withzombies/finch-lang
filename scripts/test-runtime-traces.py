#!/usr/bin/env python3
"""Check the trace readers without kernel privileges or a Finch installation."""

from contextlib import redirect_stderr, redirect_stdout
from io import StringIO
import os
from pathlib import Path
import runpy
import signal
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import Mock, patch

profiler = runpy.run_path(str(Path(__file__).with_name("profile-runtime.py")))
from runtime_traces import finish_tracer, host_lock
from runtime_traces.stacks import PAGE, SIZES, check_stacks, linux_counts

ROOT = SIZES["ROOT_BYTES"]
EXTRA = SIZES["GROWTH_BYTES"]


class TraceIsolationTests(unittest.TestCase):
    def test_traces_exclude_other_traces_and_safety_jobs_in_both_orders(self):
        with tempfile.TemporaryDirectory() as home, patch.dict(os.environ, HOME=home), \
                patch.object(sys, "platform", "darwin"):
            with host_lock.macos_run(), host_lock.macos_run():
                with self.assertRaisesRegex(SystemExit, "safety check"):
                    with host_lock.macos_run(tracing=True):
                        self.fail("trace overlapped two safety checks")
            with host_lock.macos_run(tracing=True):
                for tracing in [True, False]:
                    with self.assertRaisesRegex(SystemExit, "DTrace"):
                        with host_lock.macos_run(tracing=tracing):
                            self.fail("second job started during a trace")
            with host_lock.macos_run():
                pass

    def test_shell_lock_survives_helper_exit_and_releases_on_failure(self):
        # No DTrace invocation, sudo or actual compiler work. The shell and
        # Python helpers must agree even if started from different processes.
        root = Path(__file__).resolve().parents[1]
        probe = (
            "import runpy,sys; sys.platform='darwin'; "
            "lock=runpy.run_path('scripts/runtime_traces/host_lock.py'); "
            "guard=lock['macos_run'](tracing=True); guard.__enter__()"
        )
        command = [
            "/bin/bash", "-ec",
            'OSTYPE=darwin-test; source scripts/runtime_traces/safety-lock.sh; "$1" -I -c "$2"',
            "test", sys.executable, probe,
        ]
        with tempfile.TemporaryDirectory() as home:
            env = dict(os.environ, HOME=home)
            result = subprocess.run(command, cwd=root, env=env, text=True, capture_output=True)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("safety check is active", result.stderr)
            subprocess.run([sys.executable, "-I", "-c", probe], cwd=root, env=env, check=True)

    def test_stuck_tracer_does_not_replace_the_attachment_error(self):
        trace = Mock(pid=123)
        trace.poll.return_value = None
        trace.wait.side_effect = subprocess.TimeoutExpired("tracer", 5)
        errors = StringIO()
        with redirect_stderr(errors), self.assertRaisesRegex(RuntimeError, "attach"):
            try:
                raise RuntimeError("attach failed")
            finally:
                finish_tracer(trace, "permits")
        trace.send_signal.assert_called_once_with(signal.SIGINT)
        self.assertIn("permits: tracer process 123 did not exit", errors.getvalue())


class StackTests(unittest.TestCase):
    def collect(self, *threads):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for i, data in enumerate(threads):
                (root / f"vm.{i}").write_text(data)
            return linux_counts(root.glob("vm.*"))

    def setUp(self):
        self.reserve = (
            f"mmap(NULL, {ROOT}, PROT_READ|PROT_WRITE, "
            "MAP_PRIVATE|MAP_ANONYMOUS|MAP_STACK, -1, 0) = 0x10000\n"
        )
        self.protect = f"mprotect(0x10000, {PAGE}, PROT_NONE) = 0\n"
        self.release = f"munmap(0x10000, {ROOT}) = 0\n"
        self.idle = self.collect(self.reserve, self.protect, self.release)

    def test_address_reuse_and_unrelated_heap_mapping(self):
        # glibc can allocate a hash table with exactly the page-rounded
        # reservation of a linked segment, without a stack guard.
        heap = self.reserve.replace("|MAP_STACK", "").replace(str(ROOT), str(EXTRA))
        sample = self.collect((self.reserve + self.protect) * 2, self.release * 2 + heap)
        self.assertEqual(sample[f"stack:mmap-{ROOT}"], 2)
        self.assertNotIn(f"stack:mmap-{EXTRA}", sample)
        with redirect_stdout(StringIO()):
            check_stacks({"idle": self.idle, "tails": sample}, linux=True)

    def test_wrong_address_and_missing_second_release(self):
        for release in (self.release, self.release + self.release.replace("0x10000", "0x30000")):
            sample = self.collect((self.reserve + self.protect) * 2, release)
            with self.assertRaisesRegex(RuntimeError, "unmatched"), redirect_stdout(StringIO()):
                check_stacks({"idle": self.idle, "tails": sample}, linux=True)

    def test_guard_belongs_to_the_mapping(self):
        sample = self.collect(self.reserve, self.protect.replace("0x10000", "0x30000"), self.release)
        with self.assertRaisesRegex(RuntimeError, "missing guards"), redirect_stdout(StringIO()):
            check_stacks({"idle": self.idle, "tails": sample}, linux=True)

    def test_reject_partial_trace_and_missing_baseline(self):
        with self.assertRaisesRegex(RuntimeError, "incomplete"):
            self.collect("mmap(NULL, 81920, PROT_WRITE, MAP_STACK <unfinished ...>\n")
        with self.assertRaisesRegex(RuntimeError, "missing startup"):
            check_stacks({"idle": {}}, linux=True)

    def test_each_worker_can_reuse_two_roots_in_a_wave(self):
        def check(roots):
            counts = {f"stack:{call}-{ROOT}": roots for call in ("mmap", "munmap")}
            counts[f"stack:mprotect-{PAGE}"] = roots
            with redirect_stdout(StringIO()):
                check_stacks({"idle": self.idle, "joins4x": counts}, linux=True, workers=4)

        check(4 * (5000 - 8))
        with self.assertRaisesRegex(RuntimeError, "observed only"):
            check(4 * (5000 - 8) - 1)

    def test_dtrace_startup_offset_cannot_hide_a_missing_release(self):
        key = f"stack:munmap-{ROOT}"
        sample = {"idle": {key: 1}, "tails": self.idle.copy()}
        with self.assertRaisesRegex(RuntimeError, "unmatched"), redirect_stdout(StringIO()):
            check_stacks(sample, linux=False)
        sample["tails"][key] += 1
        with redirect_stdout(StringIO()):
            check_stacks(sample, linux=False)


class TraceLimits(unittest.TestCase):
    def test_macos_kernel_and_library_spellings(self):
        for key in ("psynch_cvwait", "bsdthread_create"):
            for prefix in ("", "__"):
                with self.subTest(operation=prefix + key), self.assertRaisesRegex(RuntimeError, key):
                    profiler["check_counts"]({"idle": {}, "timer": {prefix + key: 999}}, False, None)

    def test_dropped_process_tree_and_lost_tail_optimization(self):
        with self.assertRaisesRegex(RuntimeError, "echo child"):
            profiler["check_counts"]({"idle": {"fixture:exec": 1}, "process": {}}, False, None)
        for mode in ("tails", "forks"):
            with self.subTest(mode=mode), self.assertRaisesRegex(RuntimeError, "mmap"):
                profiler["check_counts"]({"idle": {}, mode: {"mmap": 1024}}, True, None)

    def test_epoll_must_really_replace_the_ring(self):
        for reason in ("ENOSYS", "EPERM"):
            with self.subTest(reason=reason), self.assertRaisesRegex(RuntimeError, "epoll fallback"):
                profiler["check_counts"]({"idle": {"io_uring_setup": 1, "io_uring_enter": 1}}, True, reason)

    def test_direct_epoll_rejects_even_one_file_ring_and_idle_only_registrations(self):
        check = profiler["check_backend"]
        idle = {"epoll_create1": 1, "epoll_ctl": 1, "epoll_pwait": 1}
        sample = {"idle": idle, "rearm": dict(idle, epoll_ctl=12)}
        check(sample, "epoll")
        with self.assertRaisesRegex(RuntimeError, "did not exercise"):
            check(sample, "io_uring")
        with self.assertRaisesRegex(RuntimeError, "eventfd"):
            check({"idle": idle, "rearm": idle}, "epoll")
        with self.assertRaisesRegex(RuntimeError, "did not wait"):
            check({"idle": idle, "rearm": dict(idle, epoll_ctl=3, epoll_pwait=0)}, "epoll")
        for op in ("io_uring_setup", "io_uring_register", "io_uring_enter"):
            sample["file"] = {**idle, op: 1}
            with self.subTest(op=op), self.assertRaisesRegex(RuntimeError, "file used io_uring"):
                check(sample, "epoll")


if __name__ == "__main__":
    unittest.main()
