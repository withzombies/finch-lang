//! A caller through a trait sees only the requirement. A closure, or a
//! struct that holds one, therefore stays on the calling task unless its
//! type says `& Send`. The error is at the use that crosses.
#![allow(clippy::expect_used, clippy::panic)]

use finch_sema::{SemaOutput, check_source};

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
    let output = check(body);
    let start = (COMMON.len() + body.find(at).expect("site")) as u32;
    let found = output.diagnostics.diagnostics().iter().find(|d| {
        d.code.as_ref().is_some_and(|c| c.to_string() == "E0421")
            && d.message.contains("trait method `Runner.run` cannot share")
            && d.primary_span().is_some_and(|s| s.start.0 == start)
    });
    let Some(error) = found else {
        panic!(
            "{body}\nexpected E0421 at `{at}`\n{:#?}",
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
    for (body, at) in [
        (PAIR, "job()\n par"),
        ("both(job)", "job) } }"),
        ("let alias = job\n return both(alias)", "alias) } }"),
        ("both { job() }", "job() } } }"),
        (
            "withScope { scope in scope.spawn { print(job()) } }\n return 1",
            "job()) }",
        ),
    ] {
        let error = reject(&implement("() -> Int", body), at);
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
