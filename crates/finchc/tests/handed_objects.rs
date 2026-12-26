//! What happens to the objects in a value that a method takes over.
//!
//! `x = x.method(...)` gives the collections in `x` to the method. These
//! programs run every path on which the old value could still be read, and
//! compare the results and the order of drops.

#![allow(clippy::expect_used, clippy::panic)]

pub mod common;

use common::{check_all, check_both};

/// Every way out of a method and of its caller. A token writes down that it
/// ends, so the result shows when each one ends and that none ends twice.
const PATHS: &str = r#"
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
struct Bag { let items: [Token]; let spare: [Token] = []; let tag: Int = 0 }
func bag(_ ids: [Int]) -> Bag { Bag(items: ids.map { id in Token(id: id) }) }
func checked(_ n: Int) -> Result<Int, String> { if n < 0 { .err("negative") } else { .ok(n) } }

impl Bag {
    func ids() -> [Int] { self.items.map { item in item.id } }
    func removing() -> Bag {
        let items = self.items.removingFirst()
        step("  in the method")
        return self.copy(items: items)
    }
    func adding(_ id: Int) -> Bag {
        let items = self.items.appending(Token(id: id))
        return self.copy(items: items)
    }
    func failing(_ n: Int) -> Result<Bag, String> {
        let items = self.items.removingFirst()
        let tag = checked(n)?
        return .ok(self.copy(items: items, tag: tag))
    }
    func refusing(_ n: Int) -> Result<Bag, String> {
        _ = checked(n)?
        let items = self.items.removingFirst()
        return .ok(self.copy(items: items))
    }
    func both(_ other: Bag) -> Bag {
        let items = self.items.appending(contentsOf: other.items)
        return self.copy(items: items)
    }
    func with(_ make: () -> Int) -> Bag {
        let items = self.items.appending(Token(id: make()))
        return self.copy(items: items)
    }
    func first(_ keep: Bool) -> Bag {
        if keep { return self }
        let items = self.items.removingFirst()
        return self.copy(items: items)
    }
    func remembering() -> (() -> Int, Bag) {
        let items = self.items.removingFirst()
        return ({ self.items.count }, self.copy(items: items))
    }
}
func local() {
    var x = bag([1, 2, 3])
    x = x.removing()
    step("removed")
    let old = x
    x = x.removing()
    step("another name")
    print(f"{old.ids()!r} {x.ids()!r}")
    x = x.adding(4).adding(5).first(false)
    step("a chain")
    print(f"{x.ids()!r}")
}
func early(_ n: Int, _ m: Int) -> Result<Int, String> {
    var x = bag([1, 2, 3])
    var row = [bag([4, 5]), bag([6])]
    var table: [String: Bag] = [:]
    table["a"] = bag([7, 8])
    x = x.refusing(n)?
    step("  the variable")
    row[0] = row[0].failing(n)?
    step("  an element")
    table["a"] = (table["a"] ?? bag([])).failing(m)?
    step("  an entry")
    x = x.failing(m)?
    return .ok(x.items.count + row[0].items.count + (table["a"] ?? bag([])).items.count)
}
func arguments() {
    var x = bag([1, 2])
    x = x.both(x)
    print(f"{x.ids()!r}")
    x = x.adding(x.items.count).adding(x.ids()[1])
    print(f"{x.ids()!r}")
    x = x.both(x.both(x.first(false)))
    print(f"{x.ids()!r}")
    x = x.with { x.items.count }
    print(f"{x.ids()!r}")
    let count = { x.items.count }
    x = x.first(false)
    print(f"{count()} {x.items.count}")
    let (before, next) = x.remembering()
    print(f"{before()} {next.items.count} {x.items.count}")
}
func captured() {
    var x = bag([1, 2, 3])
    let read = { x.ids() }
    let change = { x = x.removing() }
    change()
    print(f"{read()!r}")
    x = x.first(false)
    print(f"{read()!r}")
}
func cleanup() {
    var x = bag([1, 2, 3])
    var left = 0
    scoped { x = x.removing() } onExit: { left = x.items.count }
    print(f"{x.ids()!r} {left}")
}
func rounds() {
    var x = bag([1, 2, 3, 4])
    var y = bag([])
    for i in 0..<4 {
        if i == 1 { continue }
        y = x
        x = x.first(i == 2)
        if i == 2 { break }
    }
    print(f"{x.ids()!r} {y.ids()!r}")
    while x.items.count > 1 { x = x.first(false) }
    print(f"{x.ids()!r} {y.ids()!r}")
}
func main() {
    local()
    step("local")
    print(f"{early(1, 1)!r}")
    step("no failure")
    print(f"{early(-1, 1)!r}")
    step("a failure before the change")
    print(f"{early(1, -1)!r}")
    step("a failure after the change")
    arguments()
    step("arguments")
    captured()
    step("captured")
    cleanup()
    step("cleanup")
    rounds()
    step("rounds")
}
"#;

