//! `((A) -> B) & Send` keeps the capture check in the type, so the closure
//! can be stored, returned and called from any number of tasks.
#![allow(clippy::expect_used)]

use finch_diagnostics::Diagnostic;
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
            "E0423",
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

/// The error of `body` with this code: its message, the text at its
/// primary span, its notes and its help lines.
fn error_with(body: &str, code: &str) -> (String, String, Vec<String>, Vec<String>) {
    let output = check(body);
    let source = format!("{HOOK}{body}\n");
    let errors = output.diagnostics.diagnostics();
    let has_code = |d: &&Diagnostic| d.code.is_some_and(|c| c.as_str() == code);
    assert_eq!(
        errors.iter().filter(has_code).count(),
        1,
        "{body}\n{errors:#?}"
    );
    let error = errors.iter().find(has_code).expect("one error");
    let at = error.primary_span().and_then(|s| source.get(s.range()));
    (
        error.message.clone(),
        at.unwrap_or_default().to_owned(),
        error.notes.clone(),
        error
            .suggestions
            .iter()
            .map(|s| s.message.clone())
            .collect(),
    )
}

/// A class with a plain function field stays in one task. E0421 names the
/// field and says how to write its type, from the fields of the class and
/// not from the wording of the reason.
#[test]
fn sharing_a_class_with_a_plain_function_field_advises_send() {
    let (message, at, notes, help) = error_with(
        "class Job { let run: (Int) -> Int }
         func make() -> Job { Job(run: { x in x }) }
         func relay<T>(_ item: T) { withScope { scope in scope.spawn { let _ = item } } }
         func main() { let job = make()\n relay(job) }",
        "E0421",
    );
    assert_eq!(
        message,
        "cannot share `job` across tasks: field `Job.run`: unrestricted function type admits mutable captures"
    );
    assert_eq!(at, "job");
    assert_eq!(
        notes,
        ["field `Job.run`: `(Int) -> Int` can capture values that it changes"]
    );
    assert_eq!(help, ["write the type as `((Input) -> Output) & Send`"]);
    // With the type that the help names, the object goes to any task.
    accept(
        "class Job { let run: ((Int) -> Int) & Send }
         func make() -> Job { Job(run: { x in x }) }
         func relay<T: Send>(_ item: T) { withScope { scope in scope.spawn { let _ = item } } }
         func main() { let job = make()\n relay(job) }",
    );
}

/// The headline already says why a class with a `var` field or a library
/// handle stays in one task, so no note repeats it. The field of the class
/// has the secondary label, and the help says what to change.
#[test]
fn sharing_a_class_with_a_mutable_field_states_the_reason_once() {
    let body = "class Tally { var count: Int }
         func make() -> Tally { Tally(count: 0) }
         func relay<T>(_ item: T) { withScope { scope in scope.spawn { let _ = item } } }
         func main() { let t = make()\n relay(t) }";
    let (message, at, notes, help) = error_with(body, "E0421");
    assert_eq!(
        message,
        "cannot share `t` across tasks: class `Tally` has mutable field `count`"
    );
    assert_eq!(at, "t");
    assert_eq!(notes, [] as [&str; 0]);
    assert_eq!(
        help,
        [
            "declare the field with `let`, keep shared state in an `actor` or a `Mutex`, or do this work in one task"
        ]
    );
    let output = check(body);
    let source = format!("{HOOK}{body}\n");
    let labels: Vec<_> = (output.diagnostics.diagnostics().iter())
        .filter(|d| d.code.as_ref().is_some_and(|c| c.to_string() == "E0421"))
        .flat_map(|d| &d.labels)
        .filter(|label| label.message.as_deref() == Some("this field keeps it in one task"))
        .map(|label| source.get(label.span.range()))
        .collect();
    assert_eq!(labels, [Some("var count: Int")]);
}

/// E0423 has one headline wherever a closure of another task captures a
/// value that is not `Send`: a parameter, a `let`, or a `var` that is read.
#[test]
fn a_capture_that_is_not_send_has_one_headline() {
    accept(
        "func watch(_ count: Int) { withScope { scope in scope.spawn { print(count) } } }\nfunc main() { watch(3) }",
    );
    for body in [
        "func go(_ box: Box) { withScope { scope in scope.spawn { print(box.n) } } }\nfunc main() { }",
        "func main() { let box = Box(n: 0)\n withScope { scope in scope.spawn { print(box.n) } } }",
        "func make() -> Box { Box(n: 0) }\nfunc main() { let box = make()\n withScope { scope in scope.spawn { print(box.n) } } }",
        "func main() { var box = Box(n: 0)\n box = Box(n: 1)\n withScope { scope in scope.spawn { print(box.n) } } }",
    ] {
        let (message, at, _, _) = error_with(body, "E0423");
        assert_eq!(
            message, "cannot capture non-`Send` variable `box` (`Box`) across tasks",
            "{body}"
        );
        assert_eq!(at, "box", "{body}");
    }
}

