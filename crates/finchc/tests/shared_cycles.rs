//! Groups of shared objects that refer to each other through a mutex or an
//! actor. The programs count objects with `Drop`, so the results do not
//! depend on the allocator.

#![allow(clippy::expect_used, clippy::panic)]

use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::time::Duration;

pub mod common;

const LEDGER: &str = r#"import log
import process
import strings
import sync
import tasks

let made = Atomic(0)
let freed = Atomic(0)
class Token { let number: Int }
impl Drop for Token { func drop() { _ = freed.add(1) } }
func token() -> Token { Token(number: made.add(1)) }

class Extra { let next: sync.Mutex<Extra?> }
// The search on its own may use a hundredth of the time, so the last objects
// can take long on a slow machine. These rings are over the limit and pay.
func settle() -> Int {
    let began = log.Instant.now()
    while freed.read() != made.read() && log.Instant.now().elapsedMicros(since: began) < 120_000_000 {
        for _ in 0..<256 {
            let extra = Extra(next: sync.Mutex(nil))
            _ = extra.next.update { _ in .some(extra) }
        }
        tasks.yieldNow()
    }
    made.read() - freed.read()
}

"#;

/// Every shape drops 40,000 groups of one to two objects, with one token for
/// each. The limit in `crates/finch-rt/src/arc/actors/roots.rs` allows 2,048
/// roots more than are alive. Above it a task pays for its share of the search,
/// so the dead ones settle at a few times that. The last shape is one group of
/// 100,000 nodes, five times.
const SHAPES: &str = r#"
class Direct { let token: Token
 let next: sync.Mutex<Direct?> }
class Listed { let token: Token
 let next: sync.Mutex<[Listed]> }
class Keyed { let token: Token
 let next: sync.Mutex<[Int: Keyed]> }
enum Link { case none
 case some(Chosen) }
class Chosen { let token: Token
 let next: sync.Mutex<Link> }
trait Named { func number() -> Int }
struct Plain { let number: Int }
impl Named for Plain { func number() -> Int { self.number } }
struct View { let of: Erased }
impl Named for View { func number() -> Int { self.of.token.number } }
class Erased { let token: Token
 let next: sync.Mutex<any Named & Send> }
class Calling { let token: Token
 let next: sync.Mutex<((() -> Int) & Send)?> }
class Mapped { let token: Token
 let next: sync.ConcurrentMap<Int, Mapped> }
class Queued { let token: Token
 let next: sync.BoundedQueue<Queued> }
class Owned { let token: Token
 let next: sync.Mutex<Holder?> }
actor Holder { let token: Token
 var owned: Owned? = nil }
class Kept { let token: Token
 let next: sync.Mutex<Keeper?> }
class Private { let kept: Kept
 var twin: Private? = nil }
actor Keeper { let token: Token
 var private: Private? = nil }
impl Keeper { func keep(_ kept: Kept) {
    let value = Private(kept: kept)
    value.twin = .some(value)
    self.private = .some(value)
} }

func direct() {
    let a = Direct(token: token(), next: sync.Mutex(nil))
    let b = Direct(token: token(), next: sync.Mutex(.some(a)))
    _ = a.next.update { _ in .some(b) }
}
func listed() {
    let a = Listed(token: token(), next: sync.Mutex([]))
    _ = a.next.update { _ in [a, a] }
}
func keyed() {
    let a = Keyed(token: token(), next: sync.Mutex([:]))
    _ = a.next.update { _ in [1: a] }
}
func chosen() {
    let a = Chosen(token: token(), next: sync.Mutex(.none))
    _ = a.next.update { _ in .some(a) }
}
func erased() {
    let a = Erased(token: token(), next: sync.Mutex(Plain(number: 1)))
    _ = a.next.update { _ in View(of: a) }
}
func calling() {
    let a = Calling(token: token(), next: sync.Mutex(nil))
    _ = a.next.update { _ in .some({ a.token.number }) }
}
func mapped() {
    let a = Mapped(token: token(), next: sync.ConcurrentMap.new())
    _ = a.next.set(1, a)
}
func queued() {
    let queue: sync.BoundedQueue<Queued> = sync.makeBoundedQueue(capacity: 4)
    let a = Queued(token: token(), next: queue)
    _ = sync.boundedQueueTryPush(queue, a)
}
func owned() {
    let a = Owned(token: token(), next: sync.Mutex(nil))
    let holder = Holder(token: token(), owned: .some(a))
    _ = a.next.update { _ in .some(holder) }
}
func below() {
    let keeper = Keeper(token: token())
    keeper.keep(Kept(token: token(), next: sync.Mutex(.some(keeper))))
}
func large() {
    let first = Direct(token: token(), next: sync.Mutex(nil))
    var last = first
    for _ in 1..<100_000 {
        let next = Direct(token: token(), next: sync.Mutex(nil))
        _ = last.next.update { _ in .some(next) }
        last = next
    }
    _ = last.next.update { _ in .some(first) }
}
func handed() {
    let a = Direct(token: token(), next: sync.Mutex(nil))
    par let done = a.next.update { _ in .some(a) }
    _ = done
}

