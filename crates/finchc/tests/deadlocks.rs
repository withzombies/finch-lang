//! Tasks that wait for each other. The program stops only if nothing can end
//! the cycle. Otherwise it reports the cycle once and goes on.

#![allow(clippy::expect_used, clippy::panic)]

use std::os::unix::process::ExitStatusExt;
use std::process::{Command, Output};
use std::time::Duration;

pub mod common;

const WARNING: &str = "finch runtime warning: these tasks wait for each other. \
                       They continue only if one of them is cancelled.\n";
const TRAP: &str = "finch runtime trap: deadlock (confirmed wait cycle)\n";

/// Two children take two mutexes in opposite order. Both hold their first
/// one before either asks for the second.
const CROSSED: &str = r#"import http
import process
import sync
import tasks
import time

enum Stop: Debug { case early }

class Pair {
    let a: Mutex<Int>
    let b: Mutex<Int>
    let ready: Atomic<Int>
}

func pair() -> Pair { Pair(a: Mutex(1), b: Mutex(2), ready: Atomic(0)) }

func meet(_ ready: Atomic<Int>) {
    _ = ready.add(1)
    while ready.read() < 2 { tasks.yieldNow() }
}

func forward(_ p: Pair) -> Int {
    return p.a.withLock { x in
        meet(p.ready)
        return (x, p.b.withLock { y in (y, x + y) })
    }
}

func backward(_ p: Pair) -> Int {
    return p.b.withLock { x in
        meet(p.ready)
        return (x, p.a.withLock { y in (y, x + y) })
    }
}

func cross(_ p: Pair) -> Int {
    par let x = forward(p)
    par let y = backward(p)
    return x + y
}

func fail(_ p: Pair) -> Result<Int, Stop> {
    while p.ready.read() < 2 { tasks.yieldNow() }
    tasks.sleep(time.Duration.milliseconds(50))
    return .err(.early)
}
"#;

fn runs(binary: &std::path::Path, args: &[&str]) -> Vec<Output> {
    let mut outputs = vec![common::run_bounded(
        Command::new(binary).args(args),
        Duration::from_secs(20),
    )];
    // The runtime starts one worker for every CPU that it may use.
    if cfg!(target_os = "linux") {
        let mut alone = Command::new("taskset");
        alone.args(["-c", "0"]).arg(binary).args(args);
        outputs.push(common::run_bounded(&mut alone, Duration::from_secs(20)));
    }
    outputs
}

fn check(name: &str, source: &str, cases: &[&str], verify: impl Fn(&str, &Output, &str)) {
    let program = [CROSSED, source].concat();
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile(name, &program, release);
        for &case in cases {
            for output in runs(&binary, &[case]) {
                let stderr = String::from_utf8_lossy(&output.stderr);
                verify(case, &output, &stderr);
            }
        }
    }
}

#[test]
fn a_cycle_that_something_can_still_end_is_reported_once() {
    let source = r#"
func body(_ p: Pair) -> Result<Int, Stop> {
    par let x = forward(p)
    par let y = backward(p)
    let n = fail(p)?
    return .ok(n + x + y)
}

func first(_ p: Pair) -> Result<Int, Stop> {
    par let n = fail(p)?
    par let x = forward(p)
    par let y = backward(p)
    return .ok(n + x + y)
}

func last(_ p: Pair) -> Result<Int, Stop> {
    par let x = forward(p)
    par let y = backward(p)
    par let n = fail(p)?
    return .ok(n + x + y)
}

func leaveLoop(_ p: Pair) {
    for n in [0, 1, 2].stream().parMap(limit: 3, { i in
        if i == 0 { return forward(p) }
        if i == 1 { return backward(p) }
        _ = fail(p)
        return 7
    }) {
        precondition(n == 7)
        break
    }
}

func main() {
    let p = pair()
    let which = process.args().last ?? ""
    if which == "loop" {
        leaveLoop(p)
    } else if which == "timeout" {
        let late = tasks.withTimeout(time.Duration.milliseconds(200)) { () -> Result<Int, Stop> in .ok(cross(p)) }
        precondition(late.err().isSome)
    } else {
        let result = if which == "body" { body(p) } else if which == "first" { first(p) } else { last(p) }
        precondition(result.err().isSome)
    }
    // The cancelled tasks have given their mutexes back.
    precondition(p.a.withLock { x in (x, x) } == 1)
    precondition(p.b.withLock { x in (x, x) } == 2)
    print("done")
}
"#;
    let cases = ["body", "first", "last", "loop", "timeout"];
    check("open_cycles", source, &cases, |case, output, stderr| {
        assert!(output.status.success(), "{case}: {output:?}");
        assert_eq!(output.stdout, b"done\n", "{case}");
        assert!(stderr.starts_with(WARNING), "{case}: {stderr}");
        assert_eq!(stderr.lines().count(), 3, "{case}: {stderr}");
        assert_eq!(stderr.matches("waiting for mutex").count(), 2, "{case}");
    });
}

