//! Tests that draw values from a `testing.Draw`, in the native test program.

#![allow(clippy::unwrap_used)]

#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::fs;
use std::process::Command;
use std::time::Duration;

use tempfile::TempDir;

struct Run {
    out: String,
    err: String,
    code: Option<i32>,
}

/// Run the tests of `source`. No file may be left beside it.
fn run(source: &str, options: &[&str]) -> Run {
    let dir = TempDir::new().unwrap();
    let temporary = TempDir::new().unwrap();
    fs::write(dir.path().join("a_tests.finch"), source).unwrap();
    let mut command = Command::new(env!("CARGO_BIN_EXE_finchc"));
    command
        .args(["test", "a_tests.finch", "--no-cache", "--runtime-lib"])
        .arg(common::runtime_lib())
        .args(options)
        .current_dir(dir.path())
        .env("TMPDIR", temporary.path());
    let output = common::run_bounded(&mut command, Duration::from_secs(400));
    let left = |dir: &TempDir| fs::read_dir(dir.path()).unwrap().count();
    assert_eq!([left(&dir), left(&temporary)], [1, 0]);
    Run {
        out: String::from_utf8_lossy(&output.stdout).into_owned(),
        err: String::from_utf8_lossy(&output.stderr).into_owned(),
        code: output.status.code(),
    }
}

const REPORT: &str = include_str!("property_tests/report.finch");

/// Compared as a whole. The values, the numbers of tries and the order are the
/// same with one job, with many and in both profiles.
#[test]
fn a_failure_is_made_small_and_every_run_reports_the_same() {
    for mode in [&["--jobs", "7"][..], &["--jobs", "1", "--release"]] {
        let run = run(REPORT, mode);
        assert_eq!(run.code, Some(1), "{}", run.err);
        // Linux adds this if the machine keeps the memory of the program.
        let out = run.out.replace(" (core dumped)", "");
        assert_eq!(out, include_str!("property_tests/report.txt"));
        // The output of the last process stands there, and of no other one.
        assert_eq!(run.err.matches("a text of 1\n").count(), 1);
        assert_eq!(run.err.matches("a text of").count(), 1);
        assert_eq!(run.err.matches("cleaned").count(), 1);
        assert_eq!(run.err.matches("started at").count(), 2);
    }
}

#[test]
fn a_try_that_hangs_is_made_small_too() {
    let source = r#"import testing
import tasks
import time
@Test(limit: .seconds(12))
func waits(_ draw: testing.Draw) {
    if draw.int(in: 0...100) > 41 { tasks.sleep(time.Duration.seconds(1000)) }
}
@Test(limit: .seconds(12))
func spins(_ draw: testing.Draw) {
    let number = draw.int(in: 0...100)
    var round = 1
    while number > 41 && round > 0 { round = 1 + round % 7 }
}
@Test(tries: 40, limit: .seconds(3))
func manyTriesAreSlow(_ draw: testing.Draw) {
    print(draw.int(in: 0...9))
    tasks.sleep(time.Duration.milliseconds(100))
}
"#;
    let run = run(source, &["--jobs", "1"]);
    assert_eq!(run.code, Some(1));
    for (name, line) in [("waits", 6), ("spins", 10)] {
        let shown = format!(
            "\n  one try took longer than 2 seconds\n  It hangs: a try may take a sixth of the \
             time for all of them\n  drawn:\n    a_tests.finch:{line}: 42\n"
        );
        let (_, report) = run
            .out
            .split_once(&format!("\ntest {name} at try "))
            .unwrap();
        let (how, report) = report.split_at(report.find('\n').unwrap());
        assert!(how.contains(" of 1000, made smaller in "), "{how}");
        assert!(report.starts_with(&shown), "{report}");
    }
    let (_, slow) = run
        .out
        .split_once("\ntest manyTriesAreSlow at try ")
        .unwrap();
    assert!(
        slow.contains("the test took longer than its limit of 3 seconds\n  No try hangs"),
        "{slow}"
    );
}

