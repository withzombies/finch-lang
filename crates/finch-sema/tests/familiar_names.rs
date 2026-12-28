//! Names from other languages get an error that shows the Finch spelling.
//! Every row pairs the unfamiliar program with its suggested replacement.

use finch_sema::check_source;

/// The part of a suggestion to find, the rejected body and the accepted one.
const BODIES: &[(&str, &str, &str)] = &[
    (
        "Write `.some(value)`",
        "let a: Int? = 1",
        "let a: Int? = .some(1)",
    ),
    (
        "unwrap it with",
        "let a: Int = [1].first",
        "let a: Int = [1].first ?? 0",
    ),
    (
        "write `.some(value)`",
        "let a: String? = String?.some(\"x\")",
        "let a: String? = .some(\"x\")",
    ),
    (
        "\"ab\".repeating(2)",
        "let a = String.repeating(\"ab\", count: 2)",
        "let a = \"ab\".repeating(2)",
    ),
    (
        "(0..<count).stream().map",
        "let a = Array(repeating: 0, count: 3)",
        "let count = 3\nlet value = 0\nlet a = (0..<count).stream().map { _ in value }.toArray()",
    ),
    (
        "`while` loop",
        "for i in stride(from: 0, to: 9, by: 2) { print(1) }",
        "var i = 0\nwhile i < 9 { i += 2 }",
    ),
    ("Float64(value)", "let a = Double(1)", "let a = Float64(1)"),
    ("`value.count`", "let a = len([1])", "let a = [1].count"),
    ("`print(value)`", "println(1)", "print(1)"),
    ("import `strings`", "let a = Int.parse(\"1\")", "let a = 1"),
    (
        "`if ok { a } else { b }`",
        "let a = 1 ? 2 : 3",
        "let a = if 1 > 0 { 2 } else { 3 }",
    ),
    (
        "`match value",
        "switch 1 { case 1: print(1) }",
        "match 1 { case 1 => 1 case _ => 0 }",
    ),
    ("use `nil`", "let a: Int? = null", "let a: Int? = nil"),
    (
        "put it in braces",
        "match pair() { case .some(_) => return\ncase nil => print(1) }",
        "match pair() { case .some(_) => { return } case nil => print(1) }",
    ),
    (
        "put it in braces",
        "var a = 1\nmatch pair() { case .some(_) => a = 2 case nil => print(a) }",
        "var a = 1\nmatch pair() { case .some(_) => { a = 2 } case nil => print(a) }",
    ),
    (
        "only the condition",
        "precondition(1 > 2, \"reason\")",
        "precondition(1 > 2)",
    ),
    (
        "print one value",
        "print(1, 2)",
        "let a = 1\nlet b = 2\nprint(f\"{a} {b}\")",
    ),
    (
        "name the result with its type",
        "let a = json.decode(\"1\").mapError { _ in 1 }\nprint(a.isOk)",
        "let text = \"1\"\nlet a: Result<Int, JsonError> = json.decode(text)\nprint(a.mapError { _ in 1 }.isOk)",
    ),
    ("use `self`", "print(this)", "print(1)"),
    (
        "Use `par let`",
        "let a = await work()",
        "par let a = work()\nprint(a)",
    ),
    (
        "use `Float64`",
        "let a: Double = 1.0",
        "let a: Float64 = 1.0",
    ),
    (
        "[Key: Value]",
        "let a: HashMap<String, Int> = [:]",
        "let a: [String: Int] = [:]",
    ),
    (
        "items.appending(value)",
        "var a = [1]\na.append(2)",
        "var a = [1]\na = a.appending(2)",
    ),
    (
        "items.inserting(value, at: index)",
        "var a = [1]\na.insert(2, at: 0)",
        "var a = [1]\na = a.inserting(2, at: 0)",
    ),
    (
        "items.removing(at: index)",
        "var a = [1]\na.remove(at: 0)",
        "var a = [1]\na = a.removing(at: 0)",
    ),
    (
        "items.removingLast()",
        "var a = [1]\na.removeLast()",
        "var a = [1]\nlet b = a.last\na = a.removingLast()",
    ),
    (
        "items.removingFirst()",
        "var a = [1]\na.removeFirst()",
        "var a = [1]\nlet b = a.first\na = a.removingFirst()",
    ),
    (
        "items.sorted()",
        "var a = [1]\na.sort()",
        "var a = [1]\na = a.sorted()",
    ),
    (
        "items.reversed()",
        "var a = [1]\na.reverse()",
        "var a = [1]\na = a.reversed()",
    ),
    (
        "items.join(",
        "let a = [\"x\"].joined(separator: \",\")",
        "let a = [\"x\"].join(\", \")",
    ),
    (
        "table.removing(key)",
        "var a = [\"x\": 1]\na.removeValue(forKey: \"x\")",
        "var a = [\"x\": 1]\na = a.removing(\"x\")",
    ),
    (
        "`table[key] = value`",
        "var a = [\"x\": 1]\na.updateValue(2, forKey: \"x\")",
        "var a = [\"x\": 1]\na[\"x\"] = 2",
    ),
    (
        "members.inserting(value)",
        "var a = Set.from([1])\na.insert(2)",
        "var a = Set.from([1])\na = a.inserting(2)",
    ),
    (
        "members.removing(value)",
        "var a = Set.from([1])\na.remove(1)",
        "var a = Set.from([1])\na = a.removing(1)",
    ),
    (
        "`text += \"more\"`",
        "var a = \"x\"\na.append(\"y\")",
        "var a = \"x\"\na += \"more\"",
    ),
    (
        "text.hasPrefix",
        "let a = \"x\".startsWith(\"x\")",
        "let a = \"x\".hasPrefix(\"a\")",
    ),
    (
        "text.hasSuffix",
        "let a = \"x\".endsWith(\"x\")",
        "let a = \"x\".hasSuffix(\"a\")",
    ),
    (
        "text.trimmed()",
        "let a = \"x\".trim()",
        "let a = \"x\".trimmed()",
    ),
    (
        "text.uppercased()",
        "let a = \"x\".toUpperCase()",
        "let a = \"x\".uppercased()",
    ),
    (
        "text.lowercased()",
        "let a = \"x\".toLowerCase()",
        "let a = \"x\".lowercased()",
    ),
    (
        "text.replacing(\"a\", with: \"b\")",
        "let a = \"x\".replace(\"x\", \"y\")",
        "let a = \"x\".replacing(\"a\", with: \"b\")",
    ),
    ("use `count`", "let a = [1].length", "let a = [1].count"),
    (
        "text.utf8.count",
        "let a = \"x\".length",
        "let a = \"x\".count + \"x\".utf8.count",
    ),
    // `let` in a condition takes only names, `_` and tuples of them.
    (
        "write `case let .some((1, name)) = value`",
        "if let (1, b) = pair() { print(b) }",
        "if case let .some((1, b)) = pair() { print(b) }",
    ),
    (
        "write `case let .ok(item) = value`",
        "let r: Result<Int, String> = .ok(1)\nif let .ok(a) = r { print(a) }",
        "let r: Result<Int, String> = .ok(1)\nif case let .ok(a) = r { print(a) }",
    ),
    (
        "write `value != nil`",
        "if let _ = pair() { print(1) }",
        "if pair() != nil { print(1) }",
    ),
    (
        "write `let (a, b) = value`",
        "if let (a, b) { print(1) }",
        "if let (a, b) = pair() { print(a + b) }",
    ),
    (
        "as in `let a = x, let b = y`",
        "let x: Int? = nil\nlet y: Int? = nil\nif let (a, b) = (x, y) { print(1) }",
        "let x: Int? = nil\nlet y: Int? = nil\nif let a = x, let b = y { print(a + b) }",
    ),
    (
        "Use a `let` statement",
        "if let (a, b) = (1, 2) { print(1) }",
        "let (a, b) = (1, 2)\nprint(a + b)",
    ),
];

