//! `let`, `var` and `for` bind without a test. A pattern that can fail is
//! refused there (`E0312`), with the unmatched case in the message and the
//! pattern as its place. A pattern that covers its type stays accepted.
use finch_sema::check_source;

const TYPES: &str = r#"
enum Light {
    case red
    case amber
    case green
}
enum Shape {
    case circle(Int)
    case square(Int)
}
enum Wrapper {
    case value(Int, String)
}
func certain() -> Result<Int, Never> { .ok(7) }
"#;

/// Check `body` in a function. It must give one error, `E0312`, whose
/// message is `message` and whose primary label covers exactly `pattern`.
fn reject(body: &str, pattern: &str, message: &str) {
    let source = format!("{TYPES}func run(_ items: [Result<Int, String>]) {{\n{body}\n}}\n");
    reject_source(&source, body, pattern, message);
}

/// As `reject`, for a whole file. `body` is the part shown when it fails.
fn reject_source(source: &str, body: &str, pattern: &str, message: &str) {
    let output = check_source("refutable.finch", source);
    let errors: Vec<_> = output
        .diagnostics
        .diagnostics()
        .iter()
        .filter(|d| d.is_error())
        .collect();
    assert_eq!(errors.len(), 1, "{body}\n{errors:#?}");
    let error = errors[0];
    assert_eq!(error.code.map(|c| c.as_str()), Some("E0312"), "{error:#?}");
    assert_eq!(error.message, message, "{body}");
    let place = error
        .primary_span()
        .and_then(|span| source.get(span.start.raw() as usize..span.end.raw() as usize));
    assert_eq!(place, Some(pattern), "{body}\n{error:#?}");
    let help = error.suggestions.iter().any(|s| {
        s.message.contains("`match`")
            && (s.message.contains("`guard let`") || s.message.contains("`if case let`"))
    });
    assert!(help, "{error:#?}");
}

fn accept(body: &str) {
    let source = format!("{TYPES}func run(_ items: [Result<Int, String>]) {{\n{body}\n}}\n");
    let output = check_source("total.finch", source);
    assert!(output.is_ok(), "{body}\n{:#?}", output.diagnostics);
}

#[test]
fn let_refuses_a_case_of_an_optional_or_a_result() {
    reject(
        "let r: Result<Int, String> = .err(\"bad\")\nlet .ok(v) = r\nprint(f\"{v}\")",
        ".ok(v)",
        "`let` pattern does not match `.err(_)`",
    );
    reject(
        "let opt: Int? = nil\nlet .some(x) = opt\nprint(f\"{x}\")",
        ".some(x)",
        "`let` pattern does not match `.none`",
    );
    reject(
        "let opt: Int? = nil\nlet nil = opt",
        "nil",
        "`let` pattern does not match `.some(_)`",
    );
}

#[test]
fn var_refuses_a_pattern_that_can_fail() {
    reject(
        "let opt: Int? = .some(1)\nvar .some(x) = opt\nx += 1\nprint(f\"{x}\")",
        ".some(x)",
        "`var` pattern does not match `.none`",
    );
    reject(
        "var .circle(r) = Shape.circle(1)\nr += 1\nprint(f\"{r}\")",
        ".circle(r)",
        "`var` pattern does not match `.square(_)`",
    );
}

#[test]
fn let_refuses_one_case_of_a_user_enum() {
    reject(
        "let .circle(r) = Shape.circle(1)\nprint(f\"{r}\")",
        ".circle(r)",
        "`let` pattern does not match `.square(_)`",
    );
    reject(
        "let .red = Light.red",
        ".red",
        "`let` pattern does not match `.amber`",
    );
}

#[test]
fn let_refuses_a_literal() {
    reject(
        "let n = 2\nlet 1 = n",
        "1",
        "`let` pattern does not match every `Int`",
    );
    reject(
        "let name = \"a\"\nlet \"b\" = name",
        "\"b\"",
        "`let` pattern does not match every `String`",
    );
    reject(
        "let n = 2\nlet true = n == 2",
        "true",
        "`let` pattern does not match `false`",
    );
    // A tuple of open types has no case to name either.
    reject(
        "let (1, name) = (1, \"a\")\nprint(name)",
        "(1, name)",
        "`let` pattern does not match every `(Int, String)`",
    );
}

#[test]
fn let_refuses_alternatives_that_leave_a_case_out() {
    reject(
        "let .red | .amber = Light.red",
        ".red | .amber",
        "`let` pattern does not match `.green`",
    );
    reject(
        "let n = 2\nlet 1 | 2 = n",
        "1 | 2",
        "`let` pattern does not match every `Int`",
    );
}

#[test]
fn let_refuses_a_case_inside_a_tuple() {
    reject(
        "let pair: (Int?, Int) = (nil, 1)\nlet (.some(a), b) = pair\nprint(f\"{a} {b}\")",
        "(.some(a), b)",
        "`let` pattern does not match `(.none, _)`",
    );
    reject(
        "let pair = (1, Wrapper.value(2, \"two\"), Light.red)\nlet (a, .value(b, _), .green) = pair\nprint(f\"{a} {b}\")",
        "(a, .value(b, _), .green)",
        "`let` pattern does not match `(_, .value(_, _), .red)`",
    );
}

