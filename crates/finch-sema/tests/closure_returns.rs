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
fn a_bare_return_infers_void_inside_a_generic_callback() {
    accepts(
        r#"
func relay<T>(_ body: () -> T) -> T { body() }
func work(_ count: Int?) {
    withScope { scope in
        for n in 0..<3 {
            if n == 1 {
                guard let count else { return }
                precondition(count == 2)
            }
        }
        print(1)
    }
    let done = relay { return }
    let unit: Void = done
    let answer = relay {
        relay { return () }
        return 42
    }
    precondition(answer == 42)
}
"#,
    );
}

#[test]
fn unannotated_closures_distinguish_returning_from_diverging() {
    accepts(
        r#"
func choose(_ flag: Bool) {
    let finish = { return }
    let noop: () -> Void = finish
    let value = { if flag { return 42 }; 7 }
    let answer: () -> Int = value
    let loop = { while true {} }
    let spin: () -> Never = loop
}
"#,
    );
}

#[test]
fn a_bare_return_must_agree_with_every_other_result() {
    for (context, body, code, span) in [
        ("T", "if flag { return }; return 42", "E0332", "42"),
        ("T", "if flag { return }; 42", "E0371", "42"),
        ("T", "if flag { return 42 }; return", "E0332", "return"),
        ("T?", "if flag { return }; .some(1)", "E0332", "return"),
        (
            "Result<T, String>",
            "if flag { return }; .ok(1)",
            "E0332",
            "return",
        ),
    ] {
        let source = format!(
            "func relay<T>(_ body: () -> {context}) -> {context} {{ body() }}\n\
             func work(_ flag: Bool) {{ let value = relay {{ {body} }} }}"
        );
        let output = check_source("returns.finch", &source);
        let diagnostics = output.diagnostics.diagnostics();
        assert_eq!(
            output.diagnostics.error_count(),
            1,
            "{source}\n{diagnostics:?}"
        );
        let diag = &diagnostics[0];
        assert!(diag.code.is_some_and(|c| c.as_str() == code), "{diag:?}");
        assert_eq!(
            diag.primary_span().and_then(|s| source.get(s.range())),
            Some(span)
        );
        let rendered = finch_diagnostics::render_plain(&output.source_map, diag);
        assert!(!rendered.contains("?T"), "{rendered}");
    }
}

#[test]
fn an_unknown_return_type_is_not_a_literal_hint() {
    for literal in ["nil", ".none", ".some(42)"] {
        for form in ["return ", ""] {
            let source = format!("func work() {{ let f = {{ {form}{literal} }} }}");
            let output = check_source("returns.finch", source);
            let [diagnostic] = output.diagnostics.diagnostics() else {
                panic!("{:?}", output.diagnostics.diagnostics());
            };
            let text = finch_diagnostics::render_plain(&output.source_map, diagnostic);
            assert!(
                text.contains("cannot infer") && !text.contains("?T"),
                "{text}"
            );
        }
    }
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
fn never_checks_explicit_returns_against_the_innermost_callable() {
    accepts(
        r#"
func forever() -> Never {
    let finish: () -> Void = { return }
    finish()
    while true {}
}
"#,
    );
    rejects_at(
        r#"
func work(_ ready: Bool) {
    let run: () -> Never = {
        let nested = { print(1) }
        nested()
        for _ in 0..<3 {
            guard ready else { return }
        }
        while true {}
    }
}
"#,
        "E0320",
        "return",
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
