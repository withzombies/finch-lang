//! A method of a library type changes the collections inside its receiver in
//! place (`docs/rfcs/0046-library-updates-in-place.md`).
//!
//! These tests count the items that are copied, which is none. For what happens
//! to the objects in a value that was handed over see `handed_objects.rs`.

#![allow(clippy::expect_used, clippy::panic)]

pub mod common;

use common::{check_all, check_both};

const LIBRARY: &str = r#"
import testing
import tasks

struct Part<T> { let list: [T]; let name: String = "" }
struct Bag<T> {
    let items: [T]
    let names: [String: Int] = [:]
    let seen: Set<Int>
    let part: Part<T>
    let maybe: [T]? = nil
    let tag: Int = 0
}
func bag<T>(_ item: T) -> Bag<T> {
    var items: [T] = []
    for _ in 0..<50 { items = items.appending(item) }
    return Bag(items: items, seen: Set(), part: Part(list: items.map { i in i }), maybe: .some(items.map { i in i }))
}
impl<T> Part<T> {
    func adding(_ x: T, _ n: Int) -> Part<T> {
        let list = self.list.appending(x)
        return self.copy(list: list, name: f"{n}")
    }
}
func adding<T>(_ part: Part<T>, _ x: T, _ n: Int) -> Part<T> { part.adding(x, part.list.count + n) }
func checked(_ n: Int) -> Result<Int, String> { if n < 0 { .err("negative") } else { .ok(n) } }

impl<T> Bag<T> {
    func one(_ x: T, _ n: Int) -> Bag<T> { self.copy(items: self.items.appending(x)) }
    func several(_ x: T, _ n: Int) -> Bag<T> {
        let items = self.items.appending(x)
        let names = self.names.inserting(n, forKey: f"{n}")
        return self.copy(items: items, names: names)
    }
    func variable(_ x: T, _ n: Int) -> Bag<T> {
        var items = self.items
        var seen = self.seen
        items = items.appending(x)
        seen = seen.inserting(n)
        items[0] = x
        return self.copy(items: items, seen: seen)
    }
    func branches(_ x: T, _ n: Int) -> Bag<T> {
        if n == 1 { return self.copy(items: self.items.replacing(at: 0, with: x)) }
        if n == 2 { return self.copy(part: self.part.copy(list: self.part.list.appending(x))) }
        return self.copy(items: self.items.appending(x))
    }
    func looped(_ x: T, _ n: Int) -> Bag<T> {
        var items = self.items
        for _ in 0..<2 { items = items.appending(x) }
        return self.copy(items: items)
    }
    func early(_ x: T, _ n: Int) -> Bag<T> {
        guard self.tag == 0 && !self.items.isEmpty else { return self }
        let items = self.items.appending(x)
        return Bag(items: items, names: self.names, seen: self.seen, part: self.part, maybe: self.maybe)
    }
    func nested(_ x: T, _ n: Int) -> Bag<T> {
        let list = self.part.list.appending(x)
        let part = self.part.copy(list: list)
        return self.copy(part: part)
    }
    /// Reads a collection in the arguments of its own update.
    func arguments(_ x: T, _ n: Int) -> Bag<T> {
        let names = self.names.inserting(self.names.count, forKey: "b")
        let part = adding(self.part, x, self.part.list.count)
        let items = self.items.appending(contentsOf: self.items.prefix(1))
        return self.copy(items: items, names: names, part: part)
    }
    func optional(_ x: T, _ n: Int) -> Bag<T> {
        let maybe = (self.maybe ?? []).appending(x)
        return self.copy(maybe: .some(maybe))
    }
    func matched(_ x: T, _ n: Int) -> Bag<T> {
        let items = match n % 2 {
            case 0 => self.items.appending(x)
            case _ => self.items.removingLast()
        }
        return self.copy(items: items)
    }
    func waits(_ x: T, _ n: Int) -> Bag<T> {
        var items = self.items.appending(x)
        tasks.yieldNow()
        items = items.appending(x)
        return self.copy(items: items)
    }
    func calls(_ x: T, _ n: Int) -> Bag<T> { self.several(x, n).variable(x, n).nested(x, n) }
    func handsOn(_ x: T, _ n: Int) -> Bag<T> { self.copy(items: longer(self.items, x)) }
}
func longer<T>(_ items: [T], _ x: T) -> [T] {
    var all = items
    all = all.appending(x)
    return all
}
"#;

const FORMS: &[&str] = &[
    "one",
    "several",
    "variable",
    "branches",
    "looped",
    "early",
    "nested",
    "optional",
    "matched",
    "waits",
    "calls",
    "handsOn",
    "arguments",
];

/// Item types and a value of each.
const ITEMS: &[(&str, &str)] = &[
    ("Int", "i"),
    ("String", "f\"number {i}\""),
    ("Plain", "Plain(id: i)"),
    ("Noisy", "Noisy(id: i)"),
];

