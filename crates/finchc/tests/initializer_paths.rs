//! An initializer can return early and can use `self` in a branch or a loop.
//! Each path makes one object, and every field is released once.
#![allow(clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::process::Command;
use std::time::Duration;

fn check_both(name: &str, source: &str, expected: &str) {
    for release in [false, true] {
        let (_directory, binary) = common::build_finch_profile(name, source, release);
        let out = common::run_bounded(&mut Command::new(binary), Duration::from_secs(15));
        assert!(out.status.success(), "{name} release={release}: {out:?}");
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            expected,
            "{name} release={release}"
        );
    }
}

#[test]
fn a_return_can_come_before_the_last_assignment() {
    let source = r#"class Account { let name: String
    var limit: Int }
impl Account {
    init(_ name: String) {
        self.name = name
        self.limit = 10
        if name.isEmpty { return }
        self.limit = 20
    }
}
struct Point { let x: Int
    var y: Int }
impl Point {
    init(_ from: Int?) {
        self.x = from ?? 0
        self.y = 1
        guard let from else { return }
        self.y = from
    }
}
class Late { let a: String
    var b: Int }
impl Late {
    init(_ n: Int) {
        if n == 0 {
            self.a = "early"
            self.b = 1
            return
        }
        self.a = "late"
        match n {
            case 1 => {
                self.b = 5
                return
            }
            case _ => { self.b = 6 }
        }
        while true {
            self.b += 1
            if self.b > 8 { return }
        }
    }
}
func main() {
    for name in ["", "a"] { print(Account(name).limit) }
    print(Point(nil).y)
    print(Point(.some(4)).y)
    for n in 0..<3 {
        let late = Late(n)
        print(f"{late.a} {late.b}")
    }
}
"#;
    check_both(
        "early_returns",
        source,
        "10\n20\n1\n4\nearly 1\nlate 5\nlate 9\n",
    );
}

/// `seen` keeps what `self` was in a branch. The result must be that object.
#[test]
fn self_in_a_branch_or_loop_is_the_object_that_the_call_returns() {
    let source = r#"let made = Atomic(0)
let ended = Atomic(0)
class Tag { let id: Int }
impl Tag { init(_ id: Int) {
    _ = made.add(1)
    self.id = id } }
impl Drop for Tag { func drop() { _ = ended.add(1) } }

class Log { var seen: [Node] = [] }
impl Log { func add(_ node: Node) { self.seen = self.seen.appending(node) } }

class Node { let tag: Tag
    var n: Int
    weak var next: Node? = nil }
impl Node {
    init(_ n: Int, _ log: Log) {
        self.tag = Tag(n)
        if n == 0 {
            self.n = 100
            log.add(self)
            return
        }
        if n < 3 {
            self.n = 1
            if n == 1 { log.add(self) }
        } else {
            self.n = 2
        }
        for i in 0..<n {
            if i == 2 { log.add(self) }
            if i == 3 { break }
            self.n += 10
        }
        match n {
            case 2 => log.add(self)
            case 5 => {
                log.add(self)
                return
            }
            case _ => { self.n += 1000 }
        }
        let bump = { self.n += 1 }
        bump()
    }
}

class Ready { var count: Int = 3
    var log: [Int] = [] }
impl Ready {
    init(_ loud: Bool) {
        if loud { self.note() }
        self.count += 1
        guard loud else { return }
        self.note()
    }
    func note() { self.log = self.log.appending(self.count) }
}

struct Pair { var a: Int
    var b: Int }
impl Pair {
    init(_ swap: Bool) {
        self.a = 1
        self.b = 2
        if swap { self.b = self.sum() }
        for _ in 0..<2 { self.a = self.sum() }
    }
    func sum() -> Int { self.a + self.b }
}

func run() {
    let log = Log()
    for n in 0..<6 {
        let before = log.seen.count
        let node = Node(n, log)
        let kept = log.seen.count > before
        if kept { log.seen[before].n += 10000 }
        print(f"{n} {kept} {node.n}")
    }
}

func main() {
    run()
    precondition(made.read() == 6 && ended.read() == 6)
    for loud in [true, false] {
        let ready = Ready(loud)
        print(f"{ready.count} {ready.log.count}")
    }
    print(f"{Pair(true).a} {Pair(false).a}")
}
"#;
    check_both(
        "self_in_branches",
        source,
        "0 true 10100\n1 true 11012\n2 true 10022\n3 true 11033\n4 true 11033\n5 true 10032\n4 2\n4 0\n7 5\n",
    );
}

