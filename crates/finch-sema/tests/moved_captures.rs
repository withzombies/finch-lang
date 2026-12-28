//! A value built with `move` crosses a task boundary under the same rule as
//! one built without it. A `Send` type is enough. For a function the closure
//! that was moved decides.
#![allow(clippy::expect_used)]

use finch_diagnostics::Diagnostic;
use finch_sema::check_source;

const TYPES: &str = r#"
class Fixed { let n: Int }
class Counter { var n: Int }
struct Holder<T> { let value: T }
struct Plain { let value: Fixed }
struct Job { let run: () -> Int }
struct Hook { let run: (() -> Int) & Send }
class Slot<T> { let value: T }
class Work { let run: () -> Int }
enum Parcel<T> {
    case empty
    case full(T)
}
func same<T>(_ value: T) -> T { value }
func hold<T>(_ value: T) -> Holder<T> { Holder(value: move value) }
func share(_ run: () -> Int) { withScope { scope in scope.spawn { print(run()) } } }
"#;

/// The first error, as its code and the source from its location on.
fn first_error(body: &str) -> Option<(String, String)> {
    let source = format!("{TYPES}{body}\n");
    let output = check_source("moved.finch", source.clone());
    let errors: Vec<&Diagnostic> = output
        .diagnostics
        .diagnostics()
        .iter()
        .filter(|d| d.is_error())
        .collect();
    errors.first().map(|d| {
        let code = d.code.map_or("none", |c| c.as_str()).to_string();
        let start = d.primary_span().expect("a location").start.0 as usize;
        (code, source[start..].to_string())
    })
}

fn accept(body: &str) {
    assert_eq!(first_error(body), None, "{body}");
}

/// The error has this code and points at the text after `^`.
fn reject(marked: &str, code: &str) {
    let (before, at) = marked.split_once('^').expect("a marked location");
    let found = first_error(&format!("{before}{at}"));
    let expected = Some((code.to_string(), format!("{at}\n")));
    assert_eq!(found, expected, "{marked}");
}

/// Ways to build a value from `x`, and to use it in the child.
const SHAPES: [(&str, &str); 14] = [
    ("let h = Holder(value: move x)", "h.value"),
    ("let h = hold(move x)", "h.value"),
    ("let h = Optional.some(move x)", "h"),
    ("let h = Parcel.full(move x)", "h"),
    ("let h = (Holder(value: move x), 1)", "h.0"),
    ("let h = [Holder(value: move x)]", "h[0]"),
    ("let h = [1: Holder(value: move x)]", "h[1]"),
    ("let h = Slot(value: move x)", "h.value"),
    ("let h = same(move x)", "h"),
    ("let g = Holder(value: move x)\n let h = g", "h.value"),
    ("let g = Holder(value: move x)\n let h = g.value", "h"),
    ("let h = Holder(value: Optional.some(move x))", "h.value"),
    (
        "let h = if flag { Optional.some(move x) } else { nil }",
        "h",
    ),
    (
        "let h = match flag { case true => Parcel.full(move x)\n case false => Parcel.empty }",
        "h",
    ),
];

fn in_child(value: &str, build: &str, mark: &str, read: &str) -> String {
    format!(
        "func eat<T>(_ value: T) {{}}
func run(_ flag: Bool) {{
 {value}
 {build}
 withScope {{ scope in
 for _ in 0..<2 {{ scope.spawn {{ eat({mark}{read}) }} }} }} }}"
    )
}

const COUNTER: &str = "let x = Counter(n: 1)";
const COUNTING: &str = "var hits = 0\n let x = { () -> Int in hits += 1\n return hits }";
const HOLDS_COUNTER: &str = "let c = Counter(n: 1)\n let x = { () -> Int in c.n }";

#[test]
fn a_moved_value_that_one_task_owns_stays_refused() {
    for value in [COUNTER, COUNTING, HOLDS_COUNTER] {
        for (build, read) in SHAPES {
            reject(&in_child(value, build, "^", read), "E0423");
        }
    }
}

