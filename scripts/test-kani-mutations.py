"""A failed build or unrelated proof failure must never count as a caught fault."""

from contextlib import redirect_stdout
from dataclasses import replace
import io
import json
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent))
from kani_mutations import CATALOG, FAILED, cases, classify, clean_result, minimum, part, production_source, replay, run


class MutationGate(unittest.TestCase):
    def test_mutations_are_restricted_to_production_paths(self):
        for name in ("finch-text", "finch-fmt", "finchc", "finch-rt"):
            self.assertTrue(production_source(f"crates/{name}/src/lib.rs"))
        for path in ("tests/check.rs", "src/kani_proofs.rs", "src/lex/contracts.rs",
                     "src/kani_proofs/one.rs", "src/unit_tests.rs", "src/tests/two.rs",
                     "src/../one.rs", "src/foo.txt", "src/test.rs"):
            self.assertFalse(production_source("crates/finch-rt/" + path), path)
        self.assertFalse(production_source("crates/finch-nope/src/lib.rs"))

    @classmethod
    def setUpClass(cls):
        cls.case = cases()[0]
        name = cls.case.harness
        goals = minimum(name)
        cls.clean = f"""Checking harness {name}...
VERIFICATION RESULT:
 ** 0 of 18 failed (1 unreachable)
 ** {goals} of {goals} cover properties satisfied
VERIFICATION:- SUCCESSFUL
Manual Harness Summary:
Complete - 1 successfully verified harnesses, 0 failures, 1 total.
"""
        cls.failed = f"""Checking harness {name}...
VERIFICATION RESULT:
 ** 1 of 18 failed (1 unreachable)
Failed Checks: "{cls.case.expect}"
VERIFICATION:- FAILED
Manual Harness Summary:
Verification failed for - {name}
{FAILED}
"""

    def test_same_harness_clean_fault_clean(self):
        expected = [self.case.harness]
        self.assertEqual(clean_result(self.clean, expected), (1, minimum(expected[0])))
        self.assertEqual(classify(self.case, 1, self.failed), "caught")
        self.assertEqual(classify(self.case, 0, self.clean), "survived")

    def test_a_counterexample_can_make_later_cover_goals_unreachable(self):
        row = " ** 1 of 3 cover properties satisfied (2 unreachable)"
        result = self.failed.replace("Failed Checks:", row + "\nFailed Checks:")
        self.assertEqual(classify(self.case, 1, result), "caught")
        with self.assertRaises(ValueError):
            classify(self.case, 1, result.replace("2 unreachable", "3 unreachable"))

    def test_wrong_fault_or_wrong_proof_is_inconclusive(self):
        for output in [
            self.failed.replace(self.case.harness, "other_proof"),
            self.failed.replace(self.case.expect, "arithmetic overflow"),
            self.failed.replace("1 of 18", "2 of 18"),
            self.failed.replace(FAILED, ""),
            self.failed.replace("1 of 18", "1 of 1"),
            self.failed.replace("VERIFICATION RESULT:", ""),
            self.failed.replace("Manual Harness Summary:", ""),
            self.failed.replace("VERIFICATION RESULT:", "CBMC timed out.\nVERIFICATION RESULT:"),
            self.failed.replace("VERIFICATION RESULT:", " ** garbage\nVERIFICATION RESULT:"),
            self.failed + "CBMC timed out.\n",
            self.failed + self.failed,
            self.failed.replace("1 of 18", "2 of 18").replace(
                "Failed Checks:", "Failed Checks: unwinding assertion loop 1\nFailed Checks:"
            ),
        ]:
            with self.subTest(log=output), self.assertRaises(ValueError):
                classify(self.case, 1, output)

    def test_exit_status_alone_never_counts(self):
        for status, output in [
            (1, "error: cannot compile"),
            (1, "CBMC timed out.\n" + FAILED),
            (101, self.failed),
            (-9, self.failed),
            (0, self.failed),
            (1, self.clean),
            # Kani 0.68 old output can print a successful summary on timeout.
            (0, self.clean.split("VERIFICATION RESULT:")[0] + self.clean.splitlines()[-1]),
        ]:
            with self.subTest(status=status, log=output), self.assertRaises(ValueError):
                classify(self.case, status, output)

    def test_positive_controls_must_retain_required_cover_goals(self):
        without_goals = "\n".join(
            line for line in self.clean.splitlines() if "cover properties" not in line
        )
        with self.assertRaisesRegex(ValueError, "expected at least"):
            clean_result(without_goals, [self.case.harness])

    def test_caught_fault_requires_a_passing_restored_control(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            checkout, work, logs = (root / name for name in ("src", "work", "logs"))
            for path in (checkout, work, logs, checkout / "stdlib"):
                path.mkdir()
            for name in ("Cargo.toml", "Cargo.lock", "clippy.toml"):
                (checkout / name).touch()
            source = checkout / self.case.path
            source.parent.mkdir(parents=True)
            source.write_text(self.case.before)
            seen = []

            def fake_proof(work, package, names, log, timeout):
                self.assertEqual(names, [self.case.harness])
                seen.append((work / self.case.path).read_text())
                code, text = [(0, self.clean), (1, self.failed), (1, self.failed)][len(seen) - 1]
                log.write_text(text)
                return code

            with patch("kani_mutations.ROOT", checkout), patch("kani_mutations.prove", fake_proof):
                with redirect_stdout(io.StringIO()), self.assertRaisesRegex(ValueError, "restored"):
                    run(work, [self.case], logs, 1)
            self.assertEqual(seen, [self.case.before, self.case.after, self.case.before])
            self.assertEqual(source.read_text(), self.case.before)
            self.assertEqual(json.loads((logs / "results.json").read_text())[0]["result"], "caught")
            self.assertFalse((logs / "summary.json").exists())

    def test_companion_failure_must_be_declared(self):
        logs = self.failed.replace("1 of 18", "2 of 18").replace(
            "VERIFICATION:- FAILED",
            'Failed Checks: "first line\nsecond line"\nVERIFICATION:- FAILED',
        )
        with self.assertRaisesRegex(ValueError, "wrong failure"):
            classify(self.case, 1, logs)
        allowed = replace(self.case, related=("first line second line",))
        self.assertEqual(classify(allowed, 1, logs), "caught")
        with self.assertRaisesRegex(ValueError, "wrong failure"):
            classify(allowed, 1, logs.replace(self.case.expect, "unexpected assertion"))

    def test_saved_evidence_requires_the_same_inputs_and_complete_controls(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            checkout, work, logs = (root / name for name in ("src", "work", "logs"))
            for path in (checkout, work, logs, checkout / "stdlib"):
                path.mkdir()
            for name in ("Cargo.toml", "Cargo.lock", "clippy.toml"):
                (checkout / name).touch()
            source = checkout / self.case.path
            source.parent.mkdir(parents=True)
            source.write_text(self.case.before)
            proof = source.with_name("kani_proofs.rs")
            proof.write_text("original proof")

            def fake_proof(work, package, names, log, timeout):
                changed = (work / self.case.path).read_text() != self.case.before
                text = self.failed if changed else self.clean
                log.write_text(text)
                return int(changed)

            with patch("kani_mutations.ROOT", checkout), patch("kani_mutations.prove", fake_proof):
                with redirect_stdout(io.StringIO()):
                    self.assertTrue(run(work, [self.case], logs, 1))
                    self.assertTrue(replay(logs, [self.case]))
                restore = logs / f"{self.case.package}-restored.log"
                for path, replacement in [
                    (proof, "changed proof"),
                    (source, self.case.before + " changed"),
                    (logs / f"{self.case.id}.log", self.failed.replace(self.case.expect, "wrong")),
                    (logs / "results.json", "[]"),
                    (logs / "summary.json", "{}"),
                    (restore, ""),
                    (restore, self.clean.replace("of 18", "of 17")),
                ]:
                    with self.subTest(file=path):
                        original = path.read_text()
                        path.write_text(replacement)
                        with self.assertRaises(ValueError):
                            replay(logs, [self.case])
                        path.write_text(original)
                restore.unlink()
                with self.assertRaises(FileNotFoundError):
                    replay(logs, [self.case])

    def test_replay_rejects_interchanged_logs_for_the_same_assertion(self):
        # Two io_uring faults can break the same completion invariant.
        # Rechecking that message alone cannot establish which run it came from.
        first = replace(self.case, id="first", before="original", after="wrong")
        second = replace(first, id="second", after="worse")
        selected = [first, second]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            checkout, work, logs = (root / name for name in ("src", "work", "logs"))
            for path in (checkout, work, logs, checkout / "stdlib"):
                path.mkdir()
            for name in ("Cargo.toml", "Cargo.lock", "clippy.toml"):
                (checkout / name).touch()
            source = checkout / first.path
            source.parent.mkdir(parents=True)
            source.write_text(first.before)

            def fake_proof(work, package, names, log, timeout):
                changed = (work / first.path).read_text() != first.before
                text = f"Run {log.stem}\n" + (self.failed if changed else self.clean)
                log.write_text(text)
                return int(changed)

            with patch("kani_mutations.ROOT", checkout), patch("kani_mutations.prove", fake_proof):
                with redirect_stdout(io.StringIO()):
                    self.assertTrue(run(work, selected, logs, 1))
                    self.assertTrue(replay(logs, selected))
                    for a, b in [("first", "second"),
                                 (first.package + "-baseline", first.package + "-restored")]:
                        left, right = logs / f"{a}.log", logs / f"{b}.log"
                        lbytes, rbytes = left.read_bytes(), right.read_bytes()
                        left.write_bytes(rbytes)
                        right.write_bytes(lbytes)
                        with self.subTest(a=a), self.assertRaisesRegex(ValueError, "log digest"):
                            replay(logs, selected)
                        left.write_bytes(lbytes)
                        right.write_bytes(rbytes)

    def test_required_cases_cannot_disappear_or_change_proofs(self):
        rows = json.loads(CATALOG.read_text())
        other = next(row["harness"] for row in rows if row["harness"] != self.case.harness)
        with tempfile.TemporaryDirectory() as tmp:
            catalog = Path(tmp) / "catalog.json"
            with patch("kani_mutations.CATALOG", catalog):
                for incomplete in (rows[:1], rows[1:], [dict(rows[0], harness=other), *rows[1:]]):
                    catalog.write_text(json.dumps(incomplete))
                    with self.subTest(size=len(incomplete)), self.assertRaisesRegex(
                        ValueError, "required mutation"
                    ):
                        cases()
                duplicate = dict(rows[0], id="same-edit-again")
                catalog.write_text(json.dumps([*rows, duplicate]))
                with self.assertRaisesRegex(ValueError, "duplicates"):
                    cases()

    def test_parts_cover_every_case_once(self):
        entries = cases()
        for count in (1, 3, 4):
            parts = [part(entries, f"{n}/{count}") for n in range(1, count + 1)]
            ids = [case.id for selected in parts for case in selected]
            self.assertCountEqual(ids, [case.id for case in entries])
            proofs = [{case.harness for case in selected} for selected in parts]
            self.assertEqual(sum(map(len, proofs)), len(set.union(*proofs)))
        for spec in ("0/3", "4/3", "1", "1/0", "1/9999", "-1/3"):
            with self.subTest(spec=spec), self.assertRaisesRegex(ValueError, "invalid part"):
                part(entries, spec)

    def test_no_op_ambiguous_and_stale_edits_are_invalid(self):
        edit = replace(self.case, before="old", after="new")
        self.assertEqual(edit.apply("the old condition"), "the new condition")
        for source, change in [
            ("stale", edit),
            ("old+old", edit),
            ("old", replace(edit, after="old")),
        ]:
            with self.assertRaisesRegex(ValueError, "unambiguous"):
                change.apply(source)


if __name__ == "__main__":
    unittest.main()