func check(_ name: String, limit: Int = 24_000, rounds: Int = 40_000, _ body: () -> Void) {
    var most = 0
    for _ in 0..<rounds {
        body()
        let dead = made.read() - freed.read()
        if dead > most { most = dead }
    }
    let left = settle()
    if most > limit || left != 0 { print(f"{name}: {most} dead at once, {left} never freed") }
}

func main() {
    check("direct", direct)
    check("listed", listed)
    check("keyed", keyed)
    check("chosen", chosen)
    check("erased", erased)
    check("calling", calling)
    check("mapped", mapped)
    check("queued", queued)
    check("owned", owned)
    check("below", below)
    check("handed", handed)
    check("large", limit: 350_000, rounds: 5, large)
    print("ok")
}
"#;

#[test]
fn every_shape_of_a_shared_cycle_is_freed() {
    for release in [false, true] {
        let source = format!("{LEDGER}{SHAPES}");
        let (_dir, binary) = common::build_finch_profile("shapes", &source, release);
        let run = common::run_bounded(&mut Command::new(&binary), Duration::from_secs(300));
        assert!(
            run.status.success() && run.stdout == b"ok\n",
            "release={release}: {run:?}"
        );
    }
}

/// The limit counts in roots, and each node is one. It doubles with the nodes
/// that are alive. The rest of the bound is what tasks add while they pay. One
/// mutex is always in use, so a search can almost never read it.
const FLOOD: &str = r#"
class Node { let token: Token
 let next: sync.Mutex<Node?> }
let alive = Atomic(0)
// Each is written by one task only.
class Peak { let alive: Atomic<Int>
 let dead: Atomic<Int> }
func raise(_ value: Atomic<Int>, _ to: Int) {
    let now = value.read()
    if to > now { _ = value.add(to - now) }
}
func node(_ peak: Peak) -> Node {
    let node = Node(token: token(), next: sync.Mutex(nil))
    let now = alive.add(1)
    raise(peak.alive, now)
    raise(peak.dead, made.read() - freed.read() - now)
    return node
}
func ring(_ peak: Peak, size: Int) {
    let first = node(peak)
    var last = first
    for _ in 1..<size {
        let next = node(peak)
        last.next.withLock { _ in (.some(next), ()) }
        last = next
    }
    last.next.withLock { _ in (.some(first), ()) }
}
func flood(size: Int, count: Int, total: Int, contended: Bool = false) {
    let peaks = (0..<count).stream().map { _ in Peak(alive: Atomic(0), dead: Atomic(0)) }.toArray()
    // Nearly always owned or wanted, so a search can almost never read it.
    let busy = node(Peak(alive: Atomic(0), dead: Atomic(0)))
    let other = node(Peak(alive: Atomic(0), dead: Atomic(0)))
    busy.next.withLock { _ in (.some(other), ()) }
    let running = Atomic(count)
    let uses = Atomic(0)
    withScope { scope in
        if contended {
            for _ in 0..<4 { scope.spawn { while running.read() > 0 {
                busy.next.withLock { value in (value, ()) }
                _ = uses.add(1)
            } } }
        }
        for peak in peaks { scope.spawn {
            while contended && uses.read() < 100 { tasks.yieldNow() }
            for _ in 0..<(total / count / size) {
                ring(peak, size: size)
                _ = alive.add(0 - size)
            }
            _ = running.add(0 - 1)
        } }
    }
    _ = alive.add(0 - 2)
    var most = 0
    var dead = 0
    for peak in peaks {
        if peak.alive.read() > most { most = peak.alive.read() }
        if peak.dead.read() > dead { dead = peak.dead.read() }
    }
    if dead > most * 6 + 40_000 { print(f"size {size}, tasks {count}: {dead} dead, {most} alive") }
}
func main() {
    flood(size: 3, count: 4, total: 120_000, contended: true)
    flood(size: 3, count: 1, total: 60_000)
    flood(size: 3, count: 8, total: 120_000)
    flood(size: 1000, count: 4, total: 320_000, contended: true)
    flood(size: 1000, count: 32, total: 320_000)
    flood(size: 20_000, count: 8, total: 480_000)
    print("ok")
}
"#;

