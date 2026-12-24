//! Compiled code reads elements itself. It has to find what the runtime
//! stored, for every kind of element and every array that the runtime makes.

#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::path::Path;
use std::process::Command;
use std::time::Duration;

const PROGRAM: &str = r#"import process

struct Mixed: Equatable {
    let flag: UInt8
    let wide: Int
    let half: UInt16
}

struct Named {
    let name: String
    let id: Int
}

class Node { let id: Int }

enum Shape {
    case dot
    case line(Int)
    case label(String)
}

func size(_ shape: Shape) -> Int {
    match shape {
        case .dot => 0
        case .line(let n) => n
        case .label(let text) => text.utf8.count
    }
}

func keep(_ first: Mixed, _ count: Int) -> Int { first.wide + count }

func main() {
    let flags = [true, false, true]
    print(f"{flags[0]} {flags[1]} {flags[2]}")
    let small: [UInt8] = [1, 2, 255]
    print(f"{small[0]} {small[1]} {small[2]}")
    let floats = [0.5, 1.5]
    print(f"{floats[0]} {floats[1]}")
    var mixed = [Mixed(flag: 1, wide: -2, half: 3), Mixed(flag: 4, wide: 5, half: 65535)]
    print(f"{mixed[1].flag} {mixed[1].wide} {mixed[1].half} {mixed[0] == mixed[1]}")
    let pairs = [(1, true), (2, false)]
    let (number, truth) = pairs[1]
    print(f"{number} {truth}")
    let maybe: [Int?] = [nil, .some(7)]
    print(f"{maybe[0] ?? -1} {maybe[1] ?? -1}")

    // The first argument is read before the array gets a new value.
    print(keep(mixed[0], { mixed = [mixed[1]]
        return mixed.count }()))
    print(mixed[0].wide)

    let names = "red,green,blue".split(separator: ",")
    print(f"{names[0]} {names[2]}")
    let named = [Named(name: "a", id: 1), Named(name: "bc", id: 2)]
    print(f"{named[1].name} {named[1].id}")
    let nodes = [Node(id: 1), Node(id: 2)]
    print(nodes[1].id)
    let shapes: [Shape] = [.dot, .line(4), .label("three")]
    print(f"{size(shapes[0])} {size(shapes[1])} {size(shapes[2])}")
    let nested = [[1, 2], [], [3]]
    print(f"{nested[0][1]} {nested[1].count} {nested[2][0]}")
    let steps: [(Int) -> Int] = [{ n in n + 1 }, { n in n * number }]
    print(f"{steps[0](5)} {steps[1](5)}")

    var total = 0
    for byte in "h\u{e9}".utf8 { total = total + Int(byte) }
    for scalar in "h\u{e9}".scalars { total = total + 1 }
    let bytes = "h\u{e9}".utf8.toArray()
    print(f"{total} {bytes.count} {bytes[2]} {"xyz".utf8[1]}")
    print(f"{"h\u{e9}".utf16.toArray()[1]} {"h\u{e9}".utf32.toArray()[0]}")
    let table = [1: "one"]
    for (key, value) in table { print(f"{key} {value}") }
    for member in Set.from([9]) { print(member) }
    print(f"{small.get(3) ?? 0} {small.get(-1) ?? 0} {small.get(2) ?? 0}")

    let empty: [Int] = []
    match process.args().last ?? "" {
        case "high" => print(small[small.count])
        case "low" => print(small[small.count - 4])
        case "empty" => print(empty[0])
        case "text" => print("abc".utf8[small.count])
        case "before" => print("abc".utf8[small.count - 4])
        case _ => print("done")
    }
}
"#;

const OUTPUT: &str = "true false true
1 2 255
0.5 1.5
4 5 65535 false
2 false
-1 7
-1
5
red blue
bc 2
2
0 4 5
2 0 3
6 10
470 3 169 121
233 104
1 one
9
0 0 255
";

