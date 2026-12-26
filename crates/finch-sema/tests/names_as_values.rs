//! Errors for names and results that have no value or no complete type. Each
//! points to its cause once and shows the code to write.
#![allow(clippy::expect_used, clippy::panic)]

use finch_sema::check_source;

/// The code, the marked text and the help of every error.
fn errors(source: &str) -> Vec<(String, String, String)> {
    let checked = check_source("names.finch", source);
    checked
        .diagnostics
        .diagnostics()
        .iter()
        .map(|d| {
            let place = d.primary_span().expect("place").range();
            (
                d.code.expect("code").as_str().to_string(),
                source[place].to_string(),
                format!("{d:?}"),
            )
        })
        .collect()
}

fn refused(source: &str, expected: &[(&str, &str, &str)]) {
    let found = errors(source);
    assert_eq!(found.len(), expected.len(), "{source}\n{found:#?}");
    for ((code, place, all), (want, at, text)) in found.iter().zip(expected) {
        assert_eq!((code.as_str(), place.as_str()), (*want, *at), "{source}");
        assert!(all.contains(text), "missing `{text}`\n{source}\n{all}");
    }
}

fn accepted(source: &str) {
    let found = errors(source);
    assert!(found.is_empty(), "{source}\n{found:#?}");
}

#[test]
fn a_use_of_a_local_declaration_is_not_a_second_error() {
    let source = "func helper(_ n: Int) -> Int { n + 1 }
func main() {
    func helper(_ n: Int) -> Int { n * 100 }
    print(helper(2))
}
";
    refused(
        source,
        &[(
            "E0129",
            "func helper",
            "let helper = { (n: Int) -> Int in ... }",
        )],
    );
    accepted(
        "func main() {\n    let helper = { (n: Int) -> Int in n * 100 }\n    print(helper(2))\n}\n",
    );
}

