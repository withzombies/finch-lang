//! A nested child in a one-slot pool runs inline. Its arguments are live on
//! the caller's frame, while the result remains owned by the enclosing scope.
#![allow(clippy::expect_used, clippy::panic)]

use std::os::unix::process::ExitStatusExt;
use std::process::Command;
use std::time::Duration;

pub mod common;

fn run(name: &str, source: &str, expected: &str, inspect: impl Fn(&std::path::Path, bool)) {
    for release in [false, true] {
        let (dir, binary) = common::build_finch_profile(name, source, release);
        inspect(&dir.path().join(format!("{name}.finch")), release);
        let output = common::run_bounded(
            Command::new(binary).current_dir(dir.path()),
            Duration::from_secs(15),
        );
        assert!(
            output.status.success(),
            "{name} release={release}: {output:?}"
        );
        assert_eq!(String::from_utf8_lossy(&output.stdout), expected);
    }
}

fn check_packet_allocation(source: &std::path::Path, release: bool) {
    let dump = common::run_bounded(
        Command::new(env!("CARGO_BIN_EXE_finchc"))
            .arg("dump-clif")
            .arg(source)
            .args(release.then_some("--release")),
        Duration::from_secs(60),
    );
    assert!(dump.status.success(), "{dump:?}");
    let clif = String::from_utf8(dump.stdout).expect("UTF-8 CLIF");
    let body = clif
        .split("; === ")
        .find(|s| {
            s.starts_with("pair$d") && s.lines().next().is_some_and(|line| !line.contains("$par_"))
        })
        .expect("pair body");
    let call = |name: &str| {
        let id = body
            .lines()
            .find(|line| line.starts_with("    fn") && line.contains(name))
            .and_then(|line| line.split_whitespace().next())
            .unwrap_or_else(|| panic!("missing reference to {name}"));
        format!("call {id}(")
    };
    let block = |name: &str| {
        let which = call(name);
        body.split("\nblock")
            .find(|b| b.contains(&which))
            .unwrap_or_else(|| panic!("missing call to {name}"))
    };
    let allocate = call("rt_alloc_raw");
    let dispatch = block("rt_pool_admit_sibling");
    let worker = block("rt_par_spawn_owned");
    let inline = block("rt_par_inline_owned");
    // Only the outcome is common. The scheduled and cancelled paths
    // share one owned pack. Running inline still skips that allocation.
    assert_eq!(dispatch.matches(&allocate).count(), 1);
    assert_eq!(body.matches(&allocate).count(), 2);
    assert!(!worker.contains(&allocate));
    assert!(!inline.contains(&allocate));
    let mut tail = inline;
    for name in [
        "rt_actor_inline_enter",
        "$par_thunk_",
        "rt_actor_inline_exit",
        "rt_par_inline_owned",
    ] {
        (_, tail) = tail
            .split_once(&call(name))
            .unwrap_or_else(|| panic!("missing or out-of-order {name}: {inline}"));
    }
}

#[test]
fn inline_argument_transfer_keeps_reads_and_unread_drop_timing() {
    let source = r#"import sync
import tasks
import time

let released = Atomic(0)
class Ticket { let id: Int }
impl Drop for Ticket {
    func drop() { _ = released.add(1) }
}

struct Input {
    let label: String
    let ticket: Ticket
}

func deliver(_ packet: Input, _ offset: Int) -> (Ticket, String) {
    tasks.sleep(time.Duration.milliseconds(1))
    precondition(packet.ticket.id == offset)
    return (packet.ticket, packet.label)
}

func pair(_ packet: Input, _ offset: Int) -> Int {
    par let result = deliver(move packet, offset)
    let (ticket, name) = result
    precondition(name == "pass")
    return ticket.id + name.count
}

func run() -> Int {
    var total = 0
    for i in 0..<6 {
        precondition(released.read() == i)
        let input = Input(label: "pass", ticket: Ticket(id: i))
        if i % 2 == 0 {
            total += pair(move input, i)
            continue
        }
        par let unread = deliver(move input, i)
    }
    precondition(released.read() == 6)
    return total
}

func main() {
    let result = tasks.withPool(limit: 1) {
        par let outer = run()
        return outer
    }
    print(result)
    print(released.read())
}
"#;
    run("inline_packet", source, "18\n6\n", check_packet_allocation);
}

