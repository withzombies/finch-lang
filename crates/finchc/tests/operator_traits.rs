//! `+`, `-`, `*`, `/` and `%` for a struct that implements a standard trait
//! (`guide/src/traits-and-generics.md#arithmetic-operators`).

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::process::Command;
use std::time::Duration;

const TYPES: &str = r#"
struct Meters: Equatable, Debug { let value: Int }
impl Additive for Meters {
    func adding(_ other: Meters) -> Meters { Meters(value: self.value + other.value) }
    func subtracting(_ other: Meters) -> Meters { Meters(value: self.value - other.value) }
}
impl Signed for Meters {
    func negated() -> Meters { Meters(value: -self.value) }
}

// Its storage is counted, so a lost or doubled release shows in the loop.
struct Digits: Equatable, Debug { let digits: [Int] }
impl Additive for Digits {
    func adding(_ other: Digits) -> Digits { Digits(digits: self.digits.appending(contentsOf: other.digits)) }
    func subtracting(_ other: Digits) -> Digits { Digits(digits: [self.digits.count - other.digits.count]) }
}
impl Multiplicative for Digits {
    func multiplied(by other: Digits) -> Digits { Digits(digits: [self.digits.count * other.digits.count]) }
}
impl Divisible for Digits {
    func divided(by other: Digits) -> Digits { Digits(digits: [self.digits.count / other.digits.count]) }
    func remainder(dividingBy other: Digits) -> Digits { Digits(digits: [self.digits.count % other.digits.count]) }
}
"#;

