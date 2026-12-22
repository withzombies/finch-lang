//! `((A) -> B) & Send` keeps the capture check in the type, so the closure
//! can be stored, returned and called from any number of tasks.
#![allow(clippy::expect_used)]

use finch_sema::{SemaOutput, check_source};

const HOOK: &str = r#"
struct Hook { let run: ((Int) -> Int) & Send }
func call(_ hook: Hook) -> Int {
    let run = hook.run
    return run(1)
}
func twice(_ hook: Hook) -> Int {
    par let a = call(hook)
    par let b = call(hook)
    return a + b
}
class Box { var n: Int }
"#;

fn check(body: &str) -> SemaOutput {
    check_source("sendable.finch", format!("{HOOK}{body}\n"))
}

fn accept(body: &str) {
    let output = check(body);
    assert!(
        output.is_ok(),
        "{body}\n{:#?}",
        output.diagnostics.diagnostics()
    );
}

/// The error must have this code and start at the first `at` in `body`.
fn reject(body: &str, code: &str, at: &str) {
    let output = check(body);
    let start = (HOOK.len() + body.find(at).expect("site")) as u32;
    let found = output.diagnostics.diagnostics().iter().any(|d| {
        d.code.as_ref().is_some_and(|c| c.to_string() == code)
            && d.primary_span().is_some_and(|s| s.start.0 == start)
    });
    assert!(
        found,
        "{body}\nexpected {code} at `{at}`\n{:#?}",
        output.diagnostics.diagnostics()
    );
}

#[test]
fn every_place_that_keeps_only_the_type_accepts_a_checked_closure() {
    for body in [
        // Returned from a function, inline and through a branch.
        "func adding(_ n: Int) -> Hook { Hook(run: { x in x + n }) }
         func main() { let hook = adding(1)\n print(twice(hook)) }",
        "func pick(_ b: Bool, _ n: Int) -> ((Int) -> Int) & Send {
             if b { return { x in x + n } }
             return { x in x }
         }",
        "func pick(_ b: Int, _ n: Int) -> ((Int) -> Int) & Send {
             match b { case 0 => { x in x + n }\n case _ => { x in x } }
         }",
        // Arrays, dictionaries, tuples, optionals and results.
        "func main() { let n = 1
             let hooks = [Hook(run: { x in x + n }), Hook(run: { x in x * n })]
             let hook = hooks[0]\n print(twice(hook)) }",
        "func table(_ n: Int) -> [String: ((Int) -> Int) & Send] { [\"a\": { x in x + n }] }",
        "func pair(_ n: Int) -> (((Int) -> Int) & Send, Int) { ({ x in x + n }, 1) }",
        "func maybe(_ n: Int) -> (((Int) -> Int) & Send)? { .some({ x in x + n }) }",
        "func made(_ n: Int) -> Result<((Int) -> Int) & Send, String> { .ok({ x in x + n }) }",
        "func main() { let n = 1
             var all: [((Int) -> Int) & Send] = []
             all = all.appending({ x in x + n })\n print(all[0](1)) }",
        // Nominal types, including shared classes and actors.
        "class Shared { let run: ((Int) -> Int) & Send }
         func call(shared: Shared) -> Int { let run = shared.run\n return run(1) }
         func main() { let shared = Shared(run: { x in x })
             par let a = call(shared: shared)\n par let b = call(shared: shared)\n print(a + b) }",
        "actor Owner { var run: ((Int) -> Int) & Send }
         impl Owner { func replace(_ run: ((Int) -> Int) & Send) { self.run = run } }
         func main() { let n = 1\n let owner = Owner(run: { x in x })\n owner.replace({ x in x + n }) }",
        "enum Step { case run(((Int) -> Int) & Send)\n case stop }
         func step(_ n: Int) -> Step { .run({ x in x + n }) }",
        // Generic arguments, bounds, associated types and aliases.
        "func keep<T: Send>(_ value: T) -> T { value }
         func main() { let hook = keep(Hook(run: { x in x }))\n print(twice(hook)) }",
        "typealias Handler = ((Int) -> Int) & Send
         func handler(_ n: Int) -> Handler { { x in x + n } }
         func main() { print(twice(Hook(run: handler(1)))) }",
        "trait Factory { associatedtype Made\n func make() -> Self.Made }
         struct Adding { let n: Int }
         impl Factory for Adding {
             func make() -> ((Int) -> Int) & Send { let n = self.n\n return { x in x + n } }
         }
         func main() { print(twice(Hook(run: Adding(n: 1).make()))) }",
        "func each<T>(_ body: ((Int) -> T) & Send) -> [T] { [body(1), body(2)] }
         func main() { let n = 1\n print(each({ x in x + n }).count) }",
        // Named functions, bound methods, atomics and nested closures.
        "func next(_ n: Int) -> Int { n + 1 }
         func main() { print(twice(Hook(run: next))) }",
        "struct Offset { let n: Int }
         impl Offset { func add(_ x: Int) -> Int { x + self.n } }
         func main() { let offset = Offset(n: 1)\n print(twice(Hook(run: offset.add))) }",
        "func wrap(_ inner: ((Int) -> Int) & Send) -> Hook { Hook(run: { x in inner(x) + 1 }) }",
        // The result is new for each call, so it need not be `Send`.
        "struct Factory { let make: (() -> Box) & Send }
         func use(_ factory: Factory) -> Int { let make = factory.make\n let box = make()
             box.n += 1\n return box.n }
         func main() { let factory = Factory(make: { Box(n: 0) })
             par let a = use(factory)\n par let b = use(factory)\n print(a + b) }",
    ] {
        accept(body);
    }
}