#[test]
fn a_function_that_needs_a_call_shows_the_closure() {
    let shared = "import compress
import http
import strings
struct Order { let size: Int }
impl Order {
    static func parse(_ text: String) -> Order { Order(size: text.count) }
    func grown(by value: Int) -> Int { self.size + value }
}
func double(_ n: Int) -> Int { n * 2 }
func double(_ n: Int, times: Int) -> Int { n * times }
";
    for (body, code, place, help) in [
        (
            "print([\"1\"].map(compress.gzipString).count)",
            "E0357",
            "compress.gzipString",
            "`{ text in compress.gzipString(text) }`",
        ),
        (
            "let f = compress.gzipString(_:)",
            "E0357",
            "compress.gzipString(_:)",
            "`{ text in compress.gzipString(text) }`",
        ),
        (
            "let f = http.isToken(_:)",
            "E0357",
            "http.isToken(_:)",
            "write `http.isToken`",
        ),
        (
            "print([\"a\"].map(Order.parse).count)",
            "E0357",
            "Order.parse",
            "`{ text in Order.parse(text) }`",
        ),
        (
            "let f: (String) -> Order = Order.parse(_:)",
            "E0357",
            "Order.parse(_:)",
            "`{ text in Order.parse(text) }`",
        ),
        (
            "let f = Order.grown",
            "E0357",
            "Order.grown",
            "`{ receiver, value in receiver.grown(by: value) }`",
        ),
        (
            "print([1].map(double).count)",
            "E0357",
            "double",
            "write `double(_:)`",
        ),
        (
            "let f = Order.missing",
            "E0337",
            "missing",
            "type `Order` has no",
        ),
        (
            "let f = strings.missing",
            "E0337",
            "missing",
            "module `strings` has no",
        ),
        ("let f = Order", "E0359", "Order", "found a type"),
        ("let f = strings", "E0359", "strings", "found a module"),
    ] {
        let source = format!("{shared}func main() {{\n    {body}\n}}\n");
        refused(&source, &[(code, place, help)]);
    }
    accepted(&format!(
        "{shared}func main() {{
    let a = [\"1\"].map {{ text in compress.gzipString(text) }}
    let b = [\"1\"].map(http.isToken)
    let c = [\"a\"].map {{ text in Order.parse(text) }}
    let d = [Order(size: 1)].map {{ value in value.grown(by: 2) }}
    let e = [1].map(double(_:))
    [1].forEach(print(_:))
    let strings = Order(size: 3)
    print(a.count + b.count + c.count + d.count + e.count + strings.size)
}}
"
    ));
}

const LOAD: &str = "func load(_ n: Int) -> Result<Int, String> { .ok(n) }\n";

#[test]
fn a_question_mark_asks_for_the_result_type_of_its_closure() {
    for (body, place, help) in [
        (
            "let all = [1].map { n in\n        let value = load(n)?\n        return .ok(value)\n    }\n    print(all.count)",
            "load(n)?",
            "`{ n -> Result<Int, String> in ... }`",
        ),
        (
            "let all = [1].map { n in\n        par let value = load(n)?\n        return .ok(value)\n    }",
            "?",
            "`{ n -> Result<Int, String> in ... }`",
        ),
        (
            "let run = { load(1)? }",
            "load(1)?",
            "`{ () -> Result<Int, String> in ... }`",
        ),
        (
            "let run = { (n: Int) in load(n)? }",
            "load(n)?",
            "`{ (n: Int) -> Result<Int, String> in ... }`",
        ),
    ] {
        let source = format!("{LOAD}func main() {{\n    {body}\n}}\n");
        refused(&source, &[("E0361", place, help)]);
    }
    refused(
        &format!("{LOAD}func main() -> Void {{ let n = load(1)? }}\n"),
        &[("E0361", "load(1)?", "in a function returning `Void`")],
    );
    accepted(&format!(
        "{LOAD}func main() {{
    let all = [1].map {{ n -> Result<Int, String> in
        let value = load(n)?
        return .ok(value)
    }}
    let more: [Result<Int, String>] = [1].map {{ n in .ok(load(n)? + 1) }}
    let run = {{ () -> Result<Int, String> in .ok(load(1)?) }}
    print(all.count + more.count)
    print(run().isOk)
}}
"
    ));
}

const TWO: &str = "enum Two<A, B> {
    case a(A)
    case b(B)
    case none
}
func pick<T>(_ r: Result<T, String>) -> Bool { r.isOk }
";

#[test]
fn an_enum_case_reports_a_type_that_nothing_sets() {
    for (body, place, help) in [
        (
            "print(Result.ok(1).isOk)",
            "Result.ok(1)",
            "`Result<Int, E>.ok`",
        ),
        (
            "let r = Result.err(\"x\")",
            "Result.err(\"x\")",
            "`Result<T, String>.err`",
        ),
        ("let t = Two.a(3)", "Two.a(3)", "`Two<Int, B>.a`"),
        ("let t = Two.none", "Two.none", "`Two<A, B>.none`"),
        (
            "let o = Optional.none",
            "Optional.none",
            "`Optional<T>.none`",
        ),
        (
            "print(pick(Result.ok(1)))",
            "Result.ok(1)",
            "`Result<Int, E>.ok`",
        ),
        (
            "let l = [Result.ok(1), .err(\"s\")]",
            "Result.ok(1)",
            "`Result<Int, E>.ok`",
        ),
        (
            "let l = [1].map { x in\n        if x == 1 { return Result.err(\"one\") }\n        return .ok(x)\n    }",
            "Result.err(\"one\")",
            "`Result<T, String>.err`",
        ),
    ] {
        let source = format!("{TWO}func main() {{\n    {body}\n}}\n");
        refused(&source, &[("E0367", place, help)]);
    }
    // The argument has the error. The open type follows from it.
    refused(
        "func main() { let r = Optional.some(missing) }\n",
        &[("E0337", "missing", "")],
    );
    accepted(&format!(
        "{TWO}func give() -> Result<Int, String> {{ Result.ok(4) }}
func main() {{
    let r: Result<Int, String> = Result.ok(1)
    let t: Two<Int, String> = Two.a(3)
    let u: Two<Int, String> = Two.none
    let v = Two<Int, String>.none
    let o: Int? = Optional.none
    let p = Optional<Int>.none
    let s = Optional.some(3)
    print(give().isOk && r.isOk && o == nil && p == nil && s == .some(3))
}}
"
    ));
}

