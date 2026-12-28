//! A closure whose captures are all shareable can run in several tasks. Its
//! environment needs an atomic count even when another closure captures it.
#[allow(dead_code, clippy::expect_used, clippy::panic)]
mod common;

use std::process::Command;
use std::time::Duration;

const PROGRAM: &str = r#"
trait Greeter { func size(_ n: Int) -> Int }
struct Named { let name: String }
impl Greeter for Named { func size(_ n: Int) -> Int { n + self.name.utf8.count } }

func hammer(_ expected: Int, _ rounds: Int, _ body: (Int) -> Int) {
    for _ in 0..<rounds { precondition(body(1) == expected) }
}

func main() {
    let name = "he".repeating(3)
    let inner = { (n: Int) -> Int in n + name.utf8.count }
    let middle = { (n: Int) -> Int in inner(n) }
    let outer = { (n: Int) -> Int in middle(n) + inner(n) }
    let greeter: any Greeter & Send = Named(name: name)
    let boxed = { (n: Int) -> Int in greeter.size(n) }
    let wrapped = { (n: Int) -> Int in boxed(n) }
    withScope { scope in
        for _ in 0..<8 {
            scope.spawn { hammer(7, 50000) { n in middle(n) } }
            scope.spawn { hammer(14, 50000) { n in outer(n) } }
            scope.spawn { hammer(7, 50000) { n in wrapped(n) } }
        }
    }
    precondition(outer(1) == 14)
    print("shared")
}
"#;

/// The type alone carries these closures into arrays, actors and mutexes.
/// Each one keeps a heap string alive that the creator has already dropped.
const STORED: &str = r#"
import sync

struct Step { let run: ((Int) -> Int) & Send }
class Slot { let value: sync.Mutex<((Int) -> Int) & Send> }
actor Owner { var step: ((Int) -> Int) & Send }

impl Owner {
    func current() -> ((Int) -> Int) & Send { self.step }
    func replace(_ next: ((Int) -> Int) & Send) { self.step = next }
}

func sized(_ text: String) -> ((Int) -> Int) & Send { { n in n + text.utf8.count } }

func nested(_ text: String) -> Step {
    let inner = sized(text.repeating(2))
    let again = { (n: Int) -> Int in inner(n) + text.utf8.count }
    return Step(run: { n in again(n) + inner(0) })
}

/// The plain closure already has other owners when it becomes sendable.
func converted(_ text: String) -> [Step] {
    let plain = { (n: Int) -> Int in n + text.utf8.count }
    let holder = [plain, plain]
    let step = Step(run: plain)
    precondition(holder[1](1) == 7)
    return [step, Step(run: plain), nested(text)]
}

func hammer(_ steps: [Step], _ owner: Owner, _ slot: Slot) {
    for n in 0..<20000 {
        let step = steps[n % 3]
        let run = step.run
        precondition(run(1) == (if n % 3 == 2 { 31 } else { 7 }))
        let held = owner.current()
        precondition(held(1) == 7)
        if n % 16 == 0 { owner.replace(run2(steps)) }
        let kept = slot.value.withLock { old in (steps[n % 2].run, old) }
        precondition(kept(1) == 7)
    }
}

func run2(_ steps: [Step]) -> ((Int) -> Int) & Send { steps[1].run }

func main() {
    let text = "he".repeating(3)
    let steps = converted(text)
    let owner = Owner(step: sized(text))
    let slot = Slot(value: sync.Mutex(sized(text)))
    withScope { scope in
        for _ in 0..<8 { scope.spawn { hammer(steps, owner, slot) } }
    }
    print("stored")
}
"#;

/// The runtime calls these closures itself. It refused a type that promises
/// `Send`, although a plain closure around the same one was fine.
const CALLED: &str = r#"
import sync

typealias Rule = ((Int) -> Int) & Send
struct Step { let run: Rule }

