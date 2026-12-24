//! Joining children and iterating through callbacks are cancellation points.
//! Instrument normal resumption separately from mandatory cleanup. Checking
//! only the outer cancellation result would miss the unwanted side effect.
#![allow(clippy::expect_used, clippy::panic)]

use std::process::Command;
use std::time::Duration;

pub mod common;

const INTERRUPTED: &str = r#"import tasks
import time

let cleaned = Atomic(0)
let resumed = Atomic(0)
let dropped = Atomic(0)
let prepared = Atomic(0)

class Reply {
    let text: String
}

impl Drop for Reply {
    func drop() { _ = dropped.add(1) }
}

func makeReply(_ text: String) -> Reply {
    let reply = Reply(text: text)
    _ = prepared.add(1)
    return reply
}

func interrupt(_ stop: Cancellation) -> Int {
    scoped {
        while prepared.read() == cleaned.read() { tasks.yieldNow() }
        stop.cancel()
    } onExit: {
        _ = cleaned.add(1)
    }
    return 1
}

func enter(_ stop: Cancellation) -> Reply {
    withScope { scope in
        scope.spawn { _ = interrupt(stop) }
        return makeReply("saved")
    }
}

func explicitReturn(_ stop: Cancellation) -> Reply {
    par let unused = interrupt(stop)
    return makeReply("return")
}

func implicitReturn(_ stop: Cancellation) -> Reply {
    par let unused = interrupt(stop)
    makeReply("tail")
}

enum Fault { case closed }

func fallible(_ stop: Cancellation) -> Result<Reply, Fault> {
    par let unused = interrupt(stop)
    return .ok(makeReply("ok"))
}

func outerFailure(_ ready: Atomic<Int>) -> Result<Int, Fault> {
    while ready.read() == 0 { tasks.yieldNow() }
    return .err(.closed)
}

func propagateFailure(_ ready: Atomic<Int>) -> Result<Int, Fault> {
    par let error = outerFailure(ready)?
    withScope { scope in
        scope.spawn {
            scoped {
                _ = ready.add(1)
                tasks.sleep(time.Duration.minutes(1))
                _ = resumed.add(1)
            } onExit: {
                _ = cleaned.add(1)
            }
        }
    }
    _ = resumed.add(1)
    return .ok(error)
}

func main() {
    for round in 0..<16 {
        let stop = tasks.Cancellation()
        let result = tasks.withCancellation(stop) { () -> Result<String, Fault> in
            let reply: Reply = match round % 4 {
                case 0 => enter(stop)
                case 1 => explicitReturn(stop)
                case 2 => implicitReturn(stop)
                case _ => fallible(stop)?
            }
            _ = resumed.add(1)
            return .ok(reply.text)
        }
        guard case .err(.cancelled) = result else { precondition(false); return }
        precondition(cleaned.read() == round + 1)
        precondition(dropped.read() == round + 1)
        precondition(resumed.read() == 0)
    }
    let ready = Atomic(0)
    guard case .err(.closed) = propagateFailure(ready) else { precondition(false); return }
    precondition(cleaned.read() == 17 && resumed.read() == 0)
    precondition(tasks.withCancellation(tasks.Cancellation()) { () -> Result<Int, Never> in
        tasks.sleep(time.Duration.milliseconds(1))
        return .ok(42)
    }.ok() == .some(42))
    print("drained")
}
"#;

#[test]
fn cancelled_drain_discards_the_saved_reply_and_stops_ordinary_execution() {
    check_both_profiles("interrupted", INTERRUPTED, b"drained\n");
}

fn check_both_profiles(name: &str, source: &str, expected: &[u8]) {
    for release in [false, true] {
        let (dir, binary) = common::build_finch_profile(name, source, release);
        let output = common::run_bounded(
            Command::new(binary).current_dir(dir.path()),
            Duration::from_secs(15),
        );
        assert!(output.status.success(), "release={release}: {output:?}");
        assert_eq!(output.stdout, expected);
    }
}

