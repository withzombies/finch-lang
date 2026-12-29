//! Each kind with the places that it changes and those that it leaves alone.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use finch_mutate::{Arguments, KEPT_CALLS, Kind, UNCHANGED_CALLS};
use support::{all, changes, of};

#[test]
fn a_type_of_a_library_has_the_forms_of_its_operators() {
    let source = "struct Money: Equatable { let cents: Int }
impl Addable for Money {
    func adding(_ other: Money) -> Money { Money(cents: 0) }
}
impl Additive for Money {
    func subtracting(_ other: Money) -> Money { Money(cents: 0) }
}
func f(_ a: Money, _ b: Money) -> Money {
    var sum = a + b
    sum += a
    return sum
}
func g<T: Addable>(_ a: T, _ b: T) -> T { a + b }
";
    assert_eq!(
        of(Kind::named("arithmetic").unwrap(), source),
        ["a + b: -", "sum += a: -="]
    );
}

/// A hash with a part less is right and only slower. Outside of `Hashable` the same
/// call can make a number that somebody keeps.
#[test]
fn a_type_keeps_every_part_of_its_hash() {
    let source = "struct Name: Equatable, Hashable { let text: String }
func note() {}
struct Bird<T: Hashable>: Equatable { let id: Int
    let name: Name
    let extra: T }
impl<T: Hashable> Hashable for Bird<T> {
    func hash(into hasher: Hasher) {
        self.id.hash(into: hasher)
        note()
        self.name.hash(into: hasher)
        self.extra.hash(into: hasher)
    }
}
func key(_ id: Int, _ hasher: Hasher) {
    id.hash(into: hasher)
    print(id)
}
";
    assert_eq!(
        of(Kind::named("call").unwrap(), source),
        ["note(): ", "id.hash(into: hasher): "]
    );
}

/// The compiler writes code of its own, and a default argument stands at every
/// call. None of that is a place, and a generic function has each place once.
#[test]
fn only_what_a_person_wrote_is_a_place() {
    let source = "struct Point: Equatable, Hashable, Debug { let x: Int
    let y: Int }
func area(_ side: Int, times: Int = 3 * 4) -> Int { side }
func first<T: Equatable>(_ items: [T], _ item: T) -> Bool { items[0] == item }
func f(_ p: Point) -> Bool {
    let q = p.copy(x: 1)
    var grid = [[1, 2], [3]]
    grid[0][1] = area(2)
    return first([1], 1) || first([\"a\"], \"b\")
}
";
    assert_eq!(
        all(source),
        [
            "items[0] == item: !=",
            "grid[0][1] = area(2): ",
            "first([1], 1) || first([\"a\"], \"b\"): &&",
            "first([1], 1) || first([\"a\"], \"b\"): first([1], 1)",
            "first([1], 1) || first([\"a\"], \"b\"): first([\"a\"], \"b\")",
        ]
    );
}

#[test]
fn a_trait_property_changes_only_where_its_reader_was_written() {
    let source = "trait HasLast {
    associatedtype Item
    var last: Self.Item?
}
impl<T> HasLast for [T] {}
struct Row { let cells: [Int] }
impl HasLast for Row {
    var last: Int? { self.cells.last }
}
func tail<S: HasLast>(_ items: S) -> S.Item? { items.last }
";
    assert_eq!(
        of(Kind::named("collections").unwrap(), source),
        ["self.cells.last: first"]
    );
}

#[test]
fn tests_and_text_for_people_stay_as_they_are() {
    let source = "import log
import streams
struct Point { let x: Int }
impl Point {
    func far() -> Bool { self.x == 7 }
}
impl Display for Point {
    func description() -> String { if self.x > 1 { \"far\" } else { \"near\" } }
}
func f(_ n: Int, _ logger: log.TextLogger) {
    print(n + 1)
    logger.info(\"now\", attrs: [log.Attr.int(\"n\", n - 1)])
    precondition(n * 2 > 0)
    assert(n >= 5)
    _ = [1, 2].buffer(capacity: n << 1)
}
@Test func checks() { #expect(2 + 2 == 4) }
";
    assert_eq!(
        all(source),
        ["self.x == 7: !=", "_ = [1, 2].buffer(capacity: n << 1): "]
    );
}

/// A name that no longer stands for a declaration would change nothing back.
#[test]
fn every_call_that_stays_exists_in_the_library() {
    let library = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../stdlib");
    for call in UNCHANGED_CALLS {
        let text = if call.module.is_empty() {
            continue;
        } else {
            let folder = library.join(call.module);
            // Running the library tests can leave a .finch-cache beside the sources.
            std::fs::read_dir(folder)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "finch") && path.is_file())
                .map(|path| std::fs::read_to_string(path).unwrap())
                .collect::<String>()
        };
        let name = format!("pub func {}", call.function);
        let found = text.match_indices(&name).any(|(at, _)| {
            let after = text[at + name.len()..].chars().next();
            matches!(after, Some('(' | '<'))
        });
        assert!(found, "{}.{}", call.module, call.function);
        assert!(matches!(call.arguments, Arguments::All | Arguments::At(_)));
    }
}

#[test]
fn a_comment_allows_a_change_in_a_line_a_function_or_a_file() {
    let body = "func f(_ a: Int) -> Bool {
    // finch-mutate: allow(border)
    let small = a < 3
    let large = a > 9 // finch-mutate: allow(all)
    return small || large
}

// finch-mutate: allow(border, logic)
func g(_ a: Int) -> Bool {
    let small = a < 3
    return small || a > 9
}
";
    let rest = [
        "small || large: &&",
        "small || large: small",
        "small || large: large",
        "small || a > 9: small",
        "small || a > 9: a > 9",
    ];
    assert_eq!(all(body), rest);
    let file = format!("// finch-mutate: allow(side)\n\n{body}");
    let without_sides: Vec<_> = rest
        .into_iter()
        .filter(|form| !form.contains("|| ") || form.ends_with("&&"))
        .collect();
    assert_eq!(all(&file), without_sides);
}

#[test]
fn a_mistake_in_the_program_is_reported_as_it_is() {
    let changed = changes(
        "func f(_ a: Int) -> Bool { a < \"b\" }\nfunc g() -> Bool { 1 < 2 }\n",
        Kind::all(),
    );
    assert!(changed.sema.diagnostics.has_errors());
    assert_eq!(changed.changes, []);
    let plain = changes(
        "func f(_ a: Int) -> Bool { a < \"b\" }\nfunc g() -> Bool { 1 < 2 }\n",
        [],
    );
    assert_eq!(
        format!("{:?}", changed.sema.diagnostics),
        format!("{:?}", plain.sema.diagnostics)
    );
}

/// The guide shows what the catalog has, word for word.
#[test]
fn the_guide_lists_every_kind_and_every_call_that_stays() {
    let guide = include_str!("../../../guide/src/mutation-tests.md");
    for kind in Kind::all() {
        let asked = if kind.runs() { "yes" } else { "asked" };
        let row = format!("| `{}` | {} | {asked} |", kind.name(), kind.change());
        assert!(guide.contains(&row), "{row}");
    }
    let unchanged = UNCHANGED_CALLS
        .iter()
        .map(|call| (call.module, call.function));
    for (module, function) in unchanged.chain(KEPT_CALLS) {
        let name = match module {
            "" => format!("`{function}`"),
            _ => format!("`{module}.{function}`"),
        };
        assert!(guide.contains(&name), "{name}");
    }
}
