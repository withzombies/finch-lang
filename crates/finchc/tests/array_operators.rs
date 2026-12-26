//! `+` and `+=` for arrays (`guide/src/strings-and-collections.md`). They stand
//! for `appending`, so what matters here is what the signs add: which operands
//! are allowed, that a place is evaluated once, and that no form copies.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::process::Command;
use std::time::Duration;

/// Run `source` in both profiles. It checks itself and prints `ok`.
fn passes(name: &str, source: &str) {
    for release in [false, true] {
        let (_directory, binary) = common::build_finch_profile(name, source, release);
        let mut limited = Command::new("sh");
        // A form that copies exceeds the limit. Processor time does not count
        // the waits of a busy machine.
        limited
            .args(["-c", "ulimit -t 15 && exec \"$0\""])
            .arg(binary);
        let out = common::run_bounded(&mut limited, common::PROGRAM_LIMIT);
        assert!(out.status.success(), "{name} release={release}: {out:?}");
        assert_eq!(out.stdout, b"ok\n", "{name} release={release}");
    }
}

#[test]
fn joining_and_growing_keep_values_order_and_places() {
    passes(
        "array_operators",
        r#"
class Bird { let id: Int }
struct Nest { let birds: [Bird]
    let names: [String] }
class Shelf { var rows: [[Int]] = [[1], [2]]
    var birds: [Bird] = []
    var log: [String] = [] }
actor Room { var items: [Int] = []
    var byName: [String: [Int]] = [:] }
impl Room {
    func add(_ n: Int) -> Int { self.items += [n]; return self.items.count }
    func all() -> [Int] { self.items }
}
class Guest { let id: Int
    let shelf: Shelf }
impl Drop for Guest { func drop() { self.shelf.rows[0] += [self.id]; self.shelf.rows += [[2], [self.id]] } }
func visit(_ shelf: Shelf) { let _ = Guest(id: 5, shelf: shelf) }
func note(_ shelf: Shelf, _ text: String, _ index: Int) -> Int { shelf.log += [text]; return index }
func joined<T>(_ a: [T], _ b: [T]) -> [T] { a + b }
func grown<T>(_ a: [T], _ x: T) -> [T] { var out = a; out += [x]; return out }
func firstBad(_ ok: Bool) -> Result<[Int], String> {
    var items = [1]
    items += [value(ok)?, 9]
    return .ok(items)
}
func value(_ ok: Bool) -> Result<Int, String> { if ok { .ok(5) } else { .err("no") } }
let base = [1, 2]
func main() {
    let first = [1, 2]
    let all = first + [3] + [4, 5] + [6, 7, 8, 9, 10]
    assert(all == [1, 2, 3, 4, 5, 6, 7, 8, 9, 10])
    assert(first == [1, 2])
    let empty: [Int] = [] + []
    assert(empty.isEmpty)
    assert([] + [1] == [1])
    assert([1] + [] == [1])
    var items = [1, 2]
    let before = items
    items += [3]
    items += []
    items += [4, items.count]
    items += items
    assert(items == [1, 2, 3, 4, 3, 1, 2, 3, 4, 3])
    assert(before == [1, 2])
    var rows = [[1]]
    rows += [[2, 3]]
    rows += [[4], [5]]
    rows[0] += [7]
    assert(rows == [[1, 7], [2, 3], [4], [5]])
    let shelf = Shelf()
    shelf.rows[note(shelf, "index", 1)] += [note(shelf, "value", 8), note(shelf, "second", 9)]
    assert(shelf.rows == [[1], [2, 8, 9]])
    assert(shelf.log == ["index", "value", "second"])
    shelf.birds += [Bird(id: 1)]
    shelf.birds += [Bird(id: 2), Bird(id: 3)] + shelf.birds
    assert(shelf.birds.map { b in b.id } == [1, 2, 3, 1])
    let visited = Shelf()
    visit(visited)
    assert(visited.rows == [[1, 5], [2], [2], [5]])
    let nest = Nest(birds: shelf.birds + [Bird(id: 9)], names: ["a"] + ["b"])
    assert(nest.birds.count == 5 && nest.names == ["a", "b"])
    assert(joined(["x"], ["y"]) == ["x", "y"])
    let maybe: [Int?] = [.some(1), nil]
    assert(grown(maybe, .some(3)).count == 3)
    let room = Room()
    let _ = room.add(1)
    assert(room.add(2) == 2 && room.all() == [1, 2])
    assert(firstBad(true) == .ok([1, 5, 9]) && firstBad(false) == .err("no"))
    let fs: [(Int) -> Int] = [{ n in n + 1 }]
    let more = fs + [{ n in n * items.count }]
    assert(more[1](2) == 20)
    var held = 0
    let add = { (n: Int) in held += 1; items += [n] }
    add(77)
    assert(items.last == .some(77) && held == 1)
    let long = base + base
    assert(long.count == 4)
    var total: [Int] = []
    for n in 0..<3 { total += [n] + [n] }
    assert(total == [0, 0, 1, 1, 2, 2])
    assert((if first.isEmpty { items } else { first }) + [3] == [1, 2, 3])
    print("ok")
}
"#,
    );
}