#[test]
fn dead_owners_stay_within_the_documented_bound() {
    for release in [false, true] {
        let source = format!("{LEDGER}{FLOOD}");
        let (_dir, binary) = common::build_finch_profile("flood", &source, release);
        let run = common::run_bounded(&mut Command::new(&binary), Duration::from_secs(300));
        assert!(
            run.status.success() && run.stdout == b"ok\n",
            "release={release}: {run:?}"
        );
    }
}

/// One task is inside a lock nearly all the time, and another one always waits
/// for that lock. It cannot pay without making the other one wait, and must not
/// put it off for ever.
const HELD: &str = r#"
class Node { let token: Token
 let next: sync.Mutex<[Node]> }
func ring() {
    let node = Node(token: token(), next: sync.Mutex([]))
    _ = node.next.update { v in v.appending(node) }
}
func wait(_ gate: sync.Mutex<Int>, _ done: Atomic<Int>) -> Int {
    var turns = 0
    while done.read() == 0 { turns += gate.withLock { v in (v, 1) } }
    turns
}
func hold(rounds: Int) -> Int {
    let gate = sync.Mutex(0)
    let done = Atomic(0)
    var most = 0
    par let turns = wait(gate, done)
    for _ in 0..<rounds {
        let seen = gate.withLock { v in
            var most = 0
            for _ in 0..<10_000 {
                ring()
                let dead = made.read() - freed.read()
                if dead > most { most = dead }
            }
            (v + 1, most)
        }
        if seen > most { most = seen }
    }
    _ = done.add(1)
    if turns == 0 { print("the other task never had the lock") }
    most
}
func main() {
    let alone = hold(rounds: 20)
    if alone > 60_000 { print(f"one task: {alone} dead at once") }
    // Now eight pay at once, and each has a task that waits for it. They make
    // 1,600,000 rings. If their payments fall behind, the dead ones add up.
    withScope { scope in
        for _ in 0..<8 { scope.spawn {
            let most = hold(rounds: 20)
            if most > 60_000 { print(f"eight tasks: {most} dead at once") }
        } }
    }
    print("ok")
}
"#;

#[test]
fn a_task_that_is_nearly_always_inside_a_lock_pays_as_well() {
    for release in [false, true] {
        let source = format!("{LEDGER}{HELD}");
        let (_dir, binary) = common::build_finch_profile("held", &source, release);
        let run = common::run_bounded(&mut Command::new(&binary), Duration::from_secs(300));
        assert!(
            run.status.success() && run.stdout == b"ok\n",
            "release={release}: {run:?}"
        );
    }
}

/// Eight tasks each lend a node of a ring to a function that calls another one,
/// and each has only the claim on the first node. Meanwhile they make so many
/// dead rings that searches follow one another.
const LENT: &str = r#"
class Node { let token: Token
 let name: String
 let alive: Atomic<Int>
 let next: sync.Mutex<Node?> }
class Box { let node: Node }
actor Clerk { let box: Box
 var seen: Int = 0 }