#[test]
fn every_kind_of_element_is_read_where_the_runtime_stored_it() {
    for release in [false, true] {
        let (dir, exe) = common::build_finch_profile("array_reads", PROGRAM, release);
        for name in ["rt_array_get", "rt_string_byte_at"] {
            assert_eq!(hot_calls(dir.path(), "array_reads", release, "", name), 0);
        }
        let run = |how: &str| {
            let out = common::run_bounded(Command::new(&exe).arg(how), Duration::from_secs(30));
            let text = |bytes| String::from_utf8(bytes).expect("UTF-8 output");
            (out.status.success(), text(out.stdout), text(out.stderr))
        };
        let (ok, text, _) = run("");
        assert!(ok);
        assert_eq!(text, format!("{OUTPUT}done\n"));
        let line = |how: &str| {
            let case = format!("case \"{how}\"");
            1 + PROGRAM
                .lines()
                .position(|l| l.contains(&case))
                .expect("case")
        };
        for (how, message) in [
            ("high", "array index 3 out of bounds for length 3"),
            (
                "low",
                "array index 18446744073709551615 out of bounds for length 3",
            ),
            ("empty", "array index 0 out of bounds for length 0"),
            ("text", "UTF-8 index 3 out of bounds for length 3"),
            ("before", "UTF-8 index -1 out of bounds for length 3"),
        ] {
            let (ok, text, error) = run(how);
            assert!(!ok && text == OUTPUT, "{how}: {text}");
            let place = format!("array_reads.finch:{}:", line(how));
            assert!(
                error.contains(message) && error.contains(&place),
                "{how}: {error}"
            );
        }
    }
}

/// How many calls to a runtime routine are on the usual path of the
/// functions whose name starts with `function`.
fn hot_calls(dir: &Path, file: &str, release: bool, function: &str, routine: &str) -> usize {
    let out = common::run_bounded(
        Command::new(env!("CARGO_BIN_EXE_finchc"))
            .arg("dump-clif")
            .arg(dir.join(format!("{file}.finch")))
            .args(release.then_some("--release")),
        Duration::from_secs(60),
    );
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    let (mut inside, mut cold, mut seen, mut hot) = (false, false, 0, 0);
    let mut handle = None;
    for line in text.lines().map(str::trim) {
        if let Some(name) = line.strip_prefix("; === ") {
            inside = name.starts_with(function);
            handle = None;
        } else if line.ends_with(&format!("; {routine}")) {
            handle = line.split(' ').next().map(|name| format!("call {name}("));
        } else if line.starts_with("block") && line.ends_with(':') {
            cold = line.contains(" cold");
        } else if inside && handle.as_ref().is_some_and(|call| line.contains(call)) {
            seen += 1;
            hot += usize::from(!cold);
        }
    }
    assert!(seen > 0, "{function} never calls {routine}");
    hot
}

/// A variable can read an element without a claim while its array stays the
/// same. Nobody may notice when the array changes, or when an object ends.
const LENDING: &str = r#"let log = Atomic(0)

class Ticket { let id: Int }
impl Drop for Ticket { func drop() { _ = log.add(self.id) } }

class Shelf { var items: [String]
    var tickets: [Ticket] }

func text(_ n: Int) -> String { f"item {n}" }

func replaced() -> String {
    var items = [text(1), text(2)]
    let old = items[0]
    items[0] = text(3)
    let next = items[0]
    items = items.appending(text(4))
    items = []
    return f"{old}, {next}, {items.count}"
}

func looped() -> String {
    var items = [text(1), text(2), text(3)]
    var seen = ""
    for item in items {
        items = [text(9)]
        seen = f"{seen}{item};"
    }
    return f"{seen} {items.count}"
}

func through(_ shelf: Shelf) -> String {
    let first = shelf.items[0]
    shelf.items = [text(5)]
    return f"{first}, {shelf.items[0]}"
}

func dropped(_ shelf: Shelf) -> String {
    let ticket = shelf.tickets[0]
    shelf.tickets = []
    let before = log.read()
    return f"{ticket.id} {before}"
}

func local() -> Int {
    var tickets = [Ticket(id: 10), Ticket(id: 20)]
    let first = tickets[0]
    tickets = []
    // The second ticket is gone, the first one is not.
    return first.id * 1000 + log.read()
}

func deep(_ rows: [[String]]) -> String {
    var line = ""
    for row in rows { for cell in row { line = f"{line}{cell}|" } }
    return line
}

func shared(_ items: [String]) -> Int {
    let total = Atomic(0)
    withScope { scope in
        for _ in 0..<8 {
            scope.spawn {
                var length = 0
                for _ in 0..<200 { for item in items { length = length + item.utf8.count } }
                _ = total.add(length)
            }
        }
    }
    return total.read()
}

