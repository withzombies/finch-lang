//! A value containing another full copy of itself used to overflow the
//! native backend stack. Catch it at the declaration in every driver.

use finch_sema::check_source;

#[test]
fn recursive_inline_payloads_have_one_diagnostic_per_cycle_with_a_location() {
    for (source, site) in [
        ("enum Chain { case empty case item(Chain) }", "item(Chain)"),
        ("enum Chain { case empty case item(Self) }", "item(Self)"),
        ("struct Node { let next: Node? }", "next"),
        (
            "struct Retry { let outcome: Result<Int, Retry> }",
            "outcome",
        ),
        ("enum Again<T> { case more(Again<[T]>) }", "more"),
        (
            "struct Inner<T> { let value: T }\nstruct Outer<U> { let pair: Inner<(U?, Int)> }\nstruct Cycle { let field: Outer<Cycle> }",
            "field",
        ),
        (
            "enum Item<T> { case box(T) }\nstruct Bad { let item: Item<Bad> }",
            "item:",
        ),
    ] {
        let checked = check_source("layout.finch", source);
        let diagnostics = checked.diagnostics.diagnostics();
        assert_eq!(diagnostics.len(), 1, "{source}\n{diagnostics:#?}");
        let diag = &diagnostics[0];
        assert_eq!(diag.code.map(|c| c.as_str()), Some("E0374"), "{source}");
        assert!(
            diag.primary_span()
                .and_then(|s| checked.source_map.snippet(s))
                .is_some_and(|s| s.contains(site)),
            "{diag:?}"
        );
    }
}

#[test]
fn mutual_recursion_reaches_the_other_declaration() {
    let source = "enum Entry { case next(Node) }\nstruct Node { let entry: (Int, Entry?) }";
    let checked = check_source("layout.finch", source);
    let diags = checked.diagnostics.diagnostics();
    assert_eq!(diags.len(), 1, "{diags:?}");
    let labels: Vec<_> = diags[0]
        .labels
        .iter()
        .filter_map(|label| checked.source_map.snippet(label.span))
        .collect();
    assert!(
        labels.iter().any(|s| s.contains("next(Node)")),
        "{labels:?}"
    );
    assert!(labels.iter().any(|s| s.contains("entry:")), "{labels:?}");
}

#[test]
fn type_arguments_only_matter_in_positions_that_store_them_inline() {
    let src = r#"
struct Cell<T> { let value: T }
struct Children<T> { let items: [T] }
struct Mixed<A, B> {
    let values: [A]
    let item: B
}
struct Phantom<T> { let count: Int }
enum Tree {
    case branch(Children<Tree>)
    case leaf(Int)
}
struct Record {
    let children: Mixed<Record, Cell<Cell<Int>>>
    let tag: Phantom<Record>
    let map: [String: Record]
}
class Link { var next: Node? }
struct Node { let link: Link }
struct Callback { let invoke: (Callback) -> Int }
"#;
    let checked = check_source("finite.finch", src);
    assert!(checked.is_ok(), "{:#?}", checked.diagnostics.diagnostics());
}