/// The same for whole declarations.
const DECLARATIONS: &[(&str, &str, &str)] = &[
    (
        "return `Result<T, E>`",
        "func load() throws -> Int { 1 }",
        "func load() -> Result<Int, String> { .ok(1) }",
    ),
    (
        "any function can wait",
        "func load() async -> Int { 1 }",
        "func load() -> Int { 1 }",
    ),
    (
        "self.copy(field: value)",
        "struct P { let field: Int }\nimpl P { mutating func inc() -> Int { 1 } }",
        "struct P { let field: Int }\nimpl P { func inc() -> P { self.copy(field: 1) } }",
    ),
    (
        "read its fields",
        "struct P { let x: Int }\nfunc f(_ p: P?) { if let P(x: a) = p { print(1) } }",
        "struct P { let x: Int }\nfunc f(_ p: P?) { if let p { print(p.x) } }",
    ),
    (
        "outside the `impl`",
        "struct P { let x: Int }\nimpl P { typealias T = Int }",
        "typealias T = Int\nstruct P { let x: T }",
    ),
    (
        "from a `static func`",
        "func one() -> Int { 1 }\nstruct P { let x: [Int: Int] = [1: one()] }",
        "struct P { let x: [Int: Int] }\nimpl P { static func empty() -> P { P(x: [:]) } }",
    ),
    (
        "make the parameter required",
        "func one() -> Int { 1 }\nfunc f(_ x: [Int: Int] = [1: one()]) -> Int { 1 }",
        "func f(_ x: [Int: Int]) -> Int { 1 }\nfunc f() -> Int { f([:]) }",
    ),
    (
        "((Input) -> Output) & Send",
        "struct H { let f: () -> Int }\nfunc make() -> H { H(f: { 1 }) }\nfunc call(_ h: H) -> Int { 1 }\nfunc go() { let h = make()\npar let a = call(h)\nprint(a) }",
        "struct H { let f: (() -> Int) & Send }\nfunc make() -> H { H(f: { 1 }) }\nfunc call(_ h: H) -> Int { 1 }\nfunc go() { let h = make()\npar let a = call(h)\nprint(a) }",
    ),
    (
        "use `trait`",
        "protocol Named { }",
        "trait Named { func name() -> String }",
    ),
    (
        "impl Type { ... }",
        "struct P { let x: Int }\nextension P { }",
        "struct P { let x: Int }\nimpl P { func y() -> Int { self.x } }",
    ),
    (
        "use `func`",
        "def f() -> Int { 1 }",
        "func f() -> Int { 1 }",
    ),
];