#[test]
fn compiled_and_interpreted_programs_agree() {
    let source = r#"
func main() {
    var items = [1, 2]
    let before = items
    items += [3]
    items += [items.count, 9]
    items += items + [0]
    print(f"{items!r} {before + []!r} {[] + before!r}")
    var rows = [["a"]]
    rows[0] += ["b"]
    rows += [["c", "d"]]
    print(f"{rows!r}")
}
"#;
    let dir = tempfile::tempdir().expect("scratch directory");
    let input = dir.path().join("arrays.finch");
    std::fs::write(&input, source).expect("write testcase");
    for args in [&["run"][..], &["run", "--release"], &["interpret"]] {
        let output = common::try_run_bounded(
            Command::new(env!("CARGO_BIN_EXE_finchc"))
                .args(args)
                .arg(&input),
            Duration::from_secs(120),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "[1, 2, 3, 3, 9, 1, 2, 3, 3, 9, 0] [1, 2] [1, 2]\n[[\"a\", \"b\"], [\"c\", \"d\"]]\n",
            "{args:?} {output:?}"
        );
    }
}

/// `items += [x]` is the usual way to add one element, so it may not copy in
/// any place, also not for class instances, which a local keeps until its
/// scope ends.
#[test]
fn growing_does_not_copy_in_any_place() {
    let places = [
        ("var v = big", "v", "v"),
        ("let a = Field(v: big)", "a.v", "a.v"),
        ("var a = Part(id: 1, v: big)", "a.v", "a.v"),
        ("var a = [big]", "a[0]", "a[0]"),
        ("let a = Rows(rows: [[], big])", "a.rows[1]", "a.rows[1]"),
        (
            "let a = Holder(part: Part(id: 1, v: big))",
            "a.part.v",
            "a.part.v",
        ),
        (
            "var v = big\n    let add = { (more: V) in v += more }",
            "",
            "v",
        ),
    ];
    for (ty, value, size) in [("Int", "i", 2_000_000), ("Item", "Item(n: i)", 400_000)] {
        let mut functions = String::new();
        let mut calls = String::new();
        for (index, (setup, place, result)) in places.iter().enumerate() {
            let steps = if place.is_empty() {
                format!("add([{value}])")
            } else {
                format!(
                    "{place} += [{value}]\n        {place} += [{value}, {value}]\n        {place} = {place} + [{value}]"
                )
            };
            let added = if place.is_empty() { 1 } else { 4 };
            functions += &format!(
                "func t{index}(_ big: V) -> Int {{\n    {setup}\n    \
                 for i in 0..<5_000 {{\n        {steps}\n    }}\n    return {result}.count\n}}\n"
            );
            calls += &format!("    assert(t{index}(big) == {size} + {added} * 5_000)\n");
        }
        passes(
            "array_growth",
            &format!(
                "class Item {{ let n: Int }}\ntypealias V = [{ty}]\n\
                 class Field {{ var v: V }}\nstruct Part {{ let id: Int\n    var v: V }}\n\
                 class Holder {{ var part: Part }}\nclass Rows {{ var rows: [V] }}\n{functions}\
                 func main() {{\n    var big: V = []\n    \
                 for i in 0..<{size} {{ big += [{value}] }}\n{calls}    print(\"ok\")\n}}\n"
            ),
        );
    }
}
