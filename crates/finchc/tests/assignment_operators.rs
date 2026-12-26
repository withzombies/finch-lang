//! The assignment of every operator (`guide/src/basics.md`). `a op= b` stands
//! for `a = a op b`, so what matters here is what the short form adds: the
//! place is evaluated once, and `??=`, `&&=` and `||=` evaluate and store
//! their value only if it is needed.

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
struct Inner { var name: String?
    var bits: UInt8
    var on: Bool }
struct Outer { var inner: Inner
    let n: Int }
class Shelf { var outer: Outer
    var grid: [[UInt8]] = [[1, 2], [3, 4]]
    var maybe: [[Int?]] = [[nil, .some(1)]]
    var rooms: [String: [Int]] = [:]
    var log: [String] = [] }
func note<T>(_ shelf: Shelf, _ text: String, _ value: T) -> T { shelf.log += [text]; return value }
func taken(_ shelf: Shelf) -> [String] { let log = shelf.log; shelf.log = []; return log }
func shelf() -> Shelf { Shelf(outer: Outer(inner: Inner(name: nil, bits: 1, on: false), n: 1)) }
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
    shelf.outer.inner.name ??= note(shelf, "first", "a")
    shelf.outer.inner.name ??= note(shelf, "second", "b")
    assert(shelf.outer.inner.name == .some("a"))
    shelf.maybe[note(shelf, "at", 0)][0] ??= note(shelf, "nine", 9)
    shelf.maybe[note(shelf, "at", 0)][1] ??= note(shelf, "ten", 10)
    assert(shelf.maybe == [[.some(9), .some(1)]])
    assert(taken(shelf) == ["first", "at", "nine", "at"])
    shelf.outer.inner.on &&= note(shelf, "no", true)
    shelf.outer.inner.on ||= note(shelf, "or", true)
    shelf.outer.inner.on ||= note(shelf, "no", false)
    shelf.outer.inner.on &&= note(shelf, "and", false)
    assert(!shelf.outer.inner.on)
    assert(taken(shelf) == ["or", "and"])
    shelf.rooms[note(shelf, "key", "den")] ??= note(shelf, "empty", [])
    shelf.rooms[note(shelf, "key", "den")] ??= note(shelf, "no", [1])
    assert(shelf.rooms == ["den": []])
    assert(taken(shelf) == ["key", "empty", "key"])
}
func captured() {
    var held: [Int]? = nil
    var bits = 1
    let add = { (n: Int) in
        held ??= [n]
        bits <<= n
    }
    add(2)
    add(3)
    assert(held == .some([2]) && bits == 32)
}
func nested() {
    var twice: Int?? = nil
    twice ??= nil
    assert(twice != nil)
    twice ??= .some(4)
    assert(twice! == nil)
    var entries: [String: Int?] = [:]
    entries["a"] ??= nil
    entries["a"] ??= .some(3)
    assert(entries.count == 1 && entries["a"]! == nil)
}
"#;