#[test]
fn inline_failure_cancellation_and_interrupted_admission_release_once() {
    let source = r#"import sync
import tasks
import time

let dropped = Atomic(0)
let cleaned = Atomic(0)
let ready = Atomic(0)
let ran = Atomic(0)

class Ticket { let id: Int }
impl Drop for Ticket {
    func drop() { _ = dropped.add(1) }
}

func reject(_ item: Ticket) -> Result<Int, Ticket> { .err(item) }
func nestedFailure() -> Result<Int, Ticket> {
    let item = Ticket(id: 42)
    par let unread = reject(move item)?
    return .ok(99)
}

func errorNumber() -> Int {
    let result = tasks.withPool(limit: 1) {
        par let outer = nestedFailure()
        return outer
    }
    guard case .err(let item) = result else { return -1 }
    return item.id
}

func pause(_ item: Ticket, _ stop: tasks.Cancellation) -> Ticket {
    return scoped {
        stop.cancel()
        tasks.sleep(time.Duration.minutes(1))
        return item
    } onExit: {
        _ = cleaned.add(1)
    }
}

func nestedPause(_ stop: tasks.Cancellation) -> Int {
    let item = Ticket(id: 23)
    par let reply = pause(move item, stop)
    return reply.id
}

func cancelNested() {
    let stop = tasks.Cancellation()
    let result: Result<Int, CancellationError<Never>> = tasks.withCancellation(stop) {
        return tasks.withPool(limit: 1) {
            par let outer = nestedPause(stop)
            return .ok(outer)
        }
    }
    guard case .err(.cancelled) = result else { precondition(false); return }
}

func hold(_ stop: tasks.Cancellation) -> Int {
    while ready.read() == 0 { tasks.yieldNow() }
    stop.cancel()
    tasks.sleep(time.Duration.minutes(1))
    return 0
}

func use(_ item: Ticket) -> Int {
    _ = ran.add(1)
    return item.id
}

func interruptAdmission() {
    let stop = tasks.Cancellation()
    let result: Result<Int, CancellationError<Never>> = tasks.withCancellation(stop) {
        return tasks.withPool(limit: 1) {
            // Interrupt the parent waiting for its second pool slot.
            par let first = hold(stop)
            let item = Ticket(id: 51)
            _ = ready.add(1)
            par let second = use(move item)
            return .ok(first + second)
        }
    }
    guard case .err(.cancelled) = result else { precondition(false); return }
}

func main() {
    print(errorNumber())
    print(dropped.read())
    cancelNested()
    print(cleaned.read())
    print(dropped.read())
    interruptAdmission()
    print(dropped.read())
    print(ran.read())
}
"#;
    run("inline_cancel", source, "42\n1\n1\n2\n3\n0\n", |_, _| {});
}

#[test]
fn same_stack_child_cannot_reenter_the_parents_actor() {
    let source = r#"import tasks

actor Desk { var count: Int }
impl Desk {
    func read() -> Int { self.count }
    func waitForMe() -> Int {
        par let reply = self.read()
        return reply
    }
}

func main() {
    let desk = Desk(count: 2)
    let total = tasks.withPool(limit: 1) {
        par let child = desk.waitForMe()
        return child
    }
    print(total)
}
"#;
    for release in [false, true] {
        let (dir, binary) = common::build_finch_profile("inline_actor", source, release);
        let output = common::run_bounded(
            Command::new(binary).current_dir(dir.path()),
            Duration::from_secs(10),
        );
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.signal(), Some(nix::libc::SIGABRT), "{error}");
        assert!(error.contains("trap: deadlock"), "{error}");
        assert!(error.contains("inline_actor.finch:7:25"), "{error}");
        assert!(error.contains("inline_actor.finch:15:25"), "{error}");
    }
}

#[test]
fn a_cancelled_waiter_cannot_borrow_another_clients_pool_slot() {
    let source = r#"import tasks
import time

let drops = Atomic(0)

class Ticket { let id: Int }
impl Drop for Ticket {
    func drop() { _ = drops.add(1) }
}

class Gate {
    let busy: Atomic<Int> = Atomic(0)
    let release: Atomic<Int> = Atomic(0)
    let waiting: Atomic<Int> = Atomic(0)
    let ran: Atomic<Int> = Atomic(0)
    let continued: Atomic<Int> = Atomic(0)
    let cleaned: Atomic<Int> = Atomic(0)
}

func hold(_ gate: Gate) -> Int {
    _ = gate.busy.add(1)
    while gate.release.read() == 0 { tasks.yieldNow() }
    return 11
}

func run(_ gate: Gate, _ ticket: Ticket, _ names: [String]) -> Int {
    _ = gate.ran.add(1)
    return ticket.id + names.count
}

func compete(_ gate: Gate, _ pool: tasks.Pool) -> Result<Int, Never> {
    return tasks.withPool(pool) { () -> Result<Int, Never> in
        return scoped {
            let ticket = Ticket(id: 41)
            let names = ["finch"]
            _ = gate.waiting.add(1)
            par let child = run(gate, move ticket, names)
            _ = gate.continued.add(1)
            return .ok(child)
        } onExit: { _ = gate.cleaned.add(1) }
    }
}

func main() {
    let gate = Gate()
    let pool = tasks.Pool(limit: 1)
    let stop = tasks.Cancellation()
    withScope { outer in
        // A separate request owns the only slot until we see cancellation.
        outer.spawn {
            let value = tasks.withPool(pool) {
                par let child = hold(gate)
                return child
            }
            precondition(value == 11)
        }
        while gate.busy.read() == 0 { tasks.yieldNow() }
        outer.spawn {
            while gate.waiting.read() == 0 { tasks.yieldNow() }
            stop.cancel()
        }
        let result = tasks.withCancellation(stop) { compete(gate, pool) }
        guard case .err(.cancelled) = result else { precondition(false); return }
        let deadline = tasks.withTimeout(time.Duration.milliseconds(100)) { compete(gate, pool) }
        guard case .err(.expired) = deadline else { precondition(false); return }
        print(f"ran={gate.ran.read()} continued={gate.continued.read()} cleaned={gate.cleaned.read()} drops={drops.read()}")
        _ = gate.release.add(1)
    }
    precondition(compete(gate, pool).ok() == .some(42))
    print(f"fresh={gate.ran.read()} continued={gate.continued.read()} cleaned={gate.cleaned.read()} drops={drops.read()}")
}
"#;
    run(
        "pool_wait_cancel",
        source,
        "ran=0 continued=0 cleaned=2 drops=2\nfresh=1 continued=1 cleaned=3 drops=3\n",
        |_, _| {},
    );
}
