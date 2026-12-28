//! A caller through a trait sees only the requirement. A closure, or a
//! struct that holds one, therefore stays on the calling task unless its
//! type says `& Send`. The error is at the use that crosses.
#![allow(clippy::expect_used, clippy::panic)]

use finch_sema::{
    PackageInput, SemaConfig, SemaOutput, SupportedTarget, check_package, check_source,
};

const COMMON: &str = r#"
import tasks
import time
class Box { var n: Int }
func spin(_ box: Box) -> Int { box.n += 1
    return box.n }
struct Job { let run: () -> Int }
struct Outer { let job: Job }
struct Held { let box: Box }
struct Hold<T> { let value: T }
func both(_ job: () -> Int) -> Int { par let a = job()
    par let b = job()
    return a + b }
func start(_ job: Job) -> Int { let run = job.run
    return run() }
"#;

fn check(body: &str) -> SemaOutput {
    check_source("traits.finch", format!("{COMMON}{body}\n"))
}

fn accept(body: &str) {
    let output = check(body);
    assert!(
        output.is_ok(),
        "{body}\n{:#?}",
        output.diagnostics.diagnostics()
    );
}

fn reject(body: &str, at: &str) -> String {
    reject_as("E0421", body, at)
}

/// A captured variable has the headline of `E0423`, and a note has the reason.
fn reject_as(code: &str, body: &str, at: &str) -> String {
    let output = check(body);
    let start = (COMMON.len() + body.find(at).expect("site")) as u32;
    let found = output.diagnostics.diagnostics().iter().find(|d| {
        d.code.as_ref().is_some_and(|c| c.to_string() == code)
            && std::iter::once(&d.message)
                .chain(&d.notes)
                .any(|text| text.contains("trait method `Runner.run` cannot share"))
            && d.primary_span().is_some_and(|s| s.start.0 == start)
    });
    let Some(error) = found else {
        panic!(
            "{body}\nexpected {code} at `{at}`\n{:#?}",
            output.diagnostics.diagnostics()
        );
    };
    format!("{error:?}")
}

fn implement(ty: &str, body: &str) -> String {
    format!(
        "trait Runner {{ func run(_ job: {ty}) -> Int }}
struct Parallel {{ let n: Int }}
impl Runner for Parallel {{ func run(_ job: {ty}) -> Int {{ {body} }} }}"
    )
}

const PAIR: &str = "par let a = job()\n par let b = job()\n return a + b";

#[test]
fn a_closure_cannot_leave_the_task_that_called_the_trait_method() {
    for (code, body, at) in [
        ("E0421", PAIR, "job()\n par"),
        ("E0421", "both(job)", "job) } }"),
        (
            "E0421",
            "let alias = job\n return both(alias)",
            "alias) } }",
        ),
        ("E0423", "both { job() }", "job() } } }"),
        (
            "E0423",
            "withScope { scope in scope.spawn { print(job()) } }\n return 1",
            "job()) }",
        ),
    ] {
        let error = reject_as(code, &implement("() -> Int", body), at);
        assert!(error.contains("(() -> Int) & Send"), "{error}");
    }
}

#[test]
fn a_struct_cannot_carry_the_closure_across() {
    for (ty, body, at, advice) in [
        (
            "Job",
            "par let a = start(job)\n par let b = start(job)\n return a + b",
            "job)\n par",
            "declare the field `Job.run` as `(() -> Int) & Send`",
        ),
        (
            "Outer",
            "par let a = start(job.job)\n par let b = start(job.job)\n return a + b",
            "job.job)\n par",
            "every field",
        ),
        (
            "Held",
            "par let a = spin(job.box)\n par let b = spin(job.box)\n return a + b",
            "job.box)\n par",
            "every field",
        ),
        (
            "Hold<() -> Int>",
            "par let a = job.value()\n par let b = job.value()\n return a + b",
            "job.value()\n par",
            "every field",
        ),
    ] {
        let error = reject(&implement(ty, body), at);
        assert!(error.contains(advice), "{error}");
    }
}

#[test]
fn every_kind_of_method_answers_for_its_own_tasks() {
    for source in [
        // Static requirement.
        format!(
            "trait Runner {{ static func run(_ job: () -> Int) -> Int }}
            struct P {{ let n: Int }}
            impl Runner for P {{ static func run(_ job: () -> Int) -> Int {{ {PAIR} }} }}"
        ),
        // Default body, and an override of a harmless one.
        format!("trait Runner {{ func run(_ job: () -> Int) -> Int {{ {PAIR} }} }}"),
        format!(
            "trait Runner {{ func run(_ job: () -> Int) -> Int {{ job() }} }}
            struct P {{ let n: Int }}
            impl Runner for P {{ func run(_ job: () -> Int) -> Int {{ {PAIR} }} }}"
        ),
        // Generic implementation.
        format!(
            "trait Runner {{ func run(_ job: () -> Int) -> Int }}
            struct P<T> {{ let n: T }}
            impl<T> Runner for P<T> {{ func run(_ job: () -> Int) -> Int {{ {PAIR} }} }}"
        ),
    ] {
        reject(&source, "job()\n par");
    }
    let generic = "trait Runner { func run<J>(_ job: J, _ start: (J) -> Int) -> Int }
        struct P { let n: Int }
        impl Runner for P { func run<J>(_ job: J, _ start: (J) -> Int) -> Int { par let a = start(job)\n return a } }";
    assert!(!check(generic).is_ok());
}

