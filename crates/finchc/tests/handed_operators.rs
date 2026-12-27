//! An operator on a type of a program hands its left value over, as the call
//! of the method that it stands for does.

#![allow(clippy::expect_used, clippy::panic)]

pub mod common;

use common::{check_all, check_both};

/// Each result is compared with the call of the method, for both what it
/// holds and when each object ends.
const SAME_AS_THE_METHOD: &str = r#"
let ended = Atomic(0)
let order = Atomic(0)
class Token { let id: Int }
impl Drop for Token {
    func drop() {
        _ = ended.add(1)
        _ = order.add(order.read() * 9 + self.id)
    }
}
func step(_ name: String) {
    let (count, ids) = (ended.read(), order.read())
    _ = ended.add(-count)
    _ = order.add(-ids)
    print(f"{name}: {count} ended, {ids}")
}
struct Bag { let items: [Token]; let name: String = "" }
func bag(_ ids: [Int]) -> Bag { Bag(items: ids.map { id in Token(id: id) }) }
impl Bag { func ids() -> [Int] { self.items.map { item in item.id } } }
impl Addable for Bag {
    func adding(_ other: Bag) -> Bag {
        let items = self.items.appending(contentsOf: other.items)
        return self.copy(items: items, name: self.name + "+")
    }
}
impl Additive for Bag {
    func subtracting(_ other: Bag) -> Bag {
        var items = self.items
        for _ in other.items { items = items.removingFirst() }
        return self.copy(items: items, name: self.name + "-")
    }
}
impl Signed for Bag {
    func negated() -> Bag {
        let items = self.items.removingLast()
        return self.copy(items: items)
    }
}
impl Multiplicative for Bag {
    func multiplied(by other: Bag) -> Bag {
        let items = self.items.appending(Token(id: other.items.count))
        return self.copy(items: items)
    }
}
impl Divisible for Bag {
    func divided(by other: Bag) -> Bag { if other.items.isEmpty { self } else { other } }
}
impl Remainder for Bag {
    func remainder(dividingBy other: Bag) -> Bag {
        let items = self.items.removing(at: other.items.count)
        return self.copy(items: items)
    }
}
func last(_ b: Bag) -> Bag { Bag(items: [b.items[b.items.count - 1]]) }
func failing(_ b: Bag, _ n: Int) -> Result<Bag, String> { if n < 0 { .err("negative") } else { .ok(b) } }
func joined<T: Addable>(_ a: T, _ b: T) -> T {
    var all = a
    all = all + b
    all += b
    return all
}

func locals() {
    var x = bag([1, 2, 3])
    x = x PLUS bag([4])
    step("plus")
    x = x MINUS bag([5])
    step("minus")
    x = x TIMES bag([])
    step("times")
    x = x REM bag([6])
    step("remainder")
    x = NEG x
    step("negated")
    x = x OVER bag([7])
    step("divided")
    print(f"{x.ids()!r} {x.name}")
}
func aliases() {
    var a = bag([1, 2])
    a = a PLUS a
    print(f"{a.ids()!r} {a.name}")
    a = a PLUS last(a)
    print(f"{a.ids()!r}")
    a = last(a) PLUS a
    print(f"{a.ids()!r}")
    let old = a
    a = a MINUS bag([9])
    print(f"{old.ids()!r} {a.ids()!r}")
    let read = { a.ids() }
    a = a PLUS last(a)
    print(f"{read()!r}")
    a = (a PLUS a) PLUS a
    print(f"{a.items.count} {a.name}")
}
func places() {
    var row = [bag([1]), bag([2])]
    row[0] = row[0] PLUS row[1]
    row[1] = row[1] PLUS row[1]
    var table = ["a": bag([3])]
    table["a"] = (table["a"] ?? bag([])) PLUS row[0]
    print(f"{row[0].ids()!r} {row[1].ids()!r} {(table["a"] ?? bag([])).ids()!r}")
}
func early(_ n: Int) -> Result<Int, String> {
    var x = bag([1, 2])
    x = x PLUS failing(x, n)?
    step("  before the failure")
    x = failing(x PLUS bag([3]), -n)?
    return .ok(x.items.count)
}
func main() {
    locals()
    step("locals")
    aliases()
    step("aliases")
    places()
    step("places")
    print(f"{early(-1)!r}")
    step("left early")
    print(f"{early(1)!r}")
    step("left late")
    print(f"{joined(bag([1]), bag([2])).ids()!r} {joined("a", "b")} {joined([1], [2])!r} {joined(1, 2)}")
    step("generic")
}
"#;

