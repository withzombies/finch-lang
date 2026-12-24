//! A tail call can reuse a frame. A single forwarded child must still be
//! admitted and joined, and siblings with observable work stay distinct.
#![allow(clippy::expect_used, clippy::panic)]

use std::process::Command;
use std::time::Duration;

pub mod common;

const REPLAY: &str = r#"
import tasks
import time

struct Snapshot {
    let left: Int
    let right: Int
    let count: Int
    let sum: Int
}

func flip(_ n: Int, _ a: Int, _ b: Int) -> Int {
    if n == 0 { return a }
    return flip(n - 1, b, a)
}

func chain(_ n: Int, _ a: Int, _ b: Int, _ count: Int, _ sum: Int) -> Snapshot {
    guard n > 0 else {
        return Snapshot(left: a, right: b, count: count, sum: sum)
    }
    let total = sum + n
    par let child = chain(n - 1, b, a, count + 1, total)
    return child
}

// Infinite until the caller's timeout signals the running child.
func spin(_ flag: Bool) -> Int {
    par let value = spin(!flag)
    return value
}

func leafCount(_ n: Int) -> Int {
    if n == 0 { return 1 }
    par let left = leafCount(n - 1)
    par let right = leafCount(n - 1)
    return left + right
}

let entries = Atomic(0)
let exits = Atomic(0)

func observable(_ n: Int) -> Int {
    _ = entries.add(1)
    if n == 0 { return 0 }
    par let value = observable(n - 1)
    return value
}

func cleanup(_ n: Int) -> Int {
    if n == 0 { return 1 }
    return scoped {
        par let value = cleanup(n - 1)
        return value
    } onExit: { _ = exits.add(1) }
}

func main() {
    precondition(flip(100_001, 3, 7) == 7)
    let n = 100_001
    let snapshot = chain(n, 3, 7, 0, 0)
    precondition(snapshot.left == 7 && snapshot.right == 3)
    precondition(snapshot.count == n && snapshot.sum == n * (n + 1) / 2)
    let pool = tasks.Pool(limit: 1)
    let timed = tasks.withTimeout(time.Duration.milliseconds(10)) { () -> Result<Int, String> in
        return .ok(tasks.withPool(pool) { spin(true) })
    }
    precondition(timed == .err(.expired))
    let reused = tasks.withPool(pool) { leafCount(7) }
    precondition(reused == 128)
    precondition(cleanup(20) == 1 && exits.read() == 20)
    precondition(observable(20) == 0 && entries.read() == 21)
    print("ok")
}
"#;

fn body<'a>(mir: &'a str, name: &str, child: bool) -> &'a str {
    let start = format!("{name}$d");
    mir.split("\n  fn ")
        .find(|section| {
            let symbol = section.split('(').next().unwrap_or_default();
            symbol.starts_with(&start)
                && if child {
                    symbol.contains("$par_body_")
                } else {
                    symbol.matches('$').count() == 1
                }
        })
        .expect("missing function in MIR")
}

#[test]
fn one_child_iterates_with_a_cancellation_edge_and_releases_its_slot() {
    for release in [false, true] {
        let (dir, exe) = common::build_finch_profile("tail_calls", REPLAY, release);
        let dump = common::run_bounded(
            Command::new(env!("CARGO_BIN_EXE_finchc"))
                .arg("dump-mir")
                .arg(dir.path().join("tail_calls.finch"))
                .args(release.then_some("--release")),
            Duration::from_secs(60),
        );
        assert!(dump.status.success(), "{dump:?}");
        let mir = String::from_utf8(dump.stdout).expect("UTF-8 MIR");
        // Check the shape before asking a potentially regressed compiler
        // to run the deep chain or the unbounded spin.
        for name in ["flip", "chain", "spin"] {
            let parallel = name != "flip";
            let parent = body(&mir, name, false);
            assert_eq!(
                parent.matches("runtime::rt_scope_spawn(").count(),
                usize::from(parallel)
            );
            assert_eq!(
                parent.matches("runtime::rt_task_join(").count(),
                usize::from(parallel)
            );
            let step = body(&mir, name, parallel);
            assert!(step.contains("runtime::rt_poll_check("), "{step}");
            assert!(step.contains("propagateCancel"), "{step}");
            assert!(!step.contains(&format!("call {name}$")), "{step}");
        }
        assert_eq!(
            body(&mir, "leafCount", false)
                .matches("runtime::rt_scope_spawn(")
                .count(),
            2
        );
        assert!(body(&mir, "observable", true).contains("call observable$"));
        assert!(body(&mir, "cleanup", true).contains("call cleanup$"));
        let out = common::run_bounded(&mut Command::new(exe), Duration::from_secs(15));
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"ok\n");
    }
}

const LOOPS: &str = r#"import sync
struct Pair { let a: Int  let b: Int }
enum Step { case down  case swap }
let released = Atomic(0)
class Ticket { let id: Int }
impl Drop for Ticket { func drop() { _ = released.add(1) } }
struct Tree { let depth: Int }