#[test]
fn a_seed_gives_other_values_and_tries_replaces_the_number() {
    let source = r#"import testing
@Test(tries: 7) func shows(_ draw: testing.Draw) { #expect(draw.int(in: 0...1_000_000) < 0) }
@Test(tries: 7) func rare(_ draw: testing.Draw) { #expect(draw.int(in: 0...1_000_000) != 1_000_000) }
@Test func plain() {}
"#;
    let few = run(source, &["--seed", "3", "--tries", "1"]);
    assert!(
        few.out
            .contains("test shows ... FAILED at try 1 of 1 with --seed 3, made"),
        "{}",
        few.out
    );
    let many = run(source, &["--tries=5000"]);
    assert!(
        many.out.contains("test rare ... FAILED at try "),
        "{}",
        many.out
    );
    assert!(many.out.contains(" of 5000"));
    assert!(many.out.contains("test plain ... ok"));
    for wrong in [&["--seed", "x"][..], &["--seed=-1"], &["--tries", "0"]] {
        let run = run(source, wrong);
        assert!(
            run.code != Some(0) && run.err.contains(" expects "),
            "{}",
            run.err
        );
    }
}

/// What the cases share holds one of them at a time. The tries of a test are in
/// several processes, and none of them may meet another one either. No other
/// case comes between them, also while a failure gets smaller.
#[test]
fn a_test_keeps_its_turn_for_all_tries() {
    let shared = TempDir::new().unwrap();
    let source = r#"import fs
import testing
func turn(_ name: String) {
    #require(fs.createDir("SHARED/busy"))
    #require(fs.append("SHARED/log", name + "\n"))
    #require(fs.removeDir("SHARED/busy"))
}
@Test(tries: 40, sharing: "db") func fails(_ draw: testing.Draw) {
    let number = draw.int(in: 0...100)
    turn("fails")
    #expect(number < 60)
}
@Test(tries: 40, sharing: "db") func passes(_ draw: testing.Draw) { turn(draw.pick(["passes"])) }
@Test(sharing: "db") func plain() { turn("plain") }
@Test(arguments: 1...8) func free(_ n: Int) { #expect(n > 0) }
"#;
    let source = source.replace("SHARED", shared.path().to_str().unwrap());
    let log = shared.path().join("log");
    let several = run(&source, &["--jobs", "8", "--repeat", "3"]);
    assert_eq!(several.code, Some(1));
    let failure = "\n  3 of 3 runs failed. The first one:\n  a_tests.finch:11: #expect(number < 60)\n    \
                   number was 60\n    expected < 60\n  drawn:\n    a_tests.finch:9: 60\n";
    assert!(several.out.contains(failure), "{}", several.out);
    assert!(
        several
            .out
            .contains("test passes ... ok\ntest plain ... ok\n"),
        "{}",
        several.out
    );
    let turns = fs::read_to_string(&log).unwrap();
    let mut turns: Vec<_> = turns.lines().collect();
    assert_eq!(turns.iter().filter(|name| **name == "passes").count(), 120);
    turns.dedup();
    assert_eq!(turns, ["fails", "passes", "plain"]);
    assert_eq!(
        run(&source, &["--jobs", "1", "--repeat", "3"]).out,
        several.out
    );
}

/// A trap in a try with much to say, and one that draws without end.
#[test]
fn a_test_that_draws_too_much_fails_and_a_long_report_is_cut() {
    let source = r#"import testing
@Test func endless(_ draw: testing.Draw) { while draw.int(in: 0...9) >= 0 {} }
@Test func long(_ draw: testing.Draw) { for i in 0..<60 { _ = draw.bool() }; #require(false) }
"#;
    let run = run(source, &[]);
    assert_eq!(run.code, Some(1));
    assert!(
        run.out
            .contains("one try drew more than 65536 values or 1 MiB"),
        "{}",
        run.out
    );
    assert_eq!(run.out.matches("a_tests.finch:3: false").count(), 50);
    assert!(run.out.contains("\n    and 10 more\n"));
}