// Every callback requests cancellation and returns an ordinary value.
// Each operation would visit another element if its loop ignored the poll.
#[test]
fn callers_can_move_the_drained_input_while_another_child_is_still_waiting() {
    check_both_profiles(
        "two_join_points",
        r#"
import tasks

class Gate {
    let started: Atomic<Int>
    let resume: Atomic<Int>
}

class Totals { let count: Atomic<Int> }

func submit(_ value: Atomic<Int>, on group: Scope, gate: Gate) {
    group.spawn {
        _ = gate.started.add(1)
        while gate.resume.read() == 0 { tasks.yieldNow() }
        _ = value.add(1)
    }
}

func forward(_ group: Scope, _ work: () -> Void) { group.spawn(work) }

func main() {
    for _ in 0..<16 {
        let gate = Gate(started: Atomic(0), resume: Atomic(0))
        let first = Atomic(0)
        let second = Atomic(0)
        withScope { outer in
            withScope { inner in
                submit(first, on: outer, gate: gate)
                forward(inner) { _ = second.add(2) }
            }
            while gate.started.read() == 0 { tasks.yieldNow() }
            let quick = Totals(count: move second)
            precondition(quick.count.read() == 2 && first.read() == 0)
            _ = gate.resume.add(1)
        }
        let slow = Totals(count: move first)
        precondition(slow.count.read() == 1)
    }
    print("both joined")
}
"#,
        b"both joined\n",
    );
}

#[test]
fn generated_scans_stop_before_the_next_callback() {
    let source = r#"import tasks

let calls = Atomic(0)
let cleaned = Atomic(0)
let resumed = Atomic(0)

func miss(_ stop: Cancellation) -> Bool {
    _ = calls.add(1)
    stop.cancel()
    return false
}

struct Row {
    let stop: Cancellation
}

impl Equatable for Row {
    func equals(_ other: Row) -> Bool { !miss(self.stop) }
}

impl Debug for Row {
    func debugDescription() -> String {
        _ = miss(self.stop)
        return "row"
    }
}

func rows(_ stop: Cancellation) -> [Row] {
    let row = Row(stop: stop)
    return [row, row, row]
}

func check(_ scan: (Cancellation) -> Void) {
    let stop = tasks.Cancellation()
    let prior = calls.read()
    let result = tasks.withCancellation(stop) { () -> Result<Int, Never> in
        scoped {
            scan(stop)
            _ = resumed.add(1)
        } onExit: { _ = cleaned.add(1) }
        return .ok(42)
    }
    guard case .err(.cancelled) = result else { precondition(false); return }
    precondition(calls.read() == prior + 1 && cleaned.read() == prior + 1)
    precondition(resumed.read() == 0)
}

func main() {
    let values = [1, 2, 3, 4]
    let text = "e\u{301}a🐦c"
    check { stop in _ = values.firstIndex(where: { _ in miss(stop) }) }
    check { stop in _ = values.lastIndex(where: { _ in miss(stop) }, in: 1..<4) }
    check { stop in _ = values.first(where: { _ in miss(stop) }) }
    check { stop in _ = values.last(where: { _ in miss(stop) }) }
    check { stop in _ = text.first(where: { _ in miss(stop) }) }
    check { stop in _ = text.last(where: { _ in miss(stop) }) }
    check { stop in _ = text.utf8.firstIndex(where: { _ in miss(stop) }) }
    check { stop in _ = text.utf8.lastIndex(where: { _ in miss(stop) }) }
    check { stop in _ = text.map { _ in miss(stop) } }
    check { stop in _ = text.filter { _ in miss(stop) } }
    check { stop in _ = rows(stop).hasPrefix(rows(stop)) }
    check { stop in _ = rows(stop).hasSuffix(rows(stop)) }
    check { stop in _ = rows(stop) == rows(stop) }
    check { stop in _ = f"{rows(stop)!r}" }
    print(f"called {calls.read()} cleaned {cleaned.read()} resumed {resumed.read()}")
}
"#;
    check_both_profiles("scans", source, b"called 14 cleaned 14 resumed 0\n");
}