#[test]
fn a_moved_value_of_a_send_type_goes_to_other_tasks() {
    for value in [
        "let x = Fixed(n: 1)",
        "let x = Plain(value: Fixed(n: 1))",
        "let x = Hook(run: { 1 })",
        "let x: (() -> Int) & Send = { 1 }",
        "let x = \"text\"",
    ] {
        for (build, read) in SHAPES {
            accept(&in_child(value, build, "", read));
        }
    }
}

/// Ways to take the function `r` out of a value built from the function `x`.
/// The last part says whether the value keeps the proof of its closure.
const FUNCTIONS: [(&str, bool); 12] = [
    ("let h = Job(run: move x)\n let r = h.run", true),
    ("let g = Job(run: move x)\n let h = g\n let r = h.run", true),
    ("let h = Holder(value: move x)\n let r = h.value", true),
    ("let h = (Job(run: move x), 1)\n let r = h.0.run", true),
    ("let h = [Job(run: move x)]\n let r = h[0].run", true),
    (
        "let h = Optional.some(move x)\n guard let r = h else { return }",
        true,
    ),
    (
        "let h = Parcel.full(move x)\n guard case .full(r) = h else { return }",
        true,
    ),
    ("let h = Work(run: move x)\n let r = h.run", false),
    ("let r = same(move x)", false),
    ("let h = hold(move x)\n let r = h.value", false),
    (
        "let h = if flag { Job(run: move x) } else { Job(run: { 2 }) }\n let r = h.run",
        true,
    ),
    (
        "let h = match flag { case true => Job(run: move x)\n case false => Job(run: { 2 }) }\n let r = h.run",
        false,
    ),
];

fn taken_out(value: &str, take: &str, call: &str) -> String {
    format!("func run(_ flag: Bool) {{\n {value}\n {take}\n {call} }}")
}

#[test]
fn a_moved_closure_keeps_what_is_known_about_it() {
    for (take, _) in FUNCTIONS {
        for value in [COUNTING, HOLDS_COUNTER] {
            reject(&taken_out(value, take, "share(^r)"), "E0421");
            let child = "withScope { scope in scope.spawn { print(^r()) } }";
            reject(&taken_out(value, take, child), "E0423");
            reject(&taken_out(value, take, "let k = Hook(run: ^r)"), "E0421");
        }
    }
    for (take, _) in FUNCTIONS.into_iter().filter(|(_, keeps)| *keeps) {
        let value = "let n = 1\n let x = { () -> Int in n }";
        for call in [
            "share(r)",
            "withScope { scope in scope.spawn { print(r()) } }",
            "let k = Hook(run: r)",
        ] {
            accept(&taken_out(value, take, call));
        }
    }
}

/// `let x = { ... }` in `run` is known there. A parameter is known to its
/// callers only, and a `move` asks nothing of them.
#[test]
fn a_moved_parameter_has_no_proof() {
    for (take, _) in FUNCTIONS {
        for alias in ["", "let x = f\n ", "let x = { () -> Int in f() }\n "] {
            let take = format!("{alias}{take}");
            let take = if alias.is_empty() {
                take.replace("move x", "move f")
            } else {
                take
            };
            reject(
                &format!("func run(_ f: () -> Int, _ flag: Bool) {{\n {take}\n share(^r) }}"),
                "E0421",
            );
        }
    }
}

