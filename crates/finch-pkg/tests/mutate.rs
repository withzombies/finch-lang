//! `finch mutate` as a person uses it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::fs;
use std::path::Path;
use std::process::Command;

use tempfile::TempDir;

struct Ran {
    code: Option<i32>,
    out: String,
    err: String,
}

impl Ran {
    /// What it printed, without the time in the last line.
    fn report(&self) -> String {
        let end = self.out.rfind(". ");
        let end = end.unwrap_or_else(|| panic!("{}{}", self.out, self.err));
        self.out[..end].to_owned()
    }
}

fn mutate(dir: &Path, args: &[&str]) -> Ran {
    let mut command = Command::new(env!("CARGO_BIN_EXE_finch"));
    let out = command.arg("mutate").args(args).current_dir(dir).output();
    let out = out.expect("run finch");
    Ran {
        code: out.status.code(),
        out: String::from_utf8(out.stdout).unwrap(),
        err: String::from_utf8(out.stderr).unwrap(),
    }
}

fn package(files: &[(&str, &str)]) -> TempDir {
    let folder = TempDir::new().unwrap();
    let manifest = (
        "finch.toml",
        "[package]\nname = \"app\"\nversion = \"0.1.0\"\n",
    );
    for (path, text) in files.iter().chain([&manifest]) {
        let path = folder.path().join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }
    folder
}

const PORTS: &str = "pub func isPort(_ number: Int) -> Bool { number > 0 && number < 65536 }

pub func isLow(_ number: Int) -> Bool { number < 1024 }

pub func unused(_ number: Int) -> Bool { number >= 7 }

pub func twice(_ number: Int) -> Int { number * 2 }

@Test
func portsHaveLimits() {
    #expect(isPort(1) && isPort(80))
    #expect(!isPort(0) && !isPort(70000))
}