class Notes<T: Send> {
    let all: sync.Mutex<[T]> = sync.Mutex([])
}
impl<T: Send> Notes<T> {
    func add(_ item: T) { self.all.update { list in list + [item] } }
}

func each(_ rule: Rule) -> [Int] { [1, 2, 3].parMapOrdered(rule) }
func total(_ rule: Rule) -> Int { [1, 2, 3].parMap(rule).reduce(0) { a, b in a + b } }

func main() {
    let text = "he".repeating(3)
    let step = Step(run: { n in n + text.utf8.count })
    let notes: Notes<String> = Notes()
    let note: (() -> Void) & Send = { notes.add(text) }
    withScope { scope in
        for _ in 0..<8 {
            scope.spawn {
                for _ in 0..<200 {
                    precondition(each(step.run) == [7, 8, 9])
                    precondition(total(step.run) == 24)
                }
            }
            scope.spawn(note)
        }
    }
    precondition(notes.all.read().count == 8 && notes.all.read()[7] == text)
    precondition(step.run(1) == 7)
    print("called")
}
"#;

/// Each value takes over an object or a closure with `move`, then several
/// tasks use it at once and release their references.
const MOVED: &str = r#"
class Word { let text: String }
struct Holder { let word: Word }
struct Job { let run: (Int) -> Int }
struct Hook { let run: ((Int) -> Int) & Send }
enum Parcel { case empty; case full(Word) }

func hammer(_ word: Word) { for _ in 0..<20000 {
    let again = Holder(word: word)
    precondition(again.word.text.utf8.count == 6)
} }

func objects() {
    let a = Word(text: "he".repeating(3))
    let b = Word(text: "ab".repeating(3))
    let c = Word(text: "xy".repeating(3))
    let d = Word(text: "no".repeating(3))
    let holder = Holder(word: move a)
    let maybe = Optional.some(move b)
    let parcel = Parcel.full(move c)
    let list = [Holder(word: move d)]
    withScope { scope in
        for _ in 0..<8 {
            scope.spawn { hammer(holder.word) }
            scope.spawn { if let word = maybe { hammer(word) } }
            scope.spawn { if case let .full(word) = parcel { hammer(word) } }
            scope.spawn { hammer(list[0].word) }
        }
    }
}

func functions() {
    let text = "he".repeating(3)
    let first = { (n: Int) -> Int in n + text.utf8.count }
    let second = { (n: Int) -> Int in n * text.utf8.count }
    let job = Job(run: move first)
    let run = job.run
    let hook = Hook(run: move second)
    withScope { scope in
        for _ in 0..<8 {
            scope.spawn { for n in 0..<20000 { precondition(run(n) == n + 6) } }
            scope.spawn { for n in 0..<20000 {
                let call = hook.run
                precondition(call(n) == n * 6)
            } }
        }
    }
}

func main() {
    objects()
    functions()
    print("moved")
}
"#;

fn repeated(name: &str, source: &str, expected: &str) {
    for release in [false, true] {
        let (_dir, binary) = common::build_finch_profile(name, source, release);
        // The count was racy, so one clean run proved little.
        for round in 0..5 {
            let run = common::run_bounded(&mut Command::new(&binary), Duration::from_secs(60));
            assert!(
                run.status.success(),
                "release={release}, round={round}, {run:?}"
            );
            assert_eq!(String::from_utf8_lossy(&run.stdout), expected);
        }
    }
}

#[test]
fn nested_closures_keep_one_environment_across_tasks() {
    repeated("shared_closures", PROGRAM, "shared\n");
}

#[test]
fn stored_sendable_closures_keep_their_environments_across_tasks() {
    repeated("stored_closures", STORED, "stored\n");
}

#[test]
fn values_built_with_move_are_used_by_several_tasks() {
    repeated("moved_values", MOVED, "moved\n");
}

#[test]
fn the_runtime_calls_closures_that_promise_send() {
    repeated("called_closures", CALLED, "called\n");
}