#[test]
fn every_way_out_ends_each_object_once_and_in_the_same_order() {
    let expected = r#"  in the method: 1 ended, 1
removed: 0 ended, 0
  in the method: 0 ended, 0
another name: 0 ended, 0
[2, 3] [3]
a chain: 0 ended, 0
[4, 5]
local: 4 ended, 3254
  the variable: 1 ended, 1
  an element: 1 ended, 4
  an entry: 1 ended, 7
ok(3)
no failure: 5 ended, 28653
err("negative")
a failure before the change: 8 ended, 32187654
  the variable: 1 ended, 1
  an element: 1 ended, 4
err("negative")
a failure after the change: 6 ended, 786532
[1, 2, 1, 2]
[1, 2, 1, 2, 4, 2]
[1, 2, 1, 2, 4, 2, 1, 2, 1, 2, 4, 2, 2, 1, 2, 4, 2]
[1, 2, 1, 2, 4, 2, 1, 2, 1, 2, 4, 2, 2, 1, 2, 4, 2, 17]
17 17
17 16 17
arguments: 5 ended, 172421
  in the method: 0 ended, 0
[2, 3]
[3]
captured: 3 ended, 123
  in the method: 0 ended, 0
[2, 3] 2
cleanup: 3 ended, 132
[2, 3, 4] [2, 3, 4]
[4] [2, 3, 4]
rounds: 4 ended, 1324
"#;
    check_all("paths", PATHS, expected);
}

/// The same for a cancellation. Work under a lock that does not wait goes on
/// to its end, and a method that waits leaves the old value in the mutex.
const CANCELLED: &str = r#"
import sync
import tasks
import time

let ended = Atomic(0)
let going = Atomic(0)
class Token { let id: Int }
impl Drop for Token { func drop() { _ = ended.add(1) } }
func step(_ name: String) {
    let count = ended.read()
    _ = ended.add(-count)
    print(f"{name}: {count} ended")
}
struct Bag { let items: [Token] }
func bag(_ count: Int) -> Bag {
    var items: [Token] = []
    for id in 0..<count { items = items.appending(Token(id: id)) }
    return Bag(items: items)
}

impl Bag {
    func removing() -> Bag {
        let items = self.items.removingFirst()
        return Bag(items: items)
    }
    func waiting() -> Bag {
        let items = self.items.removingFirst()
        _ = going.add(1)
        tasks.sleep(time.Duration.minutes(1))
        return Bag(items: items)
    }
    // Runs until somebody has asked it to stop, and does not wait.
    func working() -> Bag {
        var items = self.items.removingFirst()
        _ = going.add(1)
        while going.read() < 2 {}
        for id in 0..<3 { items = items.appending(Token(id: id)) }
        return Bag(items: items)
    }
}
func cancelled(_ work: () -> Void) {
    let stop = tasks.Cancellation()
    _ = going.add(-going.read())
    withScope { scope in
        scope.spawn {
            while going.read() == 0 { tasks.yieldNow() }
            stop.cancel()
            _ = going.add(1)
        }
        let done = tasks.withCancellation(stop) { () -> Result<Void, Never> in
            work()
            return .ok(())
        }
        print(match done { case .ok(_) => "finished"; case .err(_) => "cancelled" })
    }
}
func main() {
    cancelled {
        var x = bag(4)
        x = x.removing()
        x = x.waiting()
        print(f"{x.items.count}")
    }
    step("a variable")
    cancelled {
        var row = [bag(3), bag(2)]
        row[0] = row[0].waiting()
        print(f"{row.count}")
    }
    step("an element")

    let one = Mutex(bag(5))
    one.withLock { x in (x.removing(), ()) }
    step("under a lock")
    cancelled { one.withLock { x in (x.waiting(), ()) } }
    print(f"{one.read().items.count} are left")
    step("a wait under a lock")
    cancelled { one.withLock { x in (x.working(), ()) } }
    print(f"{one.read().items.count} are left")
    step("work under a lock")

    let two = Mutex(bag(3))
    cancelled { sync.withLocks(one, two) { x, y in ((y.removing(), x.working()), ()) } }
    print(f"{one.read().items.count} and {two.read().items.count} are left")
    step("two locks")
    let sizes = one.withLock { x in (x.removing(), (1, "text")) }
    print(f"{sizes.0} {sizes.1} {one.read().items.count}")
    step("a reply")
    let before = one.withLock { x in (x.removing(), x.items.count) }
    print(f"{before} {one.read().items.count}")
    step("a reply from the old value")
}
"#;

#[test]
fn a_cancellation_loses_no_object_and_leaves_no_mutex_empty() {
    let expected = r#"cancelled
a variable: 4 ended
cancelled
an element: 5 ended
under a lock: 1 ended
cancelled
4 are left
a wait under a lock: 0 ended
cancelled
6 are left
work under a lock: 1 ended
cancelled
2 and 8 are left
two locks: 2 ended
1 text 1
a reply: 1 ended
1 0
a reply from the old value: 1 ended
"#;
    check_both("cancelled", CANCELLED, expected);
}
