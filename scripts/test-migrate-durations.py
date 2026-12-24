#!/usr/bin/env python3
"""Check what migrate-durations.py changes, reports and leaves alone."""
import subprocess, sys, tempfile, unittest
from pathlib import Path

SCRIPT = Path(__file__).with_name("migrate-durations.py")


def migrate(name, text):
    """The new text and the notes, after checking that a second run changes nothing."""
    with tempfile.TemporaryDirectory() as folder:
        file = Path(folder, name)
        file.write_text(text)
        run = lambda: subprocess.run([sys.executable, "-I", SCRIPT, file], capture_output=True, text=True, check=True).stdout
        notes, new = run(), file.read_text()
        run()
        assert file.read_text() == new, "a second run changed the file"
        return new, notes


class Migration(unittest.TestCase):
    def test_literals_take_their_largest_unit_and_the_import_is_added(self):
        new, notes = migrate("a.finch", "import tasks\n\nfunc main() {\n    tasks.sleep(milliseconds: 60_000)\n"
                             "    tasks.sleep(milliseconds: 1500)\n    tasks.sleep(milliseconds: n + 1)\n}\n")
        self.assertIn("import tasks\nimport time\n", new)
        for call in ("minutes(1)", "milliseconds(1500)", "milliseconds(n + 1)"):
            self.assertIn(f"tasks.sleep(time.Duration.{call})", new)
        self.assertNotIn("a.finch:", notes)

    def test_zero_that_meant_no_limit_is_not_turned_into_a_limit(self):
        new, notes = migrate("a.finch", "func f() {\n    get(r.withTimeoutMs(0))\n    get(r.withTimeoutMs(limit))\n"
                             "    pipeline(all, timeoutMs: 0)\n    c.timeoutMs(0)\n    pipeline(all, timeoutMs: -1)\n}\n")
        self.assertIn("r.withoutTimeout()", new)
        self.assertIn("pipeline(all, timeout: nil)", new)
        self.assertIn("c.timeoutMs(0)", new)
        self.assertIn("timeoutMs: -1", new)
        for line in (3, 5, 6):
            self.assertIn(f"a.finch:{line}: ", notes)

    def test_functions_of_the_program_and_patterns_are_left_and_reported(self):
        new, notes = migrate("a.finch", "func poll(_ n: Int, timeoutMs: Int) -> Int { n }\nfunc retry(delayMs: Int) {}\n"
                             "func main() {\n    retry(delayMs: 5)\n    match r {\n        case .err(.timedOut(50)) => {}\n    }\n}\n")
        self.assertIn("retry(delayMs: 5)", new)
        self.assertIn(".timedOut(50)", new)
        self.assertIn("a.finch:4: ", notes)
        self.assertIn("a.finch:6: ", notes)

    def test_helpers_in_a_test_file_get_an_import_they_can_use(self):
        body = "tasks\nfunc helper() { tasks.sleep(milliseconds: 1) }\n"
        self.assertIn("import tasks\nimport time\n", migrate("a_tests.finch", "import " + body)[0])
        self.assertIn("@Test import tasks\nimport time\n", migrate("a_tests.finch", "@Test import " + body)[0])
        test = "@Test import tasks\n\n@Test\nfunc rests() {\n    tasks.sleep(milliseconds: 1)\n}\n"
        self.assertIn("@Test import tasks\n@Test import time\n", migrate("a_tests.finch", test)[0])
        self.assertIn("@Test import time\n", migrate("a.finch", test)[0])
        helper = "@Test import time\n\nfunc h(_ s: Semaphore) {\n    _ = s.withPermit(waitingAtMost: 40) {}\n}\n"
        self.assertTrue(migrate("a_tests.finch", helper)[0].startswith("import time\n"))

    def test_strings_and_nested_calls(self):
        new, _ = migrate("a.finch", 'import tasks\nfunc f() { _ = tasks.withTimeout(milliseconds: pick("a, (b", 3)) { tasks.sleep(milliseconds: 1) } }\n')
        self.assertIn('withTimeout(time.Duration.milliseconds(pick("a, (b", 3))) { tasks.sleep(time.Duration.milliseconds(1)) }', new)

    def test_times_that_a_program_reads_stay_numbers_only_in_code(self):
        new, _ = migrate("a.finch", "/// Read `tasks.remainingMilliseconds()`.\nfunc f() {\n    let a = tasks.remainingMilliseconds()\n"
                         "    let b = tasks.remainingMilliseconds().isSome\n    let c = now.elapsedMillis(since: then)\n}\n")
        self.assertIn("/// Read `tasks.remainingTime()`.\n", new)
        self.assertIn("let a = tasks.remainingTime().map({ left in left.asMilliseconds() })\n", new)
        self.assertIn("let b = tasks.remainingTime().isSome\n", new)
        self.assertIn("let c = now.elapsed(since: then).asMilliseconds()\n", new)

    def test_a_number_that_was_a_duration_is_one_again(self):
        call = "import tasks\nimport time\nfunc f() { tasks.sleep(milliseconds: self.pause.asMilliseconds()) }\n"
        self.assertIn("tasks.sleep(self.pause)", migrate("a.finch", call)[0])
        own = migrate("a.finch", call + "impl Beat {\n    func asMilliseconds() -> Int { 1 }\n}\n")[0]
        self.assertIn("tasks.sleep(time.Duration.milliseconds(self.pause.asMilliseconds()))", own)

    def test_zero_is_a_constant(self):
        source = "import time\nfunc f() { print(time.Duration.zero().isZero()); g(Duration.zero()) }\n"
        self.assertIn("print(time.Duration.zero.isZero()); g(Duration.zero)", migrate("a.finch", source)[0])

    def test_a_time_that_a_text_shows_is_reported(self):
        new, notes = migrate("a.finch", "import process\nfunc f() {\n    match process.run(c) {\n"
                             "        case let .err(.timedOut(ms)) => print(f\"{ms} ms\")\n    }\n    print(f\"{pool.waitLimit} ms\")\n}\n")
        self.assertIn("a.finch:4: ", notes)
        self.assertIn("a.finch:6: ", notes)

    def test_the_limits_of_a_server(self):
        new, notes = migrate("a.finch", "func f() {\n    http.Server.bind(a, maxInFlight: 4, graceMs: 0, readTimeoutMs: 0,\n"
                             "        bodyTimeoutMs: 10_000, writeTimeoutMs: slow, dropWithinMs: 0)\n}\n")
        self.assertIn("grace: time.Duration.zero, readTimeout: nil,\n        bodyTimeout: .some(time.Duration.seconds(10)), "
                      "writeTimeout: .some(time.Duration.milliseconds(slow)), dropWithin: time.Duration.zero)", new)
        self.assertEqual(notes.count("0 meant no limit"), 1)

    def test_markdown_and_rust(self):
        new, _ = migrate("a.md", "```finch\nimport tasks\nfunc main() { tasks.sleep(milliseconds: 0) }\n```\n")
        self.assertIn("import time\nfunc main() { tasks.sleep(time.Duration.zero) }", new)
        new, _ = migrate("a.rs", 'const A: &str = r#"\nimport tasks\nfunc main() { tasks.sleep(milliseconds: 2000) }\n"#;\nfn sleep(milliseconds: u64) {}\n')
        self.assertIn("import time\nfunc main() { tasks.sleep(time.Duration.seconds(2)) }", new)
        self.assertIn("fn sleep(milliseconds: u64) {}", new)


if __name__ == "__main__":
    unittest.main()