#[test]
fn a_sendable_closure_can_stand_for_a_plain_one() {
    accept(
        "struct Plain { let run: (Int) -> Int }
         func apply(_ body: (Int) -> Int) -> Int { body(1) }
         func main() {
             let n = 1
             let run: ((Int) -> Int) & Send = { x in x + n }
             let plain: (Int) -> Int = run
             let saved = Plain(run: run)
             let more = [plain].appending(run)
             let again = saved.run
             let read: ((Box) -> Int) & Send = { box in box.n }
             print(read(Box(n: 1)))
             print(apply(run) + plain(1) + again(1) + more[1](1) + [1].map(run)[0])
         }",
    );
}

#[test]
fn captures_are_checked_where_the_closure_is_written() {
    for (body, code, at) in [
        (
            "func main() { var hits = 0\n let hook = Hook(run: { x in hits += x\n return hits })\n print(call(hook)) }",
            "E0422",
            "hits += x",
        ),
        (
            "func main() { var hits = 0\n let hook = Hook(run: { x in x }).copy(run: { x in hits += x\n return hits })\n print(call(hook)) }",
            "E0422",
            "hits += x",
        ),
        (
            "func make() -> ((Int) -> Int) & Send { var hits = 0\n return { x in hits += x\n return hits } }",
            "E0422",
            "hits += x",
        ),
        (
            "func main() { var hits = 0\n var all: [((Int) -> Int) & Send] = []\n all = all.appending({ x in hits += x\n return hits })\n print(all.count) }",
            "E0422",
            "hits += x",
        ),
        (
            "func each<T>(_ body: ((Int) -> T) & Send) -> T { body(1) }
             func main() { var hits = 0\n print(each { x in hits += x\n return hits }) }",
            "E0422",
            "hits += x",
        ),
        (
            "func main() { let box = Box(n: 0)\n let hook = Hook(run: { x in box.n + x })\n print(call(hook)) }",
            "E0421",
            "box.n + x",
        ),
        (
            "func main() { withScope { scope in\n let hook = Hook(run: { x in scope.spawn { print(x) }\n return x })\n print(call(hook)) } }",
            "E0420",
            "scope.spawn",
        ),
        (
            "func take(_ box: Box) -> Int { box.n }
             func main() { let box = Box(n: 0)\n let hook = Hook(run: { x in take(move box) + x })\n print(call(hook)) }",
            "E0424",
            "{ x in take",
        ),
    ] {
        reject(body, code, at);
    }
}