/// `x PLUS y` as an operator, or as `x.adding(y)`.
fn spelled(method: bool) -> String {
    let mut source = SAME_AS_THE_METHOD.replace("NEG x", if method { "x.negated()" } else { "-x" });
    for (word, sign, call) in [
        (" PLUS ", " + ", ".adding"),
        (" MINUS ", " - ", ".subtracting"),
        (" TIMES ", " * ", ".multiplied"),
        (" REM ", " % ", ".remainder"),
        (" OVER ", " / ", ".divided"),
    ] {
        while let Some(at) = source.find(word) {
            if !method {
                source = source.replace(word, sign);
                break;
            }
            let rest = &source[at + word.len()..];
            let end = operand_end(rest);
            let label = match word {
                " TIMES " | " OVER " => "by: ",
                " REM " => "dividingBy: ",
                _ => "",
            };
            source = format!(
                "{}{call}({label}{}){}",
                &source[..at],
                &rest[..end],
                &rest[end..]
            );
        }
    }
    source
}

/// The end of a name with calls and subscripts behind it.
fn operand_end(text: &str) -> usize {
    let mut depth = 0;
    for (at, each) in text.char_indices() {
        match each {
            '(' | '[' => depth += 1,
            ')' | ']' if depth > 0 => depth -= 1,
            _ if depth > 0 || each.is_alphanumeric() || "_.?".contains(each) => {}
            _ => return at,
        }
    }
    text.len()
}

#[test]
fn an_operator_ends_each_object_when_its_method_would() {
    check_all("methods", &spelled(true), EXPECTED);
    check_all("operators", &spelled(false), EXPECTED);
}

const EXPECTED: &str = r#"plus: 0 ended, 0
minus: 2 ended, 15
times: 0 ended, 0
remainder: 2 ended, 36
negated: 1 ended, 0
divided: 2 ended, 42
[7] 
locals: 1 ended, 7
[1, 2, 1, 2] +
[1, 2, 1, 2, 2]
[2, 1, 2, 1, 2, 2]
[2, 1, 2, 1, 2, 2] [1, 2, 1, 2, 2]
[1, 2, 1, 2, 2, 2]
18 +-+++
aliases: 3 ended, 921
[1, 2] [2, 2] [3, 1, 2]
places: 3 ended, 321
err("negative")
left early: 2 ended, 21
  before the failure: 0 ended, 0
err("negative")
left late: 3 ended, 321
[1, 2, 2] abb [1, 2, 2] 5
generic: 2 ended, 21
"#;

/// `x += y` reads `x` before it evaluates `y`, and a trap in the method has
/// the place of the operator.
#[test]
fn a_compound_assignment_hands_its_target_over() {
    let source = r#"
let ended = Atomic(0)
class Token { let id: Int }
impl Drop for Token { func drop() { _ = ended.add(1) } }
struct Bag { let items: [Token] }
func bag(_ ids: [Int]) -> Bag { Bag(items: ids.map { id in Token(id: id) }) }
impl Bag { func ids() -> [Int] { self.items.map { item in item.id } } }
impl Addable for Bag {
    func adding(_ other: Bag) -> Bag {
        let items = self.items.appending(contentsOf: other.items)
        return self.copy(items: items)
    }
}
func same(_ b: Bag) -> Bag { b }
func failing(_ b: Bag, _ n: Int) -> Result<Bag, String> { if n < 0 { .err("negative") } else { .ok(b) } }
func changes() -> Result<Int, String> {
    var a = bag([1, 2])
    a += a
    a += same(a) + bag([3])
    print(f"{a.ids()!r}")
    var row = [bag([4]), bag([5])]
    row[0] += row[1]
    row[1] += row[1]
    var at = 0
    let next = { () -> Int in
        at += 1
        return at - 1
    }
    row[next()] += row[next()]
    print(f"{row[0].ids()!r} {row[1].ids()!r} {at}")
    let replace = { () -> Bag in
        a = bag([7])
        return bag([8])
    }
    a += replace()
    print(f"{a.ids()!r}")
    a += failing(a, -1)?
    return .ok(1)
}
func main() {
    print(f"{changes()!r} {ended.read()}")
}
"#;
    let expected = "[1, 2, 1, 2, 1, 2, 1, 2, 3]\n[4, 5, 5, 5] [5, 5] 2\n[1, 2, 1, 2, 1, 2, 1, 2, 3, 8]\nerr(\"negative\") 7\n";
    check_all("compound", source, expected);
}