/// A program that updates a value in every form and stops if one copies.
fn updates(place: &str, leave_out: &str) -> String {
    let mut source = LIBRARY.to_owned();
    source.push_str("class Plain { let id: Int }\n");
    source.push_str("let ended = Atomic(0)\nclass Noisy { let id: Int }\n");
    source.push_str("impl Drop for Noisy { func drop() { _ = ended.add(1) } }\n");
    let mut calls = String::new();
    for (ty, value) in ITEMS {
        for form in FORMS.iter().filter(|form| **form != leave_out) {
            let body = place
                .replace("TYPE", ty)
                .replace("VALUE", value)
                .replace("FORM", form);
            source.push_str(&format!("func {form}{ty}() {{\n{body}}}\n"));
            calls.push_str(&format!("    {form}{ty}()\n"));
        }
    }
    source + "func main() {\n" + &calls + "    print(\"in place\")\n}\n"
}

#[test]
fn a_method_with_statements_updates_a_local_in_place() {
    let place = "    testing.expectInPlace {
        let i = 7
        var x: Bag<TYPE> = bag(VALUE)
        for i in 0..<6 { x = x.FORM(VALUE, i) }
        precondition(x.items.count > 40)
    }
";
    check_both("locals", &updates(place, ""), "in place\n");
}

