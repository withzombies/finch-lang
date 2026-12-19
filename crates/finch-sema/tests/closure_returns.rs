//! A closure must produce its own result on every path that reaches its end.

use finch_sema::check_source;

fn accepts(source: &str) {
    let output = check_source("closures.finch", source);
    assert!(output.is_ok(), "{:?}", output.diagnostics.diagnostics());
}

fn rejects_at(source: &str, code: &str, closure: &str) {
    let output = check_source("closures.finch", source);
    let diagnostics = output.diagnostics.diagnostics();
    assert_eq!(output.diagnostics.error_count(), 1, "{diagnostics:?}");
    assert!(
        diagnostics.iter().any(|d| {
            d.code.is_some_and(|c| c.as_str() == code)
                && d.message.contains("closure")
                && d.primary_span().and_then(|s| source.get(s.range())) == Some(closure)
        }),
        "{diagnostics:?}"
    );
}

#[test]
fn complete_branches_implicit_results_and_void_fallthrough() {
    accepts(
        r#"
func run(_ body: () -> Int) -> Int { body() }
func choose(_ flag: Bool) -> Int {
    let answer = { () -> Int in 42 }
    let noop = { () -> Void in }
    noop()
    return run {
        if flag { return answer() } else { return 0 }
    }
}
"#,
    );
}

#[test]
fn partial_return_with_explicit_or_contextual_result() {
    rejects_at(
        r#"
func choose(_ flag: Bool) -> Int {
    let answer = { () -> Int in if flag { return 42 } }
    return answer()
}
"#,
        "E0321",
        "{ () -> Int in if flag { return 42 } }",
    );
    rejects_at(
        r#"
func run(_ body: () -> Int) -> Int { body() }
func choose(_ flag: Bool) -> Int {
    run { if flag { return 42 } }
}
"#,
        "E0321",
        "{ if flag { return 42 } }",
    );
}

#[test]
fn never_requires_a_diverging_body() {
    accepts(
        r#"
func stop() -> Never { while true {} }
func forever() -> Never {
    let spin = { () -> Never in stop() }
    spin()
}
"#,
    );
    rejects_at(
        r#"
func forever() -> Never {
    let spin = { () -> Never in }
    spin()
}
"#,
        "E0320",
        "{ () -> Never in }",
    );
}

#[test]
fn a_nested_return_cannot_supply_the_outer_closure_or_vice_versa() {
    rejects_at(
        r#"
func choose() -> Int {
    let outer = { () -> Int in let inner = { () -> Int in return 42 } }
    return outer()
}
"#,
        "E0321",
        "{ () -> Int in let inner = { () -> Int in return 42 } }",
    );
    rejects_at(
        r#"
func choose(_ flag: Bool) -> Int {
    let outer = { () -> Int in
        let inner = { () -> Int in if flag { return 42 } }
        return inner()
    }
    return outer()
}
"#,
        "E0321",
        "{ () -> Int in if flag { return 42 } }",
    );
}

#[test]
fn propagation_infers_the_generic_result_but_cannot_supply_a_missing_branch() {
    accepts(
        r#"
func relay<T>(_ body: () -> T) -> T { body() }
func choose(_ flag: Bool) -> Result<Int, String> {
    let value = relay {
        if flag { return .ok(42) }
        return .err("missing")
    }?
    return .ok(value)
}
"#,
    );
    rejects_at(
        r#"
func relay<T>(_ body: () -> T) -> T { body() }
func choose(_ flag: Bool) -> Result<Int, String> {
    let value = relay { if flag { return .ok(42) } }?
    return .ok(value)
}
"#,
        "E0321",
        "{ if flag { return .ok(42) } }",
    );
}