/// Nothing is copied in the places that a program names itself.
#[test]
fn an_operator_a_chain_and_a_map_change_in_place() {
    let source = r#"
import testing
class Token { let id: Int }
impl Drop for Token { func drop() {} }
struct Bag<T> { let items: [T] }
impl<T> Bag<T> {
    func one(_ item: T) -> Bag<T> { self.copy(items: self.items.appending(item)) }
    func two(_ item: T) -> Bag<T> { self.one(item).one(item) }
}
impl<T> Addable for Bag<T> {
    func adding(_ other: Bag<T>) -> Bag<T> { self.copy(items: self.items + other.items) }
}
func many<T>(_ make: (Int) -> T) -> [T] {
    var all: [T] = []
    for n in 0..<200 { all = all.appending(make(n)) }
    return all
}
func forms<T: Send>(_ make: (Int) -> T) {
    testing.expectInPlace {
        let more = Bag(items: [make(0)])
        let start = { () -> Bag<T> in Bag(items: many(make)) }
        var x = start()
        x = x + more
        x += more
        x = x + more + more
        x = x.one(make(1)).one(make(2))
        x = x.one(make(1)).two(make(2)).one(make(3))
        var row = [start()]
        row[0] = row[0] + more
        row[0] += more
        row[0] = row[0].one(make(1)).one(make(2))
        var table = ["a": start()]
        table["a"] = (table["a"] ?? more) + more
        table["a"] = (table["a"] ?? more).one(make(1)).two(make(2))
        let mutex = Mutex(start())
        mutex.withLock { x in (x + more, ()) }
        var slots: [[T]?] = [.some(many(make))]
        slots[0] = slots[0].map { list in list.appending(make(1)) }
        var slot: [T]? = .some(many(make))
        slot = slot.map { list in list.appending(make(1)) }
        slot = slot.andThen { list in .some(list.appending(make(1))) }
        slot = slot.map { list in list.appending(make(1)) }.map { list in list.appending(make(2)) }
        let add = { (list: [T]?) -> [T] in (list ?? []).appending(make(1)) }
        slots[0] = .some(add(slots[0]))
        slots[0] = slots[0].andThen { list in .some(list.appending(make(1))) }
        print(f"{x.items.count} {row[0].items.count} {(slots[0] ?? []).count} {(slot ?? []).count}")
    }
}
func main() {
    forms { n in n }
    forms { n in f"bird {n}" }
    forms { n in Token(id: n) }
}
"#;
    check_both(
        "in place",
        source,
        "210 204 203 204\n210 204 203 204\n210 204 203 204\n",
    );
}

/// The closure of `map` can read everything but the place that is changed.
#[test]
fn a_map_of_an_element_keeps_what_others_hold() {
    let source = r#"
let ended = Atomic(0)
class Token { let id: Int }
impl Drop for Token { func drop() { _ = ended.add(1) } }
func ids(_ list: [Token]?) -> [Int] { (list ?? []).map { item in item.id } }
func main() {
    var slots: [[Token]?] = [.some([Token(id: 1)]), nil, .some([Token(id: 2)])]
    let old = slots[0]
    slots[0] = slots[0].map { list in list.appending(Token(id: 3)) }
    slots[1] = slots[1].map { list in list.appending(Token(id: 4)) }
    slots[2] = slots[2].andThen { list in if list.count > 1 { .some(list) } else { nil } }
    print(f"{ids(old)!r} {ids(slots[0])!r} {ids(slots[1])!r} {ids(slots[2])!r} {ended.read()}")
    var again = slots[0]
    again = again.map { list in list + (again ?? []) }
    print(f"{ids(again)!r} {ids(slots[0])!r}")
}
"#;
    check_all(
        "optional elements",
        source,
        "[1] [1, 3] [] [] 1\n[1, 3, 1, 3] [1, 3]\n",
    );
}