#[test]
fn a_cycle_that_nothing_can_end_stops_the_program() {
    let source = r#"
actor Desk { var calls: Int }

impl Desk {
    func ask(_ p: Pair) -> Int {
        self.calls += 1
        meet(p.ready)
        return p.a.withLock { x in (x, x) }
    }
    func count() -> Int { self.calls }
}

// The mutex holder joins a child that needs the actor.
func hold(_ desk: Desk, _ p: Pair) -> Int {
    return p.a.withLock { x in
        meet(p.ready)
        par let n = desk.count()
        par let m = desk.count()
        return (x, n + m)
    }
}

func quiet(_ p: Pair) -> Result<Int, Stop> {
    while p.ready.read() < 2 { tasks.yieldNow() }
    tasks.sleep(time.Duration.milliseconds(50))
    print("no error")
    return .ok(0)
}

func settled(_ p: Pair) -> Result<Int, Stop> {
    par let n = quiet(p)?
    par let x = forward(p)
    par let y = backward(p)
    return .ok(n + x + y)
}

func main() {
    let p = pair()
    let which = process.args().last ?? ""
    if which == "mixed" {
        let desk = Desk(calls: 0)
        par let x = desk.ask(p)
        par let y = hold(desk, p)
        print(x + y)
    } else if which == "settled" {
        print(f"{settled(p)!r}")
    } else {
        print(cross(p))
    }
}
"#;
    let cases = ["mutexes", "mixed", "settled"];
    check("final_cycles", source, &cases, |case, output, stderr| {
        assert_eq!(
            output.status.signal(),
            Some(nix::libc::SIGABRT),
            "{case}: {output:?}"
        );
        let (before, trap) = stderr.split_once(TRAP).expect("a trap");
        assert!(trap.contains("waiting for mutex"), "{case}: {stderr}");
        assert!(trap.contains("(held at "), "{case}: {stderr}");
        assert!(!trap.contains("rt_mutex"), "{case}: {stderr}");
        if case == "mutexes" {
            for name in ["func forward", "func backward"] {
                let at = CROSSED.lines().position(|line| line.contains(name));
                let at = at.expect("the function") + 1;
                // The function takes one lock here and waits for the other there.
                for line in [at + 1, at + 3] {
                    let place = format!(".finch:{line}:");
                    assert!(trap.contains(&place), "{place}: {stderr}");
                }
            }
        }
        // The parent or the other child may still run when the cycle closes.
        assert!(before.matches(WARNING).count() <= 1, "{case}: {stderr}");
        match case {
            "mixed" => assert!(trap.contains("waiting for actor"), "{stderr}"),
            "settled" => assert_eq!(output.stdout, b"no error\n", "{stderr}"),
            _ => {}
        }
    });
}

