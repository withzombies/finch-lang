//! A trait can use the associated types of the traits that it requires.
#![allow(clippy::expect_used, clippy::panic)]

use finch_sema::check_source;

fn source(returned: &str) -> String {
    format!(
        r#"
trait Driver {{
    associatedtype Conn: Send
    associatedtype Failure: Send
    func open() -> Result<Self.Conn, Self.Failure>
}}
trait Tested: Driver {{
    func number(_ conn: Self.Conn, _ n: Int) -> Result<Int, Self.Failure>
    func block<T>(_ conn: Self.Conn, _ body: (Self.Conn) -> Result<T, Self.Failure>) -> Result<T, Self.Failure>
    func ping(_ conn: Self.Conn) -> Result<Void, Self.Failure>? {{ nil }}
}}
trait Slow: Tested {{ func wait(_ conn: Self.Conn) -> Self.Failure }}
struct Link {{ let id: Int }}
enum Failed {{ case no }}
struct Notes {{}}
impl Slow for Notes {{ func wait(_ conn: Link) -> Failed {{ .no }} }}
impl Tested for Notes {{
    func number(_ conn: Link, _ n: Int) -> Result<{returned}, Failed> {{ .ok(n) }}
    func block<T>(_ conn: Link, _ body: (Link) -> Result<T, Failed>) -> Result<T, Failed> {{ body(conn) }}
}}
impl Driver for Notes {{ func open() -> Result<Link, Failed> {{ .ok(Link(id: 1)) }} }}
func first<D: Tested>(_ driver: D) -> Result<Int, D.Failure> {{
    let conn = driver.open()?
    return driver.block(conn) {{ held in driver.number(held, 1) }}
}}
func use() -> Bool {{ first(Notes()).isOk }}
"#
    )
}

#[test]
fn a_requirement_can_name_an_inherited_associated_type() {
    let output = check_source("tested.finch", source("Int"));
    assert!(output.is_ok(), "{:#?}", output.diagnostics.diagnostics());
}

#[test]
fn an_implementation_must_match_the_inherited_type() {
    // The error names the type of the driver, not `Notes.Failure`.
    let output = check_source("tested.finch", source("Link"));
    let text = format!("{:#?}", output.diagnostics.diagnostics());
    assert!(text.contains("E0273"), "{text}");
    assert!(text.contains("expected `Result<Int, Failed>`"), "{text}");
}

#[test]
fn the_supertrait_can_be_declared_later() {
    let text = source("Int");
    let start = text.find("trait Driver").expect("the supertrait");
    let end = text.find("trait Tested").expect("the trait");
    let moved = format!("{}{}{}", &text[..start], &text[end..], &text[start..end]);
    let output = check_source("tested.finch", moved);
    assert!(output.is_ok(), "{:#?}", output.diagnostics.diagnostics());
}

fn errors(source: &str) -> Vec<(String, String)> {
    let checked = check_source("associated.finch", source);
    let found = checked.diagnostics.diagnostics();
    let errors = found.iter().filter(|d| d.is_error());
    let code = |d: &finch_diagnostics::Diagnostic| d.code.map(|c| c.to_string());
    errors
        .map(|d| (code(d).unwrap_or_default(), d.message.clone()))
        .collect()
}

const TRAITS: &str = "
import iter
trait Source { associatedtype Item
    func get() -> Self.Item }
trait Below: Source { func same(_ x: Self.Item) -> Self.Item }
trait Bag: Sequence { func has(_ x: Self.Item) -> Bool }
struct Cell<T> { let value: T }
impl<T> Source for Cell<T> { func get() -> T { self.value } }
";

#[test]
fn a_wrong_type_is_refused_for_every_kind_of_type() {
    for (code, expected, implementation) in [
        (
            "E0272",
            "has type `Int`, expected `T`",
            "impl<T> Below for Cell<T> { func same(_ x: Int) -> T { self.value } }",
        ),
        (
            "E0273",
            "is `Int`, expected `T`",
            "impl<T> Below for Cell<T> { func same(_ x: T) -> Int { 1 } }",
        ),
        (
            "E0272",
            "has type `[T]`, expected `T`",
            "impl<T> Bag for [T] { func has(_ x: [T]) -> Bool { true } }",
        ),
        (
            "E0272",
            "has type `V`, expected `(K, V)`",
            "impl<K: Hashable, V> Bag for [K: V] { func has(_ x: V) -> Bool { true } }",
        ),
        (
            "E0272",
            "has type `Bool`, expected `Int`",
            "struct Few { let xs: [Int] }
             impl Sequence for Few { func iter() -> iter.PullSource<Int> { iter.pullFromArray(self.xs) } }
             impl Bag for Few { func has(_ x: Bool) -> Bool { true } }",
        ),
        (
            "E0272",
            "has type `S`, expected `S.Item`",
            "impl<S: Source> Below for (S, S) { func same(_ x: S) -> S.Item { x.get() } }
             impl<S: Source> Source for (S, S) { func get() -> S.Item { self.0.get() } }",
        ),
    ] {
        let found = errors(&format!("{TRAITS}{implementation}"));
        assert_eq!(found.len(), 1, "{implementation}\n{found:#?}");
        assert_eq!(found[0].0, code, "{found:#?}");
        assert!(found[0].1.contains(expected), "{found:#?}");
    }
}

#[test]
fn an_unknown_associated_type_is_reported_once() {
    // The error is the missing implementation, not the type that follows from it.
    let found = errors(&format!(
        "{TRAITS}struct Few {{}}\nimpl Below for Few {{ func same(_ x: Int) -> Int {{ x }} }}"
    ));
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].0, "E0266");
    let found = errors(&format!(
        "{TRAITS}trait Named {{}}\nimpl<T: Named> Below for T {{ func same(_ x: Int) -> Int {{ x }} }}"
    ));
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].0, "E0266");
    // Nothing states the type.
    let found = errors(&format!(
        "{TRAITS}struct Few {{}}\nimpl Source for Few {{ func get() -> Self.Item {{ self.get() }} }}"
    ));
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].0, "E0247");
}

#[test]
fn a_method_whose_condition_never_holds_is_refused() {
    let found = errors(
        "trait Source { associatedtype Item
            func get() -> Self.Item
            func same(_ x: Self.Item) -> Bool where Self.Item: Equatable { true } }
         class Plain { let n: Int }
         struct Few { let plain: Plain }
         impl Source for Few {
            func get() -> Plain { self.plain }
            func same(_ x: Plain) -> Bool where Self.Item: Equatable { true }
         }",
    );
    assert_eq!(found.len(), 1, "{found:#?}");
    assert_eq!(found[0].0, "E0271");
    assert!(
        found[0].1.contains("nobody can call `same(_:)`"),
        "{found:#?}"
    );
}