@Test
func eightyIsLow() { #expect(isLow(80)) }
";

const PORTS_TESTS: &str = "import app

@Test
func twiceIsMore() { #expect(app.twice(4) == 8) }

@Test
func aHighPortIsNotLow() { #expect(!app.isLow(5000)) }
";

#[test]
fn a_report_names_each_line_with_a_change_that_no_test_notices() {
    let app = package(&[("src/lib.finch", PORTS), ("tests/ports.finch", PORTS_TESTS)]);
    let ran = mutate(app.path(), &["--also", "exact"]);
    assert_eq!(ran.code, Some(0), "{}", ran.err);
    assert_eq!(
        ran.report(),
        "src/lib.finch:1: `number < 65536` could be `<=`
    1 test comes here, and both sides are never equal
src/lib.finch:3: `number < 1024` could be `<=`
    2 tests come here, and both sides are never equal
src/lib.finch:5: `number >= 7` could be `>`
    no test comes here
2 more in these lines. `--all` shows them
12 changes: 7 noticed, 5 not"
    );
    let all = mutate(app.path(), &["--also", "exact", "--all", "--jobs", "1"]);
    assert!(!all.out.contains("more in these lines"), "{}", all.out);
    assert!(
        all.out.contains("`number >= 7` could be `==`"),
        "{}",
        all.out
    );
    let many = mutate(app.path(), &["--also=exact", "--all", "--jobs=7"]);
    assert_eq!(all.report(), many.report());
    assert!(!many.err.contains("Compiling"), "{}", many.err);
}

#[test]
fn options_choose_the_kinds_the_code_and_the_tests() {
    let more = "pub func half(_ number: Int) -> Int { number / 2 }\n";
    let app = package(&[
        ("src/lib.finch", PORTS),
        ("src/more/half.finch", more),
        ("tests/ports.finch", PORTS_TESTS),
    ]);
    let count = |args: &[&str]| {
        let ran = mutate(app.path(), args);
        assert_eq!(ran.code, Some(0), "{args:?} {}", ran.err);
        let report = ran.report();
        report.lines().last().unwrap().to_owned()
    };
    assert_eq!(
        count(&["--only", "arithmetic"]),
        "2 changes: 1 noticed, 1 not"
    );
    assert_eq!(
        count(&["--only=border,logic"]),
        "5 changes: 2 noticed, 3 not"
    );
    assert_eq!(
        count(&["--only", "side", "--also", "logic"]),
        "3 changes: 3 noticed, 0 not"
    );
    assert_eq!(count(&["src/more"]), "1 change: 0 noticed, 1 not");
    assert_eq!(
        count(&["--only", "arithmetic", "--lib"]),
        "2 changes: 0 noticed, 2 not"
    );
    assert_eq!(
        count(&["--only", "arithmetic", "--test", "ports"]),
        "2 changes: 1 noticed, 1 not"
    );
    let numbers = mutate(app.path(), &["src/more", "--only", "number", "--list"]);
    assert_eq!(
        numbers.out,
        "src/more/half.finch:1: `2` could be `3` (number)
src/more/half.finch:1: `2` could be `1` (number)
src/more/half.finch:1: `2` could be `0` (number)
3 changes\n"
    );
    let unknown = mutate(app.path(), &["--only", "borders"]);
    assert_eq!(unknown.code, Some(2), "{}", unknown.err);
    assert!(unknown.err.contains("--only"), "{}", unknown.err);
}

#[test]
fn deny_missed_fails_until_each_change_is_noticed_or_allowed() {
    let source = "pub func isLow(_ n: Int) -> Bool { n < 1024 }

@Test
func low() { #expect(isLow(80) && !isLow(5000)) }
";
    let app = package(&[("src/lib.finch", source)]);
    assert_eq!(mutate(app.path(), &["--deny-missed"]).code, Some(1));
    assert_eq!(
        mutate(app.path(), &["--deny-missed", "--only", "equal"]).code,
        Some(0)
    );
    let allowed = format!("// finch-mutate: allow(border)\n{source}");
    fs::write(app.path().join("src/lib.finch"), allowed).unwrap();
    let ran = mutate(app.path(), &["--deny-missed", "--also", "exact"]);
    assert_eq!(
        (ran.code, ran.report().as_str()),
        (Some(0), "1 change: 1 noticed, 0 not")
    );
}

/// One of these loops for ever, one would need a terabyte before the rounds end
/// it, and one waits for an hour.
#[test]
fn a_change_that_never_ends_counts_as_noticed() {
    let source = "import tasks
import time

pub func steps(_ end: Int) -> Int {
    var at = 0
    while at < end { at += 1 }
    return at
}

pub func pieces(_ end: Int) -> Int {
    let piece = \"a megabyte of text\".repeating(60000)
    var all: [String] = []
    while all.count < end { all = all.appending(piece + \"x\") }
    return all.count
}

pub func pause(_ long: Bool) {
    if long { tasks.sleep(time.Duration.hours(1)) }
}

@Test func countsSteps() { #expect(steps(3) >= 3) }
@Test func makesPieces() { #expect(pieces(3) >= 3) }
@Test(limit: .seconds(2)) func waits() { pause(false) }
";
    let app = package(&[("src/lib.finch", source)]);
    let ran = mutate(app.path(), &["--all", "--only", "condition,plain"]);
    assert_eq!(ran.code, Some(0), "{}", ran.err);
    assert_eq!(
        ran.report(),
        "src/lib.finch:18: `long` could be `false`
    1 test comes here, and it is always false
7 changes: 6 noticed, 1 not"
    );
}

/// `finch test` runs one file after the other, so tests of two files need no
/// common name for something that both use.
#[test]
fn tests_of_two_files_never_meet() {
    let source = "pub func isLow(_ n: Int) -> Bool { n < 9 && n != 5 }\n";
    let app = package(&[("src/lib.finch", source)]);
    let place = app.path().join("in_use");
    fs::create_dir(app.path().join("tests")).unwrap();
    for (file, number) in [("first", 1), ("second", 2)] {
        let test = format!(
            "import app
import fs
import tasks
import time

@Test(sharing: \"{file}\")
func {file}() {{
    #require(fs.createDir(\"{}\"))
    tasks.sleep(time.Duration.milliseconds(50))
    #require(fs.removeDir(\"{}\"))
    #expect(app.isLow({number}))
}}
",
            place.display(),
            place.display()
        );
        fs::write(app.path().join(format!("tests/{file}.finch")), test).unwrap();
    }
    let ran = mutate(
        app.path(),
        &["--all", "--only", "border,equal,logic", "--jobs=8"],
    );
    assert_eq!(
        ran.report().lines().last(),
        Some("3 changes: 1 noticed, 2 not"),
        "{}{}",
        ran.out,
        ran.err
    );
}

#[test]
fn a_test_that_already_fails_stops_the_command() {
    let source = "pub func one() -> Bool { 1 < 2 }
@Test func wrong() { #expect(!one()) }
@Test func right() { #expect(one()) }
";
    let app = package(&[("src/lib.finch", source)]);
    let ran = mutate(app.path(), &[]);
    assert_eq!(ran.code, Some(1));
    assert!(
        ran.out.starts_with("These tests fail without a change"),
        "{}",
        ran.out
    );
    assert!(
        ran.out.contains("test wrong\n") && !ran.out.contains("right"),
        "{}",
        ran.out
    );
}

/// Each form of a side runs what the source would run, and no more.
#[test]
fn a_change_keeps_the_order_and_the_laziness_of_the_operands() {
    let source = "pub class Log { var text: String = \"\" }

func say(_ log: Log, _ name: String, _ answer: Bool) -> Bool {
    log.text += name
    return answer
}

pub func both(_ log: Log) -> Bool { say(log, \"a\", false) && say(log, \"b\", true) }

@Test func theSecondIsNotAsked() {
    let log = Log()
    #expect(!both(log))
    #expect(log.text == \"a\")
}
";
    let app = package(&[("src/lib.finch", source)]);
    let ran = mutate(app.path(), &["--all", "--only", "logic,side"]);
    assert_eq!(
        ran.report(),
        "src/lib.finch:8: `say(log, \"a\", false) && say(log, \"b\", true)` could be `say(log, \"a\", false)`
    1 test comes here, and it never gives another value
3 changes: 2 noticed, 1 not",
        "{}",
        ran.err
    );
}

/// A place with changes can hold its collection longer than the source says. What
/// that copies is no news about the source, so the check does not count it.
#[test]
fn a_test_for_work_in_place_passes_without_a_change() {
    let source = "import sync
import testing

pub struct Page {
    let rows: [Int]
    let isFull: Bool
}

impl Page {
    pub func adding(_ n: Int) -> Page {
        self.copy(rows: self.rows.appending(n + 1), isFull: n > 7)
    }
}

@Test func addsInPlace() {
    let page: sync.Mutex<Page> = sync.Mutex(Page(rows: [], isFull: false))
    testing.expectInPlace {
        for n in 0..<300 { _ = page.withLock { old in (old.adding(n), n) } }
    }
}
";
    let app = package(&[("src/lib.finch", source)]);
    let ran = mutate(app.path(), &["--only", "border"]);
    assert_eq!(ran.code, Some(0), "{}{}", ran.out, ran.err);
}

/// A program with changes is another one. The usual one stays as it was.
#[test]
fn the_usual_tests_do_not_know_of_changes() {
    let app = package(&[("src/lib.finch", PORTS)]);
    let test = || {
        let mut command = Command::new(env!("CARGO_BIN_EXE_finch"));
        let out = command
            .arg("test")
            .current_dir(app.path())
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stderr).unwrap()
    };
    assert!(test().contains("Compiling"));
    mutate(app.path(), &[]);
    assert!(!test().contains("Compiling"));
}