#[test]
fn a_server_reports_a_stuck_handler_and_answers_other_requests() {
    let source = r#"
func main() -> Result<Void, http.HttpError> {
    let p = pair()
    let router = http.Router.builder()
        .get("/stuck") { _ in http.Response.ok(f"{cross(p)}") }
        .get("/ok") { _ in http.Response.ok("fine") }
        .build()
    guard let routes = router.ok() else { return .ok(()) }
    let server = http.Server.bind("127.0.0.1:0", maxInFlight: 4, grace: time.Duration.milliseconds(50))?
    let base = f"http://127.0.0.1:{server.localPort()}"
    let stop = tasks.Cancellation()
    withScope { scope in
        scope.spawn {
            _ = server.serve(routes, until: stop)
        }
        let client = http.clientWithTransport(http.GreenHttp1Transport.direct())
        scope.spawn { _ = client.get(f"{base}/stuck") }
        while p.ready.read() < 2 { tasks.yieldNow() }
        tasks.sleep(time.Duration.milliseconds(50))
        for _ in 0..<20 {
            guard let reply = client.get(f"{base}/ok").ok() else {
                precondition(false)
                break
            }
            precondition(reply.text() == .ok("fine"))
        }
        print("answered")
        stop.cancel()
    }
    return .ok(())
}
"#;
    check("stuck_handler", source, &["run"], |_, output, stderr| {
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"answered\n");
        assert!(stderr.starts_with(WARNING), "{stderr}");
        assert_eq!(stderr.lines().count(), 3, "{stderr}");
    });
}

#[test]
fn repeated_cycles_print_a_bounded_number_of_warnings() {
    let source = r#"
func main() {
    for _ in 0..<40 {
        let p = pair()
        let late = tasks.withTimeout(time.Duration.milliseconds(20)) { () -> Result<Int, Stop> in .ok(cross(p)) }
        precondition(late.err().isSome)
    }
    print("done")
}
"#;
    check("many_cycles", source, &["run"], |_, output, stderr| {
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"done\n");
        assert_eq!(stderr.matches(WARNING).count(), 16, "{stderr}");
        assert!(stderr.ends_with("Further warnings of this kind are not printed.\n"));
    });
}

/// An update of a `Combinable` and the `==` of a key finish although their task
/// is cancelled. `inTurn` is such an update. `inKey` is such an `==`, or a `hash`. Each one
/// has its first lock and then waits for the next.
const HELD: &str = r#"
class Slot { let value: Mutex<Int> }

class Ring {
    let turns: [tasks.Combinable<Int>]
    let locks: [Slot]
    let ready: Atomic<Int> = Atomic(0)
    let size: Int
}

func ring(_ size: Int) -> Ring {
    var turns: [tasks.Combinable<Int>] = []
    var locks: [Slot] = []
    for _ in 0..<size {
        turns = turns.appending(tasks.Combinable.of(0))
        locks = locks.appending(Slot(value: Mutex(0)))
    }
    return Ring(turns: turns, locks: locks, size: size)
}

impl Ring {
    func meet() {
        _ = self.ready.add(1)
        while self.ready.read() < self.size { tasks.yieldNow() }
    }
    func next(_ n: Int) -> Int { (n + 1) % self.size }
}

func inTurn(_ r: Ring, _ n: Int, then work: () -> Void) {
    r.turns[n].recordAt(0) { v in
        r.meet()
        work()
        return v + 1
    }
}

func takeTurn(_ r: Ring, _ n: Int) { r.turns[n].recordAt(0) { v in v + 1 } }

struct Key { let n: Int
    let work: (() -> Void) & Send
    let inHash: Bool = false }
impl Equatable for Key {
    func equals(_ other: Key) -> Bool {
        if !self.inHash { (self.work)() }
        return self.n == other.n
    }
}
impl Hashable for Key {
    func hash(into hasher: Hasher) {
        if self.inHash { (self.work)() }
        hasher.combine(1)
    }
}

func inKey(_ r: Ring, _ n: Int, hash: Bool = false) {
    r.locks[n].value.withLock { v in
        r.meet()
        let wait: (() -> Void) & Send = { r.locks[r.next(n)].value.withLock { w in (w + 1, ()) } }
        let one = Set<Key>().inserting(Key(n: 1, work: wait, inHash: hash))
        let two = one.inserting(Key(n: 2, work: wait, inHash: hash))
        return (v + two.count, ())
    }
}

// Every task holds its own turn and waits for the next one.
func allHeld(_ size: Int) {
    let r = ring(size)
    withScope { scope in
        for n in 0..<size { scope.spawn { inTurn(r, n) { takeTurn(r, r.next(n)) } } }
    }
}