#[test]
fn for_refuses_a_pattern_that_can_fail() {
    reject(
        "for .ok(item) in items { print(f\"{item}\") }",
        ".ok(item)",
        "`for` pattern does not match `.err(_)`",
    );
    reject(
        "for .some(n) in [Optional.some(1), nil] { print(f\"{n}\") }",
        ".some(n)",
        "`for` pattern does not match `.none`",
    );
    reject(
        "for .circle(r) in [Shape.circle(1)] { print(f\"{r}\") }",
        ".circle(r)",
        "`for` pattern does not match `.square(_)`",
    );
    reject(
        "for (1, name) in [(1, \"a\")] { print(name) }",
        "(1, name)",
        "`for` pattern does not match every `(Int, String)`",
    );
    reject(
        "for (i, .ok(item)) in [(1, items[0])] { print(f\"{i} {item}\") }",
        "(i, .ok(item))",
        "`for` pattern does not match `(_, .err(_))`",
    );
    reject(
        "for .red | .green in [Light.red] { print(\"light\") }",
        ".red | .green",
        "`for` pattern does not match `.amber`",
    );
}

#[test]
fn a_pattern_that_covers_its_type_is_accepted() {
    accept("let (a, (b, _)) = (1, (2, 3))\nprint(f\"{a} {b}\")");
    accept("let _ = 12");
    accept("let .value(n, s) = Wrapper.value(4, \"four\")\nprint(f\"{n} {s}\")");
    accept("var .value(m, _) = Wrapper.value(5, \"five\")\nm += 1\nprint(f\"{m}\")");
    accept("let .ok(v) = certain()\nprint(f\"{v}\")");
    accept("let (.value(p, _), q) = (Wrapper.value(10, \"ten\"), 11)\nprint(f\"{p} {q}\")");
    accept("for (i, .value(w, _)) in [(1, Wrapper.value(20, \"x\"))] { print(f\"{i} {w}\") }");
    accept("for .ok(c) in [certain(), certain()] { print(f\"{c}\") }");
    accept("for _ in items { print(\"item\") }");
}

#[test]
fn alternatives_that_cover_every_case_are_accepted() {
    accept("let .red | .amber | .green = Light.amber");
    accept("let .circle(side) | .square(side) = Shape.square(9)\nprint(f\"{side}\")");
    accept("let true | false = items.isEmpty");
    accept("let .some(_) | .none = Optional.some(1)");
    accept("let .ok(_) | .err(_) = items[0]");
    accept("for .circle(k) | .square(k) in [Shape.circle(1), Shape.square(2)] { print(f\"{k}\") }");
}

/// The payload of `Wrap.one` and `Two.item` is declared as an associated
/// type. The check has to read it as the type the implementation gives,
/// at every depth, like the pattern check itself.
const PROJECTED: &str = r#"
trait Source {
    associatedtype Item
    func next() -> Self.Item
}
enum Wrap<S: Source> { case one(S.Item) }
enum Two<S: Source> {
    case item(S.Item)
    case stop
}
enum Light {
    case red
    case amber
    case green
}
struct Fallible { let n: Int }
impl Source for Fallible { func next() -> Result<Int, String> { .err("bad") } }
struct Maybe { let n: Int }
impl Source for Maybe { func next() -> Int? { nil } }
struct Lights { let n: Int }
impl Source for Lights { func next() -> Light { .red } }
struct Endless { let n: Int }
impl Source for Endless { func next() -> Never { while true {} } }
"#;

fn reject_projected(declaration: &str, pattern: &str, message: &str) {
    let source = format!("{PROJECTED}{declaration}\n");
    reject_source(&source, declaration, pattern, message);
}

fn accept_projected(declaration: &str) {
    let source = format!("{PROJECTED}{declaration}\n");
    let output = check_source("total.finch", source);
    assert!(output.is_ok(), "{declaration}\n{:#?}", output.diagnostics);
}

/// These three compiled: the payload type `Fallible.Item` showed no cases,
/// so the nested `.ok(x)` could not be compared and counted as total.
#[test]
fn a_case_under_an_associated_type_payload_is_refused() {
    reject_projected(
        "func run(_ w: Wrap<Fallible>) {\nlet .one(.ok(x)) = w\nprint(f\"{x}\")\n}",
        ".one(.ok(x))",
        "`let` pattern does not match `.one(.err(_))`",
    );
    reject_projected(
        "func run(_ ws: [Wrap<Maybe>]) {\nfor .one(.some(x)) in ws { print(f\"{x}\") }\n}",
        ".one(.some(x))",
        "`for` pattern does not match `.one(.none)`",
    );
    reject_projected(
        "func open<S: Source>(_ w: Wrap<S>) -> Int where S.Item == Result<Int, String> {\n\
         let .one(.ok(x)) = w\nreturn x\n}",
        ".one(.ok(x))",
        "`let` pattern does not match `.one(.err(_))`",
    );
    reject_projected(
        "func run(_ w: Wrap<Fallible>) {\nvar .one(.ok(x)) = w\nx += 1\nprint(f\"{x}\")\n}",
        ".one(.ok(x))",
        "`var` pattern does not match `.one(.err(_))`",
    );
    reject_projected(
        "func run(_ pairs: [(Int, Wrap<Maybe>)]) {\n\
         for (i, .one(.some(x))) in pairs { print(f\"{i} {x}\") }\n}",
        "(i, .one(.some(x)))",
        "`for` pattern does not match `(_, .one(.none))`",
    );
}