/// The other places that only the function itself can read, and arguments that
/// read the variable too.
#[test]
fn elements_entries_and_chains_update_in_place() {
    let place = "    testing.expectInPlace {
        let i = 7
        var row: [Bag<TYPE>] = [bag(VALUE)]
        for i in 0..<4 { row[0] = row[0].FORM(VALUE, i) }
        var table: [String: Bag<TYPE>] = [:]
        table[\"a\"] = bag(VALUE)
        for i in 0..<4 { table[\"a\"] = (table[\"a\"] ?? bag(VALUE)).FORM(VALUE, i) }
        var x: Bag<TYPE> = bag(VALUE)
        for i in 0..<4 { x = x.FORM(VALUE, x.items.count).several(VALUE, i).FORM(VALUE, i) }
    }
";
    check_both("places", &updates(place, ""), "in place\n");
}

#[test]
fn a_value_under_a_lock_updates_in_place_unless_the_method_waits() {
    let place = "    testing.expectInPlace {
        let i = 7
        let mutex = Mutex(bag(VALUE))
        for i in 0..<4 { mutex.withLock { x in (x.FORM(VALUE, i), ()) } }
        for i in 0..<4 { _ = mutex.withLock { x in (x.FORM(VALUE, i), (i, true)) } }
    }
";
    check_both("mutexes", &updates(place, "waits"), "in place\n");
}

/// `map` and `filter` build their result in a variable without a name.
#[test]
fn a_list_of_files_or_tokens_is_built_in_place() {
    let source = "
import testing
let ended = Atomic(0)
class Token { let id: Int }
impl Drop for Token { func drop() { _ = ended.add(1) } }
func main() {
    testing.expectInPlace {
        let tokens = [1, 2, 3, 4, 5, 6, 7, 8].map { id in Token(id: id) }
        let some = tokens.filter { token in token.id % 2 == 0 }.map { token in token }
        print(some.count)
    }
    print(ended.read())
}
";
    check_both("built", source, "4\n8\n");
}

#[test]
fn a_failure_before_or_after_the_change_does_not_copy() {
    let source = format!(
        "{LIBRARY}{}",
        r#"
class Plain { let id: Int }
impl<T> Bag<T> {
    func before(_ x: T, _ n: Int) -> Result<Bag<T>, String> {
        _ = checked(n)?
        let items = self.items.appending(x)
        return .ok(self.copy(items: items))
    }
    func after(_ x: T, _ n: Int) -> Result<Bag<T>, String> {
        let items = self.items.appending(x)
        let tag = checked(n)?
        return .ok(self.copy(items: items, tag: tag))
    }
}
func many(_ last: Int) -> Result<Int, String> {
    var x = bag(Plain(id: 1))
    for i in 0..<5 {
        x = x.before(Plain(id: i), i)?
        x = x.after(Plain(id: i), i)?
    }
    x = x.after(Plain(id: 9), last)?
    return .ok(x.items.count)
}
func main() {
    testing.expectInPlace { precondition(many(1) == .ok(61)) }
    testing.expectInPlace { precondition(many(-1) == .err("negative")) }
    print("in place")
}
"#
    );
    check_both("failures", &source, "in place\n");
}

const LATER_READS: &str = r#"
struct Bag { let items: [Int]; let names: [String] = []; let tag: Int = 0 }
struct Room { let bag: Bag; let title: String = "" }
func checked(_ n: Int) -> Result<Int, String> { if n < 0 { .err("negative") } else { .ok(n) } }

impl Bag {
    func late(_ n: Int) -> (Bag, Int) {
        let items = self.items.appending(n)
        return (self.copy(items: items), self.items.count)
    }
    func whole(_ n: Int) -> (Bag, [Int]) {
        let items = self.items.appending(n)
        return (self, items)
    }
    func renamed(_ n: Int) -> (Int, [Int]) {
        let items = self.items.appending(n)
        let other = self
        return (other.items.count, items)
    }
    func onFailure(_ n: Int) -> Bag {
        let items = self.items.appending(n)
        let tag = match checked(n) {
            case .ok(v) => v
            case .err(_) => { return Bag(items: self.items) }
        }
        return Bag(items: items, tag: tag)
    }
    func rounds() -> Int {
        var sum = 0
        for i in 0..<3 {
            let items = self.items.appending(i)
            sum += items.count
        }
        return sum
    }
    func captured(_ n: Int) -> (() -> Int, [Int]) {
        let items = self.items.appending(n)
        return ({ self.items.count }, items)
    }
    func capturedFirst(_ n: Int) -> Int {
        let count = { self.items.count }
        let items = self.items.appending(n)
        return items.count * 100 + count()
    }
    func cleanup(_ n: Int) -> (Int, [Int]) {
        var seen = 0
        let items = scoped { self.items.appending(n) } onExit: { seen = self.items.count }
        return (seen, items)
    }
    func eitherWay(_ n: Int) -> Bag {
        var items = self.items
        if n > 0 { items = items.appending(n) } else { return self }
        return self.copy(items: items, names: self.names.appending(f"{self.items.count}"))
    }
    func inTurn(_ n: Int) -> Bag {
        let first = self.items.appending(n)
        let second = self.items.appending(n + 1)
        return Bag(items: first + second)
    }
}
impl Room {
    func around(_ n: Int) -> (Room, [Int]) {
        let items = self.bag.items.appending(n)
        return (self.copy(title: "around"), items)
    }
    func again(_ n: Int) -> Room {
        var bag = self.bag
        for i in 0..<n {
            let items = bag.items.appending(i)
            bag = Bag(items: items, names: bag.names.appending(f"{i}"), tag: self.bag.items.count)
        }
        return self.copy(bag: bag)
    }
}
func main() {
    let kept = Bag(items: [1, 2], names: ["a"])
    let (late, before) = kept.late(3)
    print(f"{late.items!r} {before}")
    let (whole, more) = kept.whole(3)
    print(f"{whole.items!r} {more!r}")
    let (count, items) = kept.renamed(3)
    print(f"{count} {items!r}")
    print(f"{kept.onFailure(3).items!r} {kept.onFailure(-3).items!r}")
    print(f"{kept.rounds()}")
    let (read, longer) = kept.captured(3)
    print(f"{read()} {longer!r} {kept.capturedFirst(3)}")
    let (seen, rest) = kept.cleanup(3)
    print(f"{seen} {rest!r}")
    print(f"{kept.eitherWay(3).items!r} {kept.eitherWay(3).names!r} {kept.eitherWay(0).items!r}")
    print(f"{kept.inTurn(3).items!r}")
    let room = Room(bag: kept, title: "room")
    let (around, inside) = room.around(3)
    print(f"{around.bag.items!r} {around.title} {inside!r}")
    let again = room.again(2)
    print(f"{again.bag.items!r} {again.bag.names!r} {again.bag.tag} {again.title}")
    print(f"{kept.items!r} {kept.names!r} {room.bag.items!r}")
}
"#;

#[test]
fn a_field_that_is_read_later_keeps_its_value() {
    let expected = "[1, 2, 3] 2
[1, 2] [1, 2, 3]
2 [1, 2, 3]
[1, 2, 3] [1, 2]
9
2 [1, 2, 3] 302
2 [1, 2, 3]
[1, 2, 3] [\"a\", \"2\"] [1, 2]
[1, 2, 3, 1, 2, 4]
[1, 2] around [1, 2, 3]
[1, 2, 0, 1] [\"a\", \"0\", \"1\"] 2 room
[1, 2] [\"a\"] [1, 2]
";
    check_all("later_reads", LATER_READS, expected);
}

/// What a closure does with its own variables changes nothing around the call.
#[test]
fn a_closure_with_a_variable_of_its_own_updates_in_place() {
    let place = "    testing.expectInPlace {
        let i = 7
        var x: [Bag<TYPE>] = [bag(VALUE)]
        for i in 0..<4 {
            x = changing(x) { old in
                var next = old
                next = next.FORM(VALUE, i)
                return next
            }
        }
    }
";
    let helper = "func changing<T>(_ items: [T], _ change: (T) -> T) -> [T] {
    var items = items
    items[0] = change(items[0])
    return items
}
";
    let source = updates(place, "waits") + helper;
    check_both("own_variables", &source, "in place\n");
}
