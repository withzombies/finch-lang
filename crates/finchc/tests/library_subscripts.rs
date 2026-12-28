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
/// The same two types, but written around `OrderedDict` and `Deque`.
const WRAPPING: &str = include_str!("fixtures/library_subscripts/wrapping.finch");
const FORMS: &str = include_str!("fixtures/library_subscripts/forms.finch");
const LITERALS: &str = include_str!("fixtures/library_subscripts/literals.finch");
const WAITS: &str = include_str!("fixtures/library_subscripts/waits.finch");
const NATIVE: &str = "typealias Table<K: Hashable, V> = [K: V]\ntypealias List<T> = [T]\n";
const LIBRARY: &str = "typealias Table<K: Hashable, V> = MyPersonalOrderedDefaultingDict<K, V>
typealias List<T> = Row<T>\n";

const STANDARD: &str = "typealias Table<K: Hashable, V> = collections.OrderedDict<K, V>
typealias List<T> = collections.Deque<T>\n";

/// The types of a small library, those written around types of the standard
/// library, and the latter themselves.
fn libraries() -> [(&'static str, String); 3] {
    [
        ("library", format!("{TYPES}{LIBRARY}")),
        ("wrapping", format!("{WRAPPING}{LIBRARY}")),
        ("standard", STANDARD.to_owned()),
    ]
}

/// The same, and before them the native types, whose output is the expected one.
fn every_kind() -> Vec<(&'static str, String)> {
    let mut kinds = vec![("native", NATIVE.to_owned())];
    kinds.extend(libraries());
    kinds
}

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
    for (name, types) in every_kind() {
        let source = format!("import collections\n{types}{FORMS}");
        check_both(name, &source, PRINTED);
    }
}

/// Fields, payloads, arguments, results, tuples and generic initializers.
#[test]
fn a_literal_becomes_the_type_that_is_written() {
    let printed =
        "2 1 0\n1\n6\n2\n3 1 0 1 1 2 1 2\nok(1) 1 2\n2\n1\n5\n1\n2\n12\n4\n4\n2\n2\n1\n2\n";
    for (name, types) in every_kind() {
        let source = format!("import collections\n{types}{LITERALS}");
        check_both(name, &source, printed);
    }
}