#[test]
fn the_payload_of_an_open_case_sets_its_type() {
    refused(
        "func main() {
    let a = Optional.some(match 1 { case 0 => \"a\" case _ => 2 })
    print(a ?? \"\")
}
",
        &[("E0371", "2", "expected `String`, found `Int`")],
    );
}

#[test]
fn a_written_type_needs_all_its_arguments() {
    for (declaration, name, form) in [
        (
            "func f() { let a: Result<Int, TimeoutError> = .ok(1) }",
            "TimeoutError",
            "TimeoutError<E>",
        ),
        (
            "func f(_ e: TimeoutError) {}",
            "TimeoutError",
            "TimeoutError<E>",
        ),
        (
            "func f() -> [TimeoutError] { [] }",
            "TimeoutError",
            "TimeoutError<E>",
        ),
        (
            "struct S { let e: TimeoutError? }",
            "TimeoutError",
            "TimeoutError<E>",
        ),
        (
            "class S { var e: TimeoutError }",
            "TimeoutError",
            "TimeoutError<E>",
        ),
        (
            "enum S { case late(TimeoutError) }",
            "TimeoutError",
            "TimeoutError<E>",
        ),
        (
            "typealias Late = TimeoutError",
            "TimeoutError",
            "TimeoutError<E>",
        ),
        (
            "trait Named {}\nimpl Named for TimeoutError {}",
            "TimeoutError",
            "TimeoutError<E>",
        ),
        (
            "func f() { let g = { (e: TimeoutError) in 1 } }",
            "TimeoutError",
            "TimeoutError<E>",
        ),
        (
            "func g<T>() {}\nfunc f() { g<TimeoutError>() }",
            "TimeoutError",
            "TimeoutError<E>",
        ),
        (
            "func f(_ g: (TimeoutError) -> Int) {}",
            "TimeoutError",
            "TimeoutError<E>",
        ),
        (
            "func f(_ e: tasks.TimeoutError) {}",
            "TimeoutError",
            "TimeoutError<E>",
        ),
        (
            "func f(_ e: TimeoutError<Int, Int>) {}",
            "TimeoutError<Int, Int>",
            "TimeoutError<E>",
        ),
        ("func f(_ m: Mutex) {}", "Mutex", "Mutex<T>"),
        ("func f(_ r: Result<Int>) {}", "Result<Int>", "Result<T, E>"),
        (
            "func f(_ r: Dictionary) {}",
            "Dictionary",
            "Dictionary<K, V>",
        ),
        (
            "struct Box<Item> { let i: Item }\nfunc f(_ b: Box) {}",
            "Box",
            "Box<Item>",
        ),
        ("func f(_ n: Int<Int>) {}", "Int<Int>", "`Int`"),
        ("func f<T>(_ n: T<Int>) {}", "T<Int>", "`T`"),
    ] {
        let source = format!("import tasks\n{declaration}\n");
        let found = errors(&source);
        let [(code, place, all)] = found.as_slice() else {
            panic!("{source}\n{found:#?}");
        };
        assert_eq!(code, "E0367", "{source}");
        assert_eq!(place, name, "{source}");
        assert!(
            all.contains("write ") && all.contains(form),
            "{source}\n{all}"
        );
    }
    accepted(
        "import tasks
struct Box<Item> { let i: Item }
typealias Late = TimeoutError<String>
func f(_ e: tasks.TimeoutError<Never>, _ b: Box<Late>) {}
func main() { let a: Result<Int, TimeoutError<String>> = .ok(1) }
",
    );
}
