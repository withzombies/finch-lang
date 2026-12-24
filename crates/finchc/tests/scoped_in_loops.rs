//! A cleanup runs once for each value that `scoped(acquire:)` acquired, also
//! when a loop acquires again into the same slot. The value ends with its
//! cleanup and not with the next turn or the function.
#![allow(clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::process::Command;
use std::time::Duration;

const SOURCE: &str = r#"import io
import tasks
import time

let made = Atomic(0)
let ended = Atomic(0)
let dropped = Atomic(0)

class Held { let id: Int }
impl Drop for Held { func drop() { _ = dropped.add(1) } }

actor Maker { var next: Int }
impl Maker {
    func make() -> Held {
        self.next += 1
        return hold(self.next - 1)
    }
}

class Shared { let gate: Mutex<Int> }

func hold(_ id: Int) -> Held {
    _ = made.add(1)
    return Held(id: id)
}

// Nothing may stay behind, neither after a turn nor after a loop.
func settled(_ got: Int) -> Int {
    precondition(made.read() == ended.read() && ended.read() == dropped.read())
    return got
}

func use(_ id: Int) -> Int {
    scoped(acquire: { hold(id) }) { held in held.id } onExit: { _ in _ = ended.add(1) }
}

func forLoop() -> Int {
    var sum = 0
    for i in 0..<3 {
        sum += settled(scoped(acquire: { hold(i) }) { held in held.id } onExit: { _ in _ = ended.add(1) })
    }
    return sum
}

func whileLoop() -> Int {
    var i = 0
    while i < 3 {
        i += settled(scoped(acquire: { hold(1) }) { held in held.id } onExit: { _ in _ = ended.add(1) })
    }
    return i
}

func breakAndContinue() -> Int {
    var i = 0
    while true {
        let n = i
        i += 1
        let got = scoped(acquire: { hold(n) }) { held in held.id } onExit: { _ in _ = ended.add(1) }
        if settled(got) < 2 { continue }
        break
    }
    return i
}

func returnFromLoop<R>(_ work: (Int) -> R) -> R {
    var i = 0
    while true {
        let n = i
        i += 1
        let got: R? = scoped(acquire: { hold(n) }) { held in
            if held.id < 2 { return nil }
            return .some(work(held.id))
        } onExit: { _ in _ = ended.add(1) }
        if let r = got { return r }
    }
}

func errorInLoop() -> Result<Int, String> {
    for i in 0..<5 {
        let got: Result<Int, String> = scoped(acquire: { hold(i) }) { held in
            if held.id == 2 { return .err("two") }
            return .ok(held.id)
        } onExit: { _ in _ = ended.add(1) }
        _ = settled(got?)
    }
    return .ok(0)
}

func text() -> Int {
    var size = 0
    for i in 0..<3 {
        let got = scoped(acquire: {
            _ = made.add(1)
            return f"text {i}"
        }) { word in word + "!" } onExit: { word in
            _ = ended.add(1)
            _ = dropped.add(1)
        }
        size += settled(got.utf8.count)
    }
    return size
}

func nested() -> Int {
    var sum = 0
    for i in 0..<2 {
        sum += settled(scoped(acquire: { hold(i) }) { outer in
            var inner = 0
            for j in 0..<2 {
                inner += scoped(acquire: { hold(j) }) { held in outer.id + held.id } onExit: { _ in _ = ended.add(1) }
            }
            return inner
        } onExit: { _ in _ = ended.add(1) })
    }
    return sum
}

func acquiredByAnActor() -> Int {
    let maker = Maker(next: 0)
    let shared = Shared(gate: Mutex(10))
    var sum = 0
    for _ in 0..<3 {
        sum += settled(scoped(acquire: { maker.make() }) { held in
            shared.gate.withLock { n in (n + held.id, n) }
        } onExit: { _ in _ = ended.add(1) })
    }
    return sum
}

func lockAroundIt() -> Int {
    let shared = Shared(gate: Mutex(0))
    let permits = Semaphore(1)
    for i in 0..<3 {
        permits.withPermit {
            shared.gate.withLock { n in (n + settled(use(i)), ()) }
        }
    }
    return shared.gate.read() + (permits.tryWithPermit { 10 } ?? 0)
}

func useInLoop() -> Int {
    var sum = 0
    for i in 0..<3 {
        let queue = io.MemoryQueue<Int>.create()
        sum += queue.use { _ in settled(use(i)) }
    }
    return sum
}

// The compiler turns this call into a loop.
func tail(_ n: Int, _ sum: Int) -> Int {
    if n == 0 { return sum }
    let got = scoped(acquire: { hold(n) }) { held in held.id } onExit: { _ in _ = ended.add(1) }
    return tail(n - 1, sum + got)
}

func cancelledBody() -> Int {
    let cut = tasks.withTimeout(time.Duration.milliseconds(50)) { () -> Result<Int, Never> in
        for i in 0..<5 {
            _ = scoped(acquire: { hold(i) }) { held in
                if held.id == 2 { tasks.sleep(time.Duration.minutes(1)) }
                return held.id
            } onExit: { _ in _ = ended.add(1) }
        }
        return .ok(0)
    }
    return if cut.isErr { 1 } else { 0 }
}

// The third acquisition never returns, so it has no cleanup.
func cancelledAcquire() -> Int {
    let cut = tasks.withTimeout(time.Duration.milliseconds(50)) { () -> Result<Int, Never> in
        for i in 0..<5 {
            _ = scoped(acquire: {
                if i == 2 { tasks.sleep(time.Duration.minutes(1)) }
                return hold(i)
            }) { held in held.id } onExit: { _ in _ = ended.add(1) }
        }
        return .ok(0)
    }
    return if cut.isErr { 1 } else { 0 }
}

func show(_ name: String, _ run: () -> Int) {
    let before = (made.read(), ended.read(), dropped.read())
    let got = run()
    print(f"{name}: {got}, {made.read() - before.0} {ended.read() - before.1} {dropped.read() - before.2}")
}

func main() {
    show("for") { forLoop() }
    show("while") { whileLoop() }
    show("break and continue") { breakAndContinue() }
    show("return") { returnFromLoop { id in id * 10 } }
    show("error") { if errorInLoop() == .err("two") { 1 } else { 0 } }
    show("text") { text() }
    show("nested") { nested() }
    show("actor and lock") { acquiredByAnActor() }
    show("inside a lock") { lockAroundIt() }
    show("inside use") { useInLoop() }
    show("tail call") { tail(3, 0) }
    show("cancelled body") { cancelledBody() }
    show("cancelled acquire") { cancelledAcquire() }
}
"#;

/// The answer of each form, then how many values were acquired, how many
/// cleanups ran and how many values were released.
const EXPECTED: &str = "\
for: 3, 3 3 3
while: 3, 3 3 3
break and continue: 3, 3 3 3
return: 20, 3 3 3
error: 1, 3 3 3
text: 21, 3 3 3
nested: 4, 6 6 6
actor and lock: 31, 3 3 3
inside a lock: 13, 3 3 3
inside use: 3, 3 3 3
tail call: 6, 3 3 3
cancelled body: 1, 3 3 3
cancelled acquire: 1, 2 2 2
";

#[test]
fn a_cleanup_in_a_loop_runs_once_for_each_value() {
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile("scoped_in_loops", SOURCE, release);
        let run = common::run_bounded(&mut Command::new(binary), Duration::from_secs(20));
        assert!(run.status.success(), "release={release}: {run:?}");
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            EXPECTED,
            "release={release}"
        );
    }
}