/// The right side waits, locks a mutex, joins a task, reads the collection in a
/// closure, or stands in an initializer that has not set each field.
#[test]
fn the_right_side_can_do_what_it_does_with_a_native_dictionary() {
    let printed = "some(17) some(90) some(94) some(11) 0\n2\n6\n2\n";
    for (name, types) in every_kind() {
        let imports = "import collections\nimport sync\nimport tasks\nimport time\n";
        check_both(name, &format!("{imports}{types}{WAITS}"), printed);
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
        "Table<Int, [ITEM]> = [0: long(VALUE)]",
        "x[0] = (x[0] ?? []) + [VALUE]",
    ),
    (
        "Table<Int, [ITEM]> = [0: long(VALUE)]",
        "x[i % 2] = (x[i % 2] ?? []).appending(VALUE)",
    ),
    (
        "Table<Int, [ITEM]> = [0: long(VALUE)]",
        "x[0] = x.get(0, default: []) + [VALUE]",
    ),
    (
        "Table<Int, [ITEM]> = [0: long(VALUE)]",
        "x[0] = longer(x[0], VALUE)",
    ),
    (
        "Table<Int, [ITEM]> = [0: long(VALUE)]",
        "x[0] = if let old = x[0] { old.appending(VALUE) } else { [VALUE] }",
    ),
    (
        "Table<Int, [ITEM]> = [0: long(VALUE)]",
        "x[0] = match x[0] { case .some(let old) => old.appending(VALUE); case nil => [] }",
    ),
    (
        "Table<String, [ITEM]> = [\"k0\": long(VALUE)]",
        "x[f\"k{i % 1}\"] = (x[f\"k{i % 1}\"] ?? []) + [VALUE]",
    ),
    ("Table<Int, ITEM> = numbered(long(VALUE))", "x[i] = VALUE"),
    (
        "List<ITEM> = List<ITEM>.from(items: long(VALUE))",
        "x[i] = VALUE",
    ),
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
    let mut program = String::from(
        "class Plain { let id: Int }
let ended = Atomic(0)
class Noisy { let id: Int }
impl Drop for Noisy { func drop() { _ = ended.add(1) } }
struct Shelf<T> { var items: [T]; let at: Int }
struct Case<T> { var shelves: Table<String, [T]> }
func long<T>(_ item: T) -> [T] {
    var items: [T] = []
    for _ in 0..<40 { items = items.appending(item) }
    return items
}
func longer<T>(_ items: [T]?, _ item: T) -> [T] { (items ?? []).appending(item) }
func numbered<T>(_ items: [T]) -> Table<Int, T> {
    var all: Table<Int, T> = [:]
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
            program.push_str(&body.replace("ITEM", ty).replace("VALUE", value));
            calls.push_str(&format!("    {name}()\n"));
        }
    }
    program.push_str(&format!(
        "func main() {{\n{calls}    print(\"in place\")\n}}\n"
    ));
    for (name, types) in libraries() {
        let source = format!("import collections\nimport testing\n{types}{program}");
        check_both(name, &source, "in place\n");
    }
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
class Store {{ var rooms: Table<String, [Int]> = [:] }}
impl Store {{
    func add(_ limit: Int) -> Result<Int, String> {{
        self.rooms["a"] = more(self.rooms["a"], limit)?
        return .ok(self.rooms.count)
    }}
}}
actor Desk {{ var rooms: Table<String, [Int]> = [:] }}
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

/// What the wrapping type has from the traits, and its order.
#[test]
fn a_type_around_an_ordered_dictionary_has_its_order_and_a_default() {
    let source = format!(
        r#"import collections
import testing
{WRAPPING}{LIBRARY}
class Bird {{ let id: Int }}
func main() {{
    var seen: Table<String, Int> = MyPersonalOrderedDefaultingDict(fallback: .some(10))
    for name in ["wren", "owl", "wren"] {{ seen[name] = (seen[name] ?? 0) + 1 }}
    print(f"{{seen.count}} {{seen["wren"]!r}} {{seen["kite"]!r}} {{seen.containsKey("kite")}}")
    seen = seen.merging(["ibis": 3, "owl": 5]) {{ old, new in old * new }}.inserting(1, forKey: "auk")
    for (name, n) in seen.removing("wren") {{ print(f"{{name}} {{n}}") }}
    var birds: [Bird] = []
    for i in 0..<40 {{ birds = birds.appending(Bird(id: i)) }}
    testing.expectInPlace {{
        var flocks: Table<Int, [Bird]> = [1: []]
        for bird in birds {{ flocks[1] = (flocks[1] ?? []) + [bird] }}
        for bird in birds {{ flocks = flocks.merging([(1, [bird])]) {{ old, new in old + new }} }}
        print(f"{{(flocks[1] ?? []).count}} {{flocks.count}}")
    }}
}}
"#
    );
    let printed = "2 some(12) some(10) false\nowl 55\nibis 30\nauk 1\n80 1\n";
    check_both("wrapping", &source, printed);
}

// A literal acts like the call of its trait: `[a, b]` like `T.from(items:)`, `[a: b]` like
// `T.from(entries:)` and `#{a, b}` like `T.from(members:)`. The native collections are made
// without that call, which nothing may show
// (`guide/src/traits-and-generics.md#brackets-and-literals`).

const LITERAL_TYPES: &str = include_str!("fixtures/literal_calls/types.finch");

/// Order of the parts, a key that stands there twice, `?` between the parts,
/// values of a trait type, and what is released after a failure.
const LISTS_AND_TABLES: &str = include_str!("fixtures/literal_calls/lists_and_tables.finch");
const LISTS_AND_TABLES_PRINT: &str = include_str!("fixtures/literal_calls/lists_and_tables.txt");
const SETS: &str = include_str!("fixtures/literal_calls/sets.finch");
const SETS_PRINT: &str = include_str!("fixtures/literal_calls/sets.txt");

/// Every `«T| 1, 2»` of the fixture as `write` spells it.
fn write_literals(source: &str, write: impl Fn(&str, &str) -> String) -> String {
    let mut parts = source.split('«');
    let mut text = parts.next().unwrap_or_default().to_string();
    for part in parts {
        let (inside, rest) = part.split_once('»').unwrap_or((part, ""));
        let (ty, items) = inside.split_once("| ").unwrap_or((inside, ""));
        text.push_str(&write(ty, items));
        text.push_str(rest);
    }
    text
}

fn literals(source: &str, [open, close]: [&str; 2]) -> String {
    write_literals(source, |_, items| {
        let items = items.replace("<<", "").replace(" ->", ":");
        format!("{open}{}{close}", items.replace(">>", ""))
    })
}

fn calls(source: &str, label: &str) -> String {
    write_literals(source, |ty, items| {
        let label = if ty.starts_with("Table") {
            "entries"
        } else {
            label
        };
        let items = items.replace("<<", "(").replace(" ->", ",");
        format!("{ty}.from({label}: [{}])", items.replace(">>", ")"))
    })
}

fn literal_program(aliases: &str, body: &str) -> String {
    let rest = body.split_once('\n').map_or("", |(_, rest)| rest);
    format!("import collections\nimport iter\n{LITERAL_TYPES}{aliases}{rest}")
}

#[test]
fn a_list_or_a_table_acts_like_its_call() {
    for (name, table, list) in [
        ("native", "[K: V]", "[T]"),
        ("own", "OwnTable<K, V>", "OwnList<T>"),
        ("standard", "OrderedDict<K, V>", "Deque<T>"),
    ] {
        let aliases =
            format!("typealias Table<K: Hashable, V> = {table}\ntypealias List<T> = {list}\n");
        let literal = literal_program(&aliases, &literals(LISTS_AND_TABLES, ["[", "]"]));
        check_all(name, &literal, LISTS_AND_TABLES_PRINT);
        let call = literal_program(&aliases, &calls(LISTS_AND_TABLES, "items"));
        check_both(name, &call, LISTS_AND_TABLES_PRINT);
    }
}

#[test]
fn a_set_acts_like_its_call() {
    for (name, set, is_list) in [
        ("native", "Set<T>", true),
        ("own", "OwnSet<T>", false),
        ("standard", "OrderedSet<T>", true),
    ] {
        let aliases = format!("typealias Few<T: Hashable> = {set}\n");
        let check = |body: String| check_both(name, &literal_program(&aliases, &body), SETS_PRINT);
        let literal = literal_program(&aliases, &literals(SETS, ["#{", "}"]));
        // The interpreter has no `containsKey`, which an `OrderedSet` needs.
        let run = if name == "standard" {
            check_both
        } else {
            check_all
        };
        run(name, &literal, SETS_PRINT);
        check(calls(SETS, "members"));
        if is_list {
            check(literals(SETS, ["[", "]"]));
            check(calls(SETS, "items"));
        }
    }
}

/// `#` before a field of an f-string stays text, and a field can hold a set.
#[test]
fn a_set_literal_stands_beside_the_other_forms_with_a_number_sign() {
    let source = "func main() {
    let n = 3
    print(f\"#{n} ##{n} {#{n, n}.count} {#{f\"#{n}\"}!r}\")
    print(#\"#{n}\"#)
    let birds = #{
        \"owl\",
        \"wren\",
        \"owl\",
    }
    print(birds == #{\"wren\", \"owl\"} && birds == Set.from([\"owl\", \"wren\"]))
    let none: Set<String> = #{}
    print(none.isEmpty && none == Set<String>())
}
";
    check_all("signs", source, "#3 ##3 1 [\"#3\"]\n#{n}\ntrue\ntrue\n");
}
