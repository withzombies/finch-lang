//! Subscripts and literals through the traits of `collections`.

#![allow(clippy::expect_used)]

use finch_diagnostics::render_plain;
use finch_sema::check_source;

const TYPES: &str = "import collections
struct Plain { let n: Int }
struct Fixed { let map: [String: Int] = [:] }
impl Lookup for Fixed { func get(_ key: String) -> Int? { self.map[key] } }
struct Table { let map: [String: Int] = [:] }
impl Keyed for Table {
    func get(_ key: String) -> Int? { self.map[key] }
    func updating(_ key: String, _ change: (Int?) -> Int) -> Table {
        self.copy(map: self.map.updating(key, change))
    }
    func removing(_ key: String) -> Table { self.copy(map: self.map.removing(key)) }
}
impl KeyedLiteral for Table {
    static func from(entries: [(String, Int)]) -> Table { Table() }
}
struct Bag<T> { let items: [T] = [] }
impl<T> ListLiteral for Bag<T> { static func from(items: [T]) -> Bag<T> { Bag(items: items) } }
";

fn errors(source: &str) -> Vec<String> {
    let checked = check_source("traits.finch", format!("{TYPES}{source}"));
    let found = checked.diagnostics.diagnostics().iter();
    found
        .map(|error| render_plain(&checked.source_map, error))
        .collect()
}

fn accepted(source: &str) {
    assert_eq!(errors(source), [] as [&str; 0], "{source}");
}

/// The statement gives one error with all of these parts. The caret line
/// starts below `at`.
fn refused(statement: &str, at: &str, parts: &[&str]) {
    let found = errors(&format!(
        "func test(_ x: Plain, _ list: [Int]) {{\n{statement}\n}}\n"
    ));
    assert_eq!(found.len(), 1, "{statement}\n{found:#?}");
    refused_with(&found[0], parts);
    let line = TYPES.lines().count() + 2;
    let column = statement.find(at).expect("the place is in the statement") + 1;
    let place = format!("traits.finch:{line}:{column}");
    assert!(
        found[0].contains(&place),
        "`{place}` is missing:\n{}",
        found[0]
    );
}

fn refused_with(error: &str, parts: &[&str]) {
    for part in parts {
        assert!(error.contains(part), "`{part}` is missing:\n{error}");
    }
}

#[test]
fn a_subscript_needs_a_trait() {
    refused(
        "_ = x[0]",
        "x[0]",
        &["E0342", "type `Plain`", "`Lookup`", "`Indexed`"],
    );
    refused(
        "var y = x; y[0] = 1",
        "y[0]",
        &["E0342", "type `Plain`", "`Keyed`", "`Indexed`"],
    );
    let found = errors("func first<T>(_ item: T) -> Int { item[0] }\n");
    refused_with(&found[0], &["E0342", "the bounds of `T`"]);
}

#[test]
fn a_type_that_is_only_read_by_key_refuses_an_assignment() {
    accepted("func test(_ x: Fixed) -> Int { x[\"a\"] ?? 0 }\n");
    refused(
        "var y = Fixed(); y[\"a\"] = 1",
        "y[\"a\"]",
        &["E0342", "`Fixed` cannot be replaced", "`Keyed` adds"],
    );
}

#[test]
fn keys_and_values_have_the_types_of_the_implementation() {
    accepted("func test() { var y: Table = [\"a\": 1]; y[\"a\"] = (y[\"a\"] ?? 0) + 1 }\n");
    refused("_ = Table()[1]", "1]", &["E0371", "expected `String`"]);
    refused(
        "var y = Table(); y[\"a\"] = \"b\"",
        "\"b\"",
        &["E0371", "expected `Int`, found `String`"],
    );
    refused("var y = Table(); y[\"a\"] += 1", "y[\"a\"]", &["E0331"]);
    refused("let y = Table(); y[\"a\"] = 1", "y[\"a\"]", &["E0340"]);
}

