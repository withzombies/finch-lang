//! Subscripts, assignments and literals of types written in Finch
//! (`docs/rfcs/0044-collections.md`, step C of `0046-library-updates-in-place.md`).
//!
//! `stress/updates-in-place/forms.py` compares random programs the same way.
#![allow(clippy::expect_used, clippy::panic)]

pub mod common;

use common::{check_all, check_both};

/// A dictionary that keeps its order and has a default, and a list that counts
/// its changes. Both only use what every package can use.
const TYPES: &str = include_str!("fixtures/library_subscripts/types.finch");
const FORMS: &str = include_str!("fixtures/library_subscripts/forms.finch");
const LITERALS: &str = include_str!("fixtures/library_subscripts/literals.finch");
const WAITS: &str = include_str!("fixtures/library_subscripts/waits.finch");
const NATIVE: &str = "typealias Map<K: Hashable, V> = [K: V]\ntypealias List<T> = [T]\n";
const LIBRARY: &str = "typealias Map<K: Hashable, V> = MyPersonalOrderedDefaultingDict<K, V>
typealias List<T> = Row<T>\n";

const PRINTED: &str = r#"  say v
  twice
  say late
hall some([1, 2, 1, 2, 3])
new some([5])
x some([7, 2, 7])
xy some([8, 8])
none nil
4 true [0] 0 1 some([1, 2])
  say i
  say v
10 7 16 4 4 5 some(10) some(4)
5 [1] [6]
  say inner
5 3 4
  say mixed
42 1
1 3
  say tuple
5 6
  say item
[1, 2]
some(nil) some(some(9)) nil
some([1, 2])
some([1, 1]) some([2, 3]) some([2])
early some(2)
err("too big")
  poke
some(2) some(26)
some([1, 2, 1, 2, 3]) some([1, 2, 1, 2, 3, 77])
26 some([1, 2, 1, 2, 3, 77, 9])
some("ab!1")
3
"#;

/// Order of effects, `?`, objects, texts, numbers, optionals, nested places,
/// captured variables and fields of objects.
#[test]
fn a_program_prints_the_same_when_only_its_types_change() {
    check_both(
        "native",
        &format!("import collections\n{NATIVE}{FORMS}"),
        PRINTED,
    );
    check_both(
        "library",
        &format!("import collections\n{TYPES}{LIBRARY}{FORMS}"),
        PRINTED,
    );
}

/// Fields, payloads, arguments, results, tuples and generic initializers.
#[test]
fn a_literal_becomes_the_type_that_is_written() {
    let printed =
        "2 1 0\n1\n6\n2\n3 1 0 1 1 2 1 2\nok(1) 1 2\n2\n1\n5\n1\n2\n12\n4\n4\n2\n2\n1\n2\n";
    for types in [NATIVE.to_owned(), format!("{TYPES}{LIBRARY}")] {
        let source = format!("import collections\n{types}{LITERALS}");
        check_both("literals", &source, printed);
    }
}

/// The right side waits, locks a mutex, joins a task, reads the collection in a
/// closure, or stands in an initializer that has not set each field.
#[test]
fn the_right_side_can_do_what_it_does_with_a_native_dictionary() {
    let printed = "some(17) some(90) some(94) some(11) 0\n2\n6\n2\n";
    for types in [NATIVE.to_owned(), format!("{TYPES}{LIBRARY}")] {
        let imports = "import collections\nimport sync\nimport tasks\nimport time\n";
        check_both("waits", &format!("{imports}{types}{WAITS}"), printed);
    }
}

#[test]
fn the_interpreter_and_both_profiles_agree() {
    let source = format!(
        r#"import collections
{TYPES}{LIBRARY}
func say(_ n: Int) -> Int {{ print(f"say {{n}}"); return n }}
func main() {{
    var row: List<Int> = [1, 2, 3]
    row[say(0)] += say(5)
    row[1] = row[1] * 2 + row[0]
    var grid: List<List<[Int]>> = [[[1]], [[2], [3]]]
    grid[1][0] = grid[1][0].appending(say(7)) + [row[1]]
    print(f"{{row[0]}} {{row[1]}} {{row.changes}} {{grid[1][0]!r}} {{grid[1][1]!r}}")
}}
"#
    );
    let printed = "say 0\nsay 5\nsay 7\n6 10 2 [2, 7, 10] [3]\n";
    check_all("interpreted", &source, printed);
}

/// Item types and a value of each.
const ITEMS: &[(&str, &str)] = &[
    ("Int", "i"),
    ("String", "f\"number {i}\""),
    ("Plain", "Plain(id: i)"),
    ("Noisy", "Noisy(id: i)"),
    ("Int?", ".some(i)"),
];

