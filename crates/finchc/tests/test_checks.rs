//! What a test does after a failed check, in the native test program.

#![allow(clippy::unwrap_used)]

#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use tempfile::TempDir;

struct Run {
    out: String,
    err: String,
    code: Option<i32>,
}

/// Run the tests of `source`. The runner removes the temporary folder of each
/// case, so they make theirs in another one. It has to be empty afterwards.
fn run(source: &str, options: &[&str]) -> Run {
    let dir = TempDir::new().unwrap();
    let left = dir.path().join("tmp");
    fs::create_dir(&left).unwrap();
    let created = format!("TempDir.create(inDir: {left:?})");
    let source = source.replace("TempDir.create()", &created);
    fs::write(dir.path().join("a_tests.finch"), source).unwrap();
    let run = run_in(dir.path(), &left, options);
    let names: Vec<_> = fs::read_dir(&left)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(names.is_empty(), "{names:?}\n{}\n{}", run.out, run.err);
    run
}

fn run_in(dir: &Path, temporary: &Path, options: &[&str]) -> Run {
    let mut command = Command::new(env!("CARGO_BIN_EXE_finchc"));
    command
        .args(["test", "a_tests.finch", "--runtime-lib"])
        .arg(common::runtime_lib())
        .args(options)
        .current_dir(dir)
        .env("TMPDIR", temporary);
    let Output {
        status,
        stdout,
        stderr,
    } = common::run_bounded(&mut command, Duration::from_secs(240));
    Run {
        out: String::from_utf8_lossy(&stdout).into_owned(),
        err: String::from_utf8_lossy(&stderr).into_owned(),
        code: status.code(),
    }
}

const MODES: [&[&str]; 3] = [&[], &["--release"], &["--jobs", "1"]];

/// Each case holds a temporary folder and other tasks that sleep for minutes.
/// It has to end at once, with a failure and without the folder.
#[test]
fn a_failed_require_ends_the_test_from_everywhere_with_its_cleanup() {
    let source = include_str!("test_checks/ends.finch");
    let cases = source.matches("@Test\n").count();
    assert_eq!(cases, 20);
    for mode in MODES {
        let run = run(source, mode);
        assert_eq!(run.code, Some(1), "{}\n{}", run.out, run.err);
        let summary = format!("tests passed:\n1\ntests failed:\n{}\n", cases - 1);
        assert!(run.out.ends_with(&summary), "{}\n{}", run.out, run.err);
        assert!(!run.err.contains("not reached"), "{}", run.err);
        // A process that stopped says so after its failures.
        assert_eq!(run.out.matches("\n  signal: ").count(), 1, "{}", run.out);
        // A key cannot stop halfway, so this one ends the program.
        let key = "a test cannot end inside code that has to finish";
        assert_eq!(run.err.matches(key).count(), 1, "{}", run.err);
        for text in [
            "#require(missing())\n    found nil\n",
            "#require(request.method == .post)\n    request.method was Method.get\n    expected Method.post\n",
            "a_tests.finch:167: no bird here\n",
        ] {
            assert!(run.err.contains(text), "{text}\n{}", run.err);
        }
    }
}