/// The caller owes a proof when the signature itself pairs a value with a
/// function that could send it to a task, as for an ordinary function.
#[test]
fn a_caller_checks_only_what_the_signature_shows() {
    let relay = |job: &str, start: &str| {
        format!(
            "trait Runner {{ func run<J>(_ job: J, _ start: (J) -> Int) -> Int }}
            struct P {{ let n: Int }}
            impl Runner for P {{ func run<J>(_ job: J, _ start: (J) -> Int) -> Int {{ start(job) }} }}
            func use<R: Runner>(_ r: R, _ box: Box) -> Int {{ r.run({{ () -> Int in {job} }}) {start} }}"
        )
    };
    accept(&relay("1", "{ job in job() }"));
    accept(&relay("spin(box)", "{ job in job() }"));
    // An implementation could give `start` a closure of its own.
    let output = check(&relay("1", "{ job in both(job) }"));
    assert!(
        output
            .diagnostics
            .diagnostics()
            .iter()
            .any(|d| d.message
                == "cannot hide that a function shares its argument with another task")
    );
    for receiver in ["func use<R: Runner>(_ r: R", "func use(_ r: any Runner"] {
        accept(&format!(
            "{}\n{receiver}, _ box: Box) -> Int {{ r.run {{ spin(box) }} }}",
            implement("() -> Int", "job() + job()")
        ));
    }
}

#[test]
fn a_marked_requirement_checks_the_caller_instead() {
    let marked = implement("(() -> Int) & Send", PAIR);
    for receiver in ["func use<R: Runner>(_ r: R", "func use(_ r: any Runner"] {
        accept(&format!(
            "{marked}\n{receiver}, _ n: Int) -> Int {{ r.run {{ n * 2 }} }}"
        ));
        let output = check(&format!(
            "{marked}\n{receiver}, _ box: Box) -> Int {{ r.run {{ spin(box) }} }}"
        ));
        assert!(
            output
                .diagnostics
                .diagnostics()
                .iter()
                .any(|d| d.code.as_ref().is_some_and(|c| c.to_string() == "E0423")),
            "{:#?}",
            output.diagnostics.diagnostics()
        );
    }
    accept(
        "struct Shared { let run: (() -> Int) & Send }
        func go(_ job: Shared) -> Int { let run = job.run\n return run() }
        trait Runner { func run(_ job: Shared) -> Int }
        struct P { let n: Int }
        impl Runner for P { func run(_ job: Shared) -> Int { par let a = go(job)\n par let b = go(job)\n return a + b } }",
    );
    accept(
        "trait Work { func work() -> Int }
        trait Runner { func run<J: Work & Send>(_ job: J) -> Int }
        struct P { let n: Int }
        impl Runner for P { func run<J: Work & Send>(_ job: J) -> Int { par let a = job.work()\n par let b = job.work()\n return a + b } }",
    );
}

/// `tasks.withTimeout` runs its body on the calling task. Only the timer
/// that cancels it runs elsewhere.
#[test]
fn a_timeout_around_the_next_handler_stays_on_the_task() {
    accept(
        "struct Next { let call: (Int) -> Int }
        trait Layer { func handle(_ n: Int, next: Next) -> Int }
        struct Limit { let ms: Int }
        impl Layer for Limit {
            func handle(_ n: Int, next: Next) -> Int {
                let done = tasks.withTimeout(time.Duration.milliseconds(self.ms)) { () -> Result<Int, String> in .ok(next.call(n)) }
                return match done { case let .ok(n) => n\n case .err(_) => -1 }
            }
        }",
    );
}

/// The shape that first corrupted memory. Many tasks replaced one array
/// through a closure that a trait method had started twice.
#[test]
fn the_racing_append_no_longer_compiles() {
    reject(
        "class Log { var items: [Int] }
        trait Runner { func run(_ job: () -> Int) -> Int }
        struct Parallel { let n: Int }
        impl Runner for Parallel { func run(_ job: () -> Int) -> Int { par let a = job()\n par let b = job()\n return a + b } }
        func use<R: Runner>(_ runner: R, _ log: Log) -> Int {
            runner.run { for n in 0..<100000 { log.items = log.items.appending(n) }\n return 0 }
        }
        func main() { let log = Log(items: [])\n _ = use(Parallel(n: 1), log)\n print(log.items.count) }",
        "job()\n par",
    );
}

