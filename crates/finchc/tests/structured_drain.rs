//! Cancellation while joining children discards the prepared return value.
//! Instrument normal resumption separately from mandatory cleanup. Checking
//! only the outer cancellation result would miss the unwanted side effect.
#![allow(clippy::expect_used, clippy::panic)]

use std::process::Command;
use std::time::Duration;

pub mod common;

const INTERRUPTED: &str = r#"import tasks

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
                tasks.sleep(milliseconds: 60_000)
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
        tasks.sleep(milliseconds: 1)
        return .ok(42)
    }.ok() == .some(42))
    print("drained")
}
"#;

#[test]
fn cancelled_drain_discards_the_saved_reply_and_stops_ordinary_execution() {
    for release in [false, true] {
        let (dir, binary) = common::build_finch_profile("interrupted", INTERRUPTED, release);
        let output = common::run_bounded(
            Command::new(binary).current_dir(dir.path()),
            Duration::from_secs(15),
        );
        assert!(output.status.success(), "release={release}: {output:?}");
        assert_eq!(output.stdout, b"drained\n");
    }
}
