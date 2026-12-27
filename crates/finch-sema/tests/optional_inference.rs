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

/// A contextual case can meet a result type of which only a part is known.
/// It supplies its own part and leaves the rest for a later return.
#[test]
fn a_contextual_case_completes_a_partial_result_hint() {
    accepts(
        r#"
func relay<T>(_ body: () -> T) -> T { body() }
enum Pair<A, B> {
    case left(A)
    case right(B)
    case both(A, B)
}
func pick<A, B>(_ body: () -> Pair<A, B>) -> Pair<A, B> { body() }
func pair() -> Pair<UInt8, String> { .left(1) }
func choose(_ flag: Bool) -> Result<Int, String> {
    // `?` gives `Result<_, String>` and the payload gives the rest.
    let second = relay { .ok(3) }?
    let third = relay {
        if flag { return .err("missing") }
        return .ok([4])
    }?
    let numbers: [Int] = third
    let fourth = relay {
        if flag { return .ok(5) }
        return .err("missing")
    }?
    // An enum of a program is completed in the same way.
    let fifth = pick {
        if flag { return .both(UInt8(1), "two") }
        return pair()
    }
    let sides: Pair<UInt8, String> = fifth
    let sixth: Pair<Int, String> = pick {
        if flag { return .left(1) }
        return .right("two")
    }
    return .ok(second + fourth)
}
"#,
    );
}

/// The payload of a case says what the open type arguments are, for an enum
/// of a program as for `Result`. A later return of another type is refused.
#[test]
fn a_contextual_case_fixes_the_arguments_that_its_payload_names() {
    let source = r#"
enum Pair<A, B> {
    case left(A)
    case both(A, B)
}
func pick<A, B>(_ body: () -> Pair<A, B>) -> Pair<A, B> { body() }
func pair() -> Pair<UInt8, String> { .left(1) }
func choose(_ flag: Bool) {
    let value = pick {
        if flag { return .both(1, "two") }
        return pair()
    }
    let bytes: Pair<UInt8, String> = value
}
"#;
    let output = check_source("optional.finch", source);
    let found: Vec<_> = output
        .diagnostics
        .diagnostics()
        .iter()
        .map(|d| {
            (
                d.code.map(|c| c.as_str()),
                d.message.as_str(),
                d.primary_span().and_then(|s| source.get(s.range())),
            )
        })
        .collect();
    assert_eq!(
        found.first(),
        Some(&(
            Some("E0371"),
            "type mismatch in return value: expected `Pair<Int, String>`, found `Pair<UInt8, String>`",
            Some("pair()")
        )),
        "{found:?}"
    );
}

/// The part of the hint that is known still checks the payload.
#[test]
fn a_partial_result_hint_refuses_a_payload_of_another_type() {
    let source = r#"
func relay<T>(_ body: () -> T) -> T { body() }
func choose() -> Result<Int, String> {
    let value = relay { .err(5) }?
    return .ok(value)
}
"#;
    let output = check_source("optional.finch", source);
    let diagnostics = output.diagnostics.diagnostics();
    assert!(
        diagnostics.iter().any(|d| {
            d.code.is_some_and(|c| c.as_str() == "E0371")
                && d.message == "type mismatch in enum payload: expected `String`, found `Int`"
                && d.primary_span().and_then(|s| source.get(s.range())) == Some("5")
        }),
        "{diagnostics:?}"
    );
}

/// Code, message, the text under the primary label and the helps of each
/// diagnostic of `source`.
fn reports(source: &str) -> Vec<(String, String, String, Vec<String>)> {
    let output = check_source("cases.finch", source);
    output
        .diagnostics
        .diagnostics()
        .iter()
        .map(|d| {
            let code = d.code.map(|c| c.as_str().to_string()).unwrap_or_default();
            let place = d.primary_span().and_then(|s| source.get(s.range()));
            let helps = d.suggestions.iter().map(|s| s.message.clone()).collect();
            (
                code,
                d.message.clone(),
                place.unwrap_or_default().to_string(),
                helps,
            )
        })
        .collect()
}