/// A variable that starts with long lists, and a statement that changes one.
const IN_PLACE: &[(&str, &str)] = &[
    (
        "Map<Int, [ITEM]> = [0: long(VALUE)]",
        "x[0] = (x[0] ?? []) + [VALUE]",
    ),
    (
        "Map<Int, [ITEM]> = [0: long(VALUE)]",
        "x[i % 2] = (x[i % 2] ?? []).appending(VALUE)",
    ),
    (
        "Map<Int, [ITEM]> = [0: long(VALUE)]",
        "x[0] = x.get(0, default: []) + [VALUE]",
    ),
    (
        "Map<Int, [ITEM]> = [0: long(VALUE)]",
        "x[0] = longer(x[0], VALUE)",
    ),
    (
        "Map<Int, [ITEM]> = [0: long(VALUE)]",
        "x[0] = if let old = x[0] { old.appending(VALUE) } else { [VALUE] }",
    ),
    (
        "Map<Int, [ITEM]> = [0: long(VALUE)]",
        "x[0] = match x[0] { case .some(let old) => old.appending(VALUE); case nil => [] }",
    ),
    (
        "Map<String, [ITEM]> = [\"k0\": long(VALUE)]",
        "x[f\"k{i % 1}\"] = (x[f\"k{i % 1}\"] ?? []) + [VALUE]",
    ),
    ("Map<Int, ITEM> = numbered(long(VALUE))", "x[i] = VALUE"),
    ("List<ITEM> = Row(items: long(VALUE))", "x[i] = VALUE"),
    ("List<[ITEM]> = [long(VALUE)]", "x[0] += [VALUE]"),
    (
        "List<[ITEM]> = [long(VALUE)]",
        "x[0] = x[0].appending(contentsOf: [VALUE])",
    ),
    (
        "List<List<[ITEM]>> = [[long(VALUE)]]",
        "x[0][0] = x[0][0].appending(VALUE)",
    ),
    ("[List<[ITEM]>] = [[long(VALUE)]]", "x[0][0] += [VALUE]"),
    (
        "List<Shelf<ITEM>> = [Shelf(items: long(VALUE), at: 0)]",
        "x[0].items = x[0].items + [VALUE]",
    ),
    (
        "List<Shelf<ITEM>> = [Shelf(items: long(VALUE), at: 0)]",
        "x[0].items[i] = VALUE",
    ),
    (
        "Case<ITEM> = Case(shelves: [\"a\": long(VALUE)])",
        "x.shelves[\"a\"] = (x.shelves[\"a\"] ?? []) + [VALUE]",
    ),
];

/// Nothing copies a collection of 40 items: `testing.expectInPlace` ends the
/// program if something does.
#[test]
fn a_list_grows_in_place_under_a_key_of_a_library_type() {
    let mut source = format!("import collections\nimport testing\n{TYPES}{LIBRARY}");
    source.push_str(
        "class Plain { let id: Int }
let ended = Atomic(0)
class Noisy { let id: Int }
impl Drop for Noisy { func drop() { _ = ended.add(1) } }
struct Shelf<T> { var items: [T]; let at: Int }
struct Case<T> { var shelves: Map<String, [T]> }
func long<T>(_ item: T) -> [T] {
    var items: [T] = []
    for _ in 0..<40 { items = items.appending(item) }
    return items
}
func longer<T>(_ items: [T]?, _ item: T) -> [T] { (items ?? []).appending(item) }
func numbered<T>(_ items: [T]) -> Map<Int, T> {
    var all: Map<Int, T> = [:]
    for item in items { all[all.count] = item }
    return all
}
",
    );
    let mut calls = String::new();
    for (ty, value) in ITEMS {
        for (number, (start, statement)) in IN_PLACE.iter().enumerate() {
            // `if let` holds an object to the end of its block, so a list of
            // objects is copied there. A native dictionary does the same.
            let binds = statement.contains("let old");
            if binds && matches!(*ty, "Plain" | "Noisy") {
                continue;
            }
            let name = format!("form{number}{}", ty.replace('?', "Maybe"));
            let body = format!(
                "func {name}() {{\n    testing.expectInPlace {{\n        let i = 7\n        var x: {start}\n        for i in 0..<6 {{ {statement} }}\n    }}\n}}\n"
            );
            source.push_str(&body.replace("ITEM", ty).replace("VALUE", value));
            calls.push_str(&format!("    {name}()\n"));
        }
    }
    source.push_str(&format!(
        "func main() {{\n{calls}    print(\"in place\")\n}}\n"
    ));
    check_both("growth", &source, "in place\n");
}

/// The old value survives when something after the read can leave.
#[test]
fn a_failure_keeps_the_value_that_was_there() {
    let source = format!(
        r#"import collections
{TYPES}{LIBRARY}
func more(_ xs: [Int]?, _ limit: Int) -> Result<[Int], String> {{
    let xs = (xs ?? []).appending(1)
    return if xs.count > limit {{ .err("full") }} else {{ .ok(xs) }}
}}
class Store {{ var rooms: Map<String, [Int]> = [:] }}
impl Store {{
    func add(_ limit: Int) -> Result<Int, String> {{
        self.rooms["a"] = more(self.rooms["a"], limit)?
        return .ok(self.rooms.count)
    }}
}}
actor Desk {{ var rooms: Map<String, [Int]> = [:] }}
impl Desk {{
    func add(_ n: Int) -> Int {{
        self.rooms["a"] = (self.rooms["a"] ?? []) + [n]
        return (self.rooms["a"] ?? []).count
    }}
}}
func main() {{
    let store = Store()
    for limit in [2, 2, 2, 3] {{ print(f"{{store.add(limit)!r}} {{store.rooms["a"]!r}}") }}
    let desk = Desk()
    par let one = desk.add(1)
    par let two = desk.add(2)
    print(one + two)
}}
"#
    );
    let expected = "ok(1) some([1])\nok(1) some([1, 1])\nerr(\"full\") some([1, 1])\nok(1) some([1, 1, 1])\n3\n";
    check_both("failure", &source, expected);
}
