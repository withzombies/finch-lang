//! An array whose elements can close a circle is edited in place, like any
//! other. It used to be copied whole at every edit, because the assignment
//! `items = items.appending(x)` leaves the buffer on the list of candidates
//! for the search for circles, and an edit refused a buffer on that list.

#![allow(clippy::expect_used, clippy::panic)]

use std::process::Command;
use std::time::Duration;

pub mod common;

const SOURCE: &str = r#"
let dropped = Atomic(0)
class Ticket {}
impl Drop for Ticket { func drop() { _ = dropped.add(1) } }

class Node {
    let ticket: Ticket
    var peers: [Node] = []
}

trait Shape { func side() -> Int }
struct Square { let s: Int }
impl Shape for Square { func side() -> Int { self.s } }

// 200,000 edits of each kind. With a copy for each this took hours.
func manyEdits() -> Int {
    var nodes: [Node] = []
    var shapes: [any Shape] = []
    var calls: [() -> Int] = []
    var byNumber: [Int: Node] = [:]
    for i in 0..<200_000 {
        let node = Node(ticket: Ticket())
        nodes = nodes.appending(node)
        shapes = shapes.appending(Square(s: i))
        calls = calls.appending({ i })
        byNumber[i] = node
    }
    for i in 0..<200_000 { nodes[i] = nodes[199_999 - i] }
    precondition(shapes[199_999].side() == 199_999 && calls[7]() == 7)
    return nodes.count + byNumber.count
}

// The buffer is edited while it is a candidate, and then becomes part of a
// circle: the node holds the array, and the array holds the node.
func ring() {
    let node = Node(ticket: Ticket())
    var peers: [Node] = []
    for _ in 0..<8 { peers = peers.appending(node) }
    node.peers = peers
    node.peers = node.peers.appending(node)
}
func rings() -> Int {
    for _ in 0..<500 { ring() }
    return 500
}

// A second name makes the buffer a candidate here. Then it goes to a child.
func grow(_ given: [Node]) -> Int {
    var mine = given
    for _ in 0..<64 { mine = mine.appending(Node(ticket: Ticket())) }
    return mine.count
}
func candidate() -> [Node] {
    var nodes: [Node] = []
    for _ in 0..<64 { nodes = nodes.appending(Node(ticket: Ticket())) }
    let second = nodes
    precondition(second.count == 64)
    return nodes
}
func handedOver() -> Int {
    let nodes = candidate()
    par let grown = grow(move nodes)
    return grown
}

func main() {
    par let edits = manyEdits()
    print(f"edits {edits} {dropped.read()}")
    par let made = rings()
    print(f"rings {made} {dropped.read()}")
    par let grown = handedOver()
    print(f"moved {grown} {dropped.read()}")
}
"#;

#[test]
fn an_array_of_elements_that_can_close_a_circle_is_edited_in_place() {
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile("cyclic_element_edits", SOURCE, release);
        let out = common::run_bounded(&mut Command::new(binary), Duration::from_secs(120));
        assert!(out.status.success(), "release={release}: {out:?}");
        // Every ticket is dropped when its task ends: 200,000 of the edits,
        // 500 of the rings, which only the search for circles can free, and
        // 128 of the array that changed its task.
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "edits 400000 200000\nrings 500 200500\nmoved 128 200628\n",
            "release={release}"
        );
    }
}