func main() {
    print(replaced())
    print(looped())
    let shelf = Shelf(items: [text(1)], tickets: [Ticket(id: 1)])
    print(through(shelf))
    print(f"{dropped(shelf)} {log.read()}")
    print(f"{local()} {log.read()}")
    print(deep([[text(1), text(2)], [], [text(3)]]))
    print(shared([text(1), text(22)]))
}
"#;

#[test]
fn an_element_lasts_for_as_long_as_it_is_read() {
    for release in [false, true] {
        let (_dir, exe) = common::build_finch_profile("lending", LENDING, release);
        let out = common::run_bounded(&mut Command::new(exe), Duration::from_secs(30));
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            String::from_utf8(out.stdout).expect("UTF-8 output"),
            "item 1, item 3, 0
item 1;item 2;item 3; 1
item 1, item 5
1 0 1
10021 31
item 1|item 2|item 3|
20800
"
        );
    }
}

/// Compiled code edits an array of plain values itself while nobody else has
/// it. A second owner keeps the old values.
const EDITS: &str = r#"import process

struct Point { let x: Int
    let flag: Bool }

class Grid { var cells: [Int]
    var marks: [UInt8] }

func fill(_ grid: Grid) {
    for i in 0..<4 { grid.cells[i] = i * i }
    for i in 0..<20 { grid.marks = grid.marks.appending(UInt8(i)) }
}

func main() {
    var numbers = [1, 2, 3]
    let old = numbers
    numbers[1] = 20
    numbers[2] = numbers[1]
    let middle = numbers
    numbers = numbers.appending(4)
    numbers[0] = 10
    print(f"{old!r} {middle!r} {numbers!r}")

    var empty: [Int] = []
    for i in 0..<9 { empty = empty.appending(i) }
    print(f"{empty!r}")

    var points = [Point(x: 1, flag: false), Point(x: 2, flag: true)]
    let before = points
    points[0] = points[1]
    points = points.appending(Point(x: 3, flag: false))
    points[2] = Point(x: 4, flag: points[2].flag)
    print(f"{before[0].x} {points[0].x} {points[0].flag} {points[2].x} {points.count}")

    let grid = Grid(cells: [0, 0, 0, 0], marks: [])
    fill(grid)
    let cells = grid.cells
    grid.cells[0] = 9
    print(f"{cells!r} {grid.cells!r} {grid.marks.count} {grid.marks[19]}")

    // Another task had this one. Its last claim comes back to this task.
    var shared = [1, 2, 3]
    let sum = Atomic(0)
    let lent = shared
    withScope { scope in scope.spawn { for n in lent { _ = sum.add(n) } } }
    shared[0] = 5
    shared = shared.appending(6)
    print(f"{lent!r} {shared!r} {sum.read()}")

    var texts = ["a", f"b{sum.read()}"]
    let first = texts
    texts[0] = texts[1]
    print(f"{first!r} {texts!r}")

    match process.args().last ?? "" {
        case "set" => { numbers[numbers.count] = 1 }
        case "none" => { var none: [Int] = []
            none[0] = 1 }
        case _ => print("done")
    }
}
"#;

#[test]
fn an_edit_changes_only_an_array_that_nobody_else_has() {
    for release in [false, true] {
        let (dir, exe) = common::build_finch_profile("edits", EDITS, release);
        for name in ["rt_array_set", "rt_array_push"] {
            assert_eq!(hot_calls(dir.path(), "edits", release, "fill", name), 0);
        }
        let run = |how: &str| {
            let out = common::run_bounded(Command::new(&exe).arg(how), Duration::from_secs(30));
            let text = |bytes| String::from_utf8(bytes).expect("UTF-8 output");
            (out.status.success(), text(out.stdout), text(out.stderr))
        };
        let (ok, text, _) = run("");
        assert!(ok);
        assert_eq!(
            text,
            "[1, 2, 3] [1, 20, 20] [10, 20, 20, 4]
[0, 1, 2, 3, 4, 5, 6, 7, 8]
1 2 true 4 3
[0, 1, 4, 9] [9, 1, 4, 9] 20 19
[1, 2, 3] [5, 2, 3, 6] 6
[\"a\", \"b6\"] [\"b6\", \"b6\"]
done
"
        );
        for (how, message) in [
            ("set", "array index 4 out of bounds for length 4 at "),
            ("none", "array index 0 out of bounds for length 0 at "),
        ] {
            let (ok, _, error) = run(how);
            assert!(!ok && error.contains(message), "{how}: {error}");
        }
    }
}
