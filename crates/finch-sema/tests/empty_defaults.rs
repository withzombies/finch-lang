//! `[]` and `[:]` as a default or a constant for a type of a library.

#![allow(clippy::expect_used)]

use finch_diagnostics::render_plain;
use finch_sema::check_source;

const TYPES: &str = "import collections
struct Bag<T> { let items: [T] = [] }
impl<T> ListLiteral for Bag<T> { static func from(items: [T]) -> Bag<T> { Bag(items: items) } }
struct Table { let map: [String: Int] = [:] }
impl KeyedLiteral for Table {
    static func from(entries: [(String, Int)]) -> Table { Table() }
}
struct Named { let name: String; let map: [String: Int] = [:] }
impl KeyedLiteral for Named {
    static func from(entries: [(String, Int)]) -> Named { Named(name: \"\") }
}
class Shared { let items: [Int] = [] }
impl ListLiteral for Shared { static func from(items: [Int]) -> Shared { Shared(items: items) } }
";

fn errors(source: &str) -> Vec<String> {
    let checked = check_source("defaults.finch", format!("{TYPES}{source}"));
    let found = checked.diagnostics.diagnostics().iter();
    found
        .map(|error| render_plain(&checked.source_map, error))
        .collect()
}

fn accepted(source: &str) {
    assert_eq!(errors(source), [] as [&str; 0], "{source}");
}

/// One error with these parts. Its caret starts at the last `at`.
fn refused(source: &str, at: &str, parts: &[&str]) {
    let found = errors(source);
    assert_eq!(found.len(), 1, "{source}\n{found:#?}");
    let before = &source[..source.rfind(at).expect("the place is in the source")];
    let line = TYPES.lines().count() + before.matches('\n').count() + 1;
    let column = before.len() - before.rfind('\n').map_or(0, |end| end + 1) + 1;
    let place = format!("defaults.finch:{line}:{column}");
    for part in parts.iter().copied().chain([place.as_str()]) {
        assert!(
            found[0].contains(part),
            "`{part}` is missing:\n{}",
            found[0]
        );
    }
}

#[test]
fn an_empty_literal_is_a_constant_in_every_place() {
    accepted(
        "struct Room { let bag: Bag<Int> = []; let table: Table = [:]; let line: Deque<Int> = [] }
struct Shelf<K: Hashable, V> { let rows: OrderedDict<K, V> = [:]; let set: OrderedSet<K> = [] }
enum Job { case add(Bag<Int> = [], table: Table = [:]) }
let NOTHING: Bag<Int> = []
let ROOMS: [Room] = [Room(), Room(bag: [], table: [:])]
impl Room { static let none: Bag<Int>? = .some([]) }
func open(_ bag: Bag<Int> = [], table: Table = [:]) -> Int { bag.items.count + table.map.count }
class Hall { var bag: Bag<Int> = []; var table: Table = [:] }
actor Desk { var bag: Bag<Int> = [] }
func test() -> Int { open() + Room.none.map { bag in bag.items.count }.unwrapOr(0) }
",
    );
}

/// The type of the default needs `K: Hashable`, which the declaration gives.
#[test]
fn a_default_can_rely_on_the_bounds_of_its_declaration() {
    accepted(
        "func count<T: Hashable>(_ set: OrderedSet<T> = []) -> Int { set.count }
func named<T: Hashable>(_ set: OrderedSet<T> = OrderedSet<T>()) -> Int { set.count }
struct Shelf<K: Hashable> { let key: K }
impl<K: Hashable> Shelf<K> { func count(_ set: OrderedSet<K> = []) -> Int { set.count } }
enum Job<K: Hashable> { case add(OrderedSet<K> = []) }
",
    );
}

#[test]
fn a_literal_with_items_is_not_a_constant() {
    let only = "only the empty literal of `Bag<Int>` is a constant";
    for source in [
        "struct Room { let bag: Bag<Int> = [1] }\n",
        "enum Job { case add(Bag<Int> = [1]) }\n",
        "func open(_ bag: Bag<Int> = [1]) {}\n",
    ] {
        refused(source, "[1]", &["E0301", only, "function `from`"]);
    }
    refused("let ONE: Bag<Int> = [1]\n", "[1]", &["E0405", only]);
    // The default of a class field runs for each object.
    accepted("class Room { var bag: Bag<Int> = [1] }\n");
}

#[test]
fn an_empty_literal_is_no_constant_if_the_type_needs_code() {
    let runs = "a literal of `Named` runs the function `from`";
    refused(
        "struct Room { let named: Named = [:] }\n",
        "[:]",
        &["E0301", runs, "from a `static func`"],
    );
    refused("let NONE: Named = [:]\n", "[:]", &["E0405", runs]);
    refused(
        "struct Room { let shared: Shared = [] }\n",
        "[]",
        &["E0301", "a literal of `Shared` runs the function `from`"],
    );
    accepted("class Room { var named: Named = [:]; let shared: Shared = [] }\n");
}

#[test]
fn an_empty_literal_that_needs_itself_never_ends() {
    refused(
        "struct Loop { let next: Ring = [] }
struct Ring { let of: [Loop] = [Loop()] }
impl ListLiteral for Ring { static func from(items: [Loop]) -> Ring { Ring(of: items) } }
",
        "[] }",
        &["E0302", "needs a `Ring`"],
    );
}
