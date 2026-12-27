//! Compare first-match semantics with a fixed trace in native builds and
//! in both the unoptimized and optimized MIR interpreter.
#![allow(clippy::expect_used)]

use std::process::{Command, Output};
use std::time::Duration;

#[allow(clippy::panic)]
pub mod common;

fn compile(source: &str, operation: &str, args: &[&str]) -> Output {
    let dir = tempfile::tempdir().expect("match fixture");
    let file = dir.path().join("match.finch");
    std::fs::write(&file, source).expect("write match program");
    common::run_bounded(
        Command::new(env!("CARGO_BIN_EXE_finchc"))
            .arg(operation)
            .arg(file)
            .args(args)
            .env("NO_COLOR", "1"),
        Duration::from_secs(60),
    )
}

fn compare(name: &str, source: &str, expected: &str) {
    let mir = compile(source, "interpret", &["--compare"]);
    assert!(mir.status.success(), "{name} interpreted: {mir:?}");
    assert_eq!(
        String::from_utf8_lossy(&mir.stdout),
        expected,
        "{name} interpreted"
    );
    for release in [false, true] {
        let (_dir, exe) = common::build_finch_profile(name, source, release);
        let out = common::run_bounded(&mut Command::new(exe), Duration::from_secs(60));
        assert!(out.status.success(), "{name}, release={release}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            expected,
            "{name}, release={release}"
        );
    }
}

/// A literal pattern compares as the `equals` of its type does: the zeros
/// are equal, and NaN equals only NaN, which no literal can be.
#[test]
fn a_float_literal_matches_both_zeros_and_never_nan() {
    let source = r#"
func name(_ n: Float64) -> String {
    match n {
        case 0.0 => "zero"
        case 1.5 => "one and a half"
        case -1.5 => "minus one and a half"
        case _ => "other"
    }
}
func main() {
    let zero = 0.0
    let nan = zero / zero
    for n in [0.0, -0.0, 1.5, -1.5, nan, -nan, 1.0 / zero] { print(name(n)) }
    let pair = (-zero, "a")
    if case (0.0, "a") = pair { print("pair") }
    if case (0.0, _) = (nan, "a") { print("wrong") }
}
"#;
    compare(
        "float_literal_patterns",
        source,
        "zero\nzero\none and a half\nminus one and a half\nother\nother\nother\npair\n",
    );
}

#[test]
fn guard_runs_once_after_pattern_success_and_false_resumes_at_the_next_arm() {
    let source = r#"
enum Packet {
    case ping
    case data(Int, String)
    case retry(Int)
    case done
}
func observe(_ p: Packet) -> Packet {
    print("subject")
    return p
}
func guardStep(_ label: String, _ answer: Bool) -> Bool {
    print(label)
    return answer
}
func reply(_ p: Packet) -> String {
    match observe(p) {
        case .ping | .done if guardStep("either", false) => "wrong"
        case .ping => "pong"
        case .done => "done"
        case .data(let n, let s) if n > 2 && guardStep(s, n > 5) => "yes " + s
        case let .data(n, s) if guardStep("fallback " + s, n > 0) => "maybe " + s
        case .data(_, let s) => "no " + s
        case .retry(0) | .retry(1) if guardStep("small", true) => "retry"
        case let .retry(n) if guardStep("later", n > 0) => "yes"
        case _ => "other"
    }
}
func main() {
    print(reply(.data(9, "high")))
    print(reply(.data(3, "middle")))
    print(reply(.data(0, "zero")))
    print(reply(.ping))
    print(reply(.done))
    print(reply(.retry(1)))
    print(reply(.retry(-3)))
}
"#;
    compare(
        "guard_trace",
        source,
        "subject\nhigh\nyes high\n\
        subject\nmiddle\nfallback middle\nmaybe middle\n\
        subject\nfallback zero\nno zero\n\
        subject\neither\npong\nsubject\neither\ndone\n\
        subject\nsmall\nretry\nsubject\nlater\nother\n",
    );
}

