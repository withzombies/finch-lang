//! A chained call can flatten an optional returned by a generic method.
//! Its annotation still guides literals nested inside the arguments.

use finch_sema::check_source;

const METHODS: &str = r#"
struct Box {}
impl Box {
    func echo<T>(_ value: T) -> T { value }
    func run<T>(_ body: () -> T) -> T { body() }
    func head<T>(_ items: [T]) -> T { items[0] }
    func maybe<T>(_ value: T) -> T? { .some(value) }
    func both<T>(_ first: T, _ second: T) -> T { first }
}
"#;

fn accepts(source: &str) {
    let source = format!("{METHODS}\n{source}");
    let output = check_source("optional.finch", &source);
    assert!(
        output.is_ok(),
        "{source}\n{:?}",
        output.diagnostics.diagnostics()
    );
    // Checking just the outer expression can hide an unresolved payload,
    // which would leave the native compiler without a concrete layout.
    for function in &output.package.modules[&output.package.root_module].functions {
        for local in &function.locals {
            assert!(!local.ty.contains_infer(), "{local:?}");
        }
        if let Some(body) = &function.body {
            finch_sema::visit::visit_block(body, &mut |expr: &finch_sema::HirExpr| {
                assert!(!expr.ty.contains_infer(), "{expr:?}");
                true
            });
        }
    }
}

#[test]
fn closure_and_collection_literals_preserve_the_context() {
    accepts(
        r#"
func useBox(_ box: Box?) {
    let a: UInt8? = box?.run { 7 }
    let b: UInt8? = box?.run { .some(7) }
    let c: UInt8? = box?.run { nil }
    let d: UInt8? = box?.head([7])
    let e: UInt8? = box?.head([.some(7)])
    let f: UInt8? = box?.head([nil])
}
"#,
    );
}

#[test]
fn branches_choose_the_same_layout_in_both_orders() {
    accepts(
        r#"
func useBox(_ box: Box?, _ flag: Bool) {
    let a: UInt8? = box?.echo(if flag { nil } else { .some(7) })
    let b: UInt8? = box?.echo(if flag { .some(7) } else { nil })
    let c: UInt8? = box?.run {
        if flag { return nil }
        return .some(7)
    }
    let d: UInt8? = box?.run {
        match flag {
            case true => .some(7)
            case false => nil
        }
    }
}
"#,
    );
}

#[test]
fn explicit_arguments_known_values_and_declared_optionals() {
    accepts(
        r#"
enum Choice { case some(UInt8)
    case none
}
func useBox(_ box: Box?, _ byte: UInt8?, _ choice: Choice) {
    let a: UInt8? = box?.echo(byte)
    let b: UInt8? = box?.maybe(7)
    let c: UInt8? = box?.head([nil, .some(7)])
    let d: UInt8?? = box?.echo(.some(.some(7)))
    let e: Choice? = box?.echo(.some(7))
    let f: Choice? = box?.both(.none, choice)
    let g: Choice? = box?.echo<Choice?>(.some(choice))
}
"#,
    );
}

#[test]
fn nested_calls_and_collections_forward_the_result_context() {
    accepts(
        r#"
func identity<T>(_ value: T) -> T { value }
impl Box {
    func pair<T>(_ pair: (String, T)) -> T { pair.1 }
    func read<T>(_ table: [String: T]) -> T { table["a"]! }
    func unwrap<T>(_ value: T?) -> T { value! }
}
func useBox(_ box: Box?, _ byte: UInt8?) {
    let a: UInt8? = box?.run { box?.echo(.some(7)) }
    let b: UInt8? = box?.run { identity(.some(7)) }
    let c: UInt8? = box?.run { identity(byte) }
    let d: UInt8? = box?.pair(("a", .some(7)))
    let e: UInt8? = box?.read(["a": nil, "b": .some(7)])
    let f: UInt8? = box?.unwrap(.some(.some(7)))
}
"#,
    );
}

#[test]
fn propagation_inside_an_inferred_closure_uses_the_result_payload() {
    accepts(
        r#"
func readByte() -> Result<UInt8, String> { .ok(7) }
func useBox(_ box: Box?) {
    let a: Result<UInt8, String>? = box?.run { .ok(readByte()?) }
}
"#,
    );
}

#[test]
fn contextual_enum_payloads_and_closure_inputs_are_fully_resolved() {
    accepts(
        r#"
enum Wrap<T> { case item(T) }
impl Box {
    func unpack<T>(_ value: Wrap<T>) -> T {
        match value { case let .item(item) => item }
    }
    func transform<T>(_ values: [T], _ body: (T) -> T) -> T {
        body(values[0])
    }
}
func useBox(_ box: Box?) {
    let a: UInt8? = box?.unpack(.item(.some(7)))
    let b: UInt8? = box?.unpack(.item(7))
    let c: UInt8? = box?.transform([]) { byte in byte }
}
"#,
    );
}

#[test]
fn a_later_argument_resolves_unit_cases_and_empty_enum_payloads() {
    accepts(
        r#"
enum Wrap<T> {
    case empty
    case item(T)
    case batch([T], Int)
}
impl Box {
    func either<T>(_ choice: Wrap<T>, _ fallback: T) -> T {
        match choice {
            case .empty => fallback
            case let .item(value) => value
            case let .batch(values, _) => values.first ?? fallback
        }
    }
}
func useBox(_ box: Box?, _ flag: Bool) {
    let a: UInt8? = box?.either(.empty, 19)
    let b: UInt8? = box?.either(.empty, .some(19))
    let c: UInt8? = box?.either(.batch([], 0), .some(19))
    let d: UInt8? = box?.either(if flag { .empty } else { .batch([], 0) }, 19)
}
"#,
    );
}

#[test]
fn function_values_reject_explicit_type_arguments() {
    for call in [
        "run<String>(4)",
        "job.run<String>(4)",
        "pending?.run<String>(4)",
    ] {
        let source = format!(
            r#"
struct Job {{ let run: (Int) -> Int }}
func check(_ job: Job, _ pending: Job?) {{
    let run = job.run
    _ = {call}
}}
"#
        );
        let output = check_source("type_args.finch", &source);
        let errors = output.diagnostics.diagnostics();
        assert_eq!(output.diagnostics.error_count(), 1, "{source}\n{errors:?}");
        assert!(
            errors
                .iter()
                .any(|d| d.code.is_some_and(|c| c.as_str() == "E0367")),
            "{source}\n{errors:?}"
        );
    }
}

#[test]
fn an_out_of_range_literal_is_diagnosed_at_the_value() {
    let source =
        format!("{METHODS}\nfunc bad(_ box: Box?) -> UInt8? {{ box?.run {{ .some(256) }} }}");
    let output = check_source("optional.finch", &source);
    let diagnostics = output.diagnostics.diagnostics();
    assert_eq!(output.diagnostics.error_count(), 1, "{diagnostics:?}");
    assert!(
        diagnostics.iter().any(|d| {
            d.code.is_some_and(|c| c.as_str() == "E0347")
                && d.primary_span().and_then(|s| source.get(s.range())) == Some("256")
        }),
        "{diagnostics:?}"
    );
}
