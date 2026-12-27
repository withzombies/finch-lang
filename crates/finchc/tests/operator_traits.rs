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
}
impl Remainder for Digits {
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
func mixed<T: Additive & Multiplicative>(_ a: T, _ b: T) -> T { a * b - a + b }
func parts<T: Addable & Divisible & Remainder>(_ a: T, _ b: T) -> T { a / b + a % b }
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
    let generic = "func sum<T: Addable>(_ a: T, _ b: T) -> T { a + b }\n\
                   func main() { print(sum(Int.max, 1)) }\n";
    let array = "func main() { print([Int.max, 1].sum()) }\n";
    for (source, args) in [
        (generic, &["run"][..]),
        (generic, &["run", "--release"]),
        (array, &["run"]),
        (array, &["run", "--release"]),
    ] {
        std::fs::write(&input, source).expect("write testcase");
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
    assert!(
        generic.contains("add `Divisible` to the bounds of `T`"),
        "{generic}"
    );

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
        "func rest<T: Remainder>(_ a: T) -> T { a % a }\nfunc main() { print(rest(1.5)) }",
        "E0368",
        "rest(1.5)",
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
    assert!(direct.contains("`Addable.adding` can suspend"), "{direct}");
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
        format!(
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

/// An operator is a call of its method, so every check that reads calls sees
/// what the method does.
#[test]
fn a_check_follows_an_operator_into_its_method() {
    const WALK: &str = "struct Walk { let steps: Int }\n\
         impl Signed for Walk {\n\
             func adding(_ other: Walk) -> Walk { var i = 0; while i < other.steps { i += 1 }; return Walk(steps: i) }\n\
             func subtracting(_ other: Walk) -> Walk { Walk(steps: self.steps - other.steps) }\n\
             func negated() -> Walk { self + self }\n\
         }\n";
    let in_exit = |action: &str| {
        format!(
            "{WALK}func main() {{ var w = Walk(steps: 1); scoped {{ print(w.steps) }} onExit: {{ {action} }} }}"
        )
    };
    for (action, chain) in [
        ("let more = w + w", "onExit -> adding"),
        ("let less = -w", "onExit -> negated -> adding"),
        ("w += Walk(steps: 2)", "onExit -> adding"),
    ] {
        let part = format!("{{ {action} }}");
        let found = refused(&in_exit(action), "E0432", &part);
        assert!(found.contains("no proven iteration bound"), "{found}");
        assert!(found.contains(chain), "{found}");
    }
    // The bounded method, and the operators of the language.
    let shown = output(&in_exit(
        "let less = w - w; var f = -1.5; f *= f; var s = \"a\" + \"b\"; s += s",
    ));
    assert_eq!(shown, "1\n");
    let generic = refused(
        "func f<T: Signed>(_ a: T) { scoped { print(1) } onExit: { let b = -(a + a) } }\n\
         func main() { f(1) }",
        "E0432",
        "{ let b",
    );
    for name in ["Addable.adding", "Signed.negated"] {
        let note = format!("call to open trait method `{name}`");
        assert!(generic.contains(&note), "{generic}");
    }

    // A constant runs no code of the program.
    for (value, method) in [
        ("Meters(value: 1) + Meters(value: 2)", "adding"),
        ("-Meters(value: 1)", "negated"),
    ] {
        let source = format!("let fixed = {value}\nfunc main() {{ print(fixed.value) }}");
        let found = refused(&source, "E0405", value);
        assert!(
            found.contains(&format!("`{method}` is a function")),
            "{found}"
        );
    }
}

/// The result of an operator holds what its method returns, no more.
#[test]
fn an_operator_shares_only_what_its_method_keeps() {
    const HELD: &str = "class Cell { var n: Int }\n\
         struct Held { let cell: Cell; let n: Int }\n\
         impl Addable for Held { func adding(_ other: Held) -> Held { Held(cell: self.cell, n: self.n + other.n) } }\n\
         func use(_ held: Held) -> Int { held.cell.n + held.n }\n";
    let after = |name: &str| {
        format!(
            "{HELD}func main() {{\n\
                 let a = Held(cell: Cell(n: 1), n: 1)\n\
                 let b = Held(cell: Cell(n: 2), n: 2)\n\
                 let sum = a + b\n\
                 par let used = use(move sum)\n\
                 print({name}.cell.n)\n\
                 print(used)\n\
             }}"
        )
    };
    let source = format!("{TYPES}\n{}", after("b"));
    let checked = finch_sema::check_source("operators.finch", &source);
    let errors = checked.diagnostics.diagnostics();
    assert!(errors.is_empty(), "{source}\n{errors:#?}");
    let moved = refused(&after("a"), "E0410", "a");
    assert!(moved.contains("cannot use `a`"), "{moved}");
}

/// Where the type of generic code turns out to be one of the language, the
/// call becomes its instruction or join, also while a place is replaced.
#[test]
fn a_replaced_value_goes_through_the_operators_of_generic_code() {
    let shown = output(
        r#"
struct Shelf<T> { let first: T }
impl<T: Addable> Addable for Shelf<T> {
    func adding(_ other: Shelf<T>) -> Shelf<T> { Shelf(first: self.first + other.first) }
}
func grow<T: Addable>(_ a: T, _ b: T) -> T {
    var x = a
    for _ in 0..<3 { x = x + b }
    var kept = ["k": x]
    kept["k"] = (kept["k"] ?? a) + b
    return kept["k"] ?? a
}
func flip<T: Signed>(_ a: T) -> T { var x = a; x = -x; x = -x + a; return x }
func twice<S: Iterable>(_ items: S) -> [S.Item] where S.Item: Addable {
    var out: [S.Item] = []
    for item in items { out = out.appending(item + item) }
    return out
}
func main() {
    print(f"{grow("a", "bc")} {grow([1], [2])!r} {grow(1, 2)} {grow(1.5, 1.0)} {grow(Digits(digits: [0]), Digits(digits: [1]))!r}")
    print(f"{grow(Shelf(first: "x"), Shelf(first: "y")).first} {grow(Shelf(first: 1), Shelf(first: 2)).first}")
    print(f"{flip(3)} {flip(1.5)} {flip(Meters(value: 4))!r} {twice(["a"])!r} {twice([Meters(value: 2)])!r}")
}
"#,
    );
    assert_eq!(
        shown,
        "abcbcbcbc [1, 2, 2, 2, 2] 9 5.5 Digits(digits: [0, 1, 1, 1, 1])\n\
         xyyyy 9\n\
         6 3 Meters(value: 8) [\"aa\"] [Meters(value: 4)]\n"
    );
}

/// Types with one sign, and functions that ask for no more than they use.
#[test]
fn each_sign_has_a_trait_of_its_own() {
    let shown = output(
        r#"
struct Tally: Equatable, Debug { let seen: Int; let failed: Int }
impl Zero for Tally {
    static func zero() -> Tally { Tally(seen: 0, failed: 0) }
    func adding(_ other: Tally) -> Tally { Tally(seen: self.seen + other.seen, failed: self.failed + other.failed) }
}
struct Turn: Debug { let steps: Int }
impl Multiplicative for Turn { func multiplied(by other: Turn) -> Turn { Turn(steps: (self.steps + other.steps) % 4) } }
struct Clock: Debug { let hour: Int }
impl Remainder for Clock { func remainder(dividingBy other: Clock) -> Clock { Clock(hour: self.hour % other.hour) } }

func total<T: Addable>(_ items: [T], from start: T) -> T {
    var sum = start
    for item in items { sum += item }
    return sum + start
}
func twice<T: Multiplicative>(_ a: T) -> T { a * a }
func mean<T: Additive & Divisible>(_ a: T, _ b: T, two: T) -> T { (a + b) / two }
func wrapped<T: Remainder>(_ a: T, at limit: T) -> T { a % limit }
func added<T: Zero>(_ items: [T]) -> T { items.reduce(T.zero()) { sum, item in sum + item } }

func main() {
    let day = [Tally(seen: 5, failed: 1), Tally(seen: 7, failed: 0)]
    let none: [Tally] = []
    print(f"{day.sum()!r} {none.sum()!r} {added(day) == day.sum()}")
    print(f"{twice(Turn(steps: 3))!r} {twice(1.5)} {wrapped(Clock(hour: 25), at: Clock(hour: 24))!r} {wrapped(-7, at: 4)}")
    print(f"{mean(1.0, 2.0, two: 2.0)} {mean(3, 4, two: 2)} {Tally.zero()!r} {Int.zero()} {Float64.zero()} {UInt8.zero()}")
    // A text and an array have `+` alone.
    print(f"{total(["a", "b"], from: "-")} {total([[1], [2, 3]], from: [0])!r} {"a".adding("b")} {[1].adding([2])!r}")
}
"#,
    );
    assert_eq!(
        shown,
        "Tally(seen: 12, failed: 1) Tally(seen: 0, failed: 0) true\n\
         Turn(steps: 2) 2.25 Clock(hour: 1) -3\n\
         1.5 3 Tally(seen: 0, failed: 0) 0 0 0\n\
         -ab- [0, 1, 2, 3, 0] ab [1, 2]\n"
    );
}

#[test]
fn a_missing_sign_is_named() {
    let plus = refused(
        "func area<T: Multiplicative>(_ a: T) -> T { a * a + a }",
        "E0356",
        "a * a + a",
    );
    assert!(
        plus.contains("add `Addable` to the bounds of `T`"),
        "{plus}"
    );
    let sum = refused(
        "func main() { let walks = [Meters(value: 1)]; print(f\"{walks.sum()!r}\") }",
        "E0371",
        "walks",
    );
    assert!(
        sum.contains("sum() requires elements conforming to `Zero`"),
        "{sum}"
    );
    refused(
        "func main() { print([\"a\", \"b\"].sum()) }",
        "E0371",
        "[\"a\"",
    );
    refused(
        "struct Part { let n: Int }\n\
         impl Divisible for Part {\n\
             func divided(by other: Part) -> Part { self }\n\
             func remainder(dividingBy other: Part) -> Part { other }\n\
         }",
        "E0275",
        "func remainder",
    );
    // `sum()` starts from the zero, so making it cannot wait either.
    refused(
        "import tasks\nimport time\n\
         struct Slow { let n: Int }\n\
         impl Zero for Slow {\n\
             static func zero() -> Slow { tasks.sleep(time.Duration.milliseconds(1)); return Slow(n: 0) }\n\
             func adding(_ other: Slow) -> Slow { Slow(n: self.n + other.n) }\n\
         }",
        "E0446",
        "static func zero",
    );
}

/// The table of `guide/src/stdlib/prelude.md`: IEEE 754 where the type is
/// written, the total order of the traits everywhere else.
#[test]
fn nan_has_a_place_wherever_the_type_is_a_parameter() {
    let shown = output(
        r#"
struct Reading: Equatable, Hashable { let value: Float64 }
func written(_ a: Float64, _ b: Float64) -> [Bool] { [a < b, a <= b, a > b, a >= b, a == b, a != b] }
func generic<T: Comparable>(_ a: T, _ b: T) -> [Bool] { [a < b, a <= b, a > b, a >= b, a == b, a != b] }
func marks(_ tests: [Bool]) -> String { tests.map { test in if test { "1" } else { "0" } }.join("") }

func main() {
    let nan = 0.0 / 0.0
    for (a, b) in [(1.0, 2.0), (1.0, nan), (nan, 1.0), (nan, nan), (-0.0, 0.0), (nan, 1.0 / 0.0)] {
        print(f"{marks(written(a, b))} {marks(generic(a, b))} {a.equals(b)} {a.compare(to: b)!r}")
    }
    let maybe: Float64? = .some(nan)
    print(f"{[nan] == [nan]} {[nan].contains(nan)} {maybe == .some(nan)} {(nan, 1) == (nan, 1)} {Reading(value: nan) == Reading(value: nan)}")
    let keys = Set.from([nan, -nan, 0.0, -0.0, 1.5])
    var seen: [Reading: Int] = [:]
    for value in [nan, 0.0, nan, -0.0] { seen[Reading(value: value)] = (seen[Reading(value: value)] ?? 0) + 1 }
    print(f"{keys.count} {keys.contains(nan)} {seen.count} {seen[Reading(value: nan)] ?? 0} {seen[Reading(value: -0.0)] ?? 0}")
    print(f"{(0.0...nan).contains(5.0)} {(0.0...10.0).contains(nan)}")
}
"#,
    );
    assert_eq!(
        shown,
        "110001 110001 false Ordering.less\n\
         000001 110001 false Ordering.less\n\
         000001 001101 false Ordering.greater\n\
         000001 010110 true Ordering.equal\n\
         010110 010110 true Ordering.equal\n\
         000001 001101 false Ordering.greater\n\
         true true true true true\n\
         3 true 2 2 2\n\
         false false\n"
    );
}
