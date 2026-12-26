//! The assignment of every operator (`guide/src/basics.md`). `a op= b` stands
//! for `a = a op b`, so what matters here is what the short form adds: the
//! place is evaluated once. `??`, `&&` and `||` have no assignment.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::process::Command;
use std::time::Duration;

/// Compile `source`, which must check itself and print `ok`, in both profiles.
fn passes(name: &str, source: &str) {
    for release in [false, true] {
        let (_directory, binary) = common::build_finch_profile(name, source, release);
        // A form that copies exceeds this processor time.
        let mut limited = Command::new("sh");
        limited
            .args(["-c", "ulimit -t 15 && exec \"$0\""])
            .arg(binary);
        let out = common::run_bounded(&mut limited, common::PROGRAM_LIMIT);
        assert!(out.status.success(), "{name} release={release}: {out:?}");
        assert_eq!(out.stdout, b"ok\n", "{name} release={release}");
    }
}

/// Check `body` inside a function with some variables. The only error has
/// this code and marks this text.
fn refused(body: &str, code: &str, marked: &str, message: &str) {
    let source = format!(
        "struct Point {{ let x: Int }}\n\
         func stop() -> Never {{ precondition(false)  return stop() }}\n\
         func f(_ given: Int) {{\n    var flags = 1\n    var on = true\n    var ratio = 1.5\n    \
         var name: String? = nil\n    var rooms: [String: [Int]] = [:]\n    var counts: [String: Int] = [:]\n    \
         var point = Point(x: 1)\n    let fixed: Int? = nil\n    {body}\n    \
         print(f\"{{flags}} {{on}} {{ratio}} {{name!r}} {{rooms!r}} {{counts!r}} {{point.x}} {{fixed!r}}\")\n}}\n"
    );
    let dir = tempfile::tempdir().expect("scratch directory");
    let input = dir.path().join("refused.finch");
    std::fs::write(&input, &source).expect("write testcase");
    let output = common::try_run_bounded(
        Command::new(env!("CARGO_BIN_EXE_finchc"))
            .arg("check")
            .arg(&input),
        Duration::from_secs(120),
    )
    .unwrap();
    let error = String::from_utf8_lossy(&output.stderr);
    assert_eq!(error.matches("error[").count(), 1, "{body}\n{error}");
    assert!(error.contains(&format!("error[{code}]")), "{body}\n{error}");
    assert!(error.contains(message), "{body}\n{error}");
    let at = source.find(body).unwrap() + body.find(marked).unwrap();
    let line = source[..at].matches('\n').count() + 1;
    let column = at - source[..at].rfind('\n').unwrap();
    assert!(
        error.contains(&format!("refused.finch:{line}:{column}\n")),
        "{body} {line}:{column}\n{error}"
    );
}

const EVERY_PLACE: &str = r#"
struct Inner { var bits: UInt8 }
struct Outer { var inner: Inner
    let n: Int }
class Shelf { var outer: Outer
    var grid: [[UInt8]] = [[1, 2], [3, 4]]
    var log: [String] = [] }
func note<T>(_ shelf: Shelf, _ text: String, _ value: T) -> T { shelf.log += [text]; return value }
func taken(_ shelf: Shelf) -> [String] { let log = shelf.log; shelf.log = []; return log }
func shelf() -> Shelf { Shelf(outer: Outer(inner: Inner(bits: 1), n: 1)) }
func numbers() {
    var small: UInt8 = 250
    small &+= 10
    assert(small == 4)
    small &-= 5
    assert(small == 255)
    small &*= 2
    assert(small == 254)
    small &= 0x3f
    small |= 0x40
    small ^= 0xff
    assert(small == 129)
    small <<= 1
    small >>= 1
    assert(small == 1)
    var signed = -8
    signed >>= 1 + 1
    signed |= signed & 1
    assert(signed == -2)
    var wide = Int.max
    wide &+= 1
    assert(wide == Int.min)
}
func places() {
    let shelf = shelf()
    shelf.outer.inner.bits |= note(shelf, "value", 6)
    shelf.outer.inner.bits <<= 1
    assert(shelf.outer.inner.bits == 14)
    shelf.grid[note(shelf, "row", 1)][note(shelf, "column", 0)] ^= note(shelf, "mask", 7)
    assert(shelf.grid == [[1, 2], [4, 4]])
    assert(taken(shelf) == ["value", "row", "column", "mask"])
}
func captured() {
    var bits = 1
    let add = { (n: Int) in bits <<= n }
    add(2)
    add(3)
    assert(bits == 32)
}
"#;

#[test]
fn every_operator_updates_every_place_once() {
    let source =
        format!("{EVERY_PLACE}func main() {{ numbers()  places()  captured()  print(\"ok\") }}\n");
    passes("assignment_places", &source);
    // The same program without generated code.
    let dir = tempfile::tempdir().expect("scratch directory");
    let input = dir.path().join("places.finch");
    std::fs::write(&input, source).expect("write testcase");
    let output = common::try_run_bounded(
        Command::new(env!("CARGO_BIN_EXE_finchc"))
            .arg("interpret")
            .arg(&input),
        Duration::from_secs(120),
    )
    .unwrap();
    assert_eq!(output.stdout, b"ok\n", "{output:?}");
}

#[test]
fn operands_and_places_must_fit_the_operator() {
    for (body, code, marked, message) in [
        (
            "flags &= true",
            "E0371",
            "true",
            "expected `Int`, found `Bool`",
        ),
        (
            "flags <<= 1.5",
            "E0371",
            "1.5",
            "expected `Int`, found `Float64`",
        ),
        (
            "on &= false",
            "E0331",
            "on",
            "`&=` is not defined for `Bool`",
        ),
        (
            "ratio |= 1.0",
            "E0331",
            "ratio",
            "`|=` is not defined for `Float64`",
        ),
        (
            "ratio &+= 1.0",
            "E0331",
            "ratio",
            "`&+=` is not defined for `Float64`",
        ),
        (
            "point ^= point",
            "E0331",
            "point",
            "`^=` is not defined for `Point`",
        ),
        (
            "counts[\"a\"] |= 1",
            "E0331",
            "counts",
            "reads an optional value",
        ),
        (
            "counts[\"a\"] &+= 1",
            "E0331",
            "counts",
            "reads an optional value",
        ),
        ("given |= 1", "E0324", "given", "immutable parameter"),
        ("_ |= 1", "E0107", "_", "compound assignment"),
        (
            "(flags, on) ^= true",
            "E0107",
            "(flags",
            "compound assignment",
        ),
        ("var late: Int\n    late |= 1", "E0327", "late |=", "late"),
        (
            "let late: Int\n    let also = on && (if flags > 0 { late = 1; true } else { late = 2; false })\n    print(f\"{also} {late}\")",
            "E0327",
            "late}",
            "late",
        ),
    ] {
        refused(body, code, marked, message);
    }
}

/// These operators can skip their right side, and an assignment always stores.
#[test]
fn a_lazy_operator_has_no_assignment() {
    for (body, marked, help) in [
        (
            "name ??= \"a\"",
            "??=",
            "write `if name == nil { name = ... }`",
        ),
        (
            "rooms[\"a\"] ??= []",
            "??=",
            "write `if rooms[\"a\"] == nil { rooms[\"a\"] = ... }`",
        ),
        ("on &&= flags > 1", "&&=", "write `on = on && ...`"),
        ("on ||= flags > 1", "||=", "write `on = on || ...`"),
        ("on = on ||= true", "||=", "write `on = on || ...`"),
    ] {
        refused(body, "E0107", marked, help);
        refused(body, "E0107", marked, "might not evaluate or store");
    }
}
