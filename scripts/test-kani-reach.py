#!/usr/bin/env python3
"""Exercise the optional Kani entry probe with no solver dependency."""

from dataclasses import replace
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
from kani_reach import (REQUIRED_CRATES, REQUIRED_RUNTIME, Site, classify, instrument,
                        observations, require_entries, required_sites)

SAMPLE = Site("site00020", "crates/one/src/lib.rs", 2, 9, "block", 8, ("p", "q"))
ONE = """Checking harness p...

Check 7: cr::run.cover.1
     - Status: SATISFIED
     - Description: "finch_site00020"
     - Location: crates/one/src/lib.rs:2:9

SUMMARY:
 ** 0 of 54 failed (3 unreachable)
 ** 1 of 1 cover properties satisfied

VERIFICATION:- SUCCESSFUL

Manual Harness Summary:
Complete - 1 successfully verified harnesses, 0 failures, 1 total.
"""


class ReachTests(unittest.TestCase):
    def test_required_audit_cannot_shrink_to_declarations_or_skip_a_batch(self):
        sites = [replace(SAMPLE, file=f"crates/{name}/src/lib.rs") for name in REQUIRED_CRATES]
        sites.extend(replace(SAMPLE, file=name) for name in REQUIRED_RUNTIME)
        outside = replace(SAMPLE, file="crates/finch-rt/src/other.rs")
        self.assertEqual(required_sites(sites + [outside]), sites)
        # Both a new crate with its first unsafe block and a deeper ARC
        # submodule must join the gate on the first change that adds them.
        new = [SAMPLE, replace(SAMPLE, file="crates/finch-rt/src/arc/new/module.rs")]
        self.assertEqual(required_sites(sites + new + [outside]), sites + new)
        for index in range(len(sites)):
            with self.assertRaises(ValueError):
                required_sites(sites[:index] + sites[index + 1:])
            with self.assertRaises(ValueError):
                required_sites(sites[:index] + [replace(sites[index], entry=0)] + sites[index + 1:])
        require_entries({"reached": 2, "declaration": 1})
        for result in ({"declaration": 1}, {"reached": 3, "unreached": 1},
                       {"reached": 3, "not emitted": 2}, {"reached": 2, "unknown": 1}):
            with self.assertRaises(ValueError):
                require_entries(result)

    def test_only_the_named_proof_can_establish_entry(self):
        self.assertEqual(classify(SAMPLE, {("other", "SATISFIED")}), "not emitted")
        self.assertEqual(classify(SAMPLE, {("q", "UNREACHABLE")}), "unreached")
        self.assertEqual(classify(SAMPLE, {("q", "UNSATISFIABLE")}), "unreached")
        self.assertEqual(classify(SAMPLE, {("p", "UNREACHABLE"), ("q", "SATISFIED")}), "reached")
        self.assertEqual(classify(replace(SAMPLE, entry=0), set()), "declaration")

    def test_parse_marker_and_fail_closed_on_truncation(self):
        def read(text):
            return list(observations(text, ["p"], {SAMPLE.key}))

        self.assertEqual(read(ONE), [(SAMPLE.key, "p", "SATISFIED")])
        for text in [ONE.replace(" p...", " s..."), ONE.replace("site00020", "site00021"),
                     ONE.replace("SATISFIED", "unknown"), ONE + ONE, ONE[:-7],
                     ONE + "CBMC timed out\n", ONE.replace(" 0 of 54", " 1 of 54"),
                     ONE.replace(" 1 of 1", " 0 of 1"), ONE.replace("SUCCESSFUL", "FAILED")]:
            with self.subTest(text=text), self.assertRaises(ValueError):
                read(text)

    def test_rewrite_byte_offsets_once_and_preserve_line_numbers(self):
        with tempfile.TemporaryDirectory() as temp:
            work = Path(temp).resolve()
            src = work / SAMPLE.file
            src.parent.mkdir(parents=True)
            code = "// π 🐦\nunsafe fn f() { unsafe { run() } }\n".encode()
            src.write_bytes(code)
            first = replace(SAMPLE, entry=code.index(b"{") + 1)
            inner = replace(SAMPLE, entry=code.rindex(b"{") + 1, key="site00021")
            with self.assertRaises(ValueError):
                instrument(work, [inner, inner])
            with self.assertRaises(ValueError):
                instrument(work, [replace(inner, entry=2)])
            with self.assertRaises(ValueError):
                instrument(work, [replace(inner, file="../external.rs")])
            instrument(work, [inner, first, replace(SAMPLE, entry=0)])
            changed = src.read_bytes()
            self.assertEqual(changed.count(b"\n"), code.count(b"\n"))
            self.assertEqual(changed.count(b"kani::cover!"), 2)
            self.assertLess(changed.index(b"site00020"), changed.index(b"site00021"))


if __name__ == "__main__":
    unittest.main()