/// The message names the case that is missing under the payload, not the
/// case that is written.
#[test]
fn the_missing_case_under_an_associated_type_payload_is_named() {
    reject_projected(
        "func run(_ w: Wrap<Lights>) {\nlet .one(.red) = w\n}",
        ".one(.red)",
        "`let` pattern does not match `.one(.amber)`",
    );
    reject_projected(
        "func run(_ w: Wrap<Lights>) {\nlet .one(.red | .green) = w\n}",
        ".one(.red | .green)",
        "`let` pattern does not match `.one(.amber)`",
    );
    reject_projected(
        "func run(_ t: Two<Lights>) {\nlet .stop = t\n}",
        ".stop",
        "`let` pattern does not match `.item(_)`",
    );
}

#[test]
fn a_total_pattern_under_an_associated_type_payload_is_accepted() {
    accept_projected("func run(_ w: Wrap<Lights>) {\nlet .one(.red | .amber | .green) = w\n}");
    accept_projected("func run(_ w: Wrap<Lights>) {\nlet .one(l) = w\nlet _ = l\n}");
    accept_projected(
        "func run(_ w: Wrap<Maybe>) {\nlet .one(.some(_) | .none) = w\n\
         for .one(.some(_)) | .one(nil) in [w] { print(\"item\") }\n}",
    );
    accept_projected(
        "func open<S: Source>(_ w: Wrap<S>) -> Int where S.Item == Result<Int, Never> {\n\
         let .one(.ok(x)) = w\nreturn x\n}",
    );
    // An associated type that nothing fixes has no cases to miss.
    accept_projected(
        "func keep<S: Source>(_ w: Wrap<S>) -> S.Item {\nlet .one(x) = w\nreturn x\n}",
    );
}

/// `Endless.Item` is `Never`, so `.item` of a `Two<Endless>` has no value
/// and `.stop` is the only case left.
#[test]
fn a_case_whose_associated_type_payload_is_never_has_no_value() {
    accept_projected("func run(_ t: Two<Endless>) {\nlet .stop = t\n}");
    accept_projected(
        "func run(_ ts: [Result<Int, Wrap<Endless>>]) {\nfor .ok(v) in ts { print(f\"{v}\") }\n}",
    );
    reject_projected(
        "func run(_ ts: [Result<Int, Two<Endless>>]) {\nfor .ok(v) in ts { print(f\"{v}\") }\n}",
        ".ok(v)",
        "`for` pattern does not match `.err(_)`",
    );
}

/// `match` counts the cases under such a payload in the same way.
#[test]
fn match_counts_the_cases_under_an_associated_type_payload() {
    let missing = format!(
        "{PROJECTED}func run(_ w: Wrap<Fallible>) -> Int {{\nmatch w {{ case .one(.ok(x)) => x }}\n}}\n"
    );
    let output = check_source("missing.finch", missing);
    let errors: Vec<_> = output
        .diagnostics
        .diagnostics()
        .iter()
        .filter(|d| d.is_error())
        .map(|d| (d.code.map(|c| c.as_str()), d.message.as_str()))
        .collect();
    assert_eq!(
        errors,
        [(
            Some("E0311"),
            "non-exhaustive `match` on `Wrap<Fallible>`: missing pattern `.one(.err(_))`"
        )]
    );
    accept_projected(
        "func run(_ w: Wrap<Fallible>) -> Int {\n\
         match w { case .one(.ok(x)) => x case .one(.err(_)) => 0 }\n}",
    );
    accept_projected("func run(_ t: Two<Endless>) -> Int {\nmatch t { case .stop => 0 }\n}");
}

/// A pattern that already has an error gets that error and no second one.
#[test]
fn a_pattern_with_its_own_error_is_not_reported_twice() {
    let source = format!("{TYPES}func run() {{\nlet .purple = Light.red\n}}\n");
    let output = check_source("unknown.finch", source);
    let codes: Vec<_> = output
        .diagnostics
        .diagnostics()
        .iter()
        .filter(|d| d.is_error())
        .map(|d| d.code.map(|c| c.as_str()))
        .collect();
    assert_eq!(codes, [Some("E0346")]);
}

/// `if`, `guard`, `while` and `match` test the pattern and keep their rules.
#[test]
fn a_pattern_that_is_tested_may_fail() {
    accept("guard case let .ok(v) = items[0] else { return }\nprint(f\"{v}\")");
    accept("if case let .circle(r) = Shape.circle(1) { print(f\"{r}\") }");
    accept("let opt: Int? = nil\nif let x = opt { print(f\"{x}\") }");
    accept("let n = 2\nmatch n { case 1 => print(\"one\") case _ => print(\"other\") }");
}