#[test]
fn a_failed_require_shows_what_it_found_and_leaves_the_other_tests_alone() {
    let source = r#"enum LoadError { case notFound(String) }
struct Silent {}

func load(_ name: String) -> Result<Int, LoadError> { .err(.notFound(name)) }
func silent() -> Result<Int, Silent> { .err(Silent()) }

@Test func value() { print(f"{#require(load("birds.txt"))}") }
@Test func hidden() { print(f"{#require(silent())}") }
@Test func other() { let n: Int? = .some(3); #expect(#require(n) == 3) }
@Test func stops() { #expect(1 == 2) }
"#
    .replace("enum LoadError {", "enum LoadError: Debug {");
    for mode in MODES {
        let run = run(&source, mode);
        assert_eq!(run.code, Some(1));
        assert!(run.out.ends_with("tests passed:\n1\ntests failed:\n3\n"));
        let shown = "  a_tests.finch:7: #require(load(\"birds.txt\"))\n    error was LoadError.notFound(\"birds.txt\")\n";
        assert!(run.err.contains(shown), "{}", run.err);
        let silent = "  a_tests.finch:8: #require(silent())\n";
        assert!(run.err.contains(silent), "{}", run.err);
    }
}

/// Outside of a test both stop the program, as a trap does.
#[test]
fn a_program_stops_at_a_failed_require() {
    for (statement, message) in [
        (
            "#require(1 == 2)",
            "finch runtime trap: assertion failed at main.finch:3: #require(1 == 2)\n",
        ),
        (
            "testing.fail(\"no bird\")",
            "finch runtime trap: main.finch:3: no bird\n",
        ),
        (
            "testing.skip(\"no bird\")",
            "finch runtime trap: main.finch:3: no bird\n",
        ),
        (
            "testing.afterwards { print(\"never\") }",
            "finch runtime trap: main.finch:3: `testing.afterwards` needs a running test\n",
        ),
    ] {
        let dir = TempDir::new().unwrap();
        let source = format!("import testing\nfunc main() {{\n    {statement}\n}}\n");
        fs::write(dir.path().join("main.finch"), source).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_finchc"));
        command
            .args(["run", "main.finch", "--runtime-lib"])
            .arg(common::runtime_lib())
            .current_dir(dir.path());
        let output = common::run_bounded(&mut command, common::PROGRAM_LIMIT);
        let err = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success());
        assert!(err.contains(message), "{err}");
    }
}

#[test]
fn require_is_refused_where_it_has_no_meaning() {
    for (body, code, place, text) in [
        (
            "#require(Bird())",
            "E0380",
            "a_tests.finch:5:22",
            "`#require` needs an optional, a `Result` or a `Bool`",
        ),
        (
            "#require(Bird())",
            "E0380",
            "a_tests.finch:5:22",
            "this is a `Bird`",
        ),
        (
            "scoped { print(1) } onExit: { #require(1 == 1) }",
            "E0432",
            "a_tests.finch:5:",
            "Use `#expect`",
        ),
        (
            "scoped { print(1) } onExit: { check() }",
            "E0432",
            "a_tests.finch:5:",
            "Use `#expect`",
        ),
        (
            "let n: Int = #require(maybe(\"1\"))",
            "E0371",
            "a_tests.finch:5:",
            "String",
        ),
    ] {
        let source = format!(
            "struct Bird {{}}\nfunc check() {{ #require(1 == 1) }}\nfunc maybe(_ n: String) -> String? {{ .some(n) }}\n@Test\nfunc a() {{ {body} }}\n"
        )
        .replace("func a() { ", "func a() {  ");
        let run = run(&source, &[]);
        assert_eq!(run.code, Some(1), "{}", run.err);
        for part in [code, place, text] {
            assert!(run.err.contains(part), "{part}\n{}", run.err);
        }
    }
    // The lighter check stays allowed in an exit action.
    let run = run(
        "@Test\nfunc a() { scoped { print(1) } onExit: { #expect(1 == 1) } }\n",
        &[],
    );
    assert_eq!(run.code, Some(0), "{}", run.err);
}

/// Compared as a whole, so that a value too many is as wrong as a missing one.
#[test]
fn a_failed_expect_goes_on_and_shows_the_parts_that_ran() {
    for mode in MODES {
        let run = run(include_str!("test_checks/shown.finch"), mode);
        assert_eq!(run.code, Some(1));
        // The seed of the hash order differs in each run.
        let (checks, seed) = run.err.split_once("note: FINCH_HASH_SEED=").unwrap();
        assert_eq!(checks, include_str!("test_checks/shown.txt"));
        assert_eq!(seed.lines().count(), 1, "{seed}");
        assert!(run.out.ends_with("tests passed:\n0\ntests failed:\n3\n"));
    }
}

/// The value in a box prints itself, also as an element and as an error. No
/// implementation in this program asks for `Debug` as a condition.
#[test]
fn a_failed_check_shows_a_value_in_a_box() {
    let source = r#"import tasks
struct Bird: Debug { let name: String }
func matches(_ item: any Debug) -> Bool { false }
func all(_ items: [any Debug]) -> Bool { false }
func some(_ item: (any Debug)?) -> Bool { false }

@Test func boxes() {
    let item: any Debug = "x"
    let items: [any Debug] = [Bird(name: "Robin"), 3]
    let one: (any Debug)? = .some(4)
    #expect(matches(item))
    #expect(all(items))
    #expect(some(one))
}
@Test func debug() -> Result<Void, any Debug> { .err(Bird(name: "Wren")) }
@Test func display() -> Result<Void, any Display> { .err("no bird") }
@Test func late() -> Result<Void, tasks.TimeoutError<any Debug>> { .err(.operation(Bird(name: "Owl"))) }
"#;
    for mode in MODES {
        let run = run(source, mode);
        assert_eq!(run.code, Some(1), "{}\n{}", run.out, run.err);
        for text in [
            "#expect(matches(item))\n    item was \"x\"\n",
            "#expect(all(items))\n    items was [Bird(name: \"Robin\"), 3]\n",
            "#expect(some(one))\n    one was some(4)\n",
            "test debug returned an error\n    error was Bird(name: \"Wren\")\n",
            "test display returned an error\n    error was no bird\n",
            "test late returned an error\n    error was TimeoutError.operation(Bird(name: \"Owl\"))\n",
        ] {
            assert_eq!(run.err.matches(text).count(), 1, "{text}\n{}", run.err);
        }
    }
}

/// The expected output comes from the compiler before `#expect` kept any
/// part, with the points at which each `Drop` runs.
#[test]
fn a_check_that_holds_runs_the_same_things_in_the_same_order() {
    let source = include_str!("test_checks/order.finch");
    // Only a failed test shows what it printed.
    let body = source.trim_end().strip_suffix('}').unwrap();
    let source = format!("{body}    #require(false)\n}}\n");
    for mode in MODES {
        let run = run(&source, mode);
        assert_eq!(run.code, Some(1), "{}", run.err);
        let (printed, _) = run.err.split_once("  a_tests.finch:").unwrap();
        assert_eq!(printed, include_str!("test_checks/order.txt"));
        assert_eq!(run.err.matches("a_tests.finch:").count(), 1);
    }
}

#[test]
fn a_test_ends_after_twenty_failed_checks() {
    let source = r#"@Test func aLoop() { for i in 0..<1_000_000 { #expect(i < 5) }; print("not reached") }
@Test func children() { withScope { s in for i in 0..<200 { s.spawn { #expect(i < 0) } } }; print("not reached") }
@Test func nineteen() { for i in 0..<19 { #expect(i < 0) }; print("reached") }
@Test func requireStaysTheEnd() { for i in 0..<9 { #expect(i < 0) }; #require(1 == 2); print("not reached") }
@Test func passes() { for i in 0..<1000 { #expect(i >= 0) } }
"#;
    for mode in MODES {
        let run = run(source, mode);
        assert_eq!(run.code, Some(1));
        assert!(run.out.ends_with("tests passed:\n1\ntests failed:\n4\n"));
        assert!(!run.err.contains("not reached") && run.err.contains("reached\n"));
        assert_eq!(run.err.matches("a_tests.finch:1:").count(), 20);
        assert_eq!(run.err.matches("a_tests.finch:2:").count(), 20);
        assert_eq!(run.err.matches("a_tests.finch:3:").count(), 19);
        assert_eq!(run.err.matches("a_tests.finch:4:").count(), 10);
        let end = "  20 checks failed, so the test ends here\n";
        assert_eq!(run.err.matches(end).count(), 2, "{}", run.err);
    }
}

#[test]
fn a_failed_expect_in_a_service_leaves_the_service_running() {
    let source = r#"class Counter { var n: Int }
let shared = Service<Counter>()
@Test func outside() {
    withScope { scope in
        #require(scope.serve(shared, { () -> Result<Counter, Never> in .ok(Counter(n: 0)) }))
        _ = shared.call { counter in #expect(counter.n == CHECK) }
    }
    print("went on")
}
@Test func after() {}
"#;
    for mode in MODES {
        let run = run(&source.replace("CHECK", "1"), mode);
        assert_eq!(run.code, Some(1));
        assert!(run.err.contains("went on"), "{}\n{}", run.out, run.err);
        assert!(run.err.contains("    counter.n was 0\n    expected 1\n"));
        assert!(run.out.ends_with("tests passed:\n1\ntests failed:\n1\n"));
    }
}

const SKIPS: &str = r#"import tempfile
import testing
import time
import tasks

func server() -> Int { testing.skip("set BIRD_PORT") }

@Test func first() {}
@Test func onTheServer() {
    let folder = #require(tempfile.TempDir.create())
    print(f"not reached {server()} {folder.path()}")
}
@Test func inAChild() {
    withScope { scope in
        scope.spawn { _ = server() }
        scope.spawn { testing.skip("set BIRD_PORT") }
        tasks.sleep(time.Duration.minutes(10))
    }
}
@Test(arguments: [1, 2])
func rows(_ n: Int) { if n == 2 { testing.skip("two\nlines") } }
@Test func last() {}
"#;

#[test]
fn a_skipped_test_says_why_and_ends_with_its_cleanup() {
    for mode in MODES {
        let skipped = run(SKIPS, mode);
        assert_eq!(skipped.code, Some(0), "{}", skipped.err);
        assert_eq!(skipped.err, "");
        for line in [
            "test onTheServer ... skipped: set BIRD_PORT\n",
            "test inAChild ... skipped: set BIRD_PORT\n",
            "test rows[1] 2 ... skipped: two\nlines\n",
        ] {
            assert_eq!(skipped.out.matches(line).count(), 1, "{}", skipped.out);
        }
        let summary = "\ntests passed:\n3\ntests skipped:\n3\n";
        assert!(skipped.out.ends_with(summary), "{}", skipped.out);

        let denied = run(SKIPS, &[mode, &["--deny-skips"]].concat());
        assert_eq!(denied.code, Some(1));
        assert!(denied.out.ends_with(summary));
        let filtered = [mode, &["--deny-skips", "--filter", "first"]].concat();
        assert_eq!(run(SKIPS, &filtered).code, Some(0));
    }
}

#[test]
fn a_failure_counts_more_than_a_skip() {
    let source = r#"import testing
@Test func before() { #expect(1 == 2); testing.skip("late") }
@Test func after() {
    withScope { scope in
        scope.spawn { scoped { testing.skip("early") } onExit: { #expect(3 == 4) } }
    }
}
@Test func passes() {}
"#;
    for mode in MODES {
        let run = run(source, mode);
        assert_eq!(run.code, Some(1), "{}", run.out);
        assert!(!run.out.contains("skipped"), "{}", run.out);
        assert!(run.out.ends_with("tests passed:\n1\ntests failed:\n2\n"));
    }
}

/// Also for a process that stopped: a trap of the generated code, one of the
/// runtime, a failed `precondition` and a signal that nobody explained.
#[test]
fn the_failures_stand_together_at_the_end() {
    let source = r#"import process
@Test func early() { #expect("a" == "b"); #expect(1 == 2) }
@Test func passes() { print("noise") }
@Test func generated() { let empty: Int? = nil; #expect(empty.isSome); print(f"{empty!}") }
@Test func runtime() { let none: [Int] = []; print(f"{none[none.count]}") }
@Test func condition() { precondition(1 == 2) }
@Test func killed() { _ = process.shell("kill -9 $PPID; sleep 60") }
@Test func last() { print("noise") }
"#;
    for mode in MODES {
        let run = run(source, mode);
        assert_eq!(run.code, Some(1));
        let (_, end) = run.out.split_once("\nfailures:\n").expect(&run.out);
        let end = end.replace(" (core dumped)", "");
        for text in [
            "\ntest early\n  a_tests.finch:2: #expect(\"a\" == \"b\")\n    \"a\" was \"a\"\n    expected \"b\"\n  a_tests.finch:2: #expect(1 == 2)\n    1 was 1\n    expected 2\n\n",
            "\ntest generated\n  a_tests.finch:4: #expect(empty.isSome)\n    empty was nil\n  finch runtime trap: force unwrap of nil at a_tests.finch:4:",
            "\ntest runtime\n  finch runtime trap: ",
            "\ntest condition\n  finch runtime trap: precondition failed at a_tests.finch:6\n",
            "\ntest killed\n  the test program ended: signal: 9 (SIGKILL)\n",
        ] {
            assert_eq!(end.matches(text).count(), 1, "{text}\n{end}");
        }
        assert!(!end.contains("noise") && !end.contains("passes"), "{end}");
        assert!(end.ends_with("\n\ntests passed:\n2\ntests failed:\n5\n"));
    }
    assert!(
        !run("@Test func passes() {}\n", &[])
            .out
            .contains("failures")
    );
}

/// After a pass, a failure, an error, a skip and a cancellation, last one first.
/// A failure in the cleanup is reported behind the first one.
#[test]
fn afterwards_runs_its_actions_whatever_ended_the_test() {
    let shared = "did shared";
    let cases = [
        &["body of passes", "did p2", "did p1", shared, shared, shared][..],
        &["did r2", "child ended true", "did r1"],
        &["did e1"],
        &["did s1"],
        &["did c1", "cut true"],
        &["cleanup child ended true", "did f3", "went on", "did f1"],
        &["body of onlyTheCleanupFails"],
    ];
    for mode in MODES {
        let dir = TempDir::new().unwrap();
        let source = include_str!("test_checks/afterwards.finch");
        fs::write(dir.path().join("a_tests.finch"), source).unwrap();
        let run = run_in(dir.path(), dir.path(), mode);
        assert_eq!(run.code, Some(1), "{}\n{}", run.out, run.err);
        // The cases run side by side, each in a process of its own.
        let log = fs::read_to_string(dir.path().join("log")).unwrap();
        for case in cases {
            let lines: Vec<_> = log.lines().filter(|line| case.contains(line)).collect();
            assert_eq!(lines, case, "{log}");
        }
        assert_eq!(log.lines().count(), cases.concat().len(), "{log}");
        assert!(run.out.contains("skipped: no server"), "{}", run.out);
        let (_, mut rest) = run.out.split_once("\nfailures:\n").unwrap();
        for text in [
            "#require(\"first\" == \"failure\")",
            "#require(\"third\" == \"one\")",
            "#expect(\"second\" == \"failure\")",
            "the folder is gone",
            "the test has already run: no server",
            "20 checks failed, so the test ends here",
            "#expect(\"last\" == \"one\")",
        ] {
            let at = rest
                .find(text)
                .unwrap_or_else(|| panic!("{text}\n{}", run.out));
            rest = &rest[at..];
        }
    }
}

/// The limit of a test ends an action that hangs, and the others still run. A
/// check in a helper names the action that called it.
#[test]
fn the_limit_and_the_way_to_a_failure_include_the_cleanup() {
    let source = r#"import tasks
import testing
import time

func isGone(_ name: String) { #expect(name == "nothing") }
func sleep() { tasks.sleep(time.Duration.minutes(10)) }

@Test(limit: .milliseconds(300))
func hangsInItsCleanup() {
    testing.afterwards { isGone("first") }
    testing.afterwards { scoped { sleep() } onExit: { #expect("cleanup" == "") }; print("not reached") }
}
@Test(limit: .milliseconds(300))
func hangsItself() {
    testing.afterwards { isGone("nest") }
    sleep()
}
"#;
    let expected = r#"
test hangsInItsCleanup
  the test took longer than its limit of 300 milliseconds
  a_tests.finch:11: #expect("cleanup" == "")
    "cleanup" was "cleanup"
    expected ""
    called at a_tests.finch:11 in hangsInItsCleanup
  a_tests.finch:5: #expect(name == "nothing")
    name was "first"
    expected "nothing"
    called at a_tests.finch:10 in hangsInItsCleanup

test hangsItself
  the test took longer than its limit of 300 milliseconds
  a_tests.finch:5: #expect(name == "nothing")
    name was "nest"
    expected "nothing"
    called at a_tests.finch:15 in hangsItself

tests passed:
0
tests failed:
2
"#;
    for mode in MODES {
        let run = run(source, mode);
        let (_, report) = run.out.split_once("\nfailures:\n").unwrap();
        assert_eq!(report, expected, "{}", run.err);
        assert!(!run.err.contains("not reached"), "{}", run.err);
    }
}

#[test]
fn afterwards_takes_only_what_tasks_can_share() {
    let task_local = r#"class Nest { var eggs: Int }
@Test
func counts() {
    let nest = Nest(eggs: 1)
    testing.afterwards { nest.eggs = 0 }
}
"#;
    let borrowed = r#"@Test
func counts() {
    let eggs = Atomic(0)
    testing.afterwards { _ = eggs.add(1) }
}
"#;
    for (source, code, place) in [(task_local, "E0423", ":6:26"), (borrowed, "E0443", ":5:30")] {
        let run = run(&format!("import testing\n{source}"), &[]);
        assert_eq!(run.code, Some(1), "{}", run.err);
        let shown = run.err.contains(code) && run.err.contains(place);
        assert!(shown, "{}", run.err);
    }
}

/// Nobody arranged these calls. The code under test handles every error, so an error
/// would let these tests pass.
#[test]
fn an_unexpected_call_of_a_double_ends_the_test() {
    let source = r#"import http
import process
import sql
import testing
import time
import watch

@Test func answers() {
    let sent: testing.Answers<String, Int> = testing.Answers.inTurn([1, 2, 3])
    for text in ["a", "b", "c", "d"] { print(f"{sent.call(text)}") }
}
@Test func request() {
    let mock = http.MockHttpTransport.create()
    mock.always(.post, "/birds", .fail(.timeout))
    _ = http.clientWithTransport(mock).get("https://shop.example/birds")
    print("never")
}
@Test func statement() {
    let db = sql.MockSqlDb.create()
    db.inTurn("SELECT", [.rows(columns: ["n"], [])])
    _ = sql.withTransaction(db) { tx in tx.query("SELECT 1", params: []) }
    _ = sql.withTransaction(db) { tx in tx.query("SELECT 2", params: []) }
    print("never")
}
@Test func rows() {
    let db = sql.MockSqlDb.create()
    let _: Result<Int, sql.SqlError> = db.withRows("SELECT 3", params: []) { _ in .ok(1) }
    print("never")
}
@Test func command() { _ = process.MockProcessRunner(runs: testing.Answers.inTurn([])).runLine("ls"); print("never") }
@Test func pipeline() {
    let one = process.PipelineOutput(stages: [process.StageOutput(status: process.ExitStatus.exited(0), stderr: [])], stdout: [])
    let runner = process.MockProcessRunner(pipelines: testing.Answers.always(.ok(one)))
    _ = runner.pipeline([process.Command.new("a"), process.Command.new("b")])
    print("never")
}
@Test func poll() {
    let watcher = watch.MockWatcher(testing.Answers.inTurn([.ok([])]))
    for _ in 0..<2 { _ = watcher.poll(timeout: time.Duration.zero()) }
    print("never")
}
"#;
    for mode in MODES {
        let run = run(source, mode);
        assert_eq!(run.code, Some(1), "{}\n{}", run.out, run.err);
        assert!(run.out.ends_with("tests failed:\n7\n"), "{}", run.out);
        assert!(!run.out.contains("never"), "{}", run.out);
        assert!(run.err.starts_with("1\n2\n3\n"), "{}", run.err);
        for text in [
            "a_tests.finch:10: call 4, and only 3 answers were given\n",
            ": MockHttpTransport has no answer for GET https://shop.example/birds\n",
            "a_tests.finch:22: MockSqlDb has no reply for this statement: SELECT 2\n",
            "a_tests.finch:27: MockSqlDb has no reply for this statement: SELECT 3\n",
            "a_tests.finch:30: call 1, and no answers were given\n",
            "a_tests.finch:34: the reply has 1 stages, and the pipeline 2 commands\n",
            "a_tests.finch:39: call 2, and only 1 answer was given\n",
        ] {
            assert!(run.err.contains(text), "{text}\n{}", run.err);
        }
    }
}
