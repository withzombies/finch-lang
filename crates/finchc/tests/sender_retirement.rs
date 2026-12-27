//! A last release inside the receiver must not wait for the sender's lexical
//! scope, a pending closure environment or an old mutable capture cell.
#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::process::Command;
use std::time::Duration;

const PRELUDE: &str = r#"
let drops = Atomic(0)
class Item { var value: Int }
impl Drop for Item { func drop() { _ = drops.add(1) } }
func consume(_ item: Item) -> Int { item.value }
func once(_ body: () -> Int) -> Int { body() }
"#;

fn both_profiles(name: &str, program: &str, expected: &str) {
    let source = format!("{PRELUDE}\n{program}");
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile(name, &source, release);
        let run = common::run_bounded(&mut Command::new(binary), Duration::from_secs(20));
        assert!(run.status.success(), "release={release}, {run:?}");
        assert_eq!(
            String::from_utf8_lossy(&run.stdout),
            expected,
            "release={release}"
        );
    }
}

#[test]
fn ordinary_actor_and_parallel_transfers_retire_all_sender_claims() {
    both_profiles(
        "sender_aliases",
        r#"
struct Container { let items: [Item] }
actor Holder { let item: Item }
impl Holder { func value() -> Int { self.item.value } }
func forward(_ item: Item) -> Holder { Holder(item: move item) }
func throughActor(_ item: Item) -> Int {
    let alias = item
    precondition(alias.value == 2)
    let holder = forward(move item)
    return holder.value()
}
func child(_ item: Item) -> Int {
    let value = consume(move item)
    print(f"inside child {drops.read()}")
    return value
}
func exercise() {
    let first = Item(value: 1)
    let old = first
    precondition(old.value == 1)
    precondition(consume(move first) == 1)
    print(f"ordinary {drops.read()}")

    let second = Item(value: 2)
    let alias = second
    precondition(alias.value == 2)
    precondition(throughActor(move second) == 2)
    print(f"forward {drops.read()}")

    let last = Item(value: 3)
    let maybe: Item? = .some(last)
    let nested = Container(items: [last, last])
    precondition(maybe.isSome && nested.items[0].value == 3)
    par let answer = child(move last)
    precondition(answer == 3)
    print(f"after join {drops.read()}")
}
func main() {
    exercise()
    print(f"at exit {drops.read()}")
}
"#,
        "ordinary 1\nforward 2\ninside child 3\nafter join 3\nat exit 3\n",
    );
}

#[test]
fn consuming_closures_take_their_environment_before_a_nested_handoff() {
    both_profiles(
        "sender_closures",
        r#"
func main() {
    let item = Item(value: 1)
    let outer = item
    withScope { scope in
        precondition(outer.value == 1)
        let inner = item
        scope.spawn {
            precondition(consume(move inner) == 1)
            print(f"inside spawn {drops.read()}")
        }
    }
    var other = Item(value: 2)
    let answer = once {
        let changed = once {
            other = Item(value: 3)
            return other.value
        }
        precondition(changed == 3)
        return consume(move other)
    }
    print(f"nested {answer} drops {drops.read()}")
    let last = Item(value: 4)
    let callback = {
        let alias = last
        return consume(move alias)
    }
    precondition(callback() == 4)
    print(f"callback {drops.read()}")

    var cell = Item(value: 5)
    let write = {
        cell = Item(value: 6)
        return cell.value
    }
    let changed = once {
        precondition(write() == 6)
        return consume(move cell)
    }
    print(f"cell {changed} drops {drops.read()}")
}
"#,
        "inside spawn 1\nnested 3 drops 3\ncallback 4\ncell 6 drops 6\n",
    );
}

