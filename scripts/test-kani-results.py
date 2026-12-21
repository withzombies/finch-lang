"""Exercise the proof gate with terse results, including Kani's successful partial cover."""

from pathlib import Path
import sys
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
from kani_results import REQUIRED, validate


def report(name="one", reached=4, goals=4):
    cover = f" ** {reached} of {goals} cover properties satisfied\n" if goals else ""
    return f"""Checking harness {name}...
  - Stub: crate :: f -> fixture

VERIFICATION RESULT:
 ** 0 of 752 failed (7 unreachable)

{cover}
VERIFICATION:- SUCCESSFUL
Verification Time: 5.1s

"""


def summary(n=1):
    return f"Manual Harness Summary:\nComplete - {n} successfully verified harnesses, 0 failures, {n} total.\n"


class ProofGate(unittest.TestCase):
    def test_accepts_checks_with_and_without_coverage_in_any_order(self):
        log = report("two", goals=0) + report() + summary(2)
        self.assertEqual(validate(log, "example", ["one", "two"]), (2, 4))

    def test_kani_can_succeed_after_an_assumption_excludes_rollover(self):
        with self.assertRaisesRegex(ValueError, "reached 1 of 4"):
            validate(report(reached=1) + summary(), "example", ["one"])

    def test_unfiltered_abi_run_must_keep_existing_proofs_and_accept_new_ones(self):
        names = list(REQUIRED["finch-abi"])
        full = "".join(report(name, n, n) for name, n in REQUIRED["finch-abi"].items())
        n = len(names) + 1
        self.assertEqual(validate(full + report() + summary(n), "finch-abi", []), (n, sum(REQUIRED["finch-abi"].values()) + 4))
        with self.assertRaisesRegex(ValueError, "missing required"):
            validate(report(names[0], goals=0) + summary(), "finch-abi", [])

    def test_every_selected_name_must_run_exactly_once(self):
        for expected in (["one", "two"], ["one", "one"], ["other"]):
            with self.subTest(expected=expected), self.assertRaisesRegex(ValueError, "selection"):
                validate(report() + summary(), "example", expected)

    def test_must_reach_checks_as_well_as_goals(self):
        for result in ("1 of 752 failed", "0 of 7 failed", "0 of 0 failed", "unknown format"):
            with self.subTest(result=result), self.assertRaises(ValueError):
                validate(report().replace("0 of 752 failed", result) + summary(), "example", ["one"])

    def test_a_removed_goal_or_entire_required_harness_is_a_failure(self):
        required = REQUIRED["scheduler"]
        full = "".join(report(name, n, n) for name, n in required.items())
        log = full + summary(len(required))
        self.assertEqual(validate(log, "scheduler", list(required)), (len(required), sum(required.values())))
        with self.assertRaisesRegex(ValueError, "expected at least"):
            validate(log.replace("4 of 4", "3 of 3"), "scheduler", list(required))
        with self.assertRaisesRegex(ValueError, "missing required"):
            validate(report() + summary(), "scheduler", ["one"])

    def test_only_one_complete_success_report_is_accepted(self):
        header, result = "Manual Harness Summary:", "VERIFICATION RESULT:"
        full = report() + summary()
        for log in (
            full.replace(header, ""), full.replace(header, header + "\n" + header),
            full.replace(result, ""), full.replace(result, result + "\n" + result),
            full + "CBMC timed out.\n", "CBMC timed out.\n" + full,
            full.replace(result, "CBMC timed out.\n" + result),
            full.replace(result, "Failed Checks: lost claim\n" + result),
            full.replace(result, "").replace(header, result + "\n" + header),
            full.replace(result, "VERIFICATION:- SUCCESSFUL\n" + result, 1)
                .replace("VERIFICATION:- SUCCESSFUL\nVerification Time:", "Verification Time:"),
        ):
            with self.subTest(log=log), self.assertRaises(ValueError):
                validate(log, "example", ["one"])

    def test_fails_closed_when_output_is_incomplete_or_duplicated(self):
        for log in ("", summary(), report(), report() + summary(2), report() * 2 + summary(2),
                    report("other") + summary(), report().replace("SUCCESSFUL", "FAILED") + summary(),
                    report().replace("cover properties satisfied", "unknown format") + summary()):
            with self.subTest(log=log), self.assertRaises(ValueError):
                validate(log, "example", ["one"])


if __name__ == "__main__":
    unittest.main()