#[test]
fn every_operator_updates_every_place_once() {
    let source = format!(
        "{EVERY_PLACE}func main() {{ numbers()  places()  captured()  nested()  print(\"ok\") }}\n"
    );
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
fn a_default_can_leave_wait_and_meet_objects() {
    passes(
        "assignment_defaults",
        r#"
import tasks
import time

class Log { var dropped: [Int] = [] }
class Bird { let id: Int
    let log: Log }
impl Drop for Bird { func drop() { self.log.dropped += [self.id] } }
class Nest { weak var guest: Bird?
    var owner: Bird?
    var birds: [Int: Bird] = [:] }
struct Name { let text: String
    let log: Log }
impl Equatable for Name { func equals(_ other: Name) -> Bool { self.text == other.text } }
impl Hashable for Name { func hash(into hasher: Hasher) { self.log.dropped += [0]; hasher.combine(self.text) } }
actor Cache { var values: [String: Int] = [:]
    var open: Bool = false }
impl Cache {
    func value(_ key: String) -> Int { self.values[key] ??= key.count; self.open ||= true; return self.values[key]! }
    func isOpen() -> Bool { self.open }
}
class Built { let id: Int
    var note: String?
    var ready: Bool }
impl Built {
    init(id: Int) {
        self.note = nil
        self.ready = false
        self.note ??= "new"
        self.id = id
        self.ready ||= self.id > 1
    }
}
func fetch(_ ok: Bool) -> Result<Int, String> { if ok { .ok(4) } else { .err("no") } }
func load(_ first: Bool, _ second: Bool) -> Result<Int, String> {
    var found: Int? = nil
    found ??= fetch(first)?
    found ??= fetch(second)?
    return .ok(found!)
}
func stop() -> Never { precondition(false); return stop() }
func certain(_ given: Int?) -> Int { var value = given; value ??= stop(); return value! }
func early(_ given: Int?) -> Int {
    var value = given
    value ??= if given == nil { return -1 } else { 5 }
    return value!
}
func generic<T>(_ given: T?, _ other: T) -> T { var value = given; value ??= other; return value! }
func slow(_ n: Int) -> Int { tasks.sleep(time.Duration.milliseconds(1)); return n }
func objects(_ log: Log) {
    let nest = Nest(guest: nil, owner: nil)
    let bird = Bird(id: 1, log: log)
    nest.guest ??= bird
    nest.guest ??= Bird(id: 2, log: log)
    assert(nest.guest!.id == 1)
    nest.owner ??= Bird(id: 3, log: log)
    nest.owner ??= Bird(id: 4, log: log)
    nest.birds[5] ??= Bird(id: 5, log: log)
    nest.birds[5] ??= Bird(id: 6, log: log)
    // Nothing was replaced and no other bird was made.
    assert(log.dropped.isEmpty)
}
func main() {
    assert(load(true, false) == .ok(4) && load(false, true) == .err("no"))
    assert(certain(.some(2)) == 2 && early(nil) == -1 && early(.some(3)) == 3)
    let text: String? = nil
    let known: [Int]? = .some([1])
    assert(generic(text, "a") == "a" && generic(known, [2]) == [1])
    let log = Log()
    objects(log)
    assert(log.dropped.sorted() == [1, 3, 5])
    let cache = Cache()
    assert(!cache.isOpen() && cache.value("abc") == 3 && cache.value("abc") == 3 && cache.isOpen())
    let built = Built(id: 2)
    assert(built.note == .some("new") && built.ready)
    var waited: Int? = nil
    waited ??= slow(7)
    par let child = slow(1)
    waited ??= child
    assert(waited == .some(7) && child == 1)
    let hashed = Log()
    var names: [Name: Int] = [Name(text: "a", log: hashed): 1]
    hashed.dropped = []
    names[Name(text: "a", log: hashed)] ??= 2
    // An entry that exists is looked up and not stored.
    assert(hashed.dropped.count == 1)
    assert(names[Name(text: "a", log: hashed)] == .some(1))
    print("ok")
}
"#,
    );
}

/// A default must not leave a second owner behind, because the update after
/// it would then copy the whole collection.
#[test]
fn an_update_after_a_default_does_not_copy() {
    let places = [
        ("var a: [String: V] = [\"k\": big]", "a[\"k\"]", true),
        ("let a = Field(map: [\"k\": big])", "a.map[\"k\"]", true),
        ("var a: V? = .some(big)", "a", false),
        ("let a = Field(map: [:])", "a.whole", false),
        ("var a: [V?] = [nil, .some(big)]", "a[1]", false),
        ("let a = Field(map: [:])", "a.rows[0]", false),
        ("var a = Part(id: 1, v: nil)", "a.v", false),
    ];
    for (ty, value, size) in [("Int", "i", 2_000_000), ("Item", "Item(n: i)", 400_000)] {
        let mut functions = String::new();
        let mut calls = String::new();
        for (index, (setup, place, is_entry)) in places.iter().enumerate() {
            let updated = format!("{place}!.appending({value})");
            let updated = if *is_entry {
                updated
            } else {
                format!(".some({updated})")
            };
            functions += &format!(
                "func t{index}(_ big: V) -> Int {{\n    {setup}\n    for i in 0..<5_000 {{\n        \
                 {place} ??= big\n        {place} = {updated}\n    }}\n    return {place}!.count\n}}\n"
            );
            calls += &format!("    assert(t{index}(big) == {size} + 5_000)\n");
        }
        passes(
            "assignment_growth",
            &format!(
                "class Item {{ let n: Int }}\ntypealias V = [{ty}]\n\
                 class Field {{ var map: [String: V]\n    var whole: V? = nil\n    var rows: [V?] = [nil] }}\n\
                 struct Part {{ let id: Int\n    var v: V? }}\n{functions}func main() {{\n    var big: V = []\n    \
                 for i in 0..<{size} {{ big += [{value}] }}\n{calls}    print(\"ok\")\n}}\n"
            ),
        );
    }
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
            "flags &&= true",
            "E0331",
            "flags",
            "`&&=` is not defined for `Int`",
        ),
        ("on ||= 1", "E0371", "1", "expected `Bool`, found `Int`"),
        (
            "flags ??= 1",
            "E0331",
            "flags",
            "`??=` needs a place that can be `nil`",
        ),
        ("name ??= nil", "E0348", "nil", "expected `String`"),
        ("name ??= 3", "E0371", "3", "expected `String`, found `Int`"),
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
        ("rooms[\"a\"] ??= [true]", "E0371", "true", "expected `Int`"),
        (
            "fixed ??= 1",
            "E0324",
            "fixed",
            "cannot assign to immutable `let`",
        ),
        ("given |= 1", "E0324", "given", "immutable parameter"),
        ("_ ??= 1", "E0107", "_", "compound assignment"),
        (
            "(flags, on) &&= true",
            "E0107",
            "(flags",
            "compound assignment",
        ),
        (
            "var late: Int?\n    late ??= 1",
            "E0327",
            "late ??=",
            "late",
        ),
        (
            "let late: Int\n    on &&= if flags > 0 { late = 1; true } else { late = 2; false }\n    print(late)",
            "E0327",
            "late)",
            "late",
        ),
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
