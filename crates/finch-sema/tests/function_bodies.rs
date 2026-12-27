//! Body storage is temporary. Looking up a signature never needs a copied AST.

use finch_sema::collect::{SemaContext, collect_package};
use finch_sema::module_loader::load_package;
use finch_sema::{DiagnosticBag, PackageInput, SemaConfig, check_source, target_env_for};
use finch_syntax::ast::DeclKind;

const SOURCE: &str = r#"
func adjusted(_ x: Int, by delta: Int = 1) -> Int { x + delta }

trait Measure {
    func value() -> Int
    func incremented() -> Int { adjusted(self.value()) }
}

struct Item<T> {
    let stored: T
    var current: T { self.stored }
}

class Counter {
    var count: Int
    var next: Int { adjusted(self.count) }
}
impl Counter {
    init(count: Int) { self.count = count }
    func read() -> Int { self.next }
}

@Test(arguments: [1, 2])
func step(_ n: Int) {
    let counter = Counter(count: n)
    assert(counter.read() == adjusted(n))
}
"#;

#[test]
fn resolution_borrows_the_parsed_body_and_keeps_generated_rows() {
    let input = PackageInput::single_file("bodies.finch", SOURCE);
    let mut bag = DiagnosticBag::new();
    let loaded = load_package(
        &input,
        target_env_for(SemaConfig::default().target),
        &mut bag,
    );
    let mut ctx = SemaContext::new(&loaded);
    let bodies = collect_package(&mut ctx, &loaded, &mut bag);
    assert!(!bag.has_errors(), "{:?}", bag.diagnostics());
    let root = loaded.root_module;
    let scope = &ctx.modules[&root];
    let DeclKind::Func(first) = &loaded.modules[&root].files[0].decls[0].kind else {
        panic!("expected adjusted as the first declaration");
    };
    let id = scope.funcs_by_base["adjusted"][0];
    assert!(std::ptr::eq(
        bodies.get(id).unwrap(),
        first.body.as_ref().unwrap(),
    ));
    assert_eq!(scope.test_cases.len(), 2);
    for &row in &scope.test_cases {
        let body = bodies.get(row).unwrap();
        assert_eq!(body.span, ctx.funcs[&row].span);
        assert_eq!(body.stmts.len(), 1);
    }
}

#[test]
fn inference_keeps_requirements_distinct_from_source_bodies() {
    let output = check_source("bodies.finch", SOURCE);
    assert!(output.is_ok(), "{:?}", output.diagnostics.diagnostics());
    let module = &output.package.modules[&output.package.root_module];
    let methods = &module.traits[0].methods;
    assert!(methods[0].body.is_none());
    assert!(methods[1].body.is_some());
    assert_eq!(module.structs[0].computed_props[0].name, "current");
    assert_eq!(module.classes[0].computed_props[0].name, "next");
    assert_eq!(module.impls[0].methods.len(), 2);
    assert!(module.impls[0].methods.iter().all(|m| m.body.is_some()));
    assert_eq!(output.package.test_cases().len(), 2);
    assert!(module.functions.iter().all(|f| f.body.is_some()));
}

#[test]
fn all_nominal_types_reject_duplicate_getters_and_stored_properties() {
    for kind in ["struct", "class", "actor"] {
        for first in ["let x: Int", "var x: Int { 1 }"] {
            let source = format!("{kind} Item {{ {first} \n var x: Int {{ 2 }} }}");
            let output = check_source("duplicate.finch", source);
            let errors = output.diagnostics.diagnostics();
            assert!(
                errors
                    .iter()
                    .any(|d| d.code.is_some_and(|c| c.as_str() == "E0218")
                        && d.message.contains(&format!("in {kind}"))
                        && !d.labels.is_empty()),
                "{errors:?}"
            );
        }
    }
}