/// The same output from both profiles and from the interpreter.
fn output(body: &str) -> String {
    let source = format!("{TYPES}\n{body}");
    let dir = tempfile::tempdir().expect("scratch directory");
    let input = dir.path().join("operators.finch");
    std::fs::write(&input, &source).expect("write testcase");
    let mut shown = Vec::new();
    for args in [&["run"][..], &["run", "--release"], &["interpret"]] {
        let output = common::try_run_bounded(
            Command::new(env!("CARGO_BIN_EXE_finchc"))
                .args(args)
                .arg(&input),
            Duration::from_secs(120),
        )
        .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(0), "{args:?}\n{source}\n{error}");
        shown.push(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    assert_eq!(shown[0], shown[1], "debug and release");
    assert_eq!(shown[0], shown[2], "compiled and interpreted");
    shown.remove(0)
}

/// One error with `code` at `part`. Returns the message, labels and help.
fn refused(body: &str, code: &str, part: &str) -> String {
    let source = format!("{TYPES}\n{body}");
    let checked = finch_sema::check_source("operators.finch", &source);
    let errors = checked.diagnostics.diagnostics();
    assert_eq!(errors.len(), 1, "{source}\n{errors:#?}");
    let error = &errors[0];
    assert_eq!(
        error.code.map(|c| c.to_string()).as_deref(),
        Some(code),
        "{source}\n{errors:#?}"
    );
    let label = error.labels.first().expect("a label");
    let found = source
        .get(label.span.range())
        .expect("a span in the source");
    assert!(found.starts_with(part), "{found}\n{error:#?}");
    format!("{error:?}")
}

#[test]
fn an_operator_calls_the_method_of_its_trait() {
    let shown = output(
        r#"
func main() {
    let a = Meters(value: 2)
    let b = Meters(value: 3)
    print(f"{a + b!r} {a - b!r} {-a!r} {a + b + b - a!r} {a + b == b.adding(a)}")
    let x = Digits(digits: [1, 2])
    let y = Digits(digits: [3])
    print(f"{x + y!r} {x - y!r} {x * y!r} {x / y!r} {x % y!r} {x + y * x!r}")
}
"#,
    );
    assert_eq!(
        shown,
        "Meters(value: 5) Meters(value: -1) Meters(value: -2) Meters(value: 6) true\n\
         Digits(digits: [1, 2, 3]) Digits(digits: [1]) Digits(digits: [2]) Digits(digits: [2]) \
         Digits(digits: [0]) Digits(digits: [1, 2, 2])\n"
    );
}

#[test]
fn compound_assignment_stores_the_result_of_the_operator() {
    let shown = output(
        r#"
class Holder { var held: Meters }
func main() {
    let step = Meters(value: 3)
    var local = Meters(value: 2)
    local += step
    local -= Meters(value: 1)
    let holder = Holder(held: local)
    let other = holder
    holder.held += step
    var list = [local, step]
    list[1] -= local
    print(f"{local!r} {other.held!r} {list!r}")

    var grown = Digits(digits: [1])
    var seen = 0
    for _ in 0..<20000 {
        grown = grown + Digits(digits: [2]) - grown
        grown *= grown
        grown /= Digits(digits: [7])
        grown %= Digits(digits: [7, 7, 7])
        seen += grown.digits.count
    }
    print(f"{seen} {grown!r}")
}
"#,
    );
    assert_eq!(
        shown,
        "Meters(value: 4) Meters(value: 7) [Meters(value: 4), Meters(value: -1)]\n\
         20000 Digits(digits: [1])\n"
    );
}

#[test]
fn generic_code_adds_structs_and_the_numbers_of_the_language() {
    let shown = output(
        r#"
func total<T: Additive>(_ items: [T], from start: T) -> T {
    var sum = start
    for item in items { sum += item }
    return sum
}
func mixed<T: Multiplicative>(_ a: T, _ b: T) -> T { a * b - a + b }
func parts<T: Divisible>(_ a: T, _ b: T) -> T { a / b + a % b }
func flipped<T: Signed>(_ a: T) -> T { -a }

func main() {
    let two = Meters(value: 2)
    print(f"{total([two, two], from: Meters(value: 1))!r} {total([1, 2, 3], from: 0)} {total([1.5, 2.0], from: 0.0)}")
    let small: UInt8 = 200
    print(f"{mixed(3, 4)} {mixed(1.5, 2.0)} {parts(7, 2)} {parts(small, 7)} {flipped(5)} {flipped(2.5)} {flipped(two)!r}")
    print(f"{3.adding(4)} {3.subtracting(4)} {3.multiplied(by: 4)} {7.divided(by: 2)} {7.remainder(dividingBy: 4)} {5.negated()} {1.5.adding(2.0)}")
    print(f"{parts(Digits(digits: [1, 2, 3]), Digits(digits: [4, 5]))!r}")
}
"#,
    );
    assert_eq!(
        shown,
        "Meters(value: 5) 6 3.5\n13 3.5 4 32 -5 -2.5 Meters(value: -2)\n7 -1 12 3 3 -5 3.5\n\
         Digits(digits: [1, 1])\n"
    );
}

#[test]
fn a_number_of_the_language_still_traps_through_a_trait() {
    let dir = tempfile::tempdir().expect("scratch directory");
    let input = dir.path().join("trap.finch");
    let source = "func sum<T: Additive>(_ a: T, _ b: T) -> T { a + b }\n\
                  func main() { print(sum(Int.max, 1)) }\n";
    std::fs::write(&input, source).expect("write testcase");
    for args in [&["run"][..], &["run", "--release"]] {
        let output = common::try_run_bounded(
            Command::new(env!("CARGO_BIN_EXE_finchc"))
                .args(args)
                .arg(&input),
            Duration::from_secs(120),
        )
        .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        assert_ne!(output.status.code(), Some(0), "{args:?}\n{error}");
        assert!(error.contains("overflow"), "{args:?}\n{error}");
    }
}

#[test]
fn both_sides_have_one_type_and_the_trait_must_be_implemented() {
    let two = refused(
        "func main() { let a = Meters(value: 1); print(f\"{a + 1!r}\") }",
        "E0356",
        "a + 1",
    );
    assert!(
        two.contains("both sides of this operator are `Meters`"),
        "{two}"
    );

    let missing = refused(
        "func main() { let a = Meters(value: 1); print(f\"{a * a!r}\") }",
        "E0356",
        "a * a",
    );
    assert!(
        missing.contains("`Multiplicative` gives this operator"),
        "{missing}"
    );

    let generic = refused(
        "func twice<T: Additive>(_ a: T) -> T { a / a }",
        "E0356",
        "a / a",
    );
    assert!(generic.contains("`Divisible`"), "{generic}");

    let sign = refused(
        "func main() { let x = Digits(digits: []); print(f\"{-x!r}\") }",
        "E0354",
        "-x",
    );
    assert!(sign.contains("`Signed`"), "{sign}");

    refused(
        "func main() { var a = Meters(value: 1); a *= a; print(f\"{a!r}\") }",
        "E0331",
        "a *= a",
    );
    refused(
        "func main() { print(\"a\" - \"b\") }",
        "E0356",
        "\"a\" - \"b\"",
    );
    // `Float64` has no `%`, and an unsigned integer has no negation.
    refused(
        "func parts<T: Divisible>(_ a: T) -> T { a % a }\nfunc main() { print(parts(1.5)) }",
        "E0368",
        "parts(1.5)",
    );
    refused(
        "func flipped<T: Signed>(_ a: T) -> T { -a }\nfunc main() { let u: UInt = 1; print(flipped(u)) }",
        "E0368",
        "flipped(u)",
    );
}

#[test]
fn only_a_struct_can_have_an_operator() {
    let class = refused(
        "class Counter { var n: Int }\n\
         impl Additive for Counter {\n\
             func adding(_ other: Counter) -> Counter { self }\n\
             func subtracting(_ other: Counter) -> Counter { self }\n\
         }",
        "E0280",
        "impl Additive for Counter",
    );
    assert!(
        class.contains("only a `struct` can implement `Additive`"),
        "{class}"
    );

    refused(
        "enum Side { case left; case right }\n\
         impl Additive for Side {\n\
             func adding(_ other: Side) -> Side { self }\n\
             func subtracting(_ other: Side) -> Side { self }\n\
         }",
        "E0280",
        "impl Additive for Side",
    );
}

#[test]
fn the_method_behind_an_operator_cannot_wait() {
    let direct = refused(
        "import tasks\nimport time\n\
         struct Slow { let n: Int }\n\
         func pause() { tasks.sleep(time.Duration.milliseconds(1)) }\n\
         impl Additive for Slow {\n\
             func adding(_ other: Slow) -> Slow { pause(); return self }\n\
             func subtracting(_ other: Slow) -> Slow { self }\n\
         }",
        "E0446",
        "func adding",
    );
    assert!(direct.contains("`Additive.adding` can suspend"), "{direct}");
    assert!(
        direct.contains("adding -> pause -> tasks.sleep"),
        "{direct}"
    );

    // A wait behind a second operator is found through the first.
    let source = format!(
        "{TYPES}\nimport tasks\nimport time\n\
         struct Slow {{ let n: Int }}\n\
         impl Additive for Slow {{\n\
             func adding(_ other: Slow) -> Slow {{ tasks.sleep(time.Duration.milliseconds(1)); return self }}\n\
             func subtracting(_ other: Slow) -> Slow {{ self }}\n\
         }}\n\
         struct Pair {{ let slow: Slow }}\n\
         impl Additive for Pair {{\n\
             func adding(_ other: Pair) -> Pair {{ Pair(slow: self.slow + other.slow) }}\n\
             func subtracting(_ other: Pair) -> Pair {{ self }}\n\
         }}"
    );
    let checked = finch_sema::check_source("operators.finch", &source);
    let errors = checked.diagnostics.diagnostics();
    let codes: Vec<_> = errors
        .iter()
        .filter_map(|e| e.code)
        .map(|c| c.to_string())
        .collect();
    assert_eq!(codes, ["E0446", "E0446"], "{errors:#?}");

    // Allocating and stopping the program are allowed.
    let checked = finch_sema::check_source(
        "operators.finch",
        &format!(
            "{TYPES}\nstruct Strict {{ let n: Int }}\n\
         impl Additive for Strict {{\n\
             func adding(_ other: Strict) -> Strict {{ precondition(other.n > 0); return Strict(n: self.n + other.n) }}\n\
             func subtracting(_ other: Strict) -> Strict {{ self }}\n\
         }}"
        ),
    );
    assert!(
        checked.diagnostics.diagnostics().is_empty(),
        "{:#?}",
        checked.diagnostics.diagnostics()
    );
}