/// Describe what is wrong with a row, if anything.
fn problem(hint: &str, wrong: &str, right: &str) -> Option<String> {
    let output = check_source("familiar.finch", wrong);
    let messages: Vec<_> = output
        .diagnostics
        .diagnostics()
        .iter()
        .map(|d| {
            (
                &d.message,
                d.suggestions.iter().map(|s| &s.message).collect::<Vec<_>>(),
            )
        })
        .collect();
    if !messages
        .iter()
        .any(|(_, hints)| hints.iter().any(|text| text.contains(hint)))
    {
        return Some(format!("no `{hint}` for:\n{wrong}\n{messages:#?}"));
    }
    let output = check_source("finch.finch", right);
    let messages: Vec<_> = output
        .diagnostics
        .diagnostics()
        .iter()
        .map(|d| &d.message)
        .collect();
    (!output.is_ok()).then(|| format!("rejected replacement:\n{right}\n{messages:#?}"))
}

#[test]
fn every_hint_names_a_spelling_that_compiles() {
    let setup =
        "import json\nfunc pair() -> (Int, Int)? { .some((1, 2)) }\nfunc work() -> Int { 1 }\n";
    let body = |text: &str| format!("{setup}func main() {{\n{text}\n}}\n");
    let mut problems = Vec::new();
    for (hint, wrong, right) in BODIES {
        problems.extend(problem(hint, &body(wrong), &body(right)));
    }
    let whole = |text: &str| format!("{text}\nfunc main() {{ }}\n");
    for (hint, wrong, right) in DECLARATIONS {
        problems.extend(problem(hint, &whole(wrong), &whole(right)));
    }
    assert!(problems.is_empty(), "{}", problems.join("\n\n"));
}