// Direct scalar comparisons can share a poll across a block. A range
// need not start or end on a block boundary, in either direction.
#[test]
fn scalar_scans_poll_in_both_directions_and_preserve_subrange_indices() {
    let source = r#"import tasks

let cleaned = Atomic(0)
let resumed = Atomic(0)

func check(_ scan: () -> Void) {
    let stop = tasks.Cancellation()
    let result = tasks.withCancellation(stop) { () -> Result<Int, Never> in
        scoped {
            stop.cancel()
            scan()
            _ = resumed.add(1)
        } onExit: { _ = cleaned.add(1) }
        return .ok(0)
    }
    guard case .err(.cancelled) = result else { precondition(false); return }
}

func main() {
    let numbers = (0..<1025).stream().toArray()
    let text = "x".repeating(64) + "Z" + "x".repeating(960)
    let bounds = 1..<1023
    precondition(numbers.firstIndex(of: 64, in: bounds) == .some(64))
    precondition(numbers.lastIndex(of: 63, in: bounds) == .some(63))
    precondition(text.utf8.firstIndex(of: 90, in: bounds) == .some(64))
    precondition(text.utf8.lastIndex(of: 90, in: bounds) == .some(64))
    precondition(numbers.firstIndex(of: 0, in: bounds) == nil)
    precondition(numbers.lastIndex(of: 1023, in: bounds) == nil)
    check { _ = numbers.firstIndex(of: -1, in: 1..<65) }
    check { _ = numbers.lastIndex(of: -1, in: 63..<127) }
    check { _ = text.utf8.firstIndex(of: 33, in: bounds) }
    check { _ = text.utf8.lastIndex(of: 33, in: bounds) }
    check { _ = numbers.splitOnce(separator: -1) }
    check { _ = numbers.splitLast(separator: -1) }
    check { _ = numbers.hasPrefix(numbers) }
    check { _ = numbers.hasSuffix(numbers) }
    print(f"cleaned {cleaned.read()} resumed {resumed.read()}")
}
"#;
    check_both_profiles("scalar_scans", source, b"cleaned 8 resumed 0\n");
}

// Cancel after three live values have accumulated. A rejected element
// never reaches the caller, so the filter itself must check for a stop.
#[test]
fn lazy_traversals_stop_inside_a_pull_and_release_partially_built_arrays() {
    let source = r#"import tasks

let visits = Atomic(0)
let resumed = Atomic(0)
let releases = Atomic(0)

class Item {
    let number: Int
}

impl Drop for Item {
    func drop() { _ = releases.add(1) }
}

func item(_ n: Int, _ stop: Cancellation) -> Item {
    _ = visits.add(1)
    if n == 3 { stop.cancel() }
    return Item(number: n)
}

func check(_ consume: (Stream<Item>) -> Void) {
    let stop = tasks.Cancellation()
    let prior = visits.read()
    let outcome = tasks.withCancellation(stop) { () -> Result<Int, Never> in
        let items = (0..<4096).stream().map { n in item(n, stop) }
        consume(items)
        _ = resumed.add(1)
        return .ok(42)
    }
    guard case .err(.cancelled) = outcome else { precondition(false); return }
    precondition(resumed.read() == 0)
    precondition(visits.read() == prior + 4 && releases.read() == prior + 4)
}

func main() {
    check { items in _ = items.toArray() }
    check { items in _ = items.filter { x in x.number < 0 }.toArray() }
    check { items in _ = items.batched(size: 4096).toArray() }
    check { items in
        for _ in items.filter({ x in x.number < 0 }) { precondition(false) }
    }
    print(f"visited {visits.read()} released {releases.read()} resumed {resumed.read()}")
}
"#;
    check_both_profiles(
        "stream_cancel",
        source,
        b"visited 16 released 16 resumed 0\n",
    );
}

#[test]
fn stop_before_spawn_skips_both_kinds_of_child_and_releases_their_captures() {
    let source = r#"import tasks

let released = Atomic(0)

class Receipt {
    let id: Int
}

impl Drop for Receipt {
    func drop() { _ = released.add(1) }
}

func start(_ receipt: Receipt, _ runs: Atomic<Int>) -> Int {
    _ = runs.add(1)
    return receipt.id
}

func main() {
    let ran = Atomic(0)
    let continued = Atomic(0)
    let cleaned = Atomic(0)
    for i in 0..<32 {
        let token = tasks.Cancellation()
        let result = tasks.withCancellation(token) { () -> Result<Int, Never> in
            return scoped {
                let receipt = Receipt(id: i)
                if i % 2 == 0 {
                    withScope { scope in
                        token.cancel()
                        scope.spawn { _ = start(receipt, ran) }
                        _ = continued.add(1)
                    }
                } else {
                    token.cancel()
                    par let unread = start(move receipt, ran)
                    _ = continued.add(1)
                }
                _ = continued.add(1)
                return .ok(i)
            } onExit: { _ = cleaned.add(1) }
        }
        guard case .err(.cancelled) = result else { precondition(false); return }
        precondition(released.read() == i + 1 && cleaned.read() == i + 1)
    }
    print(f"runs={ran.read()} continued={continued.read()} cleanups={cleaned.read()} drops={released.read()}")
    withScope { scope in scope.spawn { _ = ran.add(1) } }
    print(f"fresh={ran.read()}")
}
"#;
    check_both_profiles(
        "stop_before_spawn",
        source,
        b"runs=0 continued=0 cleanups=32 drops=32\nfresh=1\n",
    );
}