/// A `let` with a value that is `Send` can be captured. The error for one that
/// is not points at the capture, and its note tells about the closures in it.
/// A value that is no captured variable keeps `E0421`.
#[test]
fn a_captured_let_is_refused_by_its_value() {
    let spawn = |setup: &str, use_: &str| {
        format!(
            "struct Work {{ let run: () -> Int }}
             struct Held {{ let box: Box }}
             func first(_ all: [() -> Int]) -> () -> Int {{ all[0] }}
             func main() {{ var hits = 0
                 let count = {{ () -> Int in hits += 1\n return hits }}
                 {setup}
                 withScope {{ scope in scope.spawn {{ {use_} }} }}
                 print(count()) }}"
        )
    };
    accept(&spawn("let n = [1, 2]", "print(n.count)"));
    accept(&spawn(
        "let step = 2\n let f = { () -> Int in step }",
        "print(f())",
    ));
    for (setup, use_, name, ty, note) in [
        (
            "let h = Held(box: Box(n: 0))",
            "print(h.box.n)",
            "h",
            "Held",
            None,
        ),
        (
            "let all = [Box(n: 0)]",
            "print(all.count)",
            "all",
            "[Box]",
            None,
        ),
        (
            "let w = Work(run: count)",
            "let r = w.run\n print(r())",
            "w",
            "Work",
            Some("captures mutable `var hits`"),
        ),
        (
            "let g = first([{ 1 }])",
            "print(g())",
            "g",
            "() -> Int",
            Some("`g` has an unproven closure environment"),
        ),
        (
            "var g = count\n g = count",
            "print(g())",
            "g",
            "() -> Int",
            Some("captures mutable `var hits`"),
        ),
    ] {
        let body = spawn(setup, use_);
        let (message, at, notes, _) = error_with(&body, "E0423");
        assert_eq!(
            message,
            format!("cannot capture non-`Send` variable `{name}` (`{ty}`) across tasks"),
            "{body}"
        );
        assert_eq!(at, name, "{body}");
        assert_eq!(notes, Vec::from_iter(note), "{body}");
        let errors = check(&body);
        let errors = errors.diagnostics.diagnostics();
        let site = body.find(use_).zip(use_.find(name)).map(|(a, b)| a + b);
        let start = errors[0].primary_span().map(|s| s.start.0 as usize);
        assert_eq!(start, site.map(|at| HOOK.len() + at), "{body}");
        assert_eq!(errors.len(), 1, "{body}");
    }
    reject(
        "func main() { let box = Box(n: 0)\n par let n = double(box)\n print(n) }
         func double(_ box: Box) -> Int { box.n * 2 }",
        "E0421",
        "box)\n print",
    );
}

/// Each name of an `if let` keeps what is known about the closures in the
/// optional, whether the condition takes a tuple apart or not.
#[test]
fn a_tuple_in_a_condition_keeps_the_proof_of_its_closures() {
    let run = |pattern: &str, value: &str, call: &str| {
        format!(
            "func main() {{ var hits = 0
                 let count = {{ (x: Int) -> Int in hits += x\n return hits }}
                 let step = 2
                 if {pattern} = Optional.some({value}) {{
                     withScope {{ scope in scope.spawn {{ print({call}) }} }}
                 }}
                 print(count(1) + step) }}"
        )
    };
    accept(&run("let f", "{ (x: Int) -> Int in x + step }", "f(1)"));
    accept(&run(
        "let (f, n)",
        "({ (x: Int) -> Int in x + step }, 3)",
        "f(n)",
    ));
    // A number is sendable, whatever is next to it.
    accept(&run("let (_, n)", "(count, 3)", "n"));
    for (pattern, value) in [("let f", "count"), ("let (f, _)", "(count, 3)")] {
        let body = run(pattern, value, "f(1)");
        let (message, at, notes, _) = error_with(&body, "E0423");
        assert_eq!(
            message, "cannot capture non-`Send` variable `f` (`(Int) -> Int`) across tasks",
            "{body}"
        );
        assert_eq!(notes, ["captures mutable `var hits`"], "{body}");
        assert_eq!(at, "f", "{body}");
    }
}

/// Every way to look into an optional function has the same rule: call it on
/// this task, and do not take it to another one.
#[test]
fn every_condition_follows_a_function_out_of_an_optional() {
    for (ty, pattern, value) in [
        ("((Int) -> Int)?", "let f", "count"),
        ("((Int) -> Int)?", "case .some(let f)", "count"),
        ("((Int) -> Int, Int)?", "let (f, _)", "(count, 1)"),
    ] {
        let body = |work: &str| {
            format!(
                "func use(_ work: {ty}) {{ if {pattern} = work {{ {work} }} }}
                 func main() {{ var hits = 0
                     let count = {{ (x: Int) -> Int in hits += x\n return hits }}
                     use(.some({value}))
                     print(count(1)) }}"
            )
        };
        accept(&body("print(f(1))"));
        reject(
            &body("withScope { scope in scope.spawn { print(f(1)) } }"),
            "E0423",
            "f(1)",
        );
    }
}

