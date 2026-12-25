//! A program makes a constant list or dictionary once. Everybody reads that
//! object, and an edit makes a copy.

#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::process::Command;
use std::time::Duration;

fn check(name: &str, source: &str, expected: &str) {
    for release in [false, true] {
        let (_dir, exe) = common::build_finch_profile(name, source, release);
        let out = common::run_bounded(&mut Command::new(exe), Duration::from_secs(60));
        assert!(out.status.success(), "release={release}: {out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
    }
}

#[test]
fn an_edit_leaves_the_constant_alone() {
    check(
        "edits",
        r#"struct Rule: Equatable, Debug { let name: String; let limits: [Int] = [1, 2, 3] }
struct Tree: Debug { let name: String; let kids: [Tree] = [] }
class Box { var items: [Int] = [4, 5] }

let SIZES = [180, 360, 720]
let PORTS = ["http": 80, "https": 443]
let GRID = [[1, 2], [3, 4], [1, 2]]
let RULES = [Rule(name: "a"), Rule(name: "b", limits: SIZES)]
let FOREST = Tree(name: "oak", kids: [Tree(name: "elm", kids: [Tree(name: "ash")])])
let PAIR = (SIZES, "text")
impl Rule { static let words = ["on": ["yes", "true"], "off": ["no"]] }

func edited() -> [Int] {
    var copy = SIZES
    copy = copy.appending(1)
    copy[0] = 5
    return copy
}

func main() {
    for _ in 0..<2 {
        print(f"{edited()!r} {SIZES!r}")
        var ports = PORTS
        ports["ftp"] = 21
        print(f"{ports.count} {PORTS.count} {PORTS["https"] ?? 0} {PORTS["ftp"] ?? -1}")
        var grid = GRID
        grid[1] = grid[1].appending(9)
        grid[0][0] = 7
        print(f"{grid!r} {GRID!r}")
        let box = Box()
        box.items = box.items.appending(6)
        print(f"{box.items!r} {Box().items!r}")
    }
    print(f"{RULES!r}")
    print(f"{FOREST!r} {PAIR.0 == SIZES} {Rule.words["on"]!r}")
}
"#,
        "[5, 360, 720, 1] [180, 360, 720]
3 2 443 -1
[[7, 2], [3, 4, 9], [1, 2]] [[1, 2], [3, 4], [1, 2]]
[4, 5, 6] [4, 5]
[5, 360, 720, 1] [180, 360, 720]
3 2 443 -1
[[7, 2], [3, 4, 9], [1, 2]] [[1, 2], [3, 4], [1, 2]]
[4, 5, 6] [4, 5]
[Rule(name: \"a\", limits: [1, 2, 3]), Rule(name: \"b\", limits: [180, 360, 720])]
Tree(name: \"oak\", kids: [Tree(name: \"elm\", kids: [Tree(name: \"ash\", kids: [])])]) true some([\"yes\", \"true\"])
",
    );
}

#[test]
fn many_tasks_can_make_the_first_use_together() {
    let words: Vec<String> = (0..2000).map(|i| format!("\"w{i}\"")).collect();
    let codes: Vec<String> = (0..2000).map(|i| format!("\"w{i}\": [{i}, 1]")).collect();
    let source = format!(
        r#"let WORDS = [{}]
let CODES = [{}]

func look(_ i: Int) -> Int {{
    guard let code = CODES[WORDS[i]] else {{ return -1 }}
    return code[0] + code[1]
}}

func main() {{
    let sum = Atomic(0)
    withScope {{ scope in
        for i in 0..<256 {{ scope.spawn {{ _ = sum.add(look(i)) }} }}
    }}
    print(f"{{sum.read()}} {{WORDS.count}} {{CODES.count}}")
}}
"#,
        words.join(", "),
        codes.join(", ")
    );
    check("together", &source, "32896 2000 2000\n");
}

/// The first use can be in cleanup, which may not wait or fail.
#[test]
fn cleanup_can_make_the_first_use() {
    check(
        "cleanup",
        r#"let STEPS = [10, 20]
let CODES = ["exit": 3]
let SEEN = Atomic(0)
class Guard { let id: Int }
impl Drop for Guard {
    func drop() { _ = SEEN.add(STEPS.count) }
}

func work() {
    let held = Guard(id: 1)
    scoped { print(held.id) } onExit: { _ = SEEN.add(CODES["exit"] ?? 100) }
}

func main() {
    work()
    print(SEEN.read())
}
"#,
        "1\n5\n",
    );
}

/// Equal constants of one type are one object, and nothing makes it again.
#[test]
fn one_function_makes_equal_constants() {
    let dir = tempfile::tempdir().expect("scratch directory");
    let input = dir.path().join("shared.finch");
    let source = "let A = [1, 2]\nlet B = [1, 2]\nlet C: [UInt8] = [1, 2]\n\
                  func main() { print(A[0] + B[1] + A[1] + Int(C[0])) }\n";
    std::fs::write(&input, source).expect("write source");
    let out = common::run_bounded(
        Command::new(env!("CARGO_BIN_EXE_finchc"))
            .arg("dump-mir")
            .arg(&input),
        Duration::from_secs(60),
    );
    let mir = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(mir.matches("fn constant$").count(), 2, "{mir}");
}
