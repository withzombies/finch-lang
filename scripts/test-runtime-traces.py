#!/usr/bin/env python3
"""Check the trace readers without kernel privileges or a Finch installation."""

from contextlib import redirect_stdout
from io import StringIO
from pathlib import Path
import runpy
import tempfile
import unittest

profiler = runpy.run_path(str(Path(__file__).with_name("profile-runtime.py")))
from runtime_traces.stacks import PAGE, SIZES, check_stacks, linux_counts

ROOT = SIZES["ROOT_BYTES"]
EXTRA = SIZES["GROWTH_BYTES"]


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