/// A pattern takes a value without any function out of a call or a parameter.
/// The capture is reported by its type, with the text of a `match` arm.
#[test]
fn a_plain_part_of_a_pattern_is_refused_by_its_type() {
    let decls = "struct Job { let box: Box }
         enum Message { case box(Box)\n case job(Job) }
         func load() -> Result<Box, String> { .ok(Box(n: 0)) }
         func loadJob() -> Result<Job, String> { .ok(Job(box: Box(n: 0))) }
         func find() -> Box? { .some(Box(n: 0)) }
         func pair() -> (Int, Box)? { .some((1, Box(n: 0))) }";
    let child = "withScope { scope in scope.spawn { print(FIELD) } }";
    for (condition, field, ty) in [
        ("case .ok(let item) = load()", "item.n", "Box"),
        ("case .ok(let item) = loadJob()", "item.box.n", "Job"),
        ("case .box(let item) = message", "item.n", "Box"),
        ("case .job(let item) = message", "item.box.n", "Job"),
        ("let item = find()", "item.n", "Box"),
        ("let (_, item) = pair()", "item.n", "Box"),
        (
            "let (_, item) = Optional.some((count, Box(n: 0)))",
            "item.n",
            "Box",
        ),
    ] {
        let child = child.replace("FIELD", field);
        let body = format!(
            "{decls}
             func use(_ message: Message) {{ var hits = 0
                 let count = {{ (x: Int) -> Int in hits += x\n return hits }}
                 if {condition} {{ {child} }}
                 print(count(1)) }}"
        );
        let output = check(&body);
        let errors: Vec<_> = output.diagnostics.diagnostics().iter().collect();
        assert_eq!(errors.len(), 1, "{body}\n{errors:#?}");
        let (message, at, _, _) = error_with(&body, "E0423");
        assert_eq!(
            message,
            format!("cannot capture non-`Send` variable `item` (`{ty}`) across tasks"),
            "{body}"
        );
        assert_eq!(at, "item", "{body}");
        accept(&body.replace(&child, &format!("print({field})")));
    }
    // The same rule in a `match` arm.
    let (message, at, _, _) = error_with(
        &format!(
            "{decls}
             func use() {{ match load() {{
                 case .ok(let item) => withScope {{ scope in scope.spawn {{ print(item.n) }} }}
                 case .err(_) => print(0)
             }} }}"
        ),
        "E0423",
    );
    assert_eq!(
        message,
        "cannot capture non-`Send` variable `item` (`Box`) across tasks"
    );
    assert_eq!(at, "item");
}

/// `par let` reads a name that a pattern or a parameter gave. E0421 says why
/// its type stays in one task, whether the class or a struct around it is read.
#[test]
fn a_shared_name_of_a_pattern_says_what_keeps_it_in_one_task() {
    let decls = "struct Job { let box: Box }
         func show(_ box: Box) -> Int { box.n }
         func show(job: Job) -> Int { job.box.n }
         func load() -> Result<Box, String> { .ok(Box(n: 0)) }
         func find() -> Box? { .some(Box(n: 0)) }
         func findJob() -> Job? { .some(Job(box: Box(n: 0))) }";
    let read = "{ par let r = show(item)\n print(r) }";
    let field = "class `Box` has mutable field `n`";
    for (function, ty, note) in [
        (
            format!("func use() {{ if let item = find() {read} }}"),
            "Box",
            field.to_owned(),
        ),
        (
            format!("func use() {{ if case .ok(let item) = load() {read} }}"),
            "Box",
            field.to_owned(),
        ),
        (
            format!(
                "func use() {{ match load() {{ case .ok(let item) => {read}\n case .err(_) => print(0) }} }}"
            ),
            "Box",
            field.to_owned(),
        ),
        (
            format!("func use(_ item: Box) {read}"),
            "Box",
            field.to_owned(),
        ),
        (
            format!("func use() {{ if let item = findJob() {read} }}")
                .replace("show(item)", "show(job: item)"),
            "Job",
            format!("field `Job.box`: {field}"),
        ),
    ] {
        let body = format!("{decls}\n{function}");
        let (message, at, notes, helps) = error_with(&body, "E0421");
        assert_eq!(
            message,
            format!("cannot share task-local `item` (`{ty}`) across tasks"),
            "{body}"
        );
        assert_eq!(at, "item", "{body}");
        assert_eq!(notes, [note], "{body}");
        assert_eq!(helps.len(), 2, "{body}\n{helps:#?}");
        assert!(helps[0].starts_with("use `move`"), "{body}\n{helps:#?}");
        assert!(
            helps[1].starts_with("declare the field with `let`"),
            "{body}\n{helps:#?}"
        );

        let output = check(&body);
        let source = format!("{HOOK}{body}\n");
        let error = output
            .diagnostics
            .diagnostics()
            .iter()
            .find(|d| d.code.is_some_and(|c| c.as_str() == "E0421"))
            .expect("the error");
        assert_eq!(
            error.primary_span().map(|s| s.start.0 as usize),
            source.rfind("item)"),
            "{body}"
        );
        let label = error
            .labels
            .iter()
            .find(|l| l.message.as_deref() == Some("this field keeps it in one task"))
            .expect("a label on the field");
        assert_eq!(
            label.span.start.0 as usize,
            source.find("var n: Int }").expect("the field"),
            "{body}"
        );
    }
}