/// A function kept in a field cannot share its argument without saying so.
/// A middleware written as a closure may therefore receive the next handler.
#[test]
fn a_stored_function_can_receive_a_plain_closure() {
    accept(
        "struct Next { let call: (Int) -> Int }
        trait Layer { func handle(_ n: Int, next: Next) -> Int }
        struct Custom { let run: ((Int, Next) -> Int) & Send }
        impl Layer for Custom { func handle(_ n: Int, next: Next) -> Int { let run = self.run\n return run(n, next) } }
        func plain(_ box: Box) -> Int { Custom(run: { n, next in let call = next.call\n return call(n) })
            .handle(1, next: Next(call: { n in spin(box) + n })) }",
    );
}

const TAGS: &str = "pub struct Tag<T> { pub let number: Int }
pub class Chain<T> { pub let number: Int
    pub let next: Chain<T>? }
pub struct Full<T> { pub let value: T }
pub enum Either<T> { case number(Int)
    case value(T) }
";

const TWICE: &str = "par let a = read(owner)
    par let b = read(owner)
    return a + b";

/// Checks an owner of a `stored` value against generic types that stand before
/// it, after it and in another module, and returns each output with its source.
fn with_owner(owner: &str, stored: &str, body: &str) -> Vec<(SemaOutput, String)> {
    let source = |prefix: &str| {
        format!(
            "class Counter {{ var n: Int }}
{owner} let stored: {prefix}{stored} }}
func read(_ owner: Owner) -> Int {{ 1 }}
func use(_ owner: Owner) -> Int {{ {body} }}
"
        )
    };
    let library = check_source("tags.finch", TAGS);
    let target = SupportedTarget::MacOsArm64;
    let summary = library
        .emit_module_summary(library.package.root_module, target)
        .expect("a summary");
    let mut external = summary.to_external_module_summary();
    external.module_name = "tags".into();
    let imported = format!("import tags\n{}", source("tags."));
    let mut app = PackageInput::single_file("app.finch", imported.clone());
    app.external_modules.push(external);

    let mut outputs = vec![(check_package(&app, SemaConfig::default()), imported)];
    for local in [
        format!("{TAGS}{}", source("")),
        format!("{}{TAGS}", source("")),
    ] {
        outputs.push((check_source("app.finch", local.clone()), local));
    }
    outputs
}

/// The order of the declarations and the module they come from do not matter.
#[test]
fn an_argument_that_is_not_stored_does_not_keep_the_owner_on_its_task() {
    let sent = "par let n = read(move owner)\n return n";
    for (owner, stored, body) in [
        ("class Owner {", "Tag<Counter>", TWICE),
        ("class Owner {", "Chain<Counter>", TWICE),
        ("class Owner {", "Tag<() -> Int>", TWICE),
        // This one only changes owners.
        ("class Owner { var n: Int\n", "Tag<() -> Int>", sent),
    ] {
        for (output, source) in with_owner(owner, stored, body) {
            let errors = output.diagnostics.diagnostics();
            assert!(output.is_ok(), "{source}\n{errors:#?}");
        }
    }
}

/// `Bin` is not `Send`, so the owner can only be handed over. It used to be
/// refused if its declaration came first.
#[test]
fn a_private_owner_can_be_handed_over_wherever_its_parts_are_declared() {
    let owner = "class Owner { let bin: Bin<() -> Int> }\n";
    let bin = "class Bin<T> { var number: Int }\n";
    let run = "func read(_ owner: Owner) -> Int { owner.bin.number }
func use(_ owner: Owner) -> Int { par let n = read(move owner)\n return n }";
    accept(&format!("{owner}{bin}{run}"));
    accept(&format!("{bin}{owner}{run}"));
    let full = bin.replace("number: Int", "number: Int\n let run: T");
    let output = check(&format!("{owner}{full}{run}"));
    let errors = output.diagnostics.diagnostics();
    let codes: Vec<_> = errors.iter().filter_map(|e| e.code).collect();
    assert_eq!(codes.len(), 1, "{errors:#?}");
    assert_eq!(codes[0].as_str(), "E0418");
}

#[test]
fn an_argument_that_is_stored_keeps_the_owner_on_its_task() {
    for stored in ["Full<Counter>", "Either<Counter>"] {
        for (output, source) in with_owner("class Owner {", stored, TWICE) {
            let errors = output.diagnostics.diagnostics();
            let found: Vec<_> = errors
                .iter()
                .map(|e| {
                    (
                        e.code.map(|c| c.to_string()),
                        e.primary_span().map(|s| s.start.0),
                    )
                })
                .collect();
            let wanted: Vec<_> = source
                .match_indices("owner)\n")
                .map(|(at, _)| (Some("E0421".to_string()), Some(at as u32)))
                .collect();
            assert_eq!(wanted.len(), 2, "{source}");
            assert_eq!(found, wanted, "{source}\n{errors:#?}");
            let mut facts = output.package.type_facts.values();
            let reason = "field `Owner.stored`: `Counter` is not `Send`";
            assert!(facts.any(|f| f.non_send_reason.as_deref() == Some(reason)));
        }
    }
}