func limited(_ ms: Int, _ work: () -> Void) -> Bool {
    let late = tasks.withTimeout(time.Duration.milliseconds(ms)) { () -> Result<Void, Stop> in
        work()
        return .ok(())
    }
    return late.isErr
}
"#;

#[test]
fn a_cycle_that_holds_every_cancellation_back_stops_the_program() {
    let source = r#"
// The child has its own task, because its parent waits until it has begun.
func byChild(_ work: (() -> Void) & Send) {
    let began = Atomic(0)
    withScope { scope in
        scope.spawn { _ = began.add(1); work() }
        while began.read() == 0 { tasks.yieldNow() }
    }
}

// The failure of a sibling is outside of both updates.
func siblingFails() -> Result<Int, Stop> {
    let r = ring(2)
    par let n = { () -> Result<Int, Stop> in
        while r.ready.read() < 2 { tasks.yieldNow() }
        tasks.sleep(time.Duration.milliseconds(50))
        return .err(.early)
    }()?
    par let x = { inTurn(r, 0) { takeTurn(r, 1) }; return 1 }()
    par let y = { inTurn(r, 1) { takeTurn(r, 0) }; return 1 }()
    return .ok(n + x + y)
}

func main() {
    let which = process.args().last ?? ""
    if which == "limit" { _ = limited(200) { allHeld(2) } }
    if which == "three" { _ = limited(200) { allHeld(3) } }
    if which == "expired" {
        // The signal is there before the tasks wait for each other, but only after
        // both have begun. One that never began would leave the other alone.
        let r = ring(2)
        let stop = tasks.Cancellation()
        withScope { scope in
            scope.spawn {
                while r.ready.read() < 2 { tasks.yieldNow() }
                stop.cancel()
            }
            let _: Result<Void, CancellationError<Never>> = tasks.withCancellation(stop) {
                withScope { both in
                    for n in 0..<2 {
                        both.spawn {
                            inTurn(r, n) {
                                while !stop.isCancelled() { tasks.yieldNow() }
                                takeTurn(r, r.next(n))
                            }
                        }
                    }
                }
                return .ok(())
            }
        }
    }
    if which == "cancelled" {
        let stop = tasks.Cancellation()
        withScope { scope in
            scope.spawn { tasks.sleep(time.Duration.milliseconds(100)); stop.cancel() }
            let _: Result<Void, CancellationError<Never>> = tasks.withCancellation(stop) {
                allHeld(2)
                return .ok(())
            }
        }
    }
    if which == "sibling" { _ = siblingFails() }
    if which == "keys" || which == "hash" {
        let r = ring(2)
        _ = limited(200) {
            withScope { scope in
                for n in 0..<2 { scope.spawn { inKey(r, n, hash: which == "hash") } }
            }
        }
    }
    if which == "children" {
        // The update waits for a child, which began inside of it.
        let r = ring(2)
        _ = limited(200) {
            withScope { scope in
                for n in 0..<2 {
                    scope.spawn { inTurn(r, n) { byChild { takeTurn(r, r.next(n)) } } }
                }
            }
        }
    }
    print("went on")
}
"#;
    let cases = [
        "limit",
        "three",
        "expired",
        "cancelled",
        "sibling",
        "keys",
        "hash",
        "children",
    ];
    let source = [HELD, source].concat();
    check("held_cycles", &source, &cases, |case, output, stderr| {
        assert_eq!(
            output.status.signal(),
            Some(nix::libc::SIGABRT),
            "{case}: {output:?}"
        );
        assert!(output.stdout.is_empty(), "{case}: {output:?}");
        let (before, trap) = stderr.split_once(TRAP).expect("a trap");
        let tasks = if case == "three" { 3 } else { 2 };
        assert!(trap.matches("waiting for").count() >= tasks, "{stderr}");
        // A child may close the cycle while its sibling still starts.
        assert!(before.matches(WARNING).count() <= 1, "{case}: {stderr}");
    });
}

