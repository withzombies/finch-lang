//! `#{1, 2}`, and the constructors `Array<T>()`, `Dictionary<K, V>()` and `Set<T>()`.

use finch_diagnostics::render_plain;
use finch_sema::check_source;

const TYPES: &str = "import collections
struct Tags { let names: [String] = [] }
impl SetLiteral for Tags { static func from(members: [String]) -> Tags { Tags(names: members) } }
";

fn errors(source: &str) -> Vec<String> {
    let checked = check_source("sets.finch", format!("{TYPES}{source}"));
    let found = checked.diagnostics.diagnostics().iter();
    found
        .map(|error| render_plain(&checked.source_map, error))
        .collect()
}

fn accepted(source: &str) {
    assert_eq!(errors(source), [] as [&str; 0], "{source}");
}

/// The statement gives one error with these parts, and its caret starts at `at`.
fn refused(statement: &str, at: &str, parts: &[&str]) {
    let source = format!("func test(_ list: [Int], _ set: Set<Int>) {{\n{statement}\n}}\n");
    let found = errors(&source);
    assert_eq!(found.len(), 1, "{statement}\n{found:#?}");
    let column = statement.find(at).map_or(0, |start| start + 1);
    let place = format!("sets.finch:{}:{column}", TYPES.lines().count() + 2);
    for part in parts.iter().copied().chain([place.as_str()]) {
        assert!(
            found[0].contains(part),
            "`{part}` is missing:\n{}",
            found[0]
        );
    }
}

/// The body with the edits of its only error, which `finch lint --fix` makes.
fn repaired(body: &str) -> String {
    let source = format!("{TYPES}func test(_ list: [Int], _ set: Set<Int>) {{ {body} }}\n");
    let checked = check_source("sets.finch", source.clone());
    let found = checked.diagnostics.diagnostics();
    assert_eq!(found.len(), 1, "{body}\n{found:#?}");
    let mut edits = found[0].safe_edits().unwrap_or_default().to_vec();
    edits.sort_by_key(|edit| edit.span.start);
    let mut text = source;
    for edit in edits.iter().rev() {
        text.replace_range(edit.span.range(), &edit.text);
    }
    assert!(
        check_source("sets.finch", text.clone())
            .diagnostics
            .diagnostics()
            .is_empty(),
        "{text}"
    );
    let after = text.rsplit_once("{ let").map_or("", |(_, after)| after);
    format!("let{}", after.trim_end().trim_end_matches(" }"))
}