#[test]
fn alternatives_share_bindings_by_name_even_when_payload_positions_change() {
    let source = r#"
enum Message {
    case header(Int, String)
    case body(String, Int)
    case pair(String, String)
    case end
}

func keep(_ title: String, _ count: Int) -> Bool {
    print(title)
    return count > 1
}

func label(_ packet: Message) -> String {
    let n = 90
    let answer = match packet {
        case let .header(n, text) | .body(text, n) if keep(text, n) => text + "!"
        case .header(let n, let text) | .body(let text, let n) => text + "?"
        case .pair(let part, "first") | .pair("second", let part) if keep(part, 0) => "wrong"
        case let .pair(left, right) => left + right
        case .end => "end"
    }
    precondition(n == 90)
    return answer
}

func nested(_ value: (Int, Message)) -> String {
    match value {
        case let (limit, .header(n, text) | .body(text, n)) if n > limit => text
        case _ => "short"
    }
}

func count(_ packet: Message) -> Int {
    guard case .header(let n, _) | .body(_, let n) = packet, n > 0 else { return -1 }
    return n
}

func main() {
    print(count(.header(1, "first")))
    print(count(.body("second", -1)))
    print(count(.body("third", 6)))
    print(count(.end))
    print(label(.header(8, "alpha")))
    print(label(.body("beta", 1)))
    print(label(.pair("second", "first")))
    print(label(.pair("second", "bird")))
    print(label(.end))
    print(nested((2, .header(5, "high"))))
    print(nested((4, .body("low", 1))))
}
"#;
    // Both alternatives match ("second", "first"). Only the left one
    // supplies a binding and a false guard skips the entire arm.
    compare(
        "shared_payload",
        source,
        "1\n-1\n6\n-1\nalpha\nalpha!\nbeta\nbeta?\nsecond\nsecondfirst\nbird\nsecondbird\nend\nhigh\nshort\n",
    );
}

#[test]
fn failed_patterns_and_guards_release_each_payload_once() {
    let source = r#"
class Audit {
    var drops: Int = 0
    var guards: Int = 0
}
class Item {
    let audit: Audit
    let id: Int
}
impl Drop for Item {
    func drop() { self.audit.drops += 1 }
}
enum Inventory {
    case pair(Item, Item, Int)
    case none
}
func chosen(_ item: Item) -> Bool {
    item.audit.guards += 1
    return item.id > 5
}
func pick(_ input: Inventory) -> Int {
    match input {
        case .pair(let item, _, 1) | .pair(_, let item, 2) if chosen(item) => item.id
        case let .pair(a, b, _) => a.id * 10 + b.id
        case .none => -1
    }
}
func main() {
    let audit = Audit()
    for n in 0..<200 {
        let got = pick(.pair(Item(audit: audit, id: 1), Item(audit: audit, id: 9), n % 4))
        if n % 4 == 2 {
            precondition(got == 9)
        } else {
            precondition(got == 19)
        }
    }
    print(audit.guards)
    print(audit.drops)
}
"#;
    // Half of the pairs match a pattern and each pair owns two objects.
    compare("guard_drops", source, "100\n400\n");
}

#[test]
fn propagation_in_a_guard_exits_the_function_instead_of_taking_the_fallback() {
    let source = r#"
enum Packet {
    case first(Int)
    case second(Int)
    case next
}
func check(_ number: Int) -> Result<Bool, String> {
    print(number)
    if number < 0 { return .err("bad") }
    return .ok(number > 1)
}
func selected(_ input: Packet) -> Result<Int, String> {
    match input {
        case let .first(n) | .second(n) if check(n)? => .ok(n)
        case _ => .ok(42)
    }
}
func main() {
    print(selected(.first(1)).unwrapOr(0))
    print(selected(.first(-2)).unwrapOr(-1))
    print(selected(.second(9)).unwrapOr(0))
    print(selected(.next).unwrapOr(0))
}
"#;
    compare("guard_error", source, "1\n42\n-2\n-1\n9\n9\n42\n");
}