#[test]
fn a_struct_parameter_moved_into_another_value_has_no_proof() {
    for source in [
        "func run(_ job: Job) {\n let h = Holder(value: move job)\n let r = h.value.run\n share(^r) }",
        "func run(_ job: Job) {\n let other = job\n let h = [Holder(value: move other)]\n let r = h[0].value.run\n share(^r) }",
        "func run(_ job: Job, _ flag: Bool) {\n let other = if flag { job } else { Job(run: { 1 }) }\n let h = Holder(value: move other)\n let r = h.value.run\n share(^r) }",
        "func run(_ job: Job?) {\n guard let other = job else { return }\n let h = Holder(value: move other)\n let r = h.value.run\n share(^r) }",
    ] {
        reject(source, "E0421");
    }
    // A caller of these cannot see the transfer, so there is none.
    reject(
        "func main() { let run = { (f: () -> Int) -> Void in\n let h = Job(run: ^move f)\n share(h.run) }\n run({ 1 }) }",
        "E0412",
    );
    reject(
        "trait Runs { func start(_ job: () -> Int) }
         struct Now {}
         impl Runs for Now { func start(_ job: () -> Int) {\n let h = Job(run: ^move job)\n share(h.run) } }",
        "E0417",
    );
}

/// The type of a parameter can prove what its callers did not.
#[test]
fn a_moved_parameter_of_a_send_type_needs_no_callers() {
    let end = "let h = Job(run: move x)\n let r = h.run\n share(r)";
    for body in [
        format!("func run(_ f: (() -> Int) & Send) {{ let x = {{ () -> Int in f() }}\n {end} }}"),
        format!(
            "func run(_ hook: Hook) {{ let f = hook.run\n let x = {{ () -> Int in f() }}\n {end} }}"
        ),
        format!(
            "func run<T: Send>(_ f: (T) -> Int, _ value: T) {{ let x = {{ () -> Int in eat(value) }}\n {end} }}\nfunc eat<T>(_ value: T) -> Int {{ 1 }}"
        ),
    ] {
        accept(&body);
    }
    for source in [
        "func run<T>(_ x: T) {\n let h = Holder(value: move x)\n withScope { scope in scope.spawn { eat(^h.value) } } }\nfunc eat<T>(_ value: T) {}",
        "func run<T>(_ value: T) {\n let x = { () -> Int in eat(value) }\n let h = Job(run: move x)\n let r = h.run\n withScope { scope in scope.spawn { print(^r()) } } }\nfunc eat<T>(_ value: T) -> Int { 1 }",
        "func run(_ jobs: [() -> Int]) {\n let h = Holder(value: move jobs)\n let r = h.value[0]\n withScope { scope in scope.spawn { print(^r()) } } }",
    ] {
        reject(source, "E0423");
    }
}

/// The callers of a function that shares its parameter without `move` still
/// give the proof, in the same way as before.
#[test]
fn a_parameter_that_is_not_moved_is_proven_by_the_callers() {
    let helpers =
        "func a(_ f: () -> Int, _ flag: Bool) { let g = if flag { f } else { { 2 } }\n share(g) }
func b(_ f: () -> Int) { let g = { () -> Int in f() }\n share(g) }
func c(_ job: Job) { let g = job.run\n share(g) }";
    for call in [
        "a(x, true)",
        "b(x)",
        "c(Job(run: x))",
        "c(Job(run: move x))",
    ] {
        accept(&format!(
            "{helpers}\nfunc main() {{ let n = 1\n let x = {{ () -> Int in n }}\n {call} }}"
        ));
        let bad = format!("{helpers}\nfunc main() {{ {COUNTING}\n {call} }}");
        assert!(
            first_error(&bad).is_some_and(|(code, _)| code == "E0421"),
            "{bad}"
        );
    }
}

#[test]
fn a_moved_variable_counts_every_write() {
    reject(
        "func main() { var hits = 0\n var x = { () -> Int in 1 }\n x = { () -> Int in hits += 1\n return hits }
         let h = Job(run: move x)\n let r = h.run\n share(^r) }",
        "E0421",
    );
}

#[test]
fn a_moved_value_cannot_be_used_again() {
    for (build, _) in SHAPES {
        reject(
            &format!("func run(_ flag: Bool) {{\n {COUNTER}\n {build}\n print(^x.n) }}"),
            "E0410",
        );
    }
    reject(
        "func main() { let n = 1\n let x = { () -> Int in n }\n let h = Job(run: move x)\n share(h.run)\n print(^x()) }",
        "E0410",
    );
}