/// `.case` and `.case(...)` name a missing case in the same words, and each
/// says how to reach a constant or a static function of that name.
#[test]
fn a_leading_dot_reports_an_unknown_case_once_for_both_forms() {
    const LIGHT: &str = r#"
enum Light {
    case red
    case dim(Int)
}
impl Light {
    static let standard: Light = .red
    static func bright(_ level: Int) -> Light { .dim(level) }
}
"#;
    for (body, place, helps) in [
        ("let a: Light = .green", ".green", vec![]),
        ("let a: Light = .green(1)", ".green(1)", vec![]),
        (
            "let a: Light = .standard",
            ".standard",
            vec!["`standard` is a constant; write `Light.standard`"],
        ),
        (
            "let a: Light = .standard()",
            ".standard()",
            vec!["`standard` is a constant; write `Light.standard`"],
        ),
        (
            "let a: Light = .bright",
            ".bright",
            vec!["`bright` is a static function; write `Light.bright(...)`"],
        ),
        (
            "let a: Light = .bright(2)",
            ".bright(2)",
            vec!["`bright` is a static function; write `Light.bright(...)`"],
        ),
    ] {
        let name = place
            .trim_start_matches('.')
            .split('(')
            .next()
            .unwrap_or_default();
        let source = format!("{LIGHT}func main() {{\n    {body}\n}}\n");
        let helps: Vec<String> = helps.into_iter().map(str::to_string).collect();
        assert_eq!(
            reports(&source),
            [(
                "E0352".to_string(),
                format!("type `Light` has no case `.{name}`"),
                place.to_string(),
                helps
            )],
            "{body}"
        );
    }
    // Without a type there is no enum to look in. Each form keeps its text.
    for (body, place, message) in [
        (
            "let a = .red",
            ".red",
            "cannot infer enum type for `.red` without contextual type",
        ),
        (
            "let a = .dim(1)",
            ".dim(1)",
            "cannot infer enum type for `.dim(...)` without a contextual type",
        ),
    ] {
        let source = format!("{LIGHT}func main() {{\n    {body}\n}}\n");
        let found = reports(&source);
        let found: Vec<_> = found
            .iter()
            .map(|(code, message, place, _)| (code.as_str(), message.as_str(), place.as_str()))
            .collect();
        assert_eq!(found, [("E0350", message, place)], "{body}");
    }
    // The cases that exist are found in both forms.
    accepts(&format!(
        "{LIGHT}func main() {{\n    let a: Light = .red\n    let b: Light = .dim(1)\n}}\n"
    ));
}

/// `nil` in a pattern is the `.none` case, so both spellings cover the same
/// values. Where the subject is no optional, the one error is at `nil`.
#[test]
fn a_nil_pattern_is_the_none_case() {
    accepts(
        r#"
func size(_ value: Int?) -> Int {
    match value {
        case nil => 0
        case .some(n) => n
    }
}
func both(_ pair: (Int?, Bool)) -> Int {
    match pair {
        case (nil, true) => 0
        case (.none, false) => 1
        case (.some(n), _) => n
    }
}
func nested(_ value: Int??) -> Int {
    match value {
        case nil => 0
        case .some(nil) => 1
        case .some(.some(n)) => n
    }
}
"#,
    );
    // The missing case is named as for `.none`.
    let source = r#"
func size(_ value: Int?) -> Int {
    match value {
        case nil => 0
    }
}
"#;
    let found = reports(source);
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].0, "E0311", "{found:?}");
    assert!(found[0].1.contains("`.some(_)`"), "{found:?}");

    let source = r#"
func size(_ value: Int) -> Int {
    match value {
        case nil => 0
        case _ => value
    }
}
"#;
    assert_eq!(
        reports(source),
        [(
            "E0343".to_string(),
            "`nil` pattern requires an optional type, found `Int`".to_string(),
            "nil".to_string(),
            Vec::new()
        )]
    );
}

/// A contextual case leaves the bounds of its enum to the place that names
/// the type: the annotation, or the call whose result the case completes.
/// Each of those reports once, and the case adds nothing.
#[test]
fn a_contextual_case_leaves_bounds_to_its_context() {
    const WRAP: &str = r#"
struct NoHash { let n: Int }
enum Wrap<T: Hashable> { case item(T) }
func pick<A: Hashable>(_ body: () -> Wrap<A>) -> Wrap<A> { body() }
func relay<T>(_ body: () -> T) -> T { body() }
func maybe<T>(_ body: () -> T?) -> T? { body() }
"#;
    let found = |body: &str| -> Vec<(String, String)> {
        reports(&format!("{WRAP}{body}"))
            .into_iter()
            .map(|(code, _, place, _)| (code, place))
            .collect()
    };
    let pairs = |expected: &[(&str, &str)]| -> Vec<(String, String)> {
        expected
            .iter()
            .map(|(code, place)| (code.to_string(), place.to_string()))
            .collect()
    };
    // The context gives the whole type.
    assert_eq!(
        found("func f(_ n: NoHash) { let w: Wrap<NoHash> = .item(n) }"),
        pairs(&[("E0368", "w")])
    );
    // The context leaves the argument open: the call that fixes it reports.
    assert_eq!(
        found("func f(_ n: NoHash) { _ = pick { .item(n) } }"),
        pairs(&[
            ("E0368", "pick { .item(n) }"),
            ("E0368", "pick { .item(n) }")
        ])
    );
    assert_eq!(found("func f() { _ = pick { .item(1) } }"), pairs(&[]));
    // A noncopyable payload in an open `Result` or optional.
    assert_eq!(
        found(
            "func f() -> Result<Int, String> { let v = relay { .ok(Mutex(0)) }?\n return .ok(1) }"
        ),
        pairs(&[
            ("E0440", "relay { .ok(Mutex(0)) }"),
            ("E0442", "relay { .ok(Mutex(0)) }?"),
            ("E0440", ".ok(Mutex(0))"),
        ])
    );
    assert_eq!(
        found("func f() { let v = maybe { .some(Mutex(0)) } }"),
        pairs(&[
            ("E0440", "maybe { .some(Mutex(0)) }"),
            ("E0441", "maybe { .some(Mutex(0)) }"),
            ("E0440", ".some(Mutex(0))"),
        ])
    );
}
