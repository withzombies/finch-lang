//! A malformed pattern must be diagnosed before it enters the match matrix.
use finch_sema::check_source;

fn reject(source: &str, code: &str, hint: Option<&str>) {
    let output = check_source("arity.finch", source);
    let errors: Vec<_> = output
        .diagnostics
        .diagnostics()
        .iter()
        .filter(|d| d.is_error())
        .collect();
    assert_eq!(errors.len(), 1, "{source}\n{errors:#?}");
    let error = errors[0];
    assert_eq!(error.code.map(|c| c.as_str()), Some(code), "{error:#?}");
    assert!(error.primary_span().is_some());
    if let Some(hint) = hint {
        assert!(
            error.suggestions.iter().any(|s| s.message.contains(hint)),
            "{error:#?}"
        );
    } else {
        assert!(error.suggestions.is_empty(), "{error:#?}");
    }
}

#[test]
fn a_single_tuple_payload_needs_its_own_parentheses() {
    let result = r#"
func sum(_ value: Result<(Int, Int), String>) -> Int {
    match value {
        case let .ok(x, y) => x + y
        case .err(_) => 0
    }
}
"#;
    reject(result, "E0345", Some(".ok((x, y))"));
    let fixed = result.replace(".ok(x, y)", ".ok((x, y))");
    let valid = check_source("fixed.finch", &fixed);
    assert!(valid.is_ok(), "{:?}", valid.diagnostics);
    reject(&fixed.replace("case .err(_) => 0", ""), "E0311", None);

    reject(
        "func read(_ point: (Int, Int)?) -> Int { guard case let .some(x, y) = point else { return 0 } return x + y }",
        "E0345",
        Some(".some((x, y))"),
    );
    reject(
        "func read(_ point: (Int, Int)?) -> Int { match point { case let .some(row, _) => row case nil => 0 } }",
        "E0345",
        Some(".some((row, _))"),
    );
    reject(
        "enum Item<T> { case value(T) }\nfunc read(_ item: Item<(Int, Int)>) -> Int { match item { case let .value(left, right) => left + right } }",
        "E0345",
        Some(".value((left, right))"),
    );
}

#[test]
fn two_distinct_payloads_need_no_extra_parentheses() {
    let valid = check_source(
        "pair.finch",
        r#"
enum Event { case pair(Int, Int) }
func sum(_ event: Event) -> Int {
    match event { case let .pair(x, y) => x + y }
}
"#,
    );
    assert!(valid.is_ok(), "{:?}", valid.diagnostics);
}

#[test]
fn coverage_uses_the_same_enum_as_the_payload_pattern() {
    let incomplete = r#"
trait Source { associatedtype Item }
enum Event { case point((Int, Int)) case empty }
func read<S: Source>(_ source: S, _ item: S.Item) -> Int where S.Item == Event {
    match item { case let .point((x, y)) => x + y }
}
"#;
    reject(incomplete, "E0311", None);
    let fixed = incomplete.replace("x + y", "x + y case .empty => 0");
    let valid = check_source("complete.finch", &fixed);
    assert!(valid.is_ok(), "{:?}", valid.diagnostics);
}

#[test]
fn invalid_arities_do_not_produce_secondary_coverage_errors() {
    for (ty, pattern) in [
        ("(Int, Int)", "(_, _, _)"),
        ("(Int, Int, Int)", "(_, _)"),
        ("(Int, (Int, Int))", "(_, (_, _, _))"),
    ] {
        reject(
            &format!("func f(_ x: {ty}) -> Int {{ match x {{ case {pattern} => 1 }} }}"),
            "E0344",
            None,
        );
    }
    for pattern in [
        ".empty(_)",
        ".pair(_)",
        ".pair(_, _, _)",
        ".empty | .pair(_, _, _)",
    ] {
        reject(
            &format!(
                "enum Event {{ case empty case pair(Int, Int) }}\nfunc f(_ x: Event) -> Int {{ match x {{ case {pattern} => 1 }} }}"
            ),
            "E0345",
            None,
        );
    }
    reject(
        "func f(_ x: Result<Int, String>) -> Int { match x { case .ok(_, _) => 1 case .err(_) => 0 } }",
        "E0345",
        None,
    );
    reject(
        "func f(_ x: Result<(Int, Int)?, String>) -> Int { match x { case .ok(.some(_, _)) => 1 case _ => 0 } }",
        "E0345",
        Some(".some((_, _))"),
    );
}
