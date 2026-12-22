"""Negative checks for the sanitizer driver, independent of Rust and libcurl."""

from pathlib import Path
import runpy
import unittest
from unittest.mock import patch


driver = runpy.run_path(str(Path(__file__).resolve().parents[1] / "test-sanitizers.py"))
http = driver["CURL_TEST"]
passed = (f"test {http} ... ok\n"
          "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 10 filtered out;\n")
leak = """ERROR: LeakSanitizer: detected memory leaks
Direct leak of 64 byte(s) in 1 object(s) allocated from:
    #0 0x123 in calloc+0x1
    #1 0x123 in _malloc_type_calloc_outlined+0x2
    #2 0x123 in _dispatch_continuation_alloc_from_heap+0x3 (libdispatch.dylib:arm64)
    #3 0x123 in _dispatch_apply_with_attr_f+0x4
    #4 0x123 in dispatch_apply+0x5
    #5 0x123 in dispatch_apply+0x6
    #6 0x123 in _CFPreferencesCopyAppValueWithContainerAndConfiguration+0x7
    #7 0x123 in SCDynamicStoreCopyProxiesWithOptions+0x8
    #8 0x123 in Curl_macos_init+0x9
    #9 0x123 in global_init+0xa
    #10 0x123 in curl_global_init+0xb (libcurl.4.dylib:arm64)
SUMMARY: AddressSanitizer: 64 byte(s) leaked in 1 allocation(s).
"""


class DriverTests(unittest.TestCase):
    def compare(self, control, actual):
        def command(log, *args, **kwargs):
            if log.name == "curl-build.log":
                return 0, ""
            finch = log.name.startswith("curl-finch")
            report = actual if finch else control
            return (23 if report else 0), (passed if finch else "") + report

        check = driver["curl_check"]
        with patch.dict(check.__globals__, command=command), patch("builtins.print"):
            return check("test", {}, Path(), Path(), 11)

    def test_only_matching_reports_allow_the_system_finding(self):
        self.assertFalse(self.compare("", ""))
        self.assertTrue(self.compare(leak, leak.replace("0x123", "0x456")))
        for other in ("", leak.replace("+0x7", "+0xff"), leak.replace("libdispatch", "other")):
            with self.assertRaises(RuntimeError):
                self.compare(leak, other)
        with self.assertRaises(RuntimeError):
            self.compare("", leak)

    def test_even_matching_reports_must_be_the_known_single_allocation(self):
        for report in (leak + leak, leak.replace("64 byte", "65 byte"),
                       leak.replace("#7", "#8"), leak.replace("Curl_macos_init", "other")):
            with self.assertRaises(RuntimeError):
                self.compare(report, report)

    def test_missing_filtered_or_duplicate_results_fail(self):
        for output in ("", passed.replace(http, "other"), passed.replace("10 filtered", "0 filtered"),
                       passed.splitlines()[0], passed + passed):
            with self.assertRaises(RuntimeError):
                driver["check_results"]("test.log", output, {http}, 11)

    def test_empty_binary_still_needs_a_summary(self):
        summary = "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;"
        driver["check_results"]("test.log", summary, set(), 0)
        with self.assertRaises(RuntimeError):
            driver["check_results"]("test.log", "", set(), 0)


class NativePrograms(unittest.TestCase):
    def test_a_missed_planted_leak_stops_the_run(self):
        check = driver["planted_check"]
        report = "Direct leak of 7777 byte(s) in 1 object(s) allocated from:"
        for result, passes in [((23, report), True), ((0, "test result: ok."), False),
                               ((23, "Direct leak of 64 byte(s) in 1 object(s)"), False)]:
            with self.subTest(result=result), patch("builtins.print"), \
                    patch.dict(check.__globals__, command=lambda *_, **__: result):
                if passes:
                    check(Path("test"), {}, Path("logs"))
                else:
                    with self.assertRaisesRegex(RuntimeError, "missed a planted leak"):
                        check(Path("test"), {}, Path("logs"))

    def test_real_programs_have_distinct_logs(self):
        programs = driver["native_programs"]()
        names = {source.stem for source in programs}
        self.assertEqual(len(names), len(programs))
        self.assertTrue({"transfer_cycles", "local_cycles", "collection_cycles",
                         "resource_lifetimes", "actor_cycles"} <= names)

    def test_missing_or_duplicate_workload_stops_the_run(self):
        programs = driver["native_programs"]
        for entries in [("absent_case",), ("local_cycles", "local_cycles")]:
            with patch.dict(programs.__globals__, OWNERSHIP_CASES=entries):
                with self.assertRaises(RuntimeError):
                    programs()


if __name__ == "__main__":
    unittest.main()