#[test]
fn conditional_replacement_and_loop_cleanup_preserve_live_values() {
    both_profiles(
        "sender_rebind",
        r#"
func update(_ transfer: Bool) {
    var item = Item(value: 1)
    let observed = once {
        item = Item(value: 2)
        return item.value
    }
    precondition(observed == 2)
    let alias = item
    if transfer {
        par let answer = consume(move alias)
        precondition(answer == 2)
        print(f"before replacement {drops.read()}")
    }
    item = Item(value: 3)
    precondition(item.value == 3)
}
func loop() {
    for i in 0..<3 {
        let item = Item(value: i)
        var alias = item
        if i == 1 { continue }
        if i == 2 {
            alias = Item(value: 42)
            precondition(consume(move item) == 2)
            print(f"still live {alias.value} drops {drops.read()}")
        } else {
            precondition(consume(move item) == i)
            print(f"retired {drops.read()}")
        }
    }
}
func main() {
    update(false)
    update(true)
    print(f"after update {drops.read()}")
    loop()
    print(f"at exit {drops.read()}")
}
"#,
        "before replacement 5\nafter update 6\nretired 7\nstill live 42 drops 9\nat exit 10\n",
    );
}

#[test]
fn stored_callbacks_leave_empty_environments_and_each_iteration_starts_fresh() {
    both_profiles(
        "sender_callbacks",
        r#"
func pass(_ body: () -> Int) -> () -> Int { body }
class Slot { var body: () -> Int }
impl Slot { func run() -> Int { self.body() } }
func invoke(_ value: Slot) -> Int { value.run() }
func main() {
    for i in 0..<3 {
        let item = Item(value: i)
        let callback = { consume(move item) }
        let both = (callback, callback)
        let stored = [pass(both.0)]
        let call = once
        precondition(call(stored[0]) == i)
        print(f"inside {drops.read()}")
    }
    let last = Item(value: 42)
    let finish = { consume(move last) }
    let pending = [finish]
    let call = once
    precondition(call(pending[0]) == 42)

    let left = Item(value: 13)
    let right = Item(value: 29)
    let first = { consume(move left) }
    let second = { consume(move right) }
    let pair = (first, second)
    let slot = Slot(body: { 0 })
    slot.body = pair.0
    let a = slot.run()
    slot.body = pair.1
    precondition(a + invoke(slot) == 42)
    print(f"at exit {drops.read()}")
}
"#,
        "inside 1\ninside 2\ninside 3\nat exit 6\n",
    );
}

/// `Hold<Job>` belongs to one task, since a `Job` can change. When it moves a
/// second time, what the job has got in between has to be shared too: the
/// sender goes on reading the same names.
#[test]
fn a_generic_holder_of_a_private_object_shares_what_each_move_adds() {
    both_profiles(
        "generic_holder",
        r#"
class Hold<T> { let value: T }
class Job {
    var names: [String]
    var seen: Int
}
func copies(_ names: [String], _ rounds: Int) -> Int {
    var total = 0
    var kept: [[String]] = []
    for round in 0..<rounds {
        kept = if round % 8 == 0 { [names] } else { kept.appending(names) }
        total += kept.count
    }
    return total
}
func work(_ hold: Hold<Job>) -> Hold<Job> {
    hold.value.seen = copies(hold.value.names, 2000)
    return hold
}
func round(_ index: Int) {
    let hold = Hold(value: Job(names: [], seen: 0))
    par let first = work(move hold)
    let back = first
    let names = [f"name {index}", f"another name {index}"]
    back.value.names = names
    par let second = work(move back)
    let here = copies(names, 2000)
    let last = second
    precondition(last.value.seen == here)
    precondition(names[0] == f"name {index}" && last.value.names == names)
}
func main() {
    for index in 0..<200 { round(index) }
    print("done")
}
"#,
        "done\n",
    );
}

/// The cycle stays private to the task that receives it, which can then find
/// and free it.
#[test]
fn a_moved_cycle_through_a_generic_holder_is_freed() {
    both_profiles(
        "generic_cycle",
        r#"
class Hold<T> { let value: T }
class Node {
    let item: Item
    var next: Hold<Node>? = nil
}
func ring() -> Node {
    let node = Node(item: Item(value: 1))
    node.next = .some(Hold(value: node))
    return node
}
func work(_ node: Node) -> Int { node.next?.value?.item?.value ?? 0 }
func main() {
    for _ in 0..<100 {
        let node = ring()
        par let value = work(move node)
        precondition(value == 1)
    }
    print(f"freed {drops.read()}")
}
"#,
        "freed 100\n",
    );
}