#[test]
fn a_cycle_goes_on_if_a_cancellation_reaches_one_of_its_tasks() {
    let source = r#"
func waitForLock(_ r: Ring, _ n: Int) { r.locks[n].value.withLock { v in (v + 1, ()) } }

// Holds a lock and waits for a turn, outside of any update.
func freeTask(_ r: Ring, _ lock: Int, _ turn: Int) {
    r.locks[lock].value.withLock { v in
        r.meet()
        takeTurn(r, turn)
        return (v, ())
    }
}

// The child began before the update of its parent, so the failure reaches it.
func olderChild() -> Result<Int, Stop> {
    let r = ring(2)
    par let n = { () -> Result<Int, Stop> in
        while r.ready.read() < 2 { tasks.yieldNow() }
        tasks.sleep(time.Duration.milliseconds(50))
        return .err(.early)
    }()?
    par let x = { freeTask(r, 1, 0); return 1 }()
    inTurn(r, 0) { waitForLock(r, 1) }
    precondition(r.turns[0].values() == [1])
    return .ok(n + x)
}

func main() {
    let which = process.args().last ?? ""
    if which == "inner" {
        let r = ring(2)
        withScope { scope in
            scope.spawn {
                inTurn(r, 0) { precondition(limited(100) { takeTurn(r, 1) }) }
            }
            scope.spawn { inTurn(r, 1) { takeTurn(r, 0) } }
        }
        precondition(r.turns[0].values() == [2])
        precondition(r.turns[1].values() == [1])
    }
    if which == "mixed" {
        let r = ring(2)
        precondition(limited(100) {
            withScope { scope in
                scope.spawn { inTurn(r, 0) { waitForLock(r, 1) } }
                scope.spawn { freeTask(r, 1, 0) }
            }
        })
        precondition(r.turns[0].values() == [1])
    }
    if which == "three" {
        let r = ring(3)
        precondition(limited(100) {
            withScope { scope in
                scope.spawn { inTurn(r, 0) { takeTurn(r, 1) } }
                scope.spawn { inTurn(r, 1) { waitForLock(r, 2) } }
                scope.spawn { freeTask(r, 2, 0) }
            }
        })
        precondition(r.turns[0].values() == [1])
        precondition(r.turns[1].values() == [2] || r.turns[1].values() == [1])
    }
    if which == "older" { precondition(olderChild().isErr) }
    if which == "innerkey" {
        let r = ring(2)
        withScope { scope in
            scope.spawn {
                r.locks[0].value.withLock { v in
                    r.meet()
                    let wait: (() -> Void) & Send = {
                        precondition(limited(100) { waitForLock(r, 1) })
                    }
                    let two = Set<Key>().inserting(Key(n: 1, work: wait)).inserting(Key(n: 2, work: wait))
                    return (two.count, ())
                }
            }
            scope.spawn { inKey(r, 1) }
        }
        precondition(r.locks[0].value.read() >= 2)
    }
    print("done")
}
"#;
    let cases = ["inner", "mixed", "three", "older", "innerkey"];
    let source = [HELD, source].concat();
    check("reached_cycles", &source, &cases, |case, output, stderr| {
        assert!(output.status.success(), "{case}: {output:?}");
        assert_eq!(output.stdout, b"done\n", "{case}");
        assert!(stderr.starts_with(WARNING), "{case}: {stderr}");
        assert!(!stderr.contains(TRAP), "{case}: {stderr}");
    });
}

/// Updates begin and end while other tasks search. Each cycle has a limit that
/// began inside of an update, so a stop would be wrong every time.
#[test]
fn updates_that_come_and_go_never_stop_the_program() {
    let source = r#"
func main() {
    let turns = ring(3).turns
    let rounds = 400
    withScope { scope in
        for task in 0..<12 {
            scope.spawn {
                for round in 0..<rounds {
                    let n = (task + round) % 3
                    // Outside of the update, so it reaches nobody in there.
                    _ = limited(1 + round % 3) {
                        turns[n].recordAt(0) { v in
                            _ = limited(1) { turns[(n + 1) % 3].recordAt(0) { w in w + 1 } }
                            return v + 1
                        }
                    }
                }
            }
        }
    }
    print("done")
}
"#;
    let source = [HELD, source].concat();
    check("passing_updates", &source, &["run"], |_, output, stderr| {
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"done\n");
        assert!(!stderr.contains(TRAP), "{stderr}");
    });
}