#[test]
fn inconsistent_payload_bindings_are_source_errors_even_if_unused() {
    let source = r#"
enum Choice {
    case one(Int)
    case two(Int)
    case text(String)
    case pair(Int, Int)
    case end
}
func examine(_ choice: Choice) -> Bool {
    match choice {
        case .one(let n) | .two(_) if n > 0 => true
        case .end | .two(let added) => false
        case .one(let first) | .two(let other) => false
        case .one(let x) | .text(let x) => true
        case .pair(let x, let x) => false
    }
}
func main() {}
"#;
    let out = compile(source, "check", &[]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert_eq!(stderr.matches("error[E0373]").count(), 5, "{stderr}");
    assert_eq!(stderr.matches("error[").count(), 5, "{stderr}");
    for reason in [
        "does not bind `n`",
        "does not bind `added`",
        "does not bind `first`",
        "first bound as `Int`",
        "found `String`",
        "duplicate binding",
    ] {
        assert!(stderr.contains(reason), "{stderr}");
    }
}

#[test]
fn guarded_cases_require_a_fallback_and_the_guard_must_be_boolean() {
    let out = compile(
        r#"
enum Input { case some(Int) }
func missing(_ input: Input) -> Int {
    match input { case let .some(n) if n > 2 => n }
}
func badType(_ input: Input) -> Int {
    match input {
        case .some(let n) if n => 1
        case _ => 2
    }
}
func main() {}
"#,
        "check",
        &[],
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(stderr.contains("missing pattern `.some(_)`"), "{stderr}");
    assert!(
        stderr.contains("match guard: expected `Bool`, found `Int`"),
        "{stderr}"
    );
}

/// `let`, `var` and `for` take a pattern that covers its type: one case, a
/// `Result` that cannot fail, alternatives that name every case, and these
/// inside tuples.
#[test]
fn a_statement_binds_through_a_pattern_that_cannot_fail() {
    let source = r#"
enum Wrapper { case value(Int, String) }
enum Light {
    case red
    case amber
    case green
}
enum Shape {
    case circle(Int)
    case square(Int)
}
func certain(_ n: Int) -> Result<Int, Never> { .ok(n) }
func name(_ light: Light) -> String {
    let .red | .amber | .green = light
    let (.red | .amber | .green, text) = (light, "light")
    return text
}
func size(_ shape: Shape) -> Int {
    let .circle(side) | .square(side) = shape
    return side
}
func main() {
    let (a, (b, _)) = (1, (2, 3))
    let .value(n, s) = Wrapper.value(4, "four")
    var .value(m, _) = Wrapper.value(5, "five")
    m += 1
    let .ok(v) = certain(7)
    let (.value(p, word), q) = (Wrapper.value(10, "ten"), 11)
    let true | false = a == 1
    print(f"{a} {b} {n} {s} {m} {v} {p} {word} {q}")
    print(f"{name(.amber)} {size(.circle(8))} {size(.square(9))}")
    var total = 0
    for (i, .value(w, label)) in [(1, Wrapper.value(20, "x")), (2, Wrapper.value(30, "y"))] {
        total += i * w
        print(label)
    }
    for .ok(c) in [certain(3), certain(4)] { total += c }
    for .circle(k) | .square(k) in [Shape.circle(100), Shape.square(200)] { total += k }
    print(f"{total}")
}
"#;
    compare(
        "total_patterns",
        source,
        "1 2 4 four 6 7 10 ten 11\nlight 8 9\nx\ny\n387\n",
    );
}

/// The payload of `Wrap.one` and `Two.item` is the associated type of the
/// source. A pattern that names every case of that type binds, and a case
/// whose payload is `Never` does not have to be named.
#[test]
fn a_statement_binds_through_a_payload_that_is_an_associated_type() {
    let source = r#"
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
struct Lights { let n: Int }
impl Source for Lights { func next() -> Light { .amber } }
struct Certain { let n: Int }
impl Source for Certain { func next() -> Result<Int, Never> { .ok(self.n) } }
struct Endless { let n: Int }
impl Source for Endless { func next() -> Never { while true {} } }
func open<S: Source>(_ w: Wrap<S>) -> Int where S.Item == Result<Int, Never> {
    let .one(.ok(x)) = w
    return x
}
func main() {
    let w: Wrap<Lights> = .one(Lights(n: 1).next())
    let .one(.red | .amber | .green) = w
    let .one(light) = w
    let name = match light {
        case .red => "red"
        case .amber => "amber"
        case .green => "green"
    }
    let c: Wrap<Certain> = .one(Certain(n: 7).next())
    let .one(.ok(seven)) = c
    let t: Two<Endless> = .stop
    let .stop = t
    var total = 0
    for .one(.ok(n)) in [c, c] { total += n }
    for .stop in [t, t] { total += 1 }
    print(f"{name} {seven} {open(c)} {total}")
}
"#;
    compare(
        "total_patterns_under_associated_type",
        source,
        "amber 7 7 16\n",
    );
}