#[test]
fn a_plain_function_value_does_not_become_sendable() {
    for (body, code, at) in [
        (
            "func hook(_ all: [(Int) -> Int]) -> Hook { Hook(run: all[0]) }",
            "E0421",
            "all[0]",
        ),
        (
            "func counter() -> (Int) -> Int { var hits = 0\n return { x in hits += x\n return hits } }
             func hook() -> Hook { Hook(run: counter()) }",
            "E0421",
            "counter())",
        ),
        (
            "func main() { var hits = 0\n let count = { (x: Int) -> Int in hits += x\n return hits }\n let hook = Hook(run: count)\n print(call(hook)) }",
            "E0421",
            "count)",
        ),
        (
            "func main() { var hits = 0\n let count = { (x: Int) -> Int in hits += x\n return hits }\n let hook = Hook(run: move count)\n print(call(hook)) }",
            "E0421",
            "count)\n print",
        ),
        (
            "class Slot { let run: (Int) -> Int }
             impl Slot { func hook() -> Hook { Hook(run: self.run) } }",
            "E0421",
            "self.run",
        ),
        (
            "func hook(_ all: [(Int) -> Int]) -> Hook { Hook(run: { x in all[0](x) }) }",
            "E0423",
            "all[0]",
        ),
        (
            "func keep<T: Send>(_ value: T) -> T { value }
             func main() { let run: (Int) -> Int = { x in x }\n _ = keep(run) }",
            "E0368",
            "keep(run)",
        ),
    ] {
        reject(body, code, at);
    }
}

/// An ordinary function needs no annotation. Its summary passes the
/// obligation on, also through another helper or a wrapping closure.
#[test]
fn a_parameter_stored_as_sendable_is_checked_at_the_call() {
    let helpers = "func store(_ run: (Int) -> Int) -> Hook { Hook(run: run) }
        func forward(_ run: (Int) -> Int) -> Hook { store(run) }
        func wrap(_ run: (Int) -> Int) -> Hook { forward { x in run(x) } }
        struct Plain { let run: (Int) -> Int }
        func open(_ plain: Plain) -> Hook { Hook(run: plain.run) }\n";
    for call in ["store", "forward", "wrap"] {
        accept(&format!(
            "{helpers}func main() {{ let n = 1\n print(twice({call} {{ x in x + n }})) }}"
        ));
        reject(
            &format!(
                "{helpers}func main() {{ var hits = 0\n print(twice({call} {{ x in hits += x\n return hits }})) }}"
            ),
            "E0422",
            "hits += x",
        );
    }
    accept(&format!(
        "{helpers}func main() {{ let n = 1\n print(twice(open(Plain(run: {{ x in x + n }})))) }}"
    ));
    reject(
        &format!(
            "{helpers}func main() {{ var hits = 0\n print(twice(open(Plain(run: {{ x in hits += x\n return hits }})))) }}"
        ),
        "E0422",
        "hits += x",
    );
}

#[test]
fn the_error_names_the_promise() {
    let output = check(
        "func main() { var hits = 0\n let hook = Hook(run: { x in hits += x\n return hits })\n print(call(hook)) }",
    );
    let error = &output.diagnostics.diagnostics()[0];
    assert!(
        error.labels.iter().any(|l| l
            .message
            .as_ref()
            .is_some_and(|m| m.contains("its type is `& Send`"))),
        "{error:#?}"
    );
}

#[test]
fn only_send_can_follow_a_function_type() {
    for (field, code, at) in [
        ("((Int) -> Int) & Printing", "E0368", "Printing }"),
        ("(Int) -> Int & Send", "E0101", "& Send"),
        ("(Plain) & Send", "E0101", "& Send"),
    ] {
        reject(
            &format!(
                "trait Printing {{ func show() }}\ntypealias Plain = (Int) -> Int\nstruct Bad {{ let run: {field} }}"
            ),
            code,
            at,
        );
    }
}