#[test]
fn a_literal_takes_a_library_type_only_where_one_is_written() {
    accepted(
        "struct Shelf { let bag: Bag<Int>; let table: Table = Table() }
func bag() -> Bag<String> { [\"a\"] }
func empty() -> Table { [:] }
func count<T>(_ bag: Bag<T>) -> Int { bag.items.count }
func test() -> Int {
    let native = [1, 2]
    let list: [Int] = native
    let shelf = Shelf(bag: [1, 2], table: [\"a\": 1])
    let numbers: Set<Int> = [1, 2]
    let nested: Bag<Bag<Int>> = [[1], []]
    let maybe: Bag<Int>? = .some([1])
    _ = (nested, maybe)
    return count([1, 2]) + count([\"a\"]) + shelf.bag.items.count + list.count + numbers.count
}
",
    );
    refused(
        "let y: Bag<Int> = [1, \"b\"]; _ = y",
        "\"b\"",
        &["E0371", "expected `Int`, found `String`"],
    );
    refused(
        "let y: Table = [\"a\": 1, \"b\": \"c\"]; _ = y",
        "\"c\"",
        &["E0371", "dictionary value"],
    );
    refused(
        "let y: Table = [1: 1]; _ = y",
        "1:",
        &["E0371", "dictionary key"],
    );
    refused(
        "let y: Plain = [1]; _ = y",
        "[1]",
        &["E0371", "expected `Plain`"],
    );
    refused(
        "let y: Bag<Int> = list; _ = y",
        "list;",
        &["E0371", "expected `Bag<Int>`, found `[Int]`"],
    );
}

/// A default is a constant, and the library makes the value with a function.
#[test]
fn a_default_cannot_run_the_function_of_a_literal() {
    accepted("class Room { var table: Table = [\"a\": 1] }\n");
    let found = errors("struct Room { let bag: Bag<Int> = [1] }\n");
    assert_eq!(found.len(), 1, "{found:#?}");
    refused_with(
        &found[0],
        &["E0301", "a literal of `Bag<Int>` runs the function `from`"],
    );
}

#[test]
fn a_class_cannot_be_replaced_by_an_assignment() {
    let found = errors(
        "class Store { let map: [String: Int] = [:] }
impl Keyed for Store {
    func get(_ key: String) -> Int? { self.map[key] }
    func updating(_ key: String, _ change: (Int?) -> Int) -> Store { self }
    func removing(_ key: String) -> Store { self }
}
",
    );
    assert_eq!(found.len(), 1, "{found:#?}");
    refused_with(&found[0], &["E0280", "`Keyed`", "the class `Store`"]);
    accepted(
        "class Store { let map: [String: Int] = [:] }
impl Lookup for Store { func get(_ key: String) -> Int? { self.map[key] } }
func test(_ store: Store) -> Int { store[\"a\"] ?? 0 }
",
    );
}

#[test]
fn brackets_have_one_meaning() {
    let found = errors(
        "class Steps { let end: Int }
impl Cursor for Steps { func next() -> Int? { nil } }
struct Both { let items: [Int] = [] }
impl Lookup for Both { func get(_ key: Int) -> Int? { self.items.get(key) } }
impl Sequence for Both { func iter() -> Steps { Steps(end: 0) } }
impl Container for Both { var count: Int { self.items.count } }
impl Indexed for Both {
    func item(at index: Int) -> Int { self.items[index] }
    func updating(at index: Int, _ change: (Int) -> Int) -> Both { self }
}
",
    );
    assert_eq!(found.len(), 1, "{found:#?}");
    refused_with(
        &found[0],
        &["E0282", "both `Lookup` and `Indexed`", "taken here"],
    );
}

/// The condition on the items of `S` says what a literal for it holds.
#[test]
fn a_literal_for_a_sequence_has_the_items_that_the_call_asks_for() {
    let count =
        "func count<S: Iterable, T>(_ items: S, of kind: T) -> Int where S.Item == T { 0 }\n";
    accepted(&format!(
        "{count}func test(_ table: OrderedDict<Int, [Int]>, _ line: Deque<Int?>, _ list: [Int]) -> Int {{
    let all = table.merging([:]).merging([1: []]).merging([(2, [])]) {{ old, _ in old }}
    let more = line.appending(contentsOf: [nil, .some(1)]).appending(contentsOf: [])
    return all.count + more.count + count([1], of: 2) + count(list, of: 2)
}}
"
    ));
    let own =
        "func own(_ line: Deque<String>) -> Int { line.appending(contentsOf: [\"a\", 3]).count }\n";
    let found = errors(own);
    assert_eq!(found.len(), 1, "{found:#?}");
    let column = own.find('3').expect("the wrong item") + 1;
    let place = format!("traits.finch:{}:{column}", TYPES.lines().count() + 1);
    refused_with(
        &found[0],
        &["E0371", "expected `String`, found `Int`", &place],
    );
}

/// The condition on the items of `S` also says what `T` is.
#[test]
fn a_condition_on_the_items_says_the_type_of_the_result() {
    let make = "func all<S: Iterable, T>(_ items: S) -> [T] where S.Item == T { [] }\n";
    accepted(&format!(
        "{make}func test(_ line: Deque<Int>, _ list: [String]) -> Int {{
    let numbers = all(line)
    let names = OrderedSet.from(list)
    return (numbers.first ?? 0) + (names.first ?? \"\").count + OrderedSet.from([1, 2]).count
}}
"
    ));
    let source = format!("{make}func test() -> Int {{ all([1]).first ?? \"\" }}\n");
    let found = errors(&source);
    assert_eq!(found.len(), 1, "{found:#?}");
    let column = source
        .lines()
        .nth(1)
        .and_then(|l| l.find("\"\""))
        .expect("the text")
        + 1;
    let place = format!("traits.finch:{}:{column}", TYPES.lines().count() + 2);
    refused_with(
        &found[0],
        &["E0371", "expected `Int`, found `String`", &place],
    );
}

/// A trait with the same name in a program gives no brackets.
#[test]
fn only_the_traits_of_the_module_count() {
    let checked = check_source(
        "own.finch",
        "trait Lookup { func get(_ key: Int) -> Int? }
struct Mine { let n: Int }
impl Lookup for Mine { func get(_ key: Int) -> Int? { nil } }
func test(_ mine: Mine) -> Int { mine[0] ?? 1 }
",
    );
    let found = checked.diagnostics.diagnostics();
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].code.as_ref().map(|code| code.0), Some("E0342"));
}

/// `Self.Item` of an array is known to be its item type in every signature.
#[test]
fn a_trait_of_a_program_reaches_the_items_of_an_array() {
    accepted(
        "trait Growing: Sequence {
    func adding(last item: Self.Item) -> Self
    func changing(_ change: (Self.Item) -> Self.Item) -> [Self.Item]
}
impl<T> Growing for [T] {
    func adding(last item: T) -> [T] { self.appending(item) }
    func changing(_ change: (T) -> T) -> [T] { self.map { item in change(item) } }
}
func twice<G: Growing>(_ items: G, _ item: G.Item) -> G { items.adding(last: item).adding(last: item) }
func test() -> Int { twice([1], 2).count }
",
    );
}

/// One mistake gives one error. The type is written, and only its module is
/// missing.
#[test]
fn an_unknown_type_does_not_ask_for_an_annotation() {
    let checked = check_source(
        "missing.finch",
        "func test() {
    var rounds: collections.OrderedDict<String, [Int]> = [:]
    rounds[\"a\"] = (rounds[\"a\"] ?? []).appending(1)
    rounds = [:]
}
",
    );
    let found = checked.diagnostics.diagnostics();
    assert_eq!(found.len(), 1, "{found:#?}");
    let error = render_plain(&checked.source_map, &found[0]);
    refused_with(
        &error,
        &["E0214", "missing.finch:2:17", "add `import collections`"],
    );
    refused(
        "let y = []; _ = y",
        "[]",
        &["E0353", "add a type annotation"],
    );
}

/// The help comes from what the type has and lacks.
#[test]
fn an_empty_literal_says_what_the_type_needs() {
    accepted(
        "func test() -> [Int]? { let y: DefaultDict<String, [Int]> = DefaultDict(fallback: []); return y[\"a\"] }\n",
    );
    for (literal, name) in [("[:]", "KeyedLiteral"), ("[]", "ListLiteral")] {
        refused(
            &format!("let y: DefaultDict<String, [Int]> = {literal}; _ = y"),
            literal,
            &[
                "E0371",
                &format!("expected `DefaultDict<String, [Int]>`, found `{literal}`"),
                &format!("is not `{name}`"),
                "Write `DefaultDict(fallback: ...)`",
            ],
        );
    }
    refused(
        "let y: Plain = [:]; _ = y",
        "[:]",
        &["E0371", "Write `Plain(n: ...)`"],
    );
    refused(
        "let y: DefaultDict<String, Int> = [\"a\": 1]; _ = y",
        "[\"a\"",
        &["E0371", "Write `DefaultDict(fallback: ...)`"],
    );
    refused("let y: [Int] = [:]; _ = y", "[:]", &["E0371", "is `[]`"]);
    refused(
        "let y: [Int]? = []; _ = y",
        "[]",
        &["E0371", "`.some(value)`"],
    );
}

/// The statement with the edits of its only error.
fn repaired(source: &str) -> String {
    let whole = format!("{TYPES}{source}");
    let checked = check_source("traits.finch", whole.clone());
    let found = checked.diagnostics.diagnostics();
    assert_eq!(found.len(), 1, "{source}\n{found:#?}");
    let mut edits = found[0].safe_edits().unwrap_or_default().to_vec();
    edits.sort_by_key(|edit| edit.span.start);
    let mut text = whole;
    for edit in edits.iter().rev() {
        text.replace_range(edit.span.range(), &edit.text);
    }
    text[TYPES.len()..].to_string()
}

#[test]
fn an_array_names_the_function_that_makes_the_type() {
    refused(
        "let y: Deque<Int> = list; _ = y",
        "list",
        &[
            "E0371",
            "expected `Deque<Int>`, found `[Int]`",
            "write `Deque<Int>.from(items: ...)`",
        ],
    );
    refused(
        "let map = [\"a\": 1]; let y: Table = map; _ = y",
        "map; _",
        &["E0371", "write `Table.from(entries: value.toArray())`"],
    );
    // The items have another type.
    let other = errors("func test(_ list: [Int]) -> Bag<String> { list }\n");
    assert!(other.len() == 1 && !other[0].contains("help"), "{other:#?}");

    for (before, after) in [
        ("return list", "return Bag<Int>.from(items: list)"),
        ("list + list", "Bag<Int>.from(items: list + list)"),
        (
            "[\"a\"].map { a in a.count }",
            "Bag<Int>.from(items: [\"a\"].map { a in a.count })",
        ),
    ] {
        let program = |body: &str| format!("func test(_ list: [Int]) -> Bag<Int> {{ {body} }}\n");
        assert_eq!(repaired(&program(before)), program(after));
        accepted(&program(after));
    }
    let program = |value: &str| {
        format!("func test(_ map: [String: Int]) {{ let y: Table = {value}; _ = y }}\n")
    };
    let after = program("Table.from(entries: map.toArray())");
    assert_eq!(repaired(&program("map")), after);
    accepted(&after);
}

/// The default says how to make the empty value without a function.
#[test]
fn an_empty_default_names_the_constant() {
    let found = errors("struct Room { let bag: Bag<Int> = [] }\n");
    assert_eq!(found.len(), 1, "{found:#?}");
    let place = format!("traits.finch:{}:35", TYPES.lines().count() + 1);
    refused_with(&found[0], &["E0301", "write `Bag<Int>()`", &place]);
    accepted("struct Room { let bag: Bag<Int> = Bag<Int>() }\n");
    // It cannot be made without a value.
    let found = errors(
        "struct Named { let name: String; let map: [String: Int] = [:] }
impl KeyedLiteral for Named {
    static func from(entries: [(String, Int)]) -> Named { Named(name: \"\") }
}
struct Room { let named: Named = [:] }
",
    );
    assert_eq!(found.len(), 1, "{found:#?}");
    refused_with(&found[0], &["E0301", "from a `static func`"]);
}

/// `appending(contentsOf:)`, `merging` and `union` take every `Container`.
#[test]
fn a_native_method_takes_the_containers_of_a_library() {
    accepted(
        "func add<C: Container>(_ list: [Int], _ more: C) -> [Int] where C.Item == Int {
    list.appending(contentsOf: more)
}
func test(_ line: Deque<Int>, _ table: OrderedDict<String, Int>, _ set: Set<Int>) -> Bool {
    let more = [\"a\": 1].merging(table).merging([(\"b\", 2)]) { old, new in old + new }
    let from: Set<Int> = Set.from(line)
    let holds = set.union(line).isSubset(of: from) && [1].hasPrefix(line)
    return holds && more.count == add([1], line).count
}
",
    );
    refused(
        "_ = [\"a\"].appending(contentsOf: Deque<Int>())",
        "contentsOf",
        &["E0371", "expected `[String]`, found `Deque<Int>`"],
    );
    refused(
        "_ = [\"a\": 1].merging(list)",
        "list)",
        &["E0371", "expected `[String: Int]`, found `[Int]`"],
    );
    // A function of a program takes what it says.
    let found = errors("func own(_ list: [Int]) {}\nfunc test(_ line: Deque<Int>) { own(line) }\n");
    assert_eq!(found.len(), 1, "{found:#?}");
    refused_with(
        &found[0],
        &["E0371", "expected `[Int]`, found `Deque<Int>`"],
    );
}

/// The change of an entry in a field is checked in two versions. An error in
/// one of them is an error in both, and is reported once.
#[test]
fn an_entry_of_a_field_gives_each_ownership_error_once() {
    let program = |count: &str| {
        format!(
            "class Item {{ var n: Int }}
actor Helper {{ var last: Int = 0 }}
impl Helper {{ func take(_ item: Item) {{ self.last = item.n }} }}
func consume(_ helper: Helper, _ item: Item) -> Int {{ let n = item.n; helper.take(move item); return n }}
func more(_ old: Int, _ n: Int) -> Int {{ old + n }}
func number(_ item: Item) -> Int {{ item.n += 1; return item.n }}
class Shop {{ var table: Table = Table() }}
func test(_ shop: Shop, _ helper: Helper) {{
    let item = Item(n: 1)
    {count}
}}
"
        )
    };
    accepted(&program(
        "shop.table[\"a\"] = more(shop.table[\"a\"] ?? 0, consume(helper, move item))",
    ));
    let twice = "_ = consume(helper, move item)
    shop.table[\"a\"] = more(shop.table[\"a\"] ?? 0, number(item))";
    let found = errors(&program(twice));
    assert_eq!(found.len(), 1, "{found:#?}");
    assert!(found[0].contains("error[E0410]"), "{found:#?}");
}
