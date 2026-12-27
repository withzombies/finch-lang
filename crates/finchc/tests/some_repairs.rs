//! `finchc lint --fix` puts `.some(...)` around a value where an optional is
//! expected, in a file that does not compile yet.
#![allow(clippy::expect_used, clippy::unwrap_used)]

use std::fs;
use std::process::{Command, Output};

struct Demo(tempfile::TempDir);

impl Demo {
    fn new(source: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("demo.finch"), source).unwrap();
        Self(dir)
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_finchc"))
            .current_dir(self.0.path())
            .args(args)
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    }

    fn text(&self) -> String {
        fs::read_to_string(self.0.path().join("demo.finch")).unwrap()
    }

    /// Fix the file twice. The second run has nothing left to do.
    fn fix(&self) -> String {
        let out = self.run(&["lint", "--fix", "demo.finch"]);
        assert!(out.status.success(), "{}\n{}", self.text(), err(&out));
        let fixed = self.text();
        let again = self.run(&["lint", "--fix", "demo.finch"]);
        assert!(again.status.success(), "{}", err(&again));
        assert_eq!(self.text(), fixed);
        fixed
    }
}

fn err(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The error stays an error until the edit is made. The edit is exactly this.
fn repairs(before: &str, after: &str) {
    let demo = Demo::new(before);
    assert!(
        !demo.run(&["check", "demo.finch"]).status.success(),
        "{before}"
    );
    let preview = demo.run(&["lint", "--dry-run", "demo.finch"]);
    assert!(preview.status.success(), "{before}\n{}", err(&preview));
    assert!(err(&preview).contains(".some("), "{}", err(&preview));
    assert_eq!(demo.text(), before);
    assert_eq!(demo.fix(), after);
}

/// No edit exists, so the file stays as it is.
fn refuses(source: &str, help: &str) {
    let demo = Demo::new(source);
    let out = demo.run(&["lint", "--fix", "demo.finch"]);
    assert!(!out.status.success(), "{source}");
    assert!(err(&out).contains(help), "{source}\n{}", err(&out));
    assert!(err(&out).contains("No fixes written"), "{}", err(&out));
    assert_eq!(demo.text(), source);
}

const TYPES: &str = r#"enum Side { case left case right(Int) }
struct User { let age: Int?
    let name: String }
func take(_ n: Int?, label: String? = nil) { print(n.isSome && label.isSome) }
func main() { }
"#;

fn piece(before: &str, after: &str) {
    repairs(&format!("{TYPES}{before}\n"), &format!("{TYPES}{after}\n"));
}

#[test]
fn every_position_gets_the_exact_edit() {
    for (before, after) in [
        (
            "func f() -> Int? { return 3 }",
            "func f() -> Int? { return .some(3) }",
        ),
        ("func f() -> Int? { 3 }", "func f() -> Int? { .some(3) }"),
        (
            "func f() -> UInt8? { 255 }",
            "func f() -> UInt8? { .some(255) }",
        ),
        (
            "func f(_ n: Int) -> Int? {\n    let twice = n * 2\n    twice\n}",
            "func f(_ n: Int) -> Int? {\n    let twice = n * 2\n    return .some(twice)\n}",
        ),
        (
            "func f(_ n: Int) -> Int? { if n > 1 { n } else { n + 1 } }",
            "func f(_ n: Int) -> Int? { if n > 1 { .some(n) } else { .some(n + 1) } }",
        ),
        (
            "func f(_ n: Int) -> Int? { match n { case 1 => 5 case 2 => nil case _ => n } }",
            "func f(_ n: Int) -> Int? { match n { case 1 => .some(5) case 2 => nil case _ => .some(n) } }",
        ),
        (
            "func f(_ n: Int) -> Int? {\n    match n {\n        case 1 => {\n            print(\"one\")\n            n\n        }\n        case _ => nil\n    }\n}",
            "func f(_ n: Int) -> Int? {\n    match n {\n        case 1 => {\n            print(\"one\")\n            Optional.some(n)\n        }\n        case _ => nil\n    }\n}",
        ),
        (
            "func f() -> [Int?] { [1].map { n in n } }",
            "func f() -> [Int?] { [1].map { n in .some(n) } }",
        ),
        (
            "func f(_ n: Int) { take(n, label: f\"{n}\") }",
            "func f(_ n: Int) { take(.some(n), label: .some(f\"{n}\")) }",
        ),
        (
            "func f(_ n: Int) -> User { User(age: n, name: \"a\") }",
            "func f(_ n: Int) -> User { User(age: .some(n), name: \"a\") }",
        ),
        (
            "func f(_ user: User) -> User { user.copy(age: 4) }",
            "func f(_ user: User) -> User { user.copy(age: .some(4)) }",
        ),
        (
            "func f() { var n: Int? = nil\n    n = 4\n    take(n) }",
            "func f() { var n: Int? = nil\n    n = .some(4)\n    take(n) }",
        ),
        (
            "func f() { let n: Int? = 4\n    take(n) }",
            "func f() { let n: Int? = .some(4)\n    take(n) }",
        ),
        (
            "func f() -> [Int?] { [nil, 2, .some(3)] }",
            "func f() -> [Int?] { [nil, .some(2), .some(3)] }",
        ),
        (
            "func f() -> [String: Int?] { [\"a\": 2] }",
            "func f() -> [String: Int?] { [\"a\": .some(2)] }",
        ),
        (
            "func f(_ n: Int) -> Result<Int?, String> { .ok(n) }",
            "func f(_ n: Int) -> Result<Int?, String> { .ok(.some(n)) }",
        ),
        (
            "func f(_ n: Int) -> (Int?, String, Side?) { (n, \"a\", nil) }",
            "func f(_ n: Int) -> (Int?, String, Side?) { (.some(n), \"a\", nil) }",
        ),
        (
            "func f() -> Side? { .left }",
            "func f() -> Side? { .some(.left) }",
        ),
        (
            "func f() -> Side? { return .right(2) }",
            "func f() -> Side? { return .some(.right(2)) }",
        ),
    ] {
        piece(before, after);
    }
}

#[test]
fn comments_line_breaks_and_strings_stay_as_they_are() {
    piece(
        "func f(_ n: Int) -> Int? {\n    return n + // first\n        /* second */ 2 // third\n}",
        "func f(_ n: Int) -> Int? {\n    return .some(n + // first\n        /* second */ 2) // third\n}",
    );
    piece(
        "func g(_ n: Int?) -> Int { n.unwrapOr(0) }\nfunc f(_ n: Int) { print(f\"é {g(n)} {n}\") }",
        "func g(_ n: Int?) -> Int { n.unwrapOr(0) }\nfunc f(_ n: Int) { print(f\"é {g(.some(n))} {n}\") }",
    );
    let before = format!("{TYPES}func f(_ n: Int) -> Int? {{\n    return n\n}}\n");
    let after = before.replace("return n", "return .some(n)");
    repairs(&before.replace('\n', "\r\n"), &after.replace('\n', "\r\n"));
}

#[test]
fn nested_repairs_and_rules_run_one_after_the_other() {
    // The inner argument, the outer one, and then the ordinary rules.
    piece(
        "func up(_ n: Int?) -> Int { n.unwrapOr(0) }\nfunc f(_ n: Int) -> Int? {\n    var m = up(up(n))\n    return m\n}",
        "func up(_ n: Int?) -> Int { n.unwrapOr(0) }\nfunc f(_ n: Int) -> Int? {\n    let m = up(.some(up(.some(n))))\n    return .some(m)\n}",
    );
}

#[test]
fn another_error_stays_and_the_repairs_are_written() {
    let source = format!("{TYPES}func f() -> Int? {{ return 3 }}\nfunc g() {{ print(missing) }}\n");
    let demo = Demo::new(&source);
    let preview = demo.run(&["lint", "--dry-run", "demo.finch"]);
    assert_eq!(preview.status.code(), Some(1));
    assert!(
        err(&preview).contains("return .some(3)"),
        "{}",
        err(&preview)
    );
    assert_eq!(demo.text(), source);
    let out = demo.run(&["lint", "--fix", "demo.finch"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(err(&out).contains("these errors remain"), "{}", err(&out));
    assert!(err(&out).contains("missing"), "{}", err(&out));
    let fixed = source.replace("return 3", "return .some(3)");
    assert_eq!(demo.text(), fixed);
    assert!(!demo.run(&["lint", "--fix", "demo.finch"]).status.success());
    assert_eq!(demo.text(), fixed);
}

#[test]
fn a_second_meaning_or_another_type_gets_no_edit() {
    for (source, help) in [
        (
            "func f(_ n: Int?) -> Int?? { return n }",
            "this is an optional already",
        ),
        ("func f(_ n: Int) -> Int?? { return n }", "expected `Int??`"),
        ("func f() -> UInt8? { return 256 }", "expected `UInt8?`"),
        (
            "func f() -> (Int?, Int) { (3, \"a\") }",
            "expected `(Int?, Int)`",
        ),
        ("func f() -> String? { return 3 }", "expected `String?`"),
        ("func f() -> Side? { .up }", "has no case `.up`"),
        ("func f(_ n: Int?) -> Bool { n == 3 }", "Unwrap it first"),
        ("func f(_ n: Int?) -> Bool { 3 != n }", "Unwrap it first"),
        (
            "func f(_ s: Side?) -> Bool { s == .left }",
            "Unwrap it first",
        ),
    ] {
        refuses(&format!("{TYPES}{source}\n"), help);
    }
}

#[test]
fn a_package_with_several_modules_is_repaired_together() {
    let demo = Demo::new("import shapes\nfunc main() { shapes.show(2) }\n");
    fs::create_dir(demo.0.path().join("shapes")).unwrap();
    let shapes = demo.0.path().join("shapes/shapes.finch");
    let source = "pub func show(_ n: Int?) { print(n.isSome) }\npub func one() -> Int? { 1 }\n";
    fs::write(&shapes, source).unwrap();
    let out = demo.run(&["lint", "--fix", "."]);
    assert!(out.status.success(), "{}", err(&out));
    assert!(demo.text().contains("shapes.show(.some(2))"));
    let after = fs::read_to_string(&shapes).unwrap();
    assert!(after.contains("{ .some(1) }"), "{after}");
}

/// Every form that the help shows is a program today.
#[test]
fn the_help_for_a_comparison_shows_code_that_compiles() {
    for (condition, shown) in [
        ("n == 3", ["guard let n else", "if let n, n == 3 {"]),
        ("3 == n", ["guard let n else", "if let n, n == 3 {"]),
        (
            "user.age != 3",
            [
                "guard let age = user.age else",
                "if let age = user.age, age != 3 {",
            ],
        ),
        (
            "ages[\"a\"] == 3",
            [
                "guard let value = ages[\"a\"] else",
                "if let value = ages[\"a\"], value == 3 {",
            ],
        ),
        (
            "user.age == age",
            [
                "guard let value = user.age else",
                "if let value = user.age, value == age {",
            ],
        ),
        (
            "side == .left",
            ["guard let side else", "if let side, side == .left {"],
        ),
    ] {
        let program = |body: &str| {
            format!(
                "enum Side: Equatable {{ case left case right }}\nstruct User {{ let age: Int? }}\nfunc f(n: Int?, user: User, ages: [String: Int], age: Int, side: Side?) {{ {body} }}\nfunc main() {{ }}\n"
            )
        };
        let out = Demo::new(&program(&format!("print({condition})"))).run(&["check", "demo.finch"]);
        for form in shown {
            assert!(
                err(&out).contains(form),
                "{condition}: {form}\n{}",
                err(&out)
            );
            let body = if form.starts_with("guard") {
                format!("{form} {{ return }}\n    print(1)")
            } else {
                format!("{form} print(1) }}")
            };
            let out = Demo::new(&program(&body)).run(&["check", "demo.finch"]);
            assert!(out.status.success(), "{body}\n{}", err(&out));
        }
    }
}
