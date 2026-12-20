//! A task can capture a value the parent extracted from its private state.
//! Reading the same field inside the child still captures the receiver.

use finch_sema::check_source;

fn rejects(source: &str, code: &str) {
    let output = check_source("projection.finch", source);
    let diagnostics = output.diagnostics.diagnostics();
    assert!(
        diagnostics
            .iter()
            .any(|d| d.code.is_some_and(|c| c.as_str() == code) && d.primary_span().is_some()),
        "expected {code}\n{source}\n{diagnostics:#?}"
    );
}

#[test]
fn extracting_a_send_field_does_not_require_callers_to_share_the_container() {
    let source = r#"
actor Inbox { var latest: Int }
impl Inbox {
    func record(_ n: Int) { self.latest = n }
    func read() -> Int { self.latest }
}
struct Ticket { let id: Int }
class Job<T> {
    var count: Int
    let inbox: Inbox
    let ticket: Ticket
    var pending: [T]
}
func schedule<T: Send>(_ job: Job<T>) {
    let alias = job
    let count = alias.count
    let ticket = job.ticket
    let inbox = job.inbox
    let batch = job.pending
    job.pending = []
    withScope { scope in
        scope.spawn { inbox.record(ticket.id + count + batch.count) }
    }
}
func forward(_ job: Job<String>) { schedule(job) }
func main() {
    let job = Job(count: 1, inbox: Inbox(latest: 0), ticket: Ticket(id: 5), pending: ["a"])
    forward(job)
    job.count += 1
    precondition(job.pending.isEmpty)
    precondition(job.inbox.read() == 7)
}
"#;
    let output = check_source("schedule.finch", source);
    assert!(output.is_ok(), "{:#?}", output.diagnostics.diagnostics());
    let pkg = &output.package;
    for f in &pkg.modules[&pkg.root_module].functions {
        if matches!(f.name.as_str(), "schedule" | "forward") {
            let summary = &pkg.callback_summaries[&f.def_id][0];
            assert!(!summary.requires_shared_value(), "{summary:#?}");
        }
    }
}

#[test]
fn tuple_elements_and_getter_results_can_leave_their_receiver_behind() {
    let source = r#"
class Box {
    var x: Int
    var doubled: Int { self.x * 2 }
}
func run(_ box: Box) {
    let pair = (box, box.x)
    let n = pair.1
    let double = box.doubled
    withScope { scope in scope.spawn { precondition(double + n == 63) } }
}
func main() { run(Box(x: 21)) }
"#;
    let output = check_source("projection.finch", source);
    assert!(output.is_ok(), "{:#?}", output.diagnostics.diagnostics());
}

#[test]
fn a_forwarding_call_reads_its_argument_before_the_helper_spawns() {
    let source = r#"
class Box { var x: Int }
func post(_ value: Int) {
    withScope { scope in scope.spawn { precondition(value == 9) } }
}
func dispatch(_ box: Box) { post(box.x) }
func main() { dispatch(Box(x: 9)) }
"#;
    let output = check_source("forward.finch", source);
    assert!(output.is_ok(), "{:#?}", output.diagnostics.diagnostics());
    rejects(
        &source.replace("post(box.x)", "par let sent = post(box.x)"),
        "E0421",
    );
}

#[test]
fn an_unsafe_callback_disqualifies_its_own_field_but_not_a_sibling_number() {
    let source = r#"
struct Job {
    let id: Int
    let work: () -> Void
}
func main() {
    var count = 0
    let job = Job(id: 12, work: { count += 1 })
    let id = job.id
    let callback = job.work
    withScope { scope in scope.spawn { precondition(id == 12) } }
    callback()
    precondition(count == 1)
}
"#;
    let output = check_source("sibling.finch", source);
    assert!(output.is_ok(), "{:#?}", output.diagnostics.diagnostics());
    rejects(
        &source.replace("precondition(id == 12)", "callback()"),
        "E0421",
    );
}

#[test]
fn a_child_cannot_read_from_the_private_receiver_or_its_alias() {
    let source = r#"
class Box { var x: Int }
func run(_ box: Box) {
    let alias = box
    withScope { scope in scope.spawn { print(alias.x) } }
}
"#;
    rejects(source, "E0421");
    rejects(&source.replace("alias.x", "box.x"), "E0423");
}

#[test]
fn extracted_non_send_references_and_callback_environments_stay_local() {
    let source = r#"
class State { var count: Int }
class Job {
    var state: State
    let work: () -> Void
}
func run(_ job: Job) {
    let item = job.FIELD
    let alias = item
    withScope { scope in scope.spawn { USE } }
}
"#;
    for (field, usage) in [("state", "print(alias.count)"), ("work", "alias()")] {
        rejects(
            &source.replace("FIELD", field).replace("USE", usage),
            "E0421",
        );
    }

    // A value-level proof must still follow the callback back to its caller.
    rejects(
        r#"
struct Job { let work: () -> Void }
func run(_ job: Job) {
    let action = job.work
    withScope { scope in scope.spawn { action() } }
}
func main() {
    var count = 0
    let job = Job(work: { count += 1 })
    run(job)
}
"#,
        "E0421",
    );
}

#[test]
fn a_send_result_cannot_hide_a_use_after_move() {
    rejects(
        r#"
class Box { var x: Int }
func read(_ box: Box) -> Int { box.x }
func main() {
    let box = Box(x: 1)
    let alias = box
    par let result = read(move box)
    let n = alias.x
    withScope { scope in scope.spawn { print(n) } }
    print(result)
}
"#,
        "E0410",
    );
}