func text(_ n: Int, _ s: String) -> Int {
    if n == 0 { return s.count }
    return text(n - 1, s)
}
func pick(_ n: Int, _ step: Step, _ p: Pair) -> Pair {
    if n == 0 { return p }
    match step {
        case .down => { return pick(n - 1, .swap, p) }
        case .swap => { return pick(n - 1, .down, Pair(a: p.b, b: p.a)) }
    }
}
func swap(_ n: Int, _ a: String, _ b: String) -> String {
    if n == 0 { return a }
    return swap(n - 1, b, a)
}
func grow(_ n: Int, _ items: [String], _ s: String) -> Result<String, String> {
    if n == 0 { return .ok(s) }
    if n < 0 { return .err("negative") }
    let next = items[n % items.count] + "!"
    var more = items
    more[0] = next.prefix(3)
    if n % 2 == 0 { return grow(n - 1, more, next) } else { return grow(n - 1, items, s) }
}
func check(_ n: Int, _ s: String) -> Result<Int, String> {
    if n == 0 { return .ok(s.count) }
    if n == -7 { return .err(s) }
    let r = check(n - 1, s)?
    return .ok(r)
}
func bad(_ n: Int, _ s: String) -> Result<Void, String> {
    if n == 0 { return .err(s + "?") }
    bad(n - 1, s)?
    return .ok(())
}
func find(_ items: [Int], _ want: Int, _ at: Int) -> Int? {
    if at == items.count { return nil }
    if items[at] == want { return .some(at) }
    return find(items, want, at + 1)
}
impl Tree {
    func walk(_ n: Int, _ seen: [Int]) -> Int {
        if n == 0 { return seen.count + self.depth } else { return self.walk(n - 1, seen) }
    }
}
func same<T>(_ n: Int, _ value: T) -> T {
    if n == 0 { return value }
    return same(n - 1, value)
}
func quiet(_ n: Int, _ s: String) {
    if n == 0 { return }
    quiet(n - 1, s)
}
// These keep their calls.
func holds(_ n: Int) -> Int {
    let t = Ticket(id: n)
    if n == 0 { return released.read() }
    _ = t.id
    return holds(n - 1)
}
func compose(_ n: Int, _ f: (Int) -> Int) -> Int {
    if n == 0 { return f(0) }
    return compose(n - 1) { x in f(x) + 1 }
}
func later(_ n: Int) -> Int {
    if n == 0 { return 0 }
    return later(n - 1) + 1
}
// The result changes on the way back, once by case and once by value.
func flipped(_ n: Int) -> Result<String, String> {
    if n == 0 { return .ok("x") }
    match flipped(n - 1) {
        case let .ok(v) => { return .err(v) }
        case let .err(e) => { return .ok(e) }
    }
}
func renamed(_ n: Int) -> Result<Int, String> {
    if n == 0 { return .err("deep") }
    match renamed(n - 1) {
        case let .ok(v) => { return .ok(v) }
        case let .err(e) => { return .err(e + ".") }
    }
}
func main() {
    let n = 1_000_001
    print(text(n, "abc"))
    print(pick(n * 2, .down, Pair(a: 1, b: 2)).a)
    print(swap(n, "left", "right"))
    print(f"{grow(n, ["ab", "cd", "ef"], "")!r}")
    print(f"{check(n, "abcd")!r}")
    print(f"{bad(n, "no")!r}")
    print(find(zeros(300_000), 1, 0) == nil)
    print(Tree(depth: 1).walk(n, [1, 2]))
    print(same(n, "same"))
    quiet(n, "x")
    print(holds(10))
    print(released.read())
    print(compose(1000) { x in x })
    print(later(1000))
    print(f"{flipped(3)!r} {renamed(3)!r}")
}
func zeros(_ n: Int) -> [Int] {
    var out: [Int] = []
    for _ in 0..<n { out = out.appending(0) }
    return out
}
"#;

#[test]
fn a_call_that_only_forwards_its_result_becomes_a_loop() {
    let expected = "3\n2\nright\nok(\"ef!\")\nok(4)\nerr(\"no?\")\ntrue\n3\nsame\n\
                    0\n11\n1000\n1000\nerr(\"x\") err(\"deep...\")\n";
    for release in [false, true] {
        let (dir, exe) = common::build_finch_profile("tail_loops", LOOPS, release);
        let dump = common::run_bounded(
            Command::new(env!("CARGO_BIN_EXE_finchc"))
                .arg("dump-mir")
                .arg(dir.path().join("tail_loops.finch"))
                .args(release.then_some("--release")),
            Duration::from_secs(60),
        );
        assert!(dump.status.success(), "{dump:?}");
        let mir = String::from_utf8(dump.stdout).expect("UTF-8 MIR");
        let function = |name: &str| {
            mir.split("\n  fn ")
                .find(|f| f.starts_with(&format!("{name}$")))
                .expect("missing function in MIR")
        };
        for name in [
            "text", "pick", "swap", "grow", "check", "bad", "find", "walk", "same", "quiet",
        ] {
            let body = function(name);
            assert!(!body.contains(&format!("call {name}$")), "{body}");
            // An endless loop must still stop when its task is cancelled.
            assert!(body.contains("runtime::rt_poll_check("), "{body}");
        }
        for name in ["holds", "compose", "later", "flipped", "renamed"] {
            let body = function(name);
            assert!(body.contains(&format!("call {name}$")), "{body}");
        }
        let out = common::run_bounded(&mut Command::new(exe), common::PROGRAM_LIMIT);
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
    }
}
