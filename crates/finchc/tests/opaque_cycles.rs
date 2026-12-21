//! The last client can own a closure environment or an existential box.
//! Its release must requeue a graph found live by an earlier collection.

#![allow(clippy::expect_used, clippy::panic)]

use std::process::Command;
use std::time::Duration;

pub mod common;

const SOURCE: &str = r#"
let releases = Atomic(0)
class Ticket { let number: Int = 42 }
impl Drop for Ticket { func drop() { _ = releases.add(1) } }

class Node {
    let ticket: Ticket
    var read: (() -> Int)? = nil
}
func localCallback() -> Int {
    let node = Node(ticket: Ticket())
    node.read = .some({ node.ticket.number })
    guard let callback = node.read else { return -1 }
    return callback()
}

class Cell<T> {
    let ticket: Ticket
    var value: T? = nil
}

// Make a collection happen while the caller still holds its one alias.
// Check that we actually crossed the runtime's collection threshold.
let collected = Atomic(0)
class Marker {}
impl Drop for Marker { func drop() { _ = collected.add(1) } }
class Trigger {
    let marker: Marker
    var next: Trigger? = nil
}
func abandon() {
    let node = Trigger(marker: Marker())
    node.next = .some(node)
}
func collectWhileLive() {
    let before = collected.read()
    for _ in 0..<256 { abandon() }
    precondition(collected.read() > before)
}

// Keep the callback alive across collection without reacquiring the
// owner after the poll. Its final release is the only new candidate.
func makeCallback() -> (Bool) -> Int {
    let cell = Cell<(Bool) -> Int>(ticket: Ticket())
    let body: (Bool) -> Int = { peek in if peek { cell.ticket.number } else { 42 } }
    cell.value = .some(body)
    return body
}
func keepCallback() -> Int {
    let read = makeCallback()
    collectWhileLive()
    return read(false)
}

trait Readable { func read() -> Int }
struct View { let owner: Cell<any Readable> }
impl Readable for View {
    func read() -> Int { self.owner.ticket.number }
}
func makeView() -> any Readable {
    let cell = Cell<any Readable>(ticket: Ticket())
    let view: any Readable = View(owner: cell)
    cell.value = .some(view)
    return view
}
func keepView() -> Int {
    // Dispatch copies the concrete receiver, releasing another owner.
    // Inspect only the optional tag after collection.
    let view: (any Readable)? = .some(makeView())
    collectWhileLive()
    return if view.isSome { 42 } else { 0 }
}

// No erased storage here. The back-edge appears only after substitution.
class Owner { let inner: Cell<Owner> }
func makeCell() -> Cell<Owner> {
    let cell = Cell<Owner>(ticket: Ticket())
    cell.value = .some(Owner(inner: cell))
    return cell
}
func keepCell() -> Int {
    let cell = makeCell()
    collectWhileLive()
    // Leave the owner untouched. Only the last cell release can requeue it.
    return cell.ticket.number
}

func main() {
    par let local = localCallback()
    print(f"local {local} {releases.read()}")
    par let callback = keepCallback()
    print(f"callback {callback} {releases.read()}")
    par let boxed = keepView()
    print(f"boxed {boxed} {releases.read()}")
    par let generic = keepCell()
    print(f"generic {generic} {releases.read()}")
}
"#;

#[test]
fn collect_cycles_through_closure_environment_witness_and_specialized_cell() {
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile("opaque_cycles", SOURCE, release);
        let out = common::run_bounded(&mut Command::new(binary), Duration::from_secs(15));
        assert!(out.status.success(), "release={release}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "local 42 1\ncallback 42 2\nboxed 42 3\ngeneric 42 4\n",
            "release={release}"
        );
    }
}