#[test]
fn a_path_that_sets_the_fields_later_is_refused_where_self_is_used() {
    let program = |body: &str| {
        format!(
            "class Late {{ var a: Int\n    var b: Int }}\nimpl Late {{\n    init(_ n: Int) {{\n{body}\n    }}\n    func show() {{ print(self.b) }}\n}}\nfunc main() {{ print(Late(1).b) }}\n"
        )
    };
    let refused = [
        "self.a = 1\nif n == 0 {\nself.b = 1\nself.show()\n}\nself.b = 2",
        "self.a = 1\nfor i in 0..<n {\nself.b = i\nself.show()\n}\nself.b = 2",
        "self.a = 1\nwhile n > 1 {\nself.b = 1\nself.show()\nbreak\n}\nself.b = 2",
        "self.a = 1\nfor i in 0..<n {\nself.b = i\nself.show()\nif i == 2 { continue }\nreturn\n}\nself.b = 2",
        "self.a = 1\nmatch n {\ncase 1 => {\nself.b = 1\nlet f = { self.show() }\nf()\n}\ncase _ => {}\n}\nself.b = 2",
    ];
    for body in refused {
        let source = program(body);
        let checked = finch_sema::check_source("late.finch", source.clone());
        let found: Vec<_> = checked
            .diagnostics
            .diagnostics()
            .iter()
            .map(|d| {
                let span = d.primary_span().expect("place").range();
                (d.code.expect("code").as_str(), &source[span])
            })
            .collect();
        assert_eq!(found, [("E0326", "self")], "{source}");
    }
    // The same uses are fine once no other path is behind.
    let accepted = [
        "self.a = 1\nself.b = 1\nif n == 0 { self.show() }\nself.b = 2",
        "self.a = 1\nif n == 0 { self.b = 1 }\nself.b = 2\nself.show()",
        "self.a = 1\nif n == 0 {\nself.b = 1\nself.show()\nreturn\n}\nself.b = 2",
        "self.a = 1\nif n == 0 {\nself.b = 1\nself.show()\n} else { self.b = 3 }\nself.b = 2",
    ];
    for body in accepted {
        check_both(
            "late",
            &program(body),
            if body.contains("2\nself.show") {
                "2\n2\n"
            } else {
                "2\n"
            },
        );
    }
}

/// The slot of a weak field is weak before the object exists too. A read finds
/// the value while something else holds it, and nothing after that.
#[test]
fn a_weak_field_assigned_in_init_does_not_keep_its_referent_alive() {
    let source = r#"let ended = Atomic(0)
class Tag { let id: Int }
impl Tag { init(_ id: Int) { self.id = id } }
impl Drop for Tag { func drop() { _ = ended.add(1) } }

class Holder { weak var tag: Tag? = nil
    weak var other: Tag?
    let seen: Int
    let n: Int }
impl Holder {
    init(_ n: Int, _ other: Tag) {
        self.other = .some(other)
        if n > 0 {
            let temp = Tag(n)
            self.tag = .some(temp)
            self.seen = self.tag?.id ?? 0
        } else {
            self.seen = 0
        }
        print(f"{ended.read()} {self.tag.isNone} {self.other.isNone}")
        self.n = n
    }
}

func main() {
    let other = Tag(1)
    for n in [7, 0] {
        let holder = Holder(n, other)
        print(f"{holder.seen} {holder.tag.isNone} {holder.other?.id ?? 0}")
    }
}
"#;
    check_both(
        "weak_field_init",
        source,
        "1 true false\n7 true 1\n1 true false\n0 true 1\n",
    );
}

/// A generated initializer takes the first closure after the parentheses
/// for its function field, with the fields before it given or defaulted.
#[test]
fn a_generated_initializer_takes_a_trailing_closure() {
    let source = r#"struct Step {
    let name: String
    let times: Int = 1
    let run: (Int) -> Int
}
class Stage {
    let name: String
    let run: (Int) -> Int
}
struct Pair<T> {
    let seed: T
    let next: (T) -> T
}
func apply(_ step: Step, to n: Int) -> Int {
    var result = n
    for _ in 0..<step.times { result = step.run(result) }
    return result
}
func main() {
    let offset = 3
    let double = Step(name: "double") { n in n * 2 }
    let shift = Step(name: "shift", times: 2) { n in n + offset }
    let labeled = Step(name: "square", run: { n in n * n })
    let stage = Stage(name: "negate") { n in 0 - n }
    let pair = Pair(seed: "a") { s in s + "b" }
    print(f"{double.name} {apply(double, to: 5)}")
    print(f"{shift.name} {apply(shift, to: 5)}")
    print(f"{labeled.name} {apply(labeled, to: 5)}")
    print(f"{stage.name} {stage.run(5)}")
    print(pair.next(pair.seed))
    let again = double.copy(name: "again")
    print(f"{again.name} {apply(again, to: 7)}")
}
"#;
    check_both(
        "init_trailing_closure",
        source,
        "double 10\nshift 11\nsquare 25\nnegate -5\nab\nagain 14\n",
    );
}
