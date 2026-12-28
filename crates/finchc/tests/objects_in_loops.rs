//! An object that a loop body declares ends with its turn, also when a
//! built-in call such as `withScope`, `scoped` or `map` used it in a closure.
//! If it stayed until the function returned, a file, lock or connection in it
//! would stay open too.
#![allow(clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::fmt::Write;
use std::process::Command;
use std::time::Duration;

/// A name, a statement that uses `held`, and whether the interpreter has
/// the operations that it needs.
const USES: &[(&str, &str, bool)] = &[
    ("plain closure", "let run = { see(held) }\n run()", true),
    ("withScope", "withScope { scope in see(held) }", true),
    (
        "spawn",
        "withScope { scope in scope.spawn { see(held) } }",
        false,
    ),
    ("scoped", "scoped { see(held) } onExit: {}", true),
    (
        "onExit",
        "scoped {} onExit: { precondition(dropped.read() < held.id) }",
        true,
    ),
    (
        "acquire",
        "scoped(acquire: { held }) { h in see(h) } onExit: { h in precondition(dropped.read() < h.id) }",
        true,
    ),
    ("par let", "par let id = pass(held)\n _ = id", false),
    (
        "nested",
        "withScope { scope in\n scoped { withScope { inner in see(held) } } onExit: {}\n }",
        true,
    ),
    ("map", "_ = [0, 1].map { n in n + pass(held) }", true),
    (
        "chain",
        "_ = [1].map { n in n + pass(held) }.filter { n in n > pass(held) }.count",
        true,
    ),
    (
        "sorted",
        "_ = [2, 1].sorted { a, b in a < b && pass(held) > 0 }",
        true,
    ),
    (
        "optional",
        "let o: Held? = .some(held)\n _ = o.map { h in pass(h) }",
        true,
    ),
    (
        "withLock",
        "Mutex(held).withLock { h in\n see(h)\n return (h, ())\n }",
        false,
    ),
    ("withPermit", "Semaphore(1).withPermit { see(held) }", false),
];

/// What follows the use, and how many objects one loop makes.
const EXITS: &[(&str, &str, usize)] = &[
    ("end", "", 3),
    ("break", "if turn == 2 { break }", 2),
    (
        "continue",
        "if turn > 0 { continue }\n precondition(false)",
        3,
    ),
    ("return", "if turn == 2 { return }", 2),
];

const LOOPS: &[(&str, &str, &str)] = &[
    ("for", "for turn in 1..<4 {", "}"),
    ("while", "var turn = 0\n while turn < 3 {\n turn += 1", "}"),
    (
        "nested loops",
        "for _ in 0..<2 {\n for turn in 1..<4 {",
        "}\n precondition(dropped.read() == made)\n }",
    ),
];

/// Each object checks that it is dropped once and in order. Each use checks
/// that its object is still there. Each turn checks that no older object is.
const HEAD: &str = "\
let dropped = Atomic(0)
let wrong = Atomic(0)
class Held { let id: Int }
impl Drop for Held {
    func drop() { if dropped.add(1) != self.id { _ = wrong.add(1) } }
}
func pass(_ held: Held) -> Int {
    precondition(dropped.read() == held.id - 1)
    return held.id
}
func see(_ held: Held) { _ = pass(held) }
func check(_ name: String, _ run: () -> Void) {
    run()
    print(f\"{name}: returned {dropped.read()}, wrong {wrong.read()}\")
    _ = dropped.add(-dropped.read())
}
";

fn program(interpreted: bool) -> (String, String) {
    let (mut source, mut main) = (HEAD.to_owned(), String::new());
    let mut expected = String::new();
    let forms = USES.iter().filter(|(.., can)| *can || !interpreted);
    for (index, (name, usage, _)) in forms.enumerate() {
        for (exit, leave, count) in EXITS {
            for (kind, open, close) in LOOPS {
                let function = format!("{exit}In{}{index}", kind.replace(' ', ""));
                writeln!(
                    source,
                    "func {function}() {{\n var made = 0\n {open}\n \
                     precondition(dropped.read() == made)\n made += 1\n \
                     let held = Held(id: made)\n {usage}\n {leave}\n {close}\n \
                     print(f\"loop left {{made - dropped.read()}}\")\n}}"
                )
                .expect("string");
                let name = format!("{name}, {exit}, {kind}");
                writeln!(main, " check(\"{name}\") {{ {function}() }}").expect("string");
                let leaves = *exit == "return";
                if !leaves {
                    expected.push_str("loop left 0\n");
                }
                let loops = if *kind == "nested loops" && !leaves {
                    2
                } else {
                    1
                };
                writeln!(expected, "{name}: returned {}, wrong 0", count * loops).expect("string");
            }
        }
    }
    write!(source, "func main() {{\n{main}}}\n").expect("string");
    (common::folded(&source), expected)
}

fn compare(run: std::process::Output, expected: &str, mode: &str) {
    assert!(run.status.success(), "{mode}: {run:?}");
    assert_eq!(String::from_utf8_lossy(&run.stdout), expected, "{mode}");
}

#[test]
fn an_object_in_a_loop_ends_with_its_turn() {
    let (source, expected) = program(false);
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile("objects_in_loops", &source, release);
        let run = common::run_bounded(&mut Command::new(binary), Duration::from_secs(60));
        compare(run, &expected, &format!("release={release}"));
    }
}

#[test]
fn the_interpreter_ends_an_object_with_its_turn() {
    let (source, expected) = program(true);
    let dir = tempfile::tempdir().expect("temporary directory");
    let path = dir.path().join("objects.finch");
    std::fs::write(&path, source).expect("write source");
    let run = common::run_bounded(
        Command::new(env!("CARGO_BIN_EXE_finchc"))
            .arg("interpret")
            .arg(&path),
        Duration::from_secs(60),
    );
    compare(run, &expected, "interpreter");
}

/// The call keeps the old value until it returns. The variable then takes the
/// new one, and only after that is the old one released.
const REPLACED: &str = r#"
let dropped = Atomic(0)
class Held { let id: Int }
impl Drop for Held { func drop() { _ = dropped.add(1) } }
class Bag { var items: [Held] }
func one(_ id: Int) -> [Held] { [Held(id: id)] }

func main() {
    var a = one(1)
    a = a.map { held in Held(id: held.id + 1) }
    print(f"same variable: {a[0].id}, dropped {dropped.read()}")
    a = a.map { held in Held(id: held.id + 1) }.filter { held in held.id == 3 }
    print(f"two calls: {a[0].id}, dropped {dropped.read()}")
    let kept = a.map { held in held.id }
    a = one(9)
    print(f"next statement: {a[0].id} {kept[0]}, dropped {dropped.read()}")
    a = scoped(acquire: { a }) { old in one(old[0].id + 1) } onExit: { old in }
    print(f"scoped: {a[0].id}, dropped {dropped.read()}")
    let bag = Bag(items: a)
    a = []
    bag.items = bag.items.map { held in Held(id: held.id + 1) }
    print(f"field: {bag.items[0].id}, dropped {dropped.read()}")
}
"#;

#[test]
fn a_call_can_replace_the_variable_that_it_reads() {
    let expected = "\
same variable: 2, dropped 1
two calls: 3, dropped 2
next statement: 9 3, dropped 3
scoped: 10, dropped 4
field: 11, dropped 5
";
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile("replaced", REPLACED, release);
        let run = common::run_bounded(&mut Command::new(binary), Duration::from_secs(20));
        compare(run, expected, &format!("release={release}"));
    }
}
