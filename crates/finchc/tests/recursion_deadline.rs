//! A function that calls itself stops at a deadline through the check of its
//! stack, although it has no loop and never waits.
#![allow(clippy::expect_used, clippy::panic)]

use std::process::Command;
use std::time::Duration;

pub mod common;

fn run(name: &str, source: &str) {
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile(name, source, release);
        let out = common::run_bounded(&mut Command::new(&binary), Duration::from_secs(60));
        assert!(out.status.success(), "release={release} {out:?}");
        assert_eq!(out.stdout, b"ok\n", "release={release} {out:?}");
    }
}

/// Each of these would run for hours.
#[test]
fn direct_mutual_closure_and_trait_recursion_stop() {
    run(
        "endless_calls",
        r#"
import tasks
import time

func fib(_ n: Int) -> Int { if n < 2 { n } else { fib(n - 1) + fib(n - 2) } }

func even(_ n: Int) -> Int { if n < 2 { n } else { odd(n - 1) + odd(n - 2) } }
func odd(_ n: Int) -> Int { if n < 2 { n } else { even(n - 1) + even(n - 2) } }

func twice(_ n: Int, _ next: (Int) -> Int) -> Int { next(n - 1) + next(n - 2) }
func through(_ n: Int) -> Int {
    if n < 2 { n } else { twice(n, { m in through(m) }) }
}

trait Shape { func size(_ n: Int) -> Int }
struct Leaf {}
impl Shape for Leaf {
    func size(_ n: Int) -> Int { n }
}
struct Pair { let left: any Shape }
impl Shape for Pair {
    func size(_ n: Int) -> Int {
        if n < 2 { return self.left.size(n) }
        let same: any Shape = self
        return same.size(n - 1) + same.size(n - 2)
    }
}

func generic<T: Shape>(_ shape: T, _ n: Int) -> Int {
    if n < 2 { shape.size(n) } else { generic(shape, n - 1) + generic(shape, n - 2) }
}

func expires(_ body: () -> Int) {
    let result = tasks.withTimeout(time.Duration.milliseconds(20)) { () -> Result<Int, Never> in .ok(body()) }
    precondition(result == .err(.expired))
}

func main() {
    precondition(fib(20) == 6765)
    precondition(even(20) == 6765 && through(20) == 6765)
    let pair = Pair(left: Leaf())
    precondition(pair.size(20) == 6765 && generic(Leaf(), 20) == 6765)
    expires { fib(90) }
    expires { even(90) }
    expires { through(90) }
    expires { pair.size(90) }
    expires { generic(Leaf(), 90) }
    // The mark of an ended scope must not stop or slow anything later.
    precondition(fib(20) == 6765)
    print("ok")
}
"#,
    );
}

/// Arguments of a call that never started, cleanup and `Drop` on the way out,
/// also from a stack of many segments.
#[test]
fn values_and_cleanup_are_released_once_on_the_way_out() {
    run(
        "released",
        r#"
import tasks
import time

let made = Atomic(0)
let gone = Atomic(0)
let entered = Atomic(0)
let left = Atomic(0)

class Ticket { let name: String }
func newTicket(_ n: Int) -> Ticket {
    _ = made.add(1)
    return Ticket(name: f"ticket {n}")
}
impl Drop for Ticket {
    func drop() { _ = gone.add(1) }
}

func walk(_ n: Int, _ ticket: Ticket, _ path: [Int], _ name: String) -> Int {
    if n < 2 { return path.count + name.utf8.count }
    let next = newTicket(n)
    return walk(n - 1, newTicket(n), path.appending(n), name) + walk(n - 2, next, path, name + "x")
}

func guarded(_ n: Int) -> Int {
    if n < 2 { return n }
    return scoped(acquire: { entered.add(1) }) { _ in
        return guarded(n - 1) + guarded(n - 2)
    } onExit: { _ in _ = left.add(1) }
}

func down(_ n: Int, _ ticket: Ticket) -> Int {
    if n == 0 { return walk(90, ticket, [], "deep") }
    return down(n - 1, newTicket(n)) + 1
}

func expires(_ body: () -> Int) {
    let result = tasks.withTimeout(time.Duration.milliseconds(20)) { () -> Result<Int, Never> in .ok(body()) }
    precondition(result == .err(.expired))
}

func main() {
    for _ in 0..<5 {
        expires { walk(90, newTicket(0), [], "start") }
        precondition(made.read() == gone.read())
        expires { guarded(90) }
        precondition(entered.read() == left.read())
        expires { down(20_000, newTicket(0)) }
        precondition(made.read() == gone.read())
    }
    print("ok")
}
"#,
    );
}

/// A key's own hash and equality run with cancellation held back. They finish
/// even if they recurse, and the task stops right afterwards.
#[test]
fn a_masked_recursion_finishes_and_the_task_stops_after_it() {
    run(
        "masked",
        r#"
import tasks
import time

let started = Atomic(0)
let finished = Atomic(0)

func fib(_ n: Int) -> Int { if n < 2 { n } else { fib(n - 1) + fib(n - 2) } }

struct Slow: Equatable { let n: Int }
impl Hashable for Slow {
    func hash(into hasher: Hasher) {
        _ = started.add(1)
        hasher.combine(fib(27) + self.n)
        _ = finished.add(1)
    }
}

func fill(_ n: Int, _ seen: Dictionary<Slow, Int>) -> Int {
    var next = seen
    next[Slow(n: n)] = n
    return fill(n + 1, next) + 1
}

func main() {
    let result = tasks.withTimeout(time.Duration.milliseconds(20)) { () -> Result<Int, Never> in
        .ok(fill(0, [:]))
    }
    precondition(result == .err(.expired))
    precondition(started.read() > 0 && started.read() == finished.read())
    print("ok")
}
"#,
    );
}

#[test]
fn the_earlier_of_two_deadlines_ends_only_its_own_block() {
    run(
        "nested",
        r#"
import tasks
import time

func fib(_ n: Int) -> Int { if n < 2 { n } else { fib(n - 1) + fib(n - 2) } }

func inner(_ limit: Int) -> Bool {
    let result = tasks.withTimeout(time.Duration.milliseconds(limit)) { () -> Result<Int, Never> in .ok(fib(90)) }
    return result == .err(.expired)
}

func main() {
    // The inner block ends first. The outer one goes on and recurses again.
    let goesOn = tasks.withTimeout(time.Duration.minutes(1)) { () -> Result<Int, Never> in
        precondition(inner(10))
        return .ok(fib(22))
    }
    precondition(goesOn == .ok(17711))
    // The outer deadline ends both, however long the inner limit is.
    var after = false
    let ends = tasks.withTimeout(time.Duration.milliseconds(10)) { () -> Result<Int, Never> in
        _ = inner(60_000)
        after = true
        return .ok(1)
    }
    precondition(ends == .err(.expired) && !after)
    // Many tasks at once, with more recursions than cores.
    let late = Atomic(0)
    withScope { scope in
        for _ in 0..<64 {
            scope.spawn { if inner(15) { _ = late.add(1) } }
        }
    }
    precondition(late.read() == 64 && fib(20) == 6765)
    print("ok")
}
"#,
    );
}