impl Clerk {
    func look(_ rounds: Int) -> Int {
        self.seen += use(self.box.node, rounds)
        self.seen
    }
}
func node(_ name: String) -> Node {
    Node(token: token(), name: name, alive: Atomic(1), next: sync.Mutex(nil))
}
func dead() {
    let node = node("dead")
    _ = node.next.update { _ in .some(node) }
}
func use(_ node: Node, _ rounds: Int) -> Int {
    var sum = 0
    for i in 0..<rounds {
        dead()
        if i % 64 == 0 { tasks.yieldNow() }
        sum += read(node)
    }
    sum + read(node)
}
func read(_ node: Node) -> Int { if node.name == "lent" { node.alive.read() } else { 0 - 1_000_000 } }
func walk(_ node: Node, _ rounds: Int) -> Int {
    // The next node is lent from the value of the mutex, inside its lock.
    node.next.withLock { next in
        let sum = if let other = next { use(other, rounds) } else { 0 }
        (next, sum)
    }
}
func main() {
    let sum = Atomic(0)
    withScope { scope in
        for _ in 0..<8 { scope.spawn {
            let first = node("lent")
            let box = Box(node: first)
            _ = first.next.update { _ in .some(node("lent")) }
            _ = first.next.withLock { next in
                if let other = next { _ = other.next.update { _ in .some(first) } }
                (next, ())
            }
            _ = sum.add(use(box.node, 5_000))
            _ = sum.add(walk(box.node, 5_000))
            _ = sum.add(Clerk(box: box).look(5_000))
        } }
    }
    if sum.read() != 8 * 3 * 5_001 { print(f"{sum.read()} reads") }
    let left = settle()
    print(if left == 0 { "ok" } else { f"{left} left" })
}
"#;

#[test]
fn a_lent_node_of_a_ring_stays_until_the_call_returns() {
    for release in [false, true] {
        let source = format!("{LEDGER}{LENT}");
        let (_dir, binary) = common::build_finch_profile("lent", &source, release);
        let run = common::run_bounded(&mut Command::new(&binary), Duration::from_secs(300));
        assert!(
            run.status.success() && run.stdout == b"ok\n",
            "release={release}: {run:?}"
        );
    }
}

/// The large live ring makes searches long. The number of objects after it
/// varies, so that some runs end or get stuck in the middle of a search.
const DURING: &str = r#"
class Node { let token: Token
 let next: sync.Mutex<Node?> }
func ring(_ size: Int) -> Node {
    let first = Node(token: token(), next: sync.Mutex(nil))
    var last = first
    for _ in 1..<size {
        let next = Node(token: token(), next: sync.Mutex(nil))
        last.next.withLock { _ in (.some(next), ()) }
        last = next
    }
    last.next.withLock { _ in (.some(first), ()) }
    return first
}
actor Desk { var calls: Int = 0 }
impl Desk {
    func start(_ other: Desk) -> Int {
        self.calls += 1
        return other.finish(self)
    }
    func finish(_ other: Desk) -> Int { other.start(self) }
}
func main() {
    let keep = ring(60_000)
    let more = ring(strings.parseInt(process.args()[2]).unwrapOr(1))
    print("end")
    if process.args().contains("trap") { precondition(keep.token.number < 0) }
    if process.args().contains("stuck") {
        let desk = Desk()
        let other = Desk()
        _ = desk.start(other)
    }
    precondition(keep.token.number + more.token.number > 0)
}
"#;

#[test]
fn a_search_that_is_running_does_not_change_how_a_program_ends() {
    let endings = [
        ("return", "", (Some(0), None)),
        ("trap", "precondition failed", (None, Some(6))),
        ("stuck", "deadlock", (None, Some(6))),
    ];
    for release in [false, true] {
        let source = format!("{LEDGER}{DURING}");
        let (_dir, binary) = common::build_finch_profile("during", &source, release);
        for ((how, message, status), more) in endings
            .into_iter()
            .flat_map(|ending| (1..=10).map(move |n| (ending, n * 1_500)))
        {
            let run = common::run_bounded(
                Command::new(&binary).args([how, &more.to_string()]),
                Duration::from_secs(60),
            );
            let context = format!("{how}, {more} more, release={release}: {run:?}");
            assert_eq!(run.stdout, b"end\n", "{context}");
            assert!(
                String::from_utf8_lossy(&run.stderr).contains(message),
                "{context}"
            );
            assert_eq!(
                (run.status.code(), run.status.signal()),
                status,
                "{context}"
            );
        }
    }
}