#[test]
fn a_set_literal_makes_a_set_or_the_type_that_is_written() {
    accepted(
        "func count<T: Hashable>(_ set: Set<T>) -> Int { set.count }
func empty() -> Set<String> { #{} }
func test() -> Int {
    let free = #{1, 2}
    let same: Set<Int> = free
    let nested: Set<Set<Int>> = #{#{1}, #{}, [2]}
    let maybe: Set<Int>? = .some(#{1})
    let order: OrderedSet<Int> = #{1, 2,}
    let own: Tags = #{\"a\"}
    let none: Tags = #{}
    _ = (nested, maybe, none)
    return count(#{\"a\"}) + same.count + order.count + own.names.count + empty().count
}
",
    );
    refused(
        "let y: Set<Int> = #{1, \"b\"}; _ = y",
        "\"b\"",
        &["E0371", "expected `Int`, found `String`"],
    );
    refused("let y = #{1, \"b\"}; _ = y", "\"b\"", &["E0371"]);
    refused(
        "let y: Tags = #{1}; _ = y",
        "1}",
        &["E0371", "expected `String`, found `Int`"],
    );
    refused("let y = #{}; _ = y", "#{}", &["E0353", "Set<Int>"]);
    // An optional is made with `.some`, as for an array.
    refused(
        "let y: Set<Int>? = #{1}; _ = y",
        "#{1}",
        &["E0371", ".some("],
    );
}

/// Both spellings make a `Set` and an `OrderedSet`.
#[test]
fn square_brackets_make_a_set_where_one_is_expected() {
    accepted(
        "struct Room { let set: Set<Int> = []; let order: OrderedSet<Int> = [] }
func count(_ set: Set<Int>) -> Int { set.count }
func test() -> Int {
    let some: Set<Int> = [1, 2]
    let none: Set<Int> = []
    let order: OrderedSet<Int> = [1, 2]
    return count([1]) + count([]) + some.count + none.count + order.count + Room().set.count
}
",
    );
}

/// No import loads the module with the traits of the literals here.
#[test]
fn a_set_needs_no_import() {
    let source = "struct Bird { let tags: Set<String> = [] }
func count<T: Hashable>(_ set: Set<T>) -> Int { set.count }
func test(_ bird: Bird) -> Int {
    let some: Set<Int> = [1, 2]
    let other: Set<Int> = #{1, 2}
    let wide: Set<Float64> = [1.5]
    return bird.copy(tags: [\"small\"]).tags.count + bird.copy(tags: #{\"small\"}).tags.count +
        some.count + other.count + wide.count + count([1]) + count(#{1})
}
";
    let checked = check_source("sets.finch", source.to_string());
    let found = checked.diagnostics.diagnostics();
    assert!(found.is_empty(), "{found:#?}");
}

#[test]
fn the_wrong_brackets_get_the_right_ones() {
    refused(
        "let y: [Int] = #{1, 2}; _ = y",
        "#{",
        &["E0371", "write `[1, 2]`"],
    );
    refused("let y: [Int] = #{}; _ = y", "#{}", &["E0371", "is `[]`"]);
    refused(
        "let y: Tags = [\"a\"]; _ = y",
        "[",
        &["E0371", "write `#{\"a\"}`"],
    );
    for (before, after) in [
        (
            "let y: [Int] = #{1, 2}; _ = y",
            "let y: [Int] = [1, 2]; _ = y",
        ),
        (
            "let y: Tags = [\"a\"]; _ = y",
            "let y: Tags = #{\"a\"}; _ = y",
        ),
        (
            "let y: Deque<Int> = #{1}; _ = y",
            "let y: Deque<Int> = [1]; _ = y",
        ),
    ] {
        assert_eq!(repaired(before), after);
    }
}

/// `hash` runs for each item, so only the set without items is a constant.
#[test]
fn an_empty_set_is_a_constant() {
    accepted(
        "struct Room { let a: Set<Int> = #{}; let b: Set<Int> = []; let c: Set<Int> = Set() }
struct Shelf<K: Hashable> { let keys: Set<K> = Set<K>(); let tags: Tags = #{} }
enum Job { case add(Set<Int> = #{}) }
let NOTHING: Set<Int> = #{}
let ROOMS: [Room] = [Room(), Room(a: #{})]
func open(_ set: Set<Int> = #{}, tags: Tags = #{}) -> Int { set.count + tags.names.count }
class Hall { var set: Set<Int> = #{1} }
",
    );
    for (source, code) in [
        ("struct Room { let a: Set<Int> = #{1} }", "E0301"),
        ("struct Room { let a: Set<Int> = [1] }", "E0301"),
        ("let ONE: Set<Int> = #{1}", "E0405"),
    ] {
        let found = errors(source);
        assert_eq!(found.len(), 1, "{source}\n{found:#?}");
        let column = source.find("= ").map_or(0, |at| at + 3);
        for part in [
            code.to_string(),
            "only the empty literal of `Set<Int>` is a constant".to_string(),
            format!("sets.finch:{}:{column}", TYPES.lines().count() + 1),
        ] {
            assert!(
                found[0].contains(&part),
                "`{part}` is missing:\n{}",
                found[0]
            );
        }
    }
}

/// The native containers follow the rule for the constructor of a declared type.
#[test]
fn a_container_is_made_like_a_declared_type() {
    accepted(
        "typealias Row = [Int]
typealias Table<V> = [String: V]
func rows() -> [Int] { Array() }
func test() -> Int {
    let a = Array<Int>()
    let b = Dictionary<String, Int>()
    let c = Map<String, Int>()
    let d = Set<Int>()
    let e: [Int] = Array()
    let f: [String: Int] = Dictionary()
    let g: Map<String, Int> = Map()
    let h: Set<Int> = Set()
    let i: Deque<Int> = Deque()
    let first = a.count + b.count + c.count + d.count + e.count + f.count
    return first + g.count + h.count + i.count + Row().count + Table<Int>().count + rows().count
}
",
    );
    for name in ["Array", "Dictionary", "Map", "Set", "Deque"] {
        let call = format!("{name}()");
        refused(
            &format!("let y = {call}; _ = y"),
            &call,
            &["E0367", "cannot infer"],
        );
    }
    for call in [
        "Array<Int, Int>()",
        "Dictionary<Int>()",
        "Map<Int>()",
        "Set<Int, Int>()",
        "Deque<Int, Int>()",
        "Array<Int, Int>.from(items: [1])",
    ] {
        refused(&format!("let y = {call}; _ = y"), call, &["E0367"]);
    }
    for call in [
        "Array<Int>([1])",
        "Set([1])",
        "Dictionary<Int, Int>([1: 1])",
    ] {
        refused(
            &format!("let y = {call}; _ = y"),
            &call[call.find('(').unwrap_or(0) + 1..],
            &["E0236"],
        );
    }
}

/// A trait's static method finds no type arguments, for a native and a declared type.
#[test]
fn a_static_call_of_a_trait_needs_the_type_arguments() {
    accepted(
        "func test() -> Int {
    let a: [Int] = Array.from(items: [1])
    let b = Array<Int>.from(items: [1])
    let c = Dictionary<Int, Int>.from(entries: [(1, 1)])
    let d = Set<Int>.from(members: [1])
    return a.count + b.count + c.count + d.count + Set.from([1]).count
}
",
    );
    for (name, call) in [
        ("Array", "from(items: [1])"),
        ("Dictionary", "from(entries: [(1, 1)])"),
        ("Deque", "from(items: [1])"),
    ] {
        refused(
            &format!("let y = {name}.{call}; _ = y"),
            "from",
            &["E0358", &format!("`{name}<...>.from`")],
        );
    }
}
