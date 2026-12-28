#!/usr/bin/env python3
"""Tests of kani_memory.py with small programs in the place of the solver."""
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
from kani_memory import proof_name  # noqa: E402


class Memory(unittest.TestCase):
    def run_solver(self, megabytes, limit, code=0):
        with tempfile.TemporaryDirectory() as folder:
            solver, peaks = Path(folder, "cbmc"), Path(folder, "peaks")
            os.symlink(shutil.which("perl"), solver)
            work = f"my $x = 'a' x ({megabytes} << 20); sleep 2; exit {code}"
            line = f"'{solver}' -e \"\\$ARGV[0]; {work.replace('$x', chr(92) + '$x')}\" x6memory7proof_a.out; exit $?"
            run = subprocess.run([sys.executable, "-I", HERE / "kani_memory.py", "--limit", str(limit), "--peaks", peaks,
                                  "--", "bash", "-c", line], capture_output=True, text=True, timeout=60)
            return run, peaks.read_text()

    def test_a_large_proof_is_stopped_and_named(self):
        run, _ = self.run_solver(300, 0.1)
        self.assertNotEqual(run.returncode, 0, run.stderr)
        self.assertIn("proof_a took more than 0.1 GB of memory and was stopped", run.stdout)

    def test_a_small_proof_ends_as_it_would_alone(self):
        for code in (0, 3):
            run, peaks = self.run_solver(20, 0.5, code)
            self.assertEqual((run.returncode, run.stdout), (code, ""), run.stderr)
            self.assertRegex(peaks, r"^\d+\tproof_a\n$")

    def test_names(self):
        self.assertEqual(proof_name("cbmc --x /t/finch_rt-d9__RNvNtCs1D_8finch_rt11kani_proofs8sync_fns12proof_a_long.out"), "proof_a_long")
        self.assertEqual(proof_name("cbmc 111proof_a_b_c.out"), "proof_a_b_c")
        self.assertEqual(proof_name("cbmc x_18b_8sync_fns7proof_a.out"), "proof_a")
        self.assertEqual(proof_name("cbmc --version"), "a proof without a known name")


if __name__ == "__main__":
    unittest.main()