/// Errors are at `at`, a part of the source.
#[test]
fn a_test_that_draws_values_takes_nothing_else() {
    let source = "import testing\n\
        @Test func t(_ draw: testing.Draw) { helper(draw, 1) }\n\
        @Test(tries: 20, limit: .seconds(5)) func u(_ d: testing.Draw) -> Result<Void, String> { .ok(()) }\n\
        func helper(_ draw: testing.Draw, _ size: Int) { print(draw.int(in: 0...size)) }";
    let output = check_source("draws.finch", source);
    assert!(output.is_ok(), "{:?}", output.diagnostics.diagnostics());
    let cases = output.package.test_cases();
    let tries: Vec<_> = cases.iter().map(|case| case.options.tries).collect();
    assert_eq!(tries, [Some(1000), Some(20)]);

    let with_more = "a test that draws values takes nothing else";
    let without = "only a test that draws values has `tries:`";
    for (test, at, message) in [
        (
            "@Test func t(_ d: testing.Draw, _ n: Int) {}",
            "_ n: Int",
            with_more,
        ),
        (
            "@Test func t(_ n: Int, _ d: testing.Draw) {}",
            "_ n: Int",
            with_more,
        ),
        (
            "@Test func t(_ d: testing.Draw, _ e: testing.Draw) {}",
            "_ e: testing.Draw",
            with_more,
        ),
        (
            "@Test(arguments: 1...2) func t(_ d: testing.Draw) {}",
            "1...2",
            with_more,
        ),
        ("@Test func t<T>(_ d: testing.Draw) {}", "T>", with_more),
        ("@Test(tries: 20) func t() {}", "@Test(tries: 20)", without),
        (
            "@Test(arguments: [1], tries: 20) func t(_ n: Int) {}",
            "@Test(arguments",
            without,
        ),
    ] {
        let source = format!("import testing\n{test}");
        let output = check_source("draws.finch", source.clone());
        let errors = output.diagnostics.diagnostics();
        assert_eq!(errors.len(), 1, "{test}: {errors:?}");
        assert_eq!(errors[0].code.map(|c| c.as_str()), Some("E0237"));
        assert_eq!(errors[0].message, message);
        let start = errors[0].labels[0].span.start.to_usize();
        assert!(
            source[start..].starts_with(at),
            "{test}: {}",
            &source[start..]
        );
    }
    // Only the compiler makes a `Draw`, and only for a test.
    for body in [
        "let d: testing.Draw = .start()",
        "let d = testing.Draw.start()",
        "let d = testing.Draw(lists: 0)",
    ] {
        let source = format!("import testing\n@Test func t() {{ {body} }}");
        assert!(!check_source("draws.finch", source).is_ok(), "{body}");
    }
    // Its own type of that name is not special.
    let source = "class Draw { let n: Int }\n@Test func t(_ draw: Draw) {}";
    let output = check_source("draws.finch", source);
    let codes: Vec<_> = output
        .diagnostics
        .diagnostics()
        .iter()
        .filter_map(|d| d.code)
        .collect();
    assert!(!codes.is_empty() && codes.iter().all(|code| code.as_str() != "E0237"));
}

#[test]
fn a_test_returns_nothing_or_a_result_without_a_value() {
    for signature in [
        "@Test func t()",
        "@Test func t() -> Void",
        "@Test func t() -> Result<Void, String>",
        "@Test(arguments: [1]) func t(_ n: Int) -> Result<Void, String>",
    ] {
        let end = if signature.contains("Result") {
            ".ok(())"
        } else {
            ""
        };
        let output = check_source("returns.finch", format!("{signature} {{ {end} }}"));
        assert!(output.is_ok(), "{:?}", output.diagnostics.diagnostics());
        assert_eq!(output.package.test_cases().len(), 1, "{signature}");
    }
    for (head, ty, value) in [
        ("@Test func t()", "Int", "1"),
        ("@Test func t()", "String?", "nil"),
        ("@Test func t()", "Result<Int, String>", ".ok(1)"),
        ("@Test(arguments: [1]) func t(_ n: Int)", "Bool", "n == 1"),
    ] {
        let output = check_source("returns.finch", format!("{head} -> {ty} {{ {value} }}"));
        let errors = output.diagnostics.diagnostics();
        assert_eq!(errors.len(), 1, "{errors:?}");
        assert_eq!(errors[0].code.map(|c| c.as_str()), Some("E0238"));
        assert_eq!(
            errors[0].message,
            "a test returns nothing or `Result<Void, E>`"
        );
        let span = errors[0].labels[0].span;
        assert_eq!(span.start.to_usize(), head.len() + 4);
        assert_eq!(span.end.to_usize(), head.len() + 4 + ty.len());
    }
    // An expectation in the source still takes a condition.
    let source = "func f() -> Result<Void, String> { .ok(()) }\n@Test func t() { #expect(f()) }";
    assert!(!check_source("returns.finch", source).is_ok());
}
