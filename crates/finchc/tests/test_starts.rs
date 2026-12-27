//! The way to a failed check goes on where its task started, whatever the
//! parent does at that moment.

#![allow(clippy::panic, clippy::unwrap_used)]

#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::process::Command;

const PROGRAM: &str = r#"import http
import streams
import sync
import tasks
import time

func positive(_ n: Int) { #expect(n > 0) }
func helper(_ n: Int) -> Int { positive(n); return n }
func rest(_ ms: Int) { tasks.sleep(time.Duration.milliseconds(ms)) }

@Test func spawned() {
    withScope { scope in
        scope.spawn {
            positive(0)
        }
    }
}

// The parent runs the first child itself, or a worker does.
func both(_ n: Int, wait: Int) {
    par let a = helper(n)
    par let b = helper(1)
    rest(wait)
    _ = a + b
}
@Test func parLet() { both(0, wait: 0) }
@Test func parLetOnAWorker() { both(0, wait: 30) }
@Test func parLetReadAtOnce() {
    par let a = helper(0)
    _ = a
}

@Test func parMap() {
    let all = [1, 0].stream()
        .parMap { n in helper(n) }
    #expect(all.toArray().count == 2)
}
@Test func race() {
    _ = tasks.parRace(
        { helper(0) },
        { rest(1000); return 1 })
}

func timed(_ n: Int) {
    _ = tasks.withTimeout(time.Duration.minutes(1)) { () -> Result<Int, Never> in
        .ok(helper(n))
    }
}
@Test func timeout() { timed(0) }
@Test func timeoutInATask() {
    withScope { scope in
        scope.spawn { timed(0) }
    }
}

actor Counter { var count: Int = 0 }
impl Counter { func add(_ n: Int) { positive(n); self.count += n } }
@Test func actorTurn() {
    let counter = Counter()
    withScope { scope in
        scope.spawn { counter.add(0) }
    }
}

func sendsOnce<T: http.HttpTransport>(_ client: http.Client<T>) {
    _ = client.send(http.Request.get("/wren"))
}
@Test func unexpectedRequest() {
    let mock = http.MockHttpTransport.create()
    sendsOnce(http.clientWithBaseUrl("https://birds.example", transport: mock))
}

func nest(_ n: Int, _ what: (() -> Void) & Send) {
    if n == 0 { what(); return }
    withScope { scope in
        scope.spawn { nest(n - 1, what) }
    }
}
@Test func nested() { nest(2) { positive(0) } }

@Test func parentHasGoneOn() {
    withScope { scope in
        scope.spawn { rest(30); positive(0) }
        both(1, wait: 0)
        for _ in 0..<10 { rest(5) }
    }
}

// The parent keeps its worker busy until the child is done.
@Test func parentOnAnotherWorker() {
    let done = sync.Atomic(0)
    withScope { scope in
        scope.spawn { positive(0); _ = done.add(1) }
        while done.read() == 0 {}
    }
}

func down(_ n: Int, _ what: () -> Void) -> Int {
    if n == 0 { what(); return 0 }
    return down(n - 1, what) + 1
}
@Test func parentOnSeveralStacks() {
    let depth = down(400) {
        withScope { scope in
            scope.spawn { positive(0) }
        }
    }
    #expect(depth == 400)
}
@Test func childOnSeveralStacks() {
    withScope { scope in
        scope.spawn { #expect(down(400) { positive(0) } == 400) }
    }
}
"#;

/// Without the check itself, and without the name of the file.
const EXPECTED: &str = r"
test spawned
    called at 14 in spawned
    started at 13 in spawned
    called at 12 in spawned

test parLet
    called at 8 in helper
    called at 21 in both
    started at 21 in both
    called at 26 in parLet

test parLetOnAWorker
    called at 8 in helper
    called at 21 in both
    started at 21 in both
    called at 27 in parLetOnAWorker

test parLetReadAtOnce
    called at 8 in helper
    called at 29 in parLetReadAtOnce
    started at 29 in parLetReadAtOnce

test parMap
    called at 8 in helper
    called at 35 in parMap
    started at 36 in parMap

test race
    called at 8 in helper
    called at 40 in race
    started at 39 in race

test timeout
    called at 8 in helper
    called at 46 in timed
    called at 45 in timed
    called at 49 in timeout

test timeoutInATask
    called at 8 in helper
    called at 46 in timed
    called at 45 in timed
    called at 52 in timeoutInATask
    started at 52 in timeoutInATask
    called at 51 in timeoutInATask

test actorTurn
    called at 57 in Counter.add
    called at 61 in actorTurn
    started at 61 in actorTurn
    called at 60 in actorTurn

test unexpectedRequest
  66: MockHttpTransport has no answer for GET https://birds.example/wren
    called at 70 in unexpectedRequest

test nested
    called at 79 in nested
    called at 74 in nest
    called at 76 in nest
    started at 76 in nest
    called at 75 in nest
    called at 76 in nest
    started at 76 in nest
    called at 75 in nest
    called at 79 in nested

test parentHasGoneOn
    called at 83 in parentHasGoneOn
    started at 83 in parentHasGoneOn
    called at 82 in parentHasGoneOn

test parentOnAnotherWorker
    called at 93 in parentOnAnotherWorker
    started at 93 in parentOnAnotherWorker
    called at 92 in parentOnAnotherWorker

test parentOnSeveralStacks
    called at 105 in parentOnSeveralStacks
    started at 105 in parentOnSeveralStacks
    called at 104 in parentOnSeveralStacks
    called at 99 in down
    called at 100 in down
    called at 103 in parentOnSeveralStacks

test childOnSeveralStacks
    called at 112 in childOnSeveralStacks
    called at 99 in down
    called at 100 in down
    called at 112 in childOnSeveralStacks
    started at 112 in childOnSeveralStacks
    called at 111 in childOnSeveralStacks

";

/// The report of a run in which every test fails.
fn failures(program: &str, options: &[&str]) -> String {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a_tests.finch"), program).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .current_dir(dir.path())
        .args(["test", "a_tests.finch", "--no-cache", "--runtime-lib"])
        .arg(common::runtime_lib())
        .args(options)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout) + String::from_utf8_lossy(&output.stderr);
    let report = text.split_once("failures:\n").map(|(_, report)| report);
    let report = report.and_then(|report| report.split("tests passed:").next());
    report.unwrap_or_else(|| panic!("{text}")).to_owned()
}

#[test]
fn a_way_goes_on_where_the_task_started() {
    const CHECK: &str = "  a_tests.finch:7: #expect(n > 0)\n    n was 0\n    expected > 0\n";
    for options in [&[][..], &["--release"]] {
        let report = failures(PROGRAM, options);
        let report = report.replace(CHECK, "").replace("a_tests.finch:", "");
        assert_eq!(report, EXPECTED, "{options:?}");
    }
}

#[test]
fn a_way_through_many_tasks_shows_its_two_ends() {
    let program = r"
func nest(_ n: Int) {
    if n == 0 { #expect(n > 0); return }
    withScope { scope in scope.spawn { nest(n - 1) } }
}
@Test func few() { nest(9) }
@Test func many() { nest(3000) }
";
    let report = failures(program, &[]);
    let (few, many) = report.split_once("test many\n").unwrap();
    // Each task has the same three lines, so they appear once.
    assert!(
        few.ends_with("called at a_tests.finch:6 in few\n\n"),
        "{few}"
    );
    assert!(many.ends_with("    and more calls\n\n"), "{many}");
    assert!(many.lines().count() < 25, "{many}");
}

const PROGRAM_WITH_HTTP: &str = r#"import http
func main() {
    let mock = http.MockHttpTransport.create()
    let client = http.clientWithBaseUrl("https://birds.example", transport: mock)
    print(client.send(http.Request.get("/wren")).isOk)
}
"#;

/// The runtime halves the table of calls, so it must follow the addresses.
#[test]
fn the_table_of_calls_follows_the_addresses() {
    use object::{Object, ObjectSection, ObjectSymbol, RelocationTarget};
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("main.finch");
    std::fs::write(&source, PROGRAM_WITH_HTTP).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args(["build", "--no-cache", "--keep-obj", "--runtime-lib"])
        .arg(common::runtime_lib())
        .arg(&source)
        .arg("-o")
        .arg(dir.path().join("main"))
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let bytes = std::fs::read(dir.path().join("main.o")).unwrap();
    let file = object::File::parse(bytes.as_slice()).unwrap();
    let is_table = |name: &str| {
        name == finch_abi::traps::ELF_SECTION || name == finch_abi::traps::MACHO_SECTION
    };
    let table = file
        .sections()
        .find(|section| section.name().is_ok_and(is_table))
        .unwrap();
    let mut rows: Vec<_> = table
        .relocations()
        .filter(|(offset, _)| offset % 16 == 0)
        .map(|(offset, relocation)| match relocation.target() {
            RelocationTarget::Symbol(index) => {
                (offset, file.symbol_by_index(index).unwrap().address())
            }
            other => panic!("{other:?}"),
        })
        .collect();
    rows.sort_unstable();
    assert!(rows.len() > 100, "{}", rows.len());
    assert!(rows.is_sorted_by_key(|&(_, address)| address));
}