#[test]
fn a_familiar_marker_reports_one_error() {
    for source in [
        // The unknown name explains why `print` cannot infer its type.
        "func main() { print(missing) }",
        "func main() { let a = missing()\nprint(a) }",
        "func f(_ x: Int?) -> Int { match x { case .some(n) => return n case nil => 0 } }\nfunc main() { print(f(nil)) }",
        "func load() async -> Int { 1 }\nfunc main() { print(load()) }",
        "struct P { let x: Int }\nimpl P { mutating func y() -> Int { self.x } }\nfunc main() { print(P(x: 1).y()) }",
        "func pair() -> (Int, Int)? { nil }\nfunc main() { if let (a, 2) = pair() { print(a) } }",
        "func pair() -> (Int, Int)? { nil }\nfunc main() { if let (a, 1 | 2) = pair() { print(a) } }",
        "func pair() -> (Int, Int)? { nil }\nfunc main() { guard let _ = pair() else { return } }",
        "func pair() -> (Int, Int)? { nil }\nfunc main() { while let (a, b) { print(a) } }",
        "func pair() -> (Int, Int)? { nil }\nfunc main() { while let (a, b): (Int, Int) { print(a) } }",
        "func f(_ r: Result<Int, String>) { if let .ok(a) = r { print(a) } }\nfunc main() { }",
        "enum Way { case left(Int) }\nfunc f(_ w: Way) { if let Way.left(a) = w { print(a) } }\nfunc main() { }",
        "struct P { let x: Int? }\nfunc f(_ p: P) { if let p.x { print(1) } }\nfunc main() { }",
        "struct P { let x: Int }\nfunc f(_ p: P?) { if let P(x: a) = p { print(1) } }\nfunc main() { }",
        "func f(_ x: Int?, _ y: Int?) { if let (a, b) = (x, y) { print(1) } }\nfunc main() { }",
        "func pair() -> (Int, Int)? { nil }\nfunc main() { if let (a, b, c) = pair() { print(a) } }",
        "func pair() -> (Int, Int)? { nil }\nfunc main() { if let (a, a) = pair() { print(a) } }",
        "func pair() -> (Int, Int)? { nil }\nfunc main() { if let (a, b): (Int, String) = pair() { print(a) } }",
        "func one() -> Int? { nil }\nfunc main() { if let (a, b) = one() { print(a) } }",
    ] {
        let output = check_source("markers.finch", source);
        assert_eq!(
            output.diagnostics.diagnostics().len(),
            1,
            "{source}\n{:#?}",
            output.diagnostics.diagnostics()
        );
    }
}

#[test]
fn self_takes_a_format_conversion() {
    let output = check_source(
        "conversion.finch",
        "struct P: Debug { let x: Int }\nimpl P { func show() -> String { f\"{self!r}\" } }\nfunc main() { print(P(x: 1).show()) }",
    );
    assert!(output.is_ok(), "{:#?}", output.diagnostics.diagnostics());
}

/// The advice for `print`, `assert` and `precondition` belongs to the
/// functions of the prelude. A program's own function of that name takes
/// what it declares, and a wrong call of it is told only that.
#[test]
fn a_function_of_the_program_gets_no_advice_for_the_prelude() {
    let own =
        "func print(_ a: Int, to b: Int) { }\nfunc assert(_ a: Bool, because b: String) { }\n";
    let accepted =
        format!("{own}func main() {{ print(1, to: 2)\nassert(true, because: \"x\") }}\n");
    let output = check_source("own.finch", &accepted);
    assert!(output.is_ok(), "{:#?}", output.diagnostics.diagnostics());

    for (call, at) in [
        ("print(1, 2)", "print(1, 2)"),
        ("assert(true, \"x\")", "assert(true, \"x\")"),
    ] {
        let source = format!("{own}func main() {{ {call} }}\n");
        let output = check_source("own.finch", &source);
        let [error] = output.diagnostics.diagnostics() else {
            panic!("{call}\n{:#?}", output.diagnostics.diagnostics());
        };
        assert_eq!(error.code.map(|c| c.to_string()).as_deref(), Some("E0236"));
        let place = error.primary_span().and_then(|s| source.get(s.range()));
        assert_eq!(place, Some(at), "{call}: {}", error.message);
        let advice: Vec<_> = error.suggestions.iter().map(|s| &s.message).collect();
        assert!(
            !advice.iter().any(|text| text.contains("print one value")
                || text.contains("only the condition")),
            "{call}: {advice:#?}"
        );
    }
}

/// A condition passes its type on. It does not wrap a value or change its type.
#[test]
fn a_typed_condition_still_needs_an_optional_of_that_type() {
    for (condition, message) in [
        ("let x: String = a", "expected `String`, found `Int`"),
        ("let x: Int = b", "requires an optional `T?`, found `Int`"),
        ("let x: Int = 5", "requires an optional `T?`, found `Int`"),
        ("let x: String = first([1])", "`Int`"),
        ("let x = make()", "cannot infer generic type parameter `T`"),
    ] {
        let source = format!(
            "func first<T>(_ items: [T]) -> T? {{ items.first }}\nfunc make<T>() -> T? {{ nil }}\nfunc f(a: Int?, b: Int) {{ if {condition} {{ print(1) }} }}\nfunc main() {{}}"
        );
        let output = check_source("typed.finch", source.as_str());
        let errors = output.diagnostics.diagnostics();
        assert_eq!(errors.len(), 1, "{condition}\n{errors:#?}");
        assert!(
            errors[0].message.contains(message)
                || errors[0].labels.iter().any(|label| {
                    label
                        .message
                        .as_deref()
                        .is_some_and(|text| text.contains(message))
                }),
            "{condition}\n{errors:#?}"
        );
    }
}
