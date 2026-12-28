//! TDD tests for closure summary inference, stored-closure value sharing proofs,
//! consuming captures, `par let` pending joins, `Send` & strong reference cycles,
//! region isolation (caller-side `move`), module state, `weak var`, transitive `onExit` /
//! indirect `scoped` / `Drop.drop` verification, and `.meta` serialization & invalidation.

use finch_sema::{
    ModuleInput, ModuleSummary, PackageInput, SemaConfig, SendCondition, SupportedTarget,
    check_package, check_source,
};

fn assert_ok(src: &str) -> finch_sema::SemaOutput {
    let out = check_source("test.finch", src);
    assert!(
        out.is_ok(),
        "expected program to pass sema, got diagnostics:\n{:#?}",
        out.diagnostics.diagnostics()
    );
    out
}

fn assert_reject(src: &str, expected_substr: &str) {
    let out = check_source("test.finch", src);
    assert!(
        !out.is_ok(),
        "expected rejection containing `{expected_substr}`, but program passed!"
    );
    let combined: String = out
        .diagnostics
        .diagnostics()
        .iter()
        .map(|d| {
            let mut s = d.message.clone();
            for l in &d.labels {
                if let Some(m) = &l.message {
                    s.push(' ');
                    s.push_str(m);
                }
            }
            for n in &d.notes {
                s.push(' ');
                s.push_str(n);
            }
            for h in &d.suggestions {
                s.push(' ');
                s.push_str(&h.message);
            }
            s
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        combined
            .to_lowercase()
            .contains(&expected_substr.to_lowercase()),
        "expected diagnostic containing `{expected_substr}`, got:\n{combined}"
    );
}

#[test]
fn same_task_escaping_counter_uses_mutable_box() {
    let out = assert_ok(
        r#"
func makeCounter() -> () -> Int {
    var count = 0
    return {
        count += 1
        return count
    }
}

func main() {
    let next = makeCounter()
    let alias = next
    print(next())
    print(alias())
}
"#,
    );
    let root = &out.package.modules[&out.package.root_module];
    let mk = root
        .functions
        .iter()
        .find(|f| f.name == "makeCounter")
        .unwrap();
    let count_loc = mk.locals.iter().find(|l| l.name == "count").unwrap();
    assert!(
        count_loc.needs_mutable_box,
        "escaping mutable capture `count` must be promoted to SharedMutableBox"
    );
}

#[test]
fn shareable_factory_follows_the_returned_capture_and_the_called_overload() {
    assert_ok(
        r#"
func job(private n: Int) -> () -> Void {
    var count = n
    return { count += 1 }
}

func relay(_ seed: Int) -> () -> Void {
    let callback = job(fixed: seed)
    return callback
}

func job(fixed seed: Int) -> () -> Void {
    var count = seed
    count += 1
    if count > 1 {
        let count = seed
        let action: () -> Void = { print(count) }
        return action
    }
    return { print(0) }
}

func main() {
    let work = relay(42)
    withScope { scope in
        scope.spawn(work)
        scope.spawn(work)
    }
}
"#,
    );
}

#[test]
fn wrapping_a_callback_keeps_its_capture_requirements() {
    let source = r#"
func good(_ label: String) -> () -> Void { return { print(label) } }
func bad() -> () -> Void {
    var hits = 0
    return { hits += 1 }
}
func relay(_ work: () -> Void) {
    withScope { scope in scope.spawn { work() } }
}
func main() {
    let work = SOURCE
    BODY
}
"#;
    for body in [
        "withScope { scope in scope.spawn { work() } }",
        "let alias = work\nlet wrapped: () -> Void = { alias() }\nrelay(wrapped)",
        "relay(work)",
    ] {
        let program = source.replace("BODY", body);
        assert_ok(&program.replace("SOURCE", "good(\"ready\")"));
        assert_reject(
            &program.replace("SOURCE", "bad()"),
            "captures mutable `var hits`",
        );
    }
}

#[test]
fn forwarded_factory_reports_the_actual_capture() {
    assert_reject(
        r#"
func job(fixed n: Int) -> () -> Void { return { print(n) } }
func job(private n: Int) -> () -> Void {
    if n > 0 {
        var count = n
        return { count += 1 }
    }
    return { print(n) }
}
func relay(_ n: Int) -> () -> Void { job(private: n) }
func main() {
    let work = relay(42)
    withScope { scope in scope.spawn(work) }
}
"#,
        "captures mutable `var count`",
    );
    assert_reject(
        r#"
class Notebook { var visits: Int }
func job(_ book: Notebook) -> () -> Void { return { book.visits += 1 } }
func middle(_ book: Notebook) -> () -> Void { job(book) }
func relay() -> () -> Void { return middle(Notebook(visits: 0)) }
func main() {
    let work = relay()
    withScope { scope in scope.spawn(work) }
}
"#,
        "captures task-local `book`",
    );
}

#[test]
fn sharing_a_callback_checks_every_possible_origin() {
    let programs = [
        // These assignments might not run at all.
        "var target = choose()\nwhile false { target = good() }\nUSE",
        "var target = choose()\nfor i in 0..<0 { target = good() }\nUSE",
        "var target = choose()\nguard true else { target = good()\nreturn }\nUSE",
        "var target = choose()\nlet unused: () -> Void = { target = good() }\nUSE",
        // The final arm is not necessarily the one that runs.
        "var target = good()\nmatch true { case true => { target = choose() } case false => { target = good() } }\nUSE",
        // Read the previously assigned value on the second iteration.
        "var target = good()\nfor i in 0..<2 {\nUSE\ntarget = choose()\n}",
        // Keep track of the root even when the write goes through a projection.
        "var items = [good()]\nitems[0] = choose()\nlet target = items[0]\nUSE",
        // A new element does not change the old ones.
        "let target = [choose()].appending(good())[0]\nUSE",
        "let target = [good()].appending(choose()).appending(good())[1]\nUSE",
        // A copy keeps omitted fields. A getter can introduce new captures.
        "let one = Wrapped(label: 42, run: choose())\nlet target = one.copy(label: 6).run\nUSE",
        "let target = Callable().action\nUSE",
        // A coalescing expression can return either operand.
        "let stored: (() -> Void)? = .some(choose())\nlet target = stored ?? good()\nUSE",
        "let stored: (() -> Void)? = nil\nlet target = stored ?? choose()\nUSE",
        // Optional projections and explicit branches must agree about both outcomes.
        "let pair: (() -> Void, Int)? = .some((choose(), 1))\nlet target = pair?.0 ?? good()\nUSE",
        "let pair: (() -> Void, Int)? = .some((choose(), 1))\nlet target = if let p = pair { p.0 } else { good() }\nUSE",
        "let pair: (() -> Void, Int)? = nil\nlet target = if let p = pair { p.0 } else { choose() }\nUSE",
    ];
    for body in programs {
        let program = format!(
            r#"func good() -> () -> Void {{ return {{ print("ready") }} }}
func bad() -> () -> Void {{
    var hits = 0
    return {{ hits += 1 }}
}}
struct Wrapped {{
    let label: Int
    let run: () -> Void
}}
class Callable {{ var action: () -> Void {{ choose() }} }}
func main() {{
    {body}
}}
"#
        );
        // All of these callbacks remain valid on their creating task.
        assert_ok(
            &program
                .replace("choose()", "bad()")
                .replace("USE", "let work = target\nwork()"),
        );
        let shared = program.replace(
            "USE",
            "let work = target\nwithScope { scope in scope.spawn(work) }",
        );
        assert_ok(&shared.replace("choose()", "good()"));
        let out = check_source("alias.finch", shared.replace("choose()", "bad()"));
        assert!(
            out.diagnostics
                .diagnostics()
                .iter()
                .any(|d| d.code.is_some_and(|code| code.as_str() == "E0421")),
            "expected E0421 for {body}, got {:#?}",
            out.diagnostics.diagnostics()
        );
    }
}

#[test]
fn forwarding_helpers_preserve_the_callers_sharing_obligation() {
    for body in [
        "var work = good()\nwork = job\nlaunch(work)",
        "let first = launch\nlet run = first\nrun(job)",
        "let run: (() -> Void) -> Void = { cb in launch(cb) }\nrun(job)",
        "let route = launch\nlet run: (() -> Void) -> Void = { cb in route(cb) }\nrun(job)",
        "[job].forEach(launch)",
        "let send = launch\n[job].forEach(send)",
        "[job].forEach { cb in launch(cb) }",
        "let done = [1, 2].reduce(job) { cb, n in launch(cb)\nreturn cb }\ndone()",
        "let done = [job].reduce(0) { n, cb in n + report(cb) }\nprint(done)",
        "let indexes = [job].map { cb in report(cb) }\nprint(indexes.count)",
        "let alias = job\nvar work = good()\nwork = alias\nlaunch(work)",
        "var items = [good()]\nitems[0] = job\nlaunch(items[0])",
        "var items = [[good()]]\nitems[0][0] = job\nlaunch(items[0][0])",
        "var work = good()\nlet submit: () -> Void = { launch(work) }\nwork = job\nsubmit()",
        "let pair: (() -> Void, Int)? = .some((job, 1))\nlaunch(pair?.0 ?? good())",
        "let pair: ((() -> Void, Int)?, Int)? = .some((.some((job, 1)), 2))\nlaunch(pair?.0?.0 ?? good())",
        "let stored: (() -> Void)? = .some(job)\nif let next = stored { launch(next) }",
        "var work = good()\nfor i in 0..<2 { launch(work)\nwork = job }",
        "let items = [good()].appending(job)\nlaunch(items[1])",
        "let items = [\"a\": job]\nlaunch(items[\"a\"]!)",
        "var items = [\"a\": good()]\nitems[\"a\"] = job\nlaunch(items[\"a\"]!)",
        "var items = [good()]\nitems[report(job)] = good()",
        "print(f\"index {report(job)}\")",
        "let receiver: Dispatcher? = .some(Dispatcher())\n_ = receiver?.run(job)",
    ] {
        let source = format!(
            r#"func good() -> () -> Void {{ return {{ print("ready") }} }}
func bad() -> () -> Void {{
    var hits = 0
    return {{ hits += 1 }}
}}
func launch(_ work: () -> Void) {{ RUN }}
func report(_ work: () -> Void) -> Int {{
    launch(work)
    return 0
}}
class Dispatcher {{ let label: Int = 0 }}
impl Dispatcher {{
    func run(_ work: () -> Void) {{ launch(work) }}
}}
func forward(_ job: () -> Void) {{
    {body}
}}
func main() {{ forward(choose()) }}
"#
        );
        let local = source.replace("RUN", "work()");
        assert_ok(&local.replace("choose()", "bad()"));
        let parallel = source.replace("RUN", "withScope { scope in scope.spawn(work) }");
        assert_ok(&parallel.replace("choose()", "good()"));
        assert_reject(
            &parallel.replace("choose()", "bad()"),
            "captures mutable `var hits`",
        );
    }
}

#[test]
fn unresolved_dispatch_keeps_callback_requirements_but_allows_ordinary_arguments() {
    let source = r#"
func good() -> () -> Void { return { print(1) } }
func bad() -> () -> Void {
    var hits = 0
    return { hits += 1 }
}
func launch(_ job: () -> Void) {
    withScope { scope in scope.spawn(job) }
}
func here(_ job: () -> Void) { job() }
func forward(_ run: (() -> Void) -> Void, _ job: () -> Void) { run(job) }
func apply(_ transform: (Int) -> Int, _ value: Int) -> Int { transform(value) }
func applyGeneric<T>(_ use: (T) -> Void, _ value: T) { use(value) }
func printInt(_ n: Int) { print(n) }
func each(_ jobs: [() -> Void]) { jobs.forEach(launch) }
func visitAll<T>(_ items: [T], _ apply: (T) -> Void) { items.forEach(apply) }
func visitJobs(_ apply: ([() -> Void]) -> Void, _ jobs: [() -> Void]) { apply(jobs) }
class Counter { var value: Int }
func increment(_ counter: Counter) { counter.value += 1 }
func main() {
    let local = here
    local(bad())
    let visit: (() -> Void) -> Void = { f in f() }
    visit(bad())
    let localJobs = [bad()]
    localJobs.forEach(here)
    localJobs.forEach { job in job() }
    applyGeneric(printInt, 1)
    let counter = Counter(value: 0)
    applyGeneric(increment, counter)
    visitAll([counter], increment)
    var offset = 1
    print(apply({ n in n + offset }, 2))
    BODY
}
"#;
    for body in [
        "let run = launch\nrun(choose())",
        "let run: (() -> Void) -> Void = { f in launch(f) }\nrun(choose())",
        "var run = here\nrun = launch\nrun(choose())",
        "forward(launch, choose())",
        "applyGeneric(launch, choose())",
        "each([choose()])",
        "var run = each\nrun([choose()])",
        "let run: ([() -> Void]) -> Void = { jobs in jobs.forEach(launch) }\nrun([choose()])",
        "visitAll([choose()], launch)",
        "visitJobs(each, [choose()])",
        "[choose()].forEach(launch)",
    ] {
        let program = source.replace("BODY", body);
        assert_ok(&program.replace("choose()", "good()"));
        assert_reject(
            &program.replace("choose()", "bad()"),
            "captures mutable `var hits`",
        );
    }
}

#[test]
fn reduction_checks_the_callback_used_by_the_next_iteration() {
    let source = r#"
func good() -> () -> Void { return { print(1) } }
func bad() -> () -> Void {
    var hits = 0
    return { hits += 1 }
}
func launch(_ job: () -> Void) {
    withScope { scope in scope.spawn(job) }
}
func main() {
    let work = [1, 2].reduce(good()) { current, n in
        launch(current)
        return NEXT
    }
    work()
}
"#;
    assert_ok(&source.replace("NEXT", "current"));
    assert_ok(&source.replace("NEXT", "good()"));
    assert_reject(
        &source.replace("NEXT", "bad()"),
        "reduction result is shareable on the next iteration",
    );
}

#[test]
fn generic_terminals_check_the_item_without_sharing_the_view() {
    assert_ok(
        r#"
import ranges
func main() {
    let start = [1, 2, 3].view()
    precondition(start.first(where: { n in n > 1 }) == .some(2))
    precondition(start.any { n in n == 1 })
    precondition(start.all { n in n > 0 })
    precondition(start.reduce(4) { total, n in total + n } == 10)
}
"#,
    );

    let source = r#"
import iter
import ranges
func launch(_ job: () -> Void) -> Bool {
    withScope { scope in scope.spawn(job) }
    return true
}
func forward<S: Iterable>(_ source: S, _ visit: (S.Item) -> Bool) -> Bool {
    for item in source {
        if visit(item) { return true }
    }
    return false
}
func main() {
    var hits = 0
    let count: () -> Void = { hits += 1 }
    let jobs = iter.pullFromArray([count]).view()
    BODY
}
"#;
    assert_ok(&source.replace("BODY", "precondition(forward([{ print(1) }], launch))"));
    assert_reject(
        &source.replace("BODY", "precondition(forward([count], launch))"),
        "captures mutable `var hits`",
    );
    for check in [
        "precondition(jobs.any(launch))",
        "precondition(jobs.reduce(false) { result, job in launch(job) })",
    ] {
        assert_reject(&source.replace("BODY", check), "cannot share `jobs`");
    }
}

#[test]
fn passing_the_source_alongside_an_item_still_checks_the_whole_source() {
    let source = r#"
import iter
struct Jobs {
    let run: () -> Void
}
impl Sequence for Jobs {
    func iter() -> iter.PullSource<Int> { iter.pullFromArray([1, 2]) }
}
func forward<S: Iterable>(_ source: S, _ visit: (S, S.Item) -> Void) {
    for item in source { visit(source, item) }
}
func launch(_ jobs: Jobs, _ item: Int) {
    withScope { scope in scope.spawn(jobs.run) }
}
func main() {
    var hits = 0
    let jobs = Jobs(run: { ACTION })
    forward(jobs, launch)
}
"#;
    assert_ok(&source.replace("ACTION", "print(42)"));
    assert_reject(
        &source.replace("ACTION", "hits += 1"),
        "captures mutable `var hits`",
    );
}

#[test]
fn sharing_a_field_or_item_does_not_share_its_owner() {
    assert_ok(
        r#"
import iter
import ranges
struct Head { let status: Int }
class Response { let head: Head
    var open: Bool }
func inspect(_ response: Response, _ read: (Head) -> Int) -> Int {
    read(response.head)
}
func main() {
    let response = Response(head: Head(status: 200), open: true)
    print(inspect(response) { head in head.status })
    var pulls = 0
    let next: () -> Int? = {
        pulls += 1
        return .some(pulls)
    }
    let cursor = iter.pull(next)
    let alias = cursor.iter()
    let odds = alias.view().filter { n in n % 2 == 1 }.take(2)
    precondition(odds.toArray() == [1, 3])
}
"#,
    );
    // A callback element still needs a shareable environment.
    assert_reject(
        r#"
import iter
import ranges
func launch(_ work: () -> Void) -> Int {
    withScope { scope in scope.spawn(work) }
    return 1
}
func main() {
    var hits = 0
    let count: () -> Void = { hits += 1 }
    let cursor = iter.pullFromArray([count])
    let results = cursor.view().map(launch)
    print(results.toArray().count)
}
"#,
        "environment cannot be proven shareable",
    );
}

#[test]
fn generic_reducer_exports_its_next_iteration_check_through_metadata() {
    let library = assert_ok(
        r#"
func fold<T>(_ start: T, _ step: (T, Int) -> T) -> T {
    return [1, 2].reduce(start, step)
}
pub func foldJobs(
    _ start: () -> Void,
    _ step: (() -> Void, Int) -> () -> Void
) -> () -> Void {
    return fold(start, step)
}
"#,
    );
    let target = SupportedTarget::MacOsArm64;
    let metadata = library
        .emit_module_summary(library.package.root_module, target)
        .unwrap();
    let parsed = ModuleSummary::from_json(&metadata.to_json().unwrap()).unwrap();
    parsed.verify_compatibility(target).unwrap();
    let fold = parsed
        .functions
        .iter()
        .find(|f| f.name == "foldJobs")
        .unwrap();
    assert!(fold.callback_summaries[1].feeds_result_back);
    let mut external = parsed.to_external_module_summary();
    external.module_name = "jobs".to_string();

    let client = r#"
import jobs
func good() -> () -> Void { return { print(1) } }
func bad() -> () -> Void {
    var hits = 0
    return { hits += 1 }
}
func combine(_ work: () -> Void, _ index: Int) -> () -> Void {
    withScope { scope in scope.spawn(work) }
    return NEXT
}
func main() {
    let finalJob = jobs.foldJobs(good(), combine)
    finalJob()
}
"#;
    for (next, passes) in [("good()", true), ("bad()", false)] {
        let output = check_package(
            &PackageInput {
                package_name: "client_pkg".to_string(),
                root_module_name: "client".to_string(),
                modules: vec![ModuleInput {
                    name: "client".to_string(),
                    package_name: None,
                    files: vec![("client.finch".to_string(), client.replace("NEXT", next))],
                }],
                external_modules: vec![external.clone()],
                packed_modules: Vec::new(),
            },
            SemaConfig::default(),
        );
        let diagnostics = output.diagnostics.diagnostics();
        assert_eq!(output.is_ok(), passes, "{diagnostics:#?}");
        if !passes {
            assert!(
                diagnostics
                    .iter()
                    .any(|d| d.message.contains("reduction result is shareable")),
                "{diagnostics:#?}"
            );
        }
    }
}

#[test]
fn optional_method_checks_a_callback_produced_at_the_call_site() {
    let source = r#"
class Dispatcher { let label: Int = 0 }
impl Dispatcher {
    func run(_ work: () -> Void) {
        withScope { scope in scope.spawn(work) }
    }
}
func makeJob() -> () -> Void {
    var hits = 0
    return { ACTION }
}
func main() {
    let receiver: Dispatcher? = .some(Dispatcher())
    _ = receiver?.run(makeJob())
}
"#;
    assert_ok(&source.replace("ACTION", "print(1)"));
    assert_reject(
        &source.replace("ACTION", "hits += 1"),
        "captures mutable `var hits`",
    );
}

#[test]
fn unknown_closure_origins_stay_local() {
    for source in [
        "func factory(_ f: () -> Void) -> () -> Void { f }",
        "func factory(_ f: () -> Void) -> () -> Void { factory(f) }",
        "func factory(_ f: () -> Void) -> () -> Void { var work = { print(0) }\nwork = f\nreturn work }",
    ] {
        assert_reject(
            &format!(
                r#"{source}
func main() {{
    var count = 0
    let work = factory({{ count += 1 }})
    withScope {{ scope in scope.spawn(work) }}
}}
"#,
            ),
            "cannot be proven shareable",
        );
    }
}

#[test]
fn reject_cross_task_mutable_capture_direct_and_through_forwarding_helper() {
    // Direct `parEach` mutation: REJECT
    assert_reject(
        r#"
func bad(_ values: [Int]) {
    var total = 0
    values.parEach(limit: 4) { value in
        total += value
    }
}
"#,
        "cannot write to captured `var total`",
    );

    // Forwarding helper `distribute` -> `parEach`: REJECT!
    assert_reject(
        r#"
func distribute(_ values: [Int], _ work: (Int) -> Void) {
    values.parEach(limit: 4) { value in
        work(value)
    }
}

func bad(_ values: [Int]) {
    var total = 0
    distribute(values) { value in
        total += value
    }
}
"#,
        "cannot write to captured `var total`",
    );
}

#[test]
fn conditional_task_captures_respect_the_result_type() {
    assert_ok(
        r#"
struct Size { let value: Int }
impl Size {
    func count() -> Int { self.value }
}
func submit(_ flag: Bool) {
    let count: Int = if flag { 2 } else { 1 }
    let items: [Int] = match flag {
        case true => [count, count]
        case false => [count]
    }
    let size: Size? = .some(Size(value: count))
    let reported = size?.count()
    withScope { scope in
        scope.spawn {
            precondition(items.count == count)
            precondition(reported == .some(count))
        }
    }
}
func main() {
    submit(true)
    submit(false)
}
"#,
    );
    assert_reject(
        r#"
func submit(_ flag: Bool) {
    var count = 0
    let increment = { count += 1 }
    let fixed = { print(1) }
    let callback: () -> Void = if flag { increment } else { fixed }
    withScope { scope in
        scope.spawn { callback() }
    }
}
"#,
        "unproven closure environment",
    );
    assert_reject(
        r#"
struct Job { let run: () -> Void }
func submit(_ flag: Bool) {
    var count = 0
    let unsafe = Job(run: { count += 1 })
    let safe = Job(run: { print(1) })
    let selected = if flag { unsafe } else { safe }
    withScope { scope in
        scope.spawn { selected.run() }
    }
}
"#,
        "unproven closure environment",
    );
    assert_reject(
        r#"
class Tally { var count: Int }
func submit(_ flag: Bool) {
    let left = Tally(count: 1)
    let right = Tally(count: 2)
    let selected = if flag { left } else { right }
    withScope { scope in
        scope.spawn { print(selected.count) }
    }
}
"#,
        "cannot capture non-`Send` variable `selected` (`Tally`)",
    );
}

#[test]
fn stored_closure_value_level_sharing_proof_vs_generic_send_bound() {
    // `pair(fixed)` accepted!
    assert_ok(
        r#"
struct Job {
    let run: () -> Int
}

func execute(_ job: Job) -> Int { job.run() }

func pair(_ job: Job) -> (Int, Int) {
    par let left = execute(job)
    par let right = execute(job)
    return (left, right)
}

func main() {
    let answer = 42
    let fixed = Job(run: { answer })
    let results = pair(fixed)
    print(results.0)
}
"#,
    );

    // `pair(counter)` REJECTED (mutable `count` inside `makeCounter()`)!
    assert_reject(
        r#"
struct Job {
    let run: () -> Int
}
func makeCounter() -> () -> Int {
    var count = 0
    return {
        count += 1
        return count
    }
}
func execute(_ job: Job) -> Int { job.run() }
func pair(_ job: Job) -> (Int, Int) {
    par let left = execute(job)
    par let right = execute(job)
    return (left, right)
}
func main() {
    let counter = Job(run: makeCounter())
    let _ = pair(counter)
}
"#,
        "cannot share `counter` across tasks",
    );

    // Generic `identity<T: Send>(fixed)` REJECTED because `Job` has an unrestricted `() -> Int` field!
    assert_reject(
        r#"
struct Job {
    let run: () -> Int
}
func identity<T: Send>(_ value: T) -> T { value }
func main() {
    let answer = 42
    let fixed = Job(run: { answer })
    let _ = identity(fixed)
}
"#,
        "does not conform to `Send`",
    );
}

#[test]
fn consuming_move_capture_once_vs_twice_and_alias_rejection() {
    // `once { process(move buffer) }` and `twice { process(Scratch(...)) }` ACCEPTED!
    assert_ok(
        r#"
class Scratch {
    var bytes: [Int]
}

func process(_ buffer: Scratch) {
    buffer.bytes = buffer.bytes.appending(1)
}

func once(_ work: () -> Void) { work() }

func twice(_ work: () -> Void) {
    work()
    work()
}

func main() {
    let buffer = Scratch(bytes: [10])
    once { process(move buffer) }
    twice { process(Scratch(bytes: [20])) }
}
"#,
    );

    // `twice { process(move buffer) }` REJECTED!
    assert_reject(
        r#"
class Scratch { var bytes: [Int] }
func process(_ buffer: Scratch) {}
func twice(_ work: () -> Void) {
    work()
    work()
}
func main() {
    let buffer = Scratch(bytes: [10])
    twice { process(move buffer) }
}
"#,
        "may be invoked more than once",
    );

    // Aliased consuming closure invoked twice (`let again = run; run(); again()`): REJECTED!
    assert_reject(
        r#"
class Scratch { var bytes: [Int] }
func process(_ buffer: Scratch) {}
func main() {
    let other = Scratch(bytes: [20])
    let run = { process(move other) }
    let again = run
    run()
    again()
}
"#,
        "this consuming closure may already have run",
    );
}

#[test]
fn pending_par_let_capture_forced_join_and_scope_non_escape() {
    // Returning closure capturing `par let` records `forced_par_joins`!
    let out = assert_ok(
        r#"
func fetchName() -> String { "Ada" }

func makeGreeting() -> () -> String {
    par let name = fetchName()
    return { name }
}
"#,
    );
    let root = &out.package.modules[&out.package.root_module];
    let mg = root
        .functions
        .iter()
        .find(|f| f.name == "makeGreeting")
        .unwrap();
    let body = mg.body.as_ref().unwrap();
    let has_forced = body.stmts.iter().any(|s| match &s.kind {
        finch_sema::HirStmtKind::Return(Some(e)) => match &e.kind {
            finch_sema::HirExprKind::Closure {
                forced_par_joins, ..
            } => !forced_par_joins.is_empty(),
            _ => false,
        },
        _ => false,
    });
    assert!(
        has_forced,
        "escaping closure capturing `par let` must record forced_par_joins"
    );

    // Reject reading pending `par let` inside `onExit`!
    assert_reject(
        r#"
func fetchNum() -> Int { 42 }
func bad() {
    par let x = fetchNum()
    scoped {
        assert(true)
    } onExit: {
        let _ = x
    }
}
"#,
        "pending `par let` binding",
    );

    // Reject returning `Scope` from `withScope`!
    assert_reject(
        r#"
func bad() -> Scope {
    withScope { scope in
        return scope
    }
}
"#,
        "`Scope` cannot escape",
    );
}

#[test]
fn send_derivation_strong_cycles_and_drop_acyclicity() {
    let out = assert_ok(
        r#"
struct Message {
    let body: String
}

class Scratch {
    var bytes: [Int]
}

class Node {
    let name: String
    var children: [Node]
    weak var parent: Node?
}

class Index { let head: Node }
class Callback { var f: () -> Int }
trait Readable { func read() -> Int }
class Erased { let thing: any Readable }
class Hidden { let callback: Callback }
class Mixed {
    let head: Node
    let nested: Hidden
}
class Observer { weak var watched: Hidden? }
impl Drop for Observer { func drop() {} }

class Parent {
    let child: Child
}

class Child {
    weak var parent: Parent?
}

class Sub {
    var active: Bool
}

impl Drop for Sub {
    func drop() {
        self.active = false
    }
}
"#,
    );

    let find_facts = |name: &str| {
        let (&def_id, _) = out
            .package
            .def_names
            .iter()
            .find(|(_, n)| n.as_str() == name)
            .unwrap();
        out.package.type_facts[&def_id].clone()
    };

    let msg = find_facts("Message");
    assert!(*msg.send_condition() == SendCondition::Always && !msg.can_cycle && !msg.reaches_cycle);

    let scratch = find_facts("Scratch");
    assert!(
        *scratch.send_condition() == SendCondition::Never
            && !scratch.can_cycle
            && !scratch.reaches_cycle
    );

    let node = find_facts("Node");
    assert!(*node.send_condition() == SendCondition::Never && node.can_cycle && node.reaches_cycle);

    let index = find_facts("Index");
    assert!(!index.can_cycle && index.reaches_cycle);
    for name in ["Callback", "Erased", "Hidden", "Mixed"] {
        let facts = find_facts(name);
        assert!(facts.can_cycle && facts.reaches_cycle, "{name}");
    }
    let observer = find_facts("Observer");
    assert!(observer.has_drop && !observer.can_cycle && !observer.reaches_cycle);

    // Weak back-edge in `Child.parent` breaks strong cycle -> BOTH Parent and Child are acyclic!
    let parent = find_facts("Parent");
    let child = find_facts("Child");
    assert!(!parent.can_cycle && !parent.reaches_cycle);
    assert!(!child.can_cycle && !child.reaches_cycle);

    let sub = find_facts("Sub");
    assert!(sub.has_drop && !sub.reaches_cycle);

    // Reject `impl Drop` on cyclic class (`reaches_cycle == true`)!
    assert_reject(
        r#"
class Ring {
    var next: Ring?
}
impl Drop for Ring {
    func drop() {}
}
"#,
        "strong reference cycle",
    );

    // Reject manual `impl Send`!
    assert_reject(
        r#"
class Local { var n: Int }
impl Send for Local {}
"#,
        "cannot be implemented manually",
    );
}

#[test]
fn there_is_no_channel_type() {
    // The prelude once had a private `Channel<T>`, and naming it was E0216.
    // Now the name is unknown until the program declares it.
    for (source, code, message, at) in [
        (
            "func main() { _ = Channel<Int>() }",
            "E0233",
            "cannot find function `Channel` in this scope",
            "Channel<Int>()",
        ),
        (
            "func submit(_ queue: Channel<Int>) {}",
            "E0213",
            "cannot find type `Channel` in this scope",
            "Channel<Int>",
        ),
    ] {
        let out = check_source("test.finch", source);
        let found: Vec<_> = out
            .diagnostics
            .diagnostics()
            .iter()
            .map(|d| {
                let label = d.labels.first().map(|l| l.span);
                let at = label.map(|span| &source[span.start.0 as usize..span.end.0 as usize]);
                (d.code.map(|c| c.as_str().to_owned()), d.message.clone(), at)
            })
            .collect();
        assert_eq!(
            found,
            [(Some(code.to_owned()), message.to_owned(), Some(at))],
            "{source}"
        );
    }
    assert_ok(
        r#"
class Channel<T> { var last: T }
func main() { print(Channel<Int>(last: 1).last) }
"#,
    );
}

#[test]
fn region_isolation_invalidates_aliases_across_enums_branches_loops_and_weak_links() {
    // Reading `buffer` after moving `Job.pending(buffer)` into a child task: REJECT!
    assert_reject(
        r#"
class Buffer { var bytes: [Int] }
enum Job {
    case pending(Buffer)
    case finished(Int)
}
func finish(_ job: Job) -> Int { 0 }
func submit() -> Int {
    let buffer = Buffer(bytes: [1])
    let job = Job.pending(buffer)
    par let result = finish(move job)
    print(buffer.bytes.count)
    return result
}
"#,
        "cannot use `buffer` after its region was transferred",
    );

    // A helper cannot give away a parameter through a plain call.
    assert_reject(
        r#"
class Buffer { var bytes: [Int] }
func consume(_ b: Buffer) {}
func handoff(_ b: Buffer) { consume(move b) }
func bad(_ b: Buffer) { handoff(b) }
"#,
        "requires `move`",
    );

    // Reading after conditional send in `if`: REJECT!
    assert_reject(
        r#"
class Buffer { var bytes: [Int] }
func consume(_ b: Buffer) {}
func bad(_ flag: Bool) {
    let b = Buffer(bytes: [1])
    if flag {
        consume(move b)
    }
    print(b.bytes.count)
}
"#,
        "cannot use `b` after its region was transferred",
    );

    // Sending same object twice in a loop: REJECT!
    assert_reject(
        r#"
class Buffer { var bytes: [Int] }
func consume(_ b: Buffer) {}
func bad(_ cond: Bool) {
    let b = Buffer(bytes: [1])
    while cond {
        consume(move b)
    }
}
"#,
        "cannot use `b` after its region was transferred",
    );

    // Transferring `parent` while retaining `child` with `weak var parent` link: REJECT!
    assert_reject(
        r#"
class Node {
    let name: String
    weak var parent: Node?
}
func handoff(_ n: Node) {}
func bad() {
    let parent = Node(name: "root", parent: nil)
    let child = Node(name: "leaf", parent: .some(parent))
    handoff(move parent)
    print(child.name)
}
"#,
        "cannot use `child` after its region was transferred",
    );

    // Transferring inside `scoped` body while `onExit` captures alias: REJECT!
    assert_reject(
        r#"
class Buffer { var bytes: [Int] }
func consume(_ b: Buffer) {}
func bad() {
    let b = Buffer(bytes: [1])
    scoped {
        consume(move b)
    } onExit: {
        let _ = b.bytes.count
    }
}
"#,
        "enclosing `onExit:` action still needs it",
    );
}

#[test]
fn module_level_state_and_weak_var_rules() {
    // Valid module `let`: constant, `Atomic(0)`, `Service<ProfileCache>()`
    assert_ok(
        r#"
class ProfileCache { var n: Int }
let limit = 100
let requests = Atomic(0)
let profiles = Service<ProfileCache>()
"#,
    );

    // Reject module `var`
    assert_reject("var count = 0\n", "module-level `var count` is forbidden");

    // Reject module class instance
    assert_reject(
        "class Cache { var n: Int }\nlet c = Cache(n: 0)\n",
        "cannot store task-local type",
    );

    // Reject module `Mutex` (and `Mutex` hidden in struct!)
    assert_reject("let seats = Mutex(20)\n", "cannot store a `Mutex`");
    assert_reject(
        "struct Wrap { let m: Mutex<Int> }\nlet w = Wrap(m: Mutex(1))\n",
        "a struct field cannot store noncopyable `Mutex<Int>`",
    );

    // Reject invalid `weak var` declarations (`guide/src/structs-and-classes.md#breaking-reference-cycles-with-weak-var`)
    assert_reject(
        "class Bad { weak var count: Int? }\n",
        "optional class type",
    );
    assert_reject(
        "class Node { weak var parent: Node }\n",
        "optional class type",
    );
    assert_reject(
        "class Node {}\nstruct Bad { weak var n: Node? }\n",
        "only allowed on `class`",
    );
}

#[test]
fn transitive_on_exit_indirect_scoped_and_drop_hook_verification() {
    // Valid bounded `onExit` with helper & audited runtime primitive (`atomic.add`, `sem.release`)
    assert_ok(
        r#"
let finished = Atomic(0)

func recordDone() {
    let _ = finished.add(1)
}

func run(_ sem: Semaphore) {
    scoped {
        print("working")
    } onExit: {
        recordDone()
        sem.release()
    }
}
"#,
    );

    // Reject parking inside `onExit` transitively through a helper!
    assert_reject(
        r#"
import tasks
import time
func flush() { tasks.sleep(time.Duration.milliseconds(10)) }
func finish() { flush() }
func bad() {
    scoped {
        assert(true)
    } onExit: {
        finish()
    }
}
"#,
        "can suspend/park",
    );

    // Reject `while` loop, recursion, open trait, and dropping `[Subscription]` in `onExit`!
    assert_reject(
        r#"
func bad(_ cond: Bool) {
    scoped {
        assert(true)
    } onExit: {
        while cond {}
    }
}
"#,
        "without a proven bound",
    );

    assert_reject(
        r#"
trait Finishable { func finish() }
func run<T: Finishable>(_ item: T) {
    scoped {
        assert(true)
    } onExit: {
        item.finish()
    }
}
"#,
        "unverified target",
    );

    assert_reject(
        r#"
class Subscription { var active: Bool }
impl Drop for Subscription {
    func drop() { self.active = false }
}
func bad(_ subs: [Subscription]) {
    var list = subs
    scoped {
        assert(true)
    } onExit: {
        list = []
    }
}
"#,
        "unbounded `Drop` teardown",
    );

    // Indirect `scoped(_:onExit:)` passed to higher-order `exercise(plain)` (`guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`)!
    assert_ok(
        r#"
let count = Atomic(0)
func waitForEvent() { print("wait") }
func countFinished() { let _ = count.add(1) }

func exercise(_ run: (() -> Void, () -> Void) -> Void) {
    run({ waitForEvent() }, { countFinished() })
}

func main() {
    let plain: (() -> Void, () -> Void) -> Void = scoped(_:onExit:)
    exercise(plain)
}
"#,
    );

    // Indirect `scoped(_:onExit:)` with parking second argument REJECTED!
    assert_reject(
        r#"
func waitForEvent() { print("wait") }
func exercise(_ run: (() -> Void, () -> Void) -> Void) {
    run({ waitForEvent() }, { waitForEvent() })
}
func main() {
    let plain: (() -> Void, () -> Void) -> Void = scoped(_:onExit:)
    exercise(plain)
}
"#,
        "can suspend/park",
    );

    // User-defined `tools.scoped` is NOT prelude `scoped` (recognized strictly by `DefId`!):
    // so parking in its `onExit:` is ALLOWED!
    let tools = ModuleInput {
        name: "tools".to_string(),
        package_name: None,
        files: vec![(
            "tools.finch".to_string(),
            "pub func scoped(_ body: () -> Void, onExit: () -> Void) {\n    body()\n    onExit()\n}\n"
                .to_string(),
        )],
    };
    let caller = ModuleInput {
        name: "main".to_string(),
        package_name: None,
        files: vec![(
            "main.finch".to_string(),
            "import tools\nfunc main() {\n    tools.scoped { print(1) } onExit: { print(2) }\n}\n"
                .to_string(),
        )],
    };
    let out = check_package(
        &PackageInput {
            package_name: "app".to_string(),
            root_module_name: "main".to_string(),
            modules: vec![tools, caller],
            external_modules: vec![],
            packed_modules: Vec::new(),
        },
        SemaConfig::default(),
    );
    assert!(
        out.is_ok(),
        "user `tools.scoped` should not trigger prelude exit checks: {:#?}",
        out.diagnostics.diagnostics()
    );

    // `Drop.drop` allows `self.slot.disable()`, rejects `self` resurrection & parking!
    assert_ok(
        r#"
class Slot { var active: Bool }
impl Slot { func disable() { self.active = false } }
class Sub { let slot: Slot }
impl Drop for Sub {
    func drop() { self.slot.disable() }
}
"#,
    );

    assert_reject(
        r#"
class Sub { var active: Bool }
func save(_ s: Sub) {}
impl Drop for Sub {
    func drop() { save(self) }
}
"#,
        "resurrection of dying `self`",
    );

    assert_reject(
        r#"
class Sub { var active: Bool }
impl Drop for Sub {
    func drop() { print("dropping") }
}
"#,
        "can suspend/park",
    );
}

/// The one error, with the text that its label marks and its notes.
fn exit_error(src: &str) -> (String, String) {
    let out = check_source("test.finch", src);
    let errors = out.diagnostics.diagnostics();
    assert_eq!(errors.len(), 1, "{errors:#?}");
    let error = &errors[0];
    assert_eq!(error.code.map(|code| code.as_str()), Some("E0432"));
    let range = error.labels[0].span.range();
    (src[range].to_owned(), error.notes.join("; "))
}

#[test]
fn an_exit_action_cannot_wait_for_a_stream_or_a_feeder() {
    let feeder = |action: &str| {
        format!(
            "import streams\nfunc walk() -> Stream<Int> {{\n    \
             streams.worklist(seeds: [1]) {{ item, feeder in\n        \
             scoped {{ item }} onExit: {action}\n    }}\n}}\n"
        )
    };
    for (action, method) in [
        ("{ _ = feeder.push(1) }", "a `Feeder` can wait"),
        ("{ feeder.pushAll([1]) }", "a `Feeder` can wait"),
    ] {
        let (marked, notes) = exit_error(&feeder(action));
        assert_eq!(marked, action);
        assert!(notes.contains(method), "{notes}");
    }
    assert_ok(&feeder("{ feeder.close() }"));

    let (marked, notes) = exit_error(
        r#"
func total(_ numbers: Stream<Int>) -> Int { numbers.toArray().count }
func finish(_ numbers: Stream<Int>) {
    scoped { assert(true) } onExit: { _ = total(numbers) }
}
"#,
    );
    assert_eq!(marked, "{ _ = total(numbers) }");
    assert!(notes.contains("`Stream.toArray` may wait"), "{notes}");
    assert!(notes.contains("Stream.toArray"), "{notes}");

    let (marked, notes) = exit_error(
        r#"
class Held { let numbers: [Int] }
impl Drop for Held {
    func drop() { _ = self.numbers.stream().toArray() }
}
"#,
    );
    assert_eq!(
        marked,
        "func drop() { _ = self.numbers.stream().toArray() }"
    );
    assert!(notes.contains("`Stream.toArray` may wait"), "{notes}");
}

#[test]
fn meta_summary_roundtrip_compatibility_and_incremental_invalidation() {
    let v1 = assert_ok(
        r#"
pub struct Point {
    pub let x: Int
    pub let y: Int
}

func privateHelper(_ n: Int) -> Int { n + 1 }

pub func compute(_ p: Point) -> Int {
    privateHelper(p.x + p.y)
}
"#,
    );
    let sum1 = v1
        .emit_module_summary(v1.package.root_module, SupportedTarget::MacOsArm64)
        .unwrap();
    let json = sum1.to_json().unwrap();
    let parsed = ModuleSummary::from_json(&json).unwrap();
    assert_eq!(sum1, parsed);
    assert!(
        parsed
            .verify_compatibility(SupportedTarget::MacOsArm64)
            .is_ok()
    );
    // Mismatched target must be rejected!
    assert!(
        parsed
            .verify_compatibility(SupportedTarget::LinuxX64)
            .is_err()
    );

    // Tampered fingerprint must be rejected!
    let mut tampered = parsed.clone();
    tampered.identity.fingerprint ^= 1;
    assert!(
        tampered
            .verify_compatibility(SupportedTarget::MacOsArm64)
            .is_err()
    );

    // Editing a private function body with unchanged public interface/effects leaves fingerprint IDENTICAL!
    let v2 = assert_ok(
        r#"
pub struct Point {
    pub let x: Int
    pub let y: Int
}

func privateHelper(_ n: Int) -> Int { n + 2 }

pub func compute(_ p: Point) -> Int {
    privateHelper(p.x + p.y)
}
"#,
    );
    let sum2 = v2
        .emit_module_summary(v2.package.root_module, SupportedTarget::MacOsArm64)
        .unwrap();
    assert!(!sum2.invalidates_downstream(&sum1));

    // Changing private helper to PARK (`print`) changes `compute`'s exported `ExitEffectSummary`
    // -> MUST invalidate downstream callers!
    let v3 = assert_ok(
        r#"
pub struct Point {
    pub let x: Int
    pub let y: Int
}

func privateHelper(_ n: Int) -> Int {
    print(n)
    return n + 1
}

pub func compute(_ p: Point) -> Int {
    privateHelper(p.x + p.y)
}
"#,
    );
    let sum3 = v3
        .emit_module_summary(v3.package.root_module, SupportedTarget::MacOsArm64)
        .unwrap();
    assert!(sum3.invalidates_downstream(&sum1));

    // Separate compilation: downstream module importing `sum3` via `.meta` -> `ExternalModuleSummary`
    // MUST reject calling `main.compute` inside `onExit:`!
    let ext = sum3.to_external_module_summary();
    let mut renamed_ext = ext;
    renamed_ext.module_name = "lib".to_string();
    let client = ModuleInput {
        name: "client".to_string(),
        package_name: None,
        files: vec![(
            "client.finch".to_string(),
            r#"
import lib
func bad(_ p: lib.Point) {
    scoped {
        assert(true)
    } onExit: {
        let _ = lib.compute(p)
    }
}
"#
            .to_string(),
        )],
    };
    let out = check_package(
        &PackageInput {
            package_name: "client_pkg".to_string(),
            root_module_name: "client".to_string(),
            modules: vec![client],
            external_modules: vec![renamed_ext],
            packed_modules: Vec::new(),
        },
        SemaConfig::default(),
    );
    assert!(
        !out.is_ok(),
        "separately compiled parking helper imported via `.meta` must be rejected in `onExit:`!"
    );
}

#[test]
fn drop_requires_acyclic_storage_for_every_matching_specialization() {
    // The class declaration has no edge for T. The impl supplies the missing
    // edge, including through another generic type's enum payload.
    assert_reject(
        r#"
class Link { var next: Link? = nil }
class Box<T> { let value: T }
impl Drop for Box<Link> { func drop() {} }
"#,
        "strong reference cycle",
    );
    assert_reject(
        r#"
class Link { var next: Link? = nil }
enum Entry<T> { case item(T) }
class Box<T> { let value: T }
impl Drop for Box<Entry<Link>> { func drop() {} }
"#,
        "strong reference cycle",
    );
    for erased in ["() -> Int", "any Readable"] {
        assert_reject(
            &format!(
                "trait Readable {{ func read() -> Int }}
                 class Box<T> {{ let value: T }}
                 impl Drop for Box<{erased}> {{ func drop() {{}} }}"
            ),
            "strong reference cycle",
        );
    }
    // A generic impl must prove this for all its substitutions. A trait
    // bound such as Hashable makes no promise about ownership cycles.
    for params in ["T", "T: Hashable"] {
        assert_reject(
            &format!(
                "class Box<T> {{ let value: T }}
                 impl<{params}> Drop for Box<T> {{ func drop() {{}} }}"
            ),
            "concrete specialization",
        );
    }
}

#[test]
fn drop_uses_stored_types_and_ignores_phantom_and_weak_edges() {
    assert_ok(
        r#"
class Link { weak var next: Link? = nil }
class Box<T> { let value: T }
impl Drop for Box<Int> { func drop() {} }
impl Drop for Box<Link> { func drop() {} }
impl Drop for Box<Box<Int>> { func drop() {} }
struct Wrap<T> { let wrapped: Box<T> }
impl Drop for Box<Wrap<Int>> { func drop() {} }

class Ring { var next: Ring? = nil }
class Tag<T> { let id: Int }
impl<T> Drop for Tag<T> { func drop() {} }
class Owner { let tag: Tag<Ring> }
impl Drop for Owner { func drop() {} }

trait Source {
    associatedtype Item
    func get() -> Self.Item
}
class Slot<S: Source> { let value: S.Item }
impl<S: Source> Drop for Slot<S> where S.Item == Int {
    func drop() {}
}
"#,
    );
}

#[test]
fn exit_collection_teardown_follows_specialized_drop_and_stored_payloads() {
    let source = |element: &str| {
        format!(
            r#"
class Ticket<T> {{ let number: Int }}
impl Drop for Ticket<Int> {{ func drop() {{}} }}
class Key<T> {{ let number: Int }}
impl<T: Hashable> Drop for Key<T> {{ func drop() {{}} }}
struct Wrapper<T> {{ let value: T }}
enum Entry<T> {{ case item(T) }}
class Holder<T> {{ let value: T }}
class Shelf {{ var items: [{element}] = [] }}
func clear(_ shelf: Shelf) {{
    scoped {{ print("working") }} onExit: {{ shelf.items = [] }}
}}
"#
        )
    };
    for element in [
        "Ticket<String>",
        "Wrapper<Ticket<String>>",
        "Key<Ticket<String>>",
    ] {
        assert_ok(&source(element));
    }
    for element in [
        "Ticket<Int>",
        "Key<Int>",
        "Wrapper<Ticket<Int>>",
        "Entry<Ticket<Int>>",
        "Holder<Ticket<Int>>",
        "Wrapper<Wrapper<Ticket<Int>>>",
        "(Wrapper<Ticket<String>>, Wrapper<Ticket<Int>>)",
    ] {
        assert_reject(&source(element), "unbounded `Drop` teardown");
    }
}

#[test]
fn exit_collection_reads_are_safe_but_generic_replacement_needs_a_proof() {
    // No element is released by inspecting the count, even when T has Drop.
    assert_ok(
        r#"
class Reservation { var active: Bool }
impl Drop for Reservation { func drop() { self.active = false } }
func inspect<T>(_ items: [T]) {
    scoped { print("body") } onExit: { _ = items.count }
}
func main() { inspect([Reservation(active: true)]) }
"#,
    );
    // The caller can supply a class with a hook for T. Overwriting the
    // last reference to this shelf's array could run every element's hook.
    assert_reject(
        r#"
class Reservation { var active: Bool }
impl Drop for Reservation { func drop() { self.active = false } }
class Shelf<T> { var items: [T] }
func clear<T>(_ shelf: Shelf<T>) {
    scoped { print("body") } onExit: { shelf.items = [] }
}
func main() { clear(Shelf(items: [Reservation(active: true)])) }
"#,
        "unbounded `Drop` teardown",
    );
    // A where equality can supply exactly the missing proof.
    assert_ok(
        r#"
trait Source {
    associatedtype Item
    func get() -> Self.Item
}
class Shelf<S: Source> { var items: [S.Item] }
func clear<S: Source>(_ shelf: Shelf<S>) where S.Item == Int {
    scoped { print("body") } onExit: { shelf.items = [] }
}
"#,
    );
}

#[test]
fn exit_checks_erased_values_and_captured_owners_in_collections() {
    let declarations = r#"
trait Reader { func read() -> Int }
class Ticket { let number: Int }
impl Reader for Ticket { func read() -> Int { self.number } }
impl Drop for Ticket { func drop() {} }
func readInt() -> Int { 1 }
func callback(_ ticket: Ticket) -> () -> Int { { ticket.number } }
"#;
    for example in [
        r#"
class Shelf { var items: [any Reader] }
func clear(_ shelf: Shelf) {
    scoped { print("body") } onExit: { shelf.items = [] }
}
func main() { clear(Shelf(items: [Ticket(number: 1)])) }
"#,
        r#"
class Shelf { var items: [() -> Int] }
func clear(_ shelf: Shelf) {
    scoped { print("body") } onExit: { shelf.items = [] }
}
func main() { clear(Shelf(items: [callback(Ticket(number: 2))])) }
"#,
        r#"
func clear(_ ticket: Ticket) {
    var items: [() -> Int] = [readInt]
    scoped { items[0] = { ticket.number } } onExit: { items = [] }
}
"#,
        r#"
func clear(_ ticket: Ticket) {
    var items: [() -> Int] = [readInt]
    scoped { items = [{ ticket.number }] } onExit: { items = [] }
}
"#,
    ] {
        assert_reject(
            &format!("{declarations}{example}"),
            "unbounded `Drop` teardown",
        );
    }
    assert_ok(&format!(
        r#"{declarations}
struct Plain {{ let value: Int }}
impl Reader for Plain {{ func read() -> Int {{ self.value }} }}
func clear(_ value: Int, _ input: [any Reader], _ work: [() -> Int]) {{
    var functions: [() -> Int] = [readInt, {{ 1 }}, {{ value }}]
    var readers: [any Reader] = [Plain(value: value)]
    scoped {{ print("body") }} onExit: {{
        _ = input.count
        _ = work.count
        functions = []
        readers = []
    }}
}}
"#
    ));
}

#[test]
fn exit_overwriting_a_generic_or_opaque_value_can_release_a_whole_collection() {
    let declarations = r#"
class Ticket { let number: Int }
impl Drop for Ticket { func drop() {} }
class Shelf<T> { var item: T }
trait Reader { func count() -> Int }
struct Batch { let items: [Ticket] }
impl Reader for Batch { func count() -> Int { self.items.count } }
func readInt() -> Int { 1 }
"#;
    for example in [
        r#"
func replace<T>(_ shelf: Shelf<T>, with value: T) {
    scoped {} onExit: { shelf.item = value }
}
func main() {
    let shelf = Shelf(item: [Ticket(number: 1)])
    let empty: [Ticket] = []
    replace(shelf, with: empty)
}
"#,
        r#"
func clear(_ shelf: Shelf<any Reader>) {
    scoped {} onExit: { shelf.item = Batch(items: []) }
}
"#,
        r#"
func clear(_ shelf: Shelf<() -> Int>) {
    scoped {} onExit: { shelf.item = readInt }
}
"#,
        r#"
func clear(_ owned: [Ticket]) {
    var count: () -> Int = readInt
    scoped { count = { owned.count } } onExit: { count = readInt }
}
"#,
    ] {
        assert_reject(
            &format!("{declarations}{example}"),
            "unbounded `Drop` teardown",
        );
    }
    // One captured ticket can run one hook. A phantom type argument
    // has no stored owners, even when the argument is a collection.
    assert_ok(&format!(
        r#"{declarations}
struct Tag<T> {{ let id: Int }}
func clear(_ ticket: Ticket, _ shelf: Shelf<Tag<[Ticket]>>) {{
    var read: () -> Int = {{ ticket.number }}
    scoped {{ print(read()) }} onExit: {{
        read = readInt
        shelf.item = Tag<[Ticket]>(id: 0)
    }}
}}
"#
    ));
}

#[test]
fn exit_tracks_optional_callbacks_aliases_and_recursively_owned_hooks() {
    let decls = r#"
class Ticket { let number: Int }
impl Drop for Ticket { func drop() {} }
class Node<T> { let value: T
    let next: Node<T>?
}
class Queue<T> { var head: Node<T>? }
func zero() -> Int { 0 }
"#;
    assert_ok(&format!(
        r#"{decls}
func clear(_ queue: Queue<Int>, _ ticket: Ticket) {{
    let saved = zero
    var task: () -> Int = saved
    var optional: (() -> Int)? = .some(saved)
    let one = {{ ticket.number }}
    var other = one
    scoped {{ print(task()) }} onExit: {{
        task = zero
        optional = nil
        other = saved
        queue.head = nil
    }}
}}
"#
    ));
    for program in [
        r#"
func clear(_ queue: Queue<Ticket>) {
    scoped {} onExit: { queue.head = nil }
}
"#,
        r#"
func clear(_ head: Node<Ticket>) {
    let saved = { head.value.number }
    var task: (() -> Int)? = .some(saved)
    scoped {} onExit: { task = nil }
}
"#,
        r#"
func clear(_ ticket: Ticket) {
    let one = { ticket.number }
    var tasks: [() -> Int] = [one]
    scoped {} onExit: { tasks = [] }
}
"#,
    ] {
        assert_reject(&format!("{decls}{program}"), "unbounded `Drop` teardown");
    }
}

#[test]
fn exit_overwriting_a_wrapper_follows_its_stored_collections() {
    let declarations = r#"
class Ticket { let number: Int }
impl Drop for Ticket { func drop() {} }
struct Batch<T> { let items: [T] }
class Shelf { var batch: Batch<Ticket> }
"#;
    assert_reject(
        &format!(
            r#"{declarations}
func clear(_ shelf: Shelf) {{
    scoped {{ print("body") }} onExit: {{ shelf.batch = Batch<Ticket>(items: []) }}
}}
"#
        ),
        "unbounded `Drop` teardown",
    );
    // Neither replacing a single Ticket nor replacing an array of Int
    // through the same wrapper can run unbounded user cleanup.
    assert_ok(&format!(
        r#"{declarations}
class Safe {{ var batch: Batch<Int>
    var ticket: Ticket?
}}
func clear(_ shelf: Safe) {{
    scoped {{ print("body") }} onExit: {{
        shelf.batch = Batch<Int>(items: [])
        shelf.ticket = nil
    }}
}}
"#
    ));
}

/// Regression: `ty_has_drop` must not recurse forever on recursive nominal types
/// (`[TomlValue]`, `[Asn1Value]`) when checking assignments for implicit `Drop` teardown.
#[test]
fn reassigning_recursive_enum_collections_terminates() {
    assert_ok(
        r#"
enum Value {
    case number(Int)
    case list([Value])
    case table([(String, Value)])
}
struct Node {
    var children: [Node]
}
struct Holder {
    var items: [Value]
}
func rebuild() -> Int {
    var items: [Value] = [.number(1), .list([.number(2)])]
    items = [.table([("k", .number(3))])]
    var nodes: [Node] = [Node(children: [])]
    nodes = [Node(children: [Node(children: [])])]
    var holder = Holder(items: items)
    holder.items = []
    return items.count + nodes.count + holder.items.count
}
func main() { print(rebuild()) }
"#,
    );

    // A recursive enum that genuinely reaches a `Drop` class is still rejected
    // when its collection is overwritten inside `onExit`.
    assert_reject(
        r#"
class Subscription { var active: Bool }
impl Drop for Subscription {
    func drop() { self.active = false }
}
enum Tree {
    case leaf(Subscription)
    case branch([Tree])
}
func bad(_ trees: [Tree]) {
    var list = trees
    scoped {
        assert(true)
    } onExit: {
        list = []
    }
}
"#,
        "unbounded `Drop` teardown",
    );
}

#[test]
fn recursive_component_has_one_direct_witness_per_function() {
    let count = 96;
    let source = (0..count)
        .map(|i| format!("func f{i}() -> Int {{ f{}() }}\n", (i + 1) % count))
        .collect::<String>();
    let output = assert_ok(&source);
    let package = &output.package;
    let module = &package.modules[&package.root_module];
    assert_eq!(module.functions.len(), count);
    for f in &module.functions {
        let effects = &package.exit_summaries[&f.def_id];
        assert!(effects.unbounded_work);
        assert_eq!(effects.reasons.len(), 1);
        let reason = &effects.reasons[0];
        assert_eq!(reason.kind, finch_sema::ExitViolationKind::Recursion);
        assert_eq!(reason.call_chain, [f.name.as_str()]);
        assert!(reason.detail.contains(&format!("`{}`", f.name)));
    }
}

#[test]
fn exit_diagnostic_takes_the_shorter_path_to_the_same_effect() {
    let out = assert_ok(
        r#"
func root() { detour()
    direct() }
func detour() { extra() }
func extra() { leaf() }
func direct() { leaf() }
func leaf() { print(1) }
"#,
    );
    let package = &out.package;
    let module = &package.modules[&package.root_module];
    let root = module
        .functions
        .iter()
        .find(|f| f.name == "root")
        .map(|f| f.def_id);
    let effects = root.and_then(|id| package.exit_summaries.get(&id));
    assert!(
        effects.is_some_and(|sum| sum.reasons.iter().any(|reason| reason
            .call_chain
            .iter()
            .map(String::as_str)
            .take(3)
            .eq(["root", "direct", "leaf"]))),
        "{effects:?}"
    );
}

#[test]
fn cleanup_sites_are_checked_inside_conditions_and_collection_literals() {
    for body in [
        "if scoped({ true }, onExit: { print(1) }) { print(2) }",
        "let values = [scoped({ true }, onExit: { print(1) })]",
        "let values = [1: scoped({ true }, onExit: { print(1) })]",
        "let values = (1, scoped({ true }, onExit: { print(1) }))",
        "var values = [1]\n values[scoped({ 0 }, onExit: { print(1) })] = 3",
    ] {
        assert_reject(
            &format!("func main() {{ {body} }}"),
            "onExit action can suspend/park",
        );
    }
}

#[test]
fn indirect_cleanup_follows_the_resolved_overload_across_helpers() {
    let safe = "func cleanup(done value: Int) { let _ = value }";
    let parks = "func cleanup(busy value: Int) { print(value) }";
    let program = r#"
func runIt(_ run: (() -> Void, () -> Void) -> Void) {
    let local = run
    local({ print(1) }, { cleanup(LABEL: 2) })
}
func forward(_ body: (() -> Void, () -> Void) -> Void) {
    runIt(body)
}
func main() {
    let plain: (() -> Void, () -> Void) -> Void = scoped(_:onExit:)
    forward(plain)
}
"#;
    for defs in [format!("{safe}\n{parks}"), format!("{parks}\n{safe}")] {
        let source = format!("{defs}\n{program}");
        assert_ok(&source.replace("LABEL", "done"));
        assert_reject(
            &source.replace("LABEL", "busy"),
            "onExit action can suspend/park",
        );
    }
}

#[test]
fn cleanup_allows_scalar_conversion_but_checks_its_input() {
    assert_ok("func main() { scoped { } onExit: { let _ = UInt8(exactly: 4) } }");
    assert_reject(
        "func noisy() -> Int { print(42)\n return 1 }\nfunc main() { scoped { } onExit: { let _ = UInt8(exactly: noisy()) } }",
        "onExit action can suspend/park",
    );
}

#[test]
fn cleanup_follows_comparison_implementations_by_identity() {
    let source = r#"
import tasks
import time
struct Ticket { let id: Int }
impl Equatable for Ticket {
    func equals(_ other: Ticket) -> Bool {
        return self.id == other.id
    }
}
impl Comparable for Ticket {
    func compare(to other: Ticket) -> Ordering {
        tasks.sleep(time.Duration.milliseconds(1))
        return .equal
    }
}
func run(_ a: Ticket, _ b: Ticket) {
    scoped {} onExit: { ACTION }
}
"#;
    assert_ok(&source.replace("ACTION", "_ = a == b"));
    assert_ok(&source.replace("ACTION", "_ = [a, b].sorted(by: { x, y in x.id < y.id })"));
    for action in [
        "_ = a < b",
        "_ = a <= b",
        "_ = a > b",
        "_ = a >= b",
        "_ = a.compare(to: b)",
        "_ = [a, b].sorted()",
        "_ = [a, b].sorted(by: { x, y in x < y })",
        "_ = [a].contains(where: { x in x < b })",
        r#"let text = f"before: {a < b}""#,
        "var ids = [0]; ids[if a < b { 0 } else { 0 }] = 1",
    ] {
        assert_reject(
            &source.replace("ACTION", action),
            "onExit action can suspend/park",
        );
    }

    // A different method with the same spelling must not affect the witness.
    let safe = source.replace("tasks.sleep(time.Duration.milliseconds(1))", "").replace(
        "func run(",
        "impl Ticket { func compare(against other: Ticket) -> Ordering { print(1); return .equal } }\nfunc run(",
    );
    assert_ok(&safe.replace("ACTION", "_ = a < b"));
}

#[test]
fn cleanup_follows_equality_through_derived_fields_and_payloads() {
    let source = r#"
struct Slow { let id: Int }
impl Equatable for Slow {
    func equals(_ other: Slow) -> Bool { print(self.id); return true }
}
struct Pair<T: Equatable>: Equatable {
    let first: T
    let second: T
}
enum Receipt: Equatable {
    case ready(Pair<Slow>?)
    case waiting
}
func run(_ a: Slow, _ b: Slow, _ x: Receipt, _ y: Receipt, _ maybe: Slow?, _ result: Result<Int, Slow>) {
    scoped {} onExit: { ACTION }
}
"#;
    for action in [
        "_ = a != b",
        "_ = x == y",
        "_ = x.equals(y)",
        "_ = maybe == .some(b)",
        "_ = result != .err(b)",
        "_ = (a, x) != (b, y)",
        "_ = [x] == [y]",
        "_ = [x].equals([y])",
        "_ = [a].contains(b)",
        "_ = [a].firstIndex(of: b)",
        "_ = [a].splitLast(separator: b)",
    ] {
        assert_reject(
            &source.replace("ACTION", action),
            "onExit action can suspend/park",
        );
    }
    for action in [
        "_ = maybe != nil",
        "_ = nil == maybe",
        "_ = maybe.isSome",
        "_ = result.isErr",
        "_ = [a.id].equals([b.id])",
    ] {
        assert_ok(&source.replace("ACTION", action));
    }
    assert_ok(
        r#"
func tags<T>(_ value: T?, _ result: Result<T, T>) {
    scoped {} onExit: {
        _ = value == nil
        _ = value.isNone
        _ = result.isOk
    }
}
"#,
    );
    assert_ok(
        &source
            .replace("print(self.id); ", "")
            .replace("ACTION", "_ = x == y"),
    );
}

#[test]
fn implicit_comparisons_obey_transitive_drop_and_recursion_checks() {
    assert_reject(
        r#"
struct Code { let value: Int }
impl Equatable for Code {
    func equals(_ other: Code) -> Bool { print(self.value); return true }
}
func same(_ a: Code, _ b: Code) -> Bool { a == b }
class Owner { let code: Code }
impl Drop for Owner {
    func drop() { _ = same(self.code, self.code) }
}
"#,
        "Drop.drop action can suspend/park",
    );

    for (bound, op) in [("Equatable", "=="), ("Comparable", "<")] {
        assert_reject(
            &format!(
                "func check<T: {bound}>(_ a: T, _ b: T) {{ scoped {{}} onExit: {{ _ = a {op} b }} }}"
            ),
            "unverified target",
        );
    }
    assert_reject(
        r#"
enum Branch: Equatable { case children([Branch]); case leaf }
func run(_ a: Branch, _ b: Branch) {
    scoped {} onExit: { _ = a == b }
}
"#,
        "without a proven bound",
    );

    // Nested concrete specializations are finite, even if the name repeats.
    assert_ok(
        r#"
struct Box<T: Equatable>: Equatable { let item: T }
func run(_ a: Box<Box<Int>>, _ b: Box<Box<Int>>) {
    scoped {} onExit: { _ = a == b }
}
"#,
    );
}

/// A synthesized method has no body of its own. What it does depends on the
/// encoder, decoder or visitor that the call passes.
#[test]
fn cleanup_follows_a_synthesized_codec_into_its_format() {
    let program = r#"
struct Bird: Encode, Decode { let name: String }
class Format {}
impl Encoder for Format {
    func beginRecord(_ name: String) -> Result<Void, EncodeError> { BEGIN return .ok(()) }
    func field<T: Encode>(_ name: String, value: T) -> Result<Void, EncodeError> { WRITE return .ok(()) }
    func endRecord() -> Result<Void, EncodeError> { END return .ok(()) }
    func beginList(count: Int) -> Result<Void, EncodeError> { .ok(()) }
    func item<T: Encode>(_ value: T) -> Result<Void, EncodeError> { .ok(()) }
    func endList() -> Result<Void, EncodeError> { .ok(()) }
    func integer(_ value: Int) -> Result<Void, EncodeError> { .ok(()) }
    func string(_ value: String) -> Result<Void, EncodeError> { .ok(()) }
    func boolean(_ value: Bool) -> Result<Void, EncodeError> { .ok(()) }
    func float(_ value: Float64) -> Result<Void, EncodeError> { .ok(()) }
    func null() -> Result<Void, EncodeError> { .ok(()) }
}
impl Decoder for Format {
    func record(_ name: String) -> Result<Format, DecodeError> { RECORD return .ok(self) }
    func list() -> Result<Never, DecodeError> { .err(.invalidValue("Array")) }
    func integer() -> Result<Int, DecodeError> { .ok(0) }
    func string() -> Result<String, DecodeError> { .ok("") }
    func boolean() -> Result<Bool, DecodeError> { .ok(false) }
    func float() -> Result<Float64, DecodeError> { .ok(0.0) }
    func optional<T: Decode>() -> Result<T?, DecodeError> { .ok(nil) }
}
impl RecordDecoder for Format {
    func field<T: Decode>(_ name: String) -> Result<Field<T>, DecodeError> { READ return .ok(.missing) }
    func keys() -> [String] { [] }
}
impl FieldVisitor for Format {
    func field<T: Decode>(_ name: String, hasDefault: Bool) { VISIT }
}
func run(_ bird: Bird, _ format: Format) {
    scoped {} onExit: { ACTION }
}
"#;
    let encode = "_ = bird.encode(to: format)";
    let decode = "let read: Result<Bird, DecodeError> = Bird.decode(from: format); _ = read";
    let visit = "_ = Bird.visitFields(format)";
    let places = [
        ("BEGIN", encode),
        ("WRITE", encode),
        ("END", encode),
        ("RECORD", decode),
        ("READ", decode),
        ("VISIT", visit),
    ];
    let waits_in = |slow: &str| {
        places
            .iter()
            .fold(program.to_owned(), |source, (place, _)| {
                source.replace(place, if *place == slow { "print(1);" } else { "" })
            })
    };
    let quiet = waits_in("nowhere");
    for action in [encode, decode, visit] {
        assert_ok(&quiet.replace("ACTION", action));
        for (place, used_by) in places {
            let source = waits_in(place).replace("ACTION", action);
            if used_by == action {
                assert_reject(&source, "onExit action can suspend/park");
            } else {
                assert_ok(&source);
            }
        }
    }
}

#[test]
fn cleanup_checks_hashing_and_collision_equality_only_when_used() {
    let program = r#"
struct Key { let id: Int }
impl Equatable for Key {
    func equals(_ other: Key) -> Bool { EQUAL return self.id == other.id }
}
impl Hashable for Key {
    func hash(into h: Hasher) { HASH h.combine(0) }
}
func run(_ k: Key, _ d: [Key: Int], _ s: Set<Key>, _ keys: [Key]) {
    scoped {} onExit: { ACTION }
}
"#;
    let slow_hash = program.replace("HASH", "print(1);").replace("EQUAL", "");
    let slow_equals = program.replace("EQUAL", "print(1);").replace("HASH", "");
    let fast = program.replace("HASH", "").replace("EQUAL", "");
    let lookup = [
        "_ = d[k]",
        "var copy = d; copy[k] = 3",
        "_ = d == d",
        "_ = s != s",
        "_ = [k: 1, k: 2]",
        "_ = Set.from(keys)",
        "_ = d.containsKey(k)",
        "_ = d.get(k, default: 1)",
        "_ = d.removing(k)",
        "_ = d.inserting(1, forKey: k)",
        "_ = d.merging(d)",
        "_ = d.mapValues { v in v + 1 }",
        "_ = d.filter { key, v in true }",
        "_ = keys.map { key in d[key] }",
        "_ = keys.reduce(0) { acc, key in acc + d.get(key, default: 0) }",
        "_ = \"abc\".map { c in d[k] }",
        "let maybe: Key? = .some(k); _ = maybe.andThen { key in d[key] }",
        "let result: Result<Key, Int> = .ok(k); _ = result.map { key in d[key] }",
        "_ = s.contains(k)",
        "_ = s.inserting(k)",
        "_ = s.removing(k)",
        "_ = s.union(s)",
        "_ = s.intersection(s)",
        "_ = s.subtracting(s)",
        "_ = s.symmetricDifference(s)",
        "_ = s.isSubset(of: s)",
        "_ = s.isSuperset(of: s)",
        "_ = s.isDisjoint(with: s)",
    ];
    assert_ok(&fast.replace("ACTION", &lookup.join("\n")));
    for action in lookup {
        for source in [&slow_hash, &slow_equals] {
            assert_reject(
                &source.replace("ACTION", action),
                "onExit action can suspend/park",
            );
        }
    }
    // A first insertion cannot collide. Hashing a set traverses its elements
    // but doesn't do a membership lookup.
    for action in [
        "_ = [k: 1]",
        "_ = Set.from([k])",
        "let h = Hasher(); h.combine(k)",
        "let h = Hasher(); h.combine(s)",
    ] {
        assert_reject(
            &slow_hash.replace("ACTION", action),
            "onExit action can suspend/park",
        );
        assert_ok(&slow_equals.replace("ACTION", action));
    }
    assert_ok(&slow_hash.replace("ACTION", "_ = [1: k] == [1: k]"));
    // Appending a function stores it without invoking it.
    assert_ok(&slow_hash.replace(
        "ACTION",
        r#"
        let closures: [() -> Void] = []
        _ = closures.appending({ _ = d[k] })
    "#,
    ));
    assert_ok(
        &program
            .replace("EQUAL", "print(1);")
            .replace("HASH", "print(2);")
            .replace(
                "ACTION",
                r#"
        let empty: [Key: Int] = [:]
        _ = Set<Key>()
        _ = [1: k]
        _ = d.keys()
        _ = d.values()
        _ = d.count
        _ = s.toArray()
        _ = s.stream()
        "#,
            ),
    );
}

#[test]
fn cleanup_follows_nested_hash_witnesses_and_keeps_them_distinct_from_equality() {
    let program = r#"
struct Id { let value: Int }
impl Equatable for Id {
    func equals(_ other: Id) -> Bool { EQUAL return self.value == other.value }
}
impl Hashable for Id {
    func hash(into h: Hasher) { HASH h.combine(self.value) }
}
struct Wrap<T: Hashable>: Equatable, Hashable { let items: [T?] }
enum Key: Equatable, Hashable {
    case item(Wrap<Id>)
    case empty
}
func run(_ k: Key, _ d: [Key: Int]) {
    scoped {} onExit: { let h = Hasher(); ACTION }
}
"#;
    let slow = program.replace("HASH", "print(1);").replace("EQUAL", "");
    for action in [
        "_ = d[k]",
        "h.combine(k)",
        "k.hash(into: h)",
        "_ = k == k; h.combine(k)",
    ] {
        assert_reject(
            &slow.replace("ACTION", action),
            "onExit action can suspend/park",
        );
    }
    let slow = program.replace("EQUAL", "print(1);").replace("HASH", "");
    assert_ok(&slow.replace("ACTION", "h.combine(k)"));
    assert_reject(
        &slow.replace("ACTION", "h.combine(k); _ = k == k"),
        "onExit action can suspend/park",
    );
    assert_reject(
        "func run<T: Hashable>(_ k: T) { scoped {} onExit: { Hasher().combine(k) } }",
        "unverified target",
    );
    assert_reject(
        r#"
struct Key: Equatable { let value: Int }
impl Hashable for Key {
    func hash(into h: Hasher) { h.combine(self) }
}
func run(_ k: Key) { scoped {} onExit: { Hasher().combine(k) } }
"#,
        "without a proven bound",
    );
}

/// Compiles one module against the summaries of others and returns its own.
fn summary_of(
    name: &str,
    source: &str,
    external_modules: Vec<finch_sema::ExternalModuleSummary>,
) -> Option<finch_sema::ExternalModuleSummary> {
    let out = check_package(
        &PackageInput {
            package_name: name.to_string(),
            root_module_name: name.to_string(),
            modules: vec![ModuleInput {
                name: name.to_string(),
                package_name: Some(name.to_string()),
                files: vec![(format!("{name}.finch"), source.to_string())],
            }],
            external_modules,
            packed_modules: Vec::new(),
        },
        SemaConfig::default(),
    );
    assert!(out.is_ok(), "{:#?}", out.diagnostics.diagnostics());
    let target = SupportedTarget::MacOsArm64;
    let summary = out.emit_module_summary(out.package.root_module, target)?;
    let parsed = ModuleSummary::from_json(&summary.to_json().ok()?).ok()?;
    parsed.verify_compatibility(target).ok()?;
    Some(parsed.to_external_module_summary())
}

/// Two loaded modules each declare a trait `Shape`. A third module's summary
/// names the one it was compiled against, as a conformance and as a
/// supertrait, whichever of the two the checker loads first.
#[test]
fn a_summary_names_the_trait_of_the_module_it_was_compiled_against() {
    let alpha = summary_of(
        "alpha",
        "pub trait Shape { func sides() -> Int }\n",
        Vec::new(),
    )
    .unwrap();
    let beta = summary_of(
        "beta",
        "pub trait Shape { func corners() -> Int }\n",
        Vec::new(),
    )
    .unwrap();
    let gamma = summary_of(
        "gamma",
        r#"
import alpha
pub struct Tile { pub let edge: Int }
impl alpha.Shape for Tile {
    pub func sides() -> Int { return 4 }
}
pub trait Solid: alpha.Shape { func depth() -> Int }
pub func depthOf<T: Solid>(_ solid: T) -> Int { return solid.depth() }
pub func depthOfAny(_ solid: any Solid) -> Int { return solid.depth() }
"#,
        vec![alpha.clone()],
    )
    .unwrap();
    let check = |source: &str, externals: Vec<finch_sema::ExternalModuleSummary>| {
        check_package(
            &PackageInput {
                package_name: "client_pkg".to_string(),
                root_module_name: "client".to_string(),
                modules: vec![ModuleInput {
                    name: "client".to_string(),
                    package_name: None,
                    files: vec![("client.finch".to_string(), source.to_string())],
                }],
                external_modules: externals,
                packed_modules: Vec::new(),
            },
            SemaConfig::default(),
        )
    };
    let accepted = r#"
import alpha
import beta
import gamma
func sides<T: alpha.Shape>(_ shape: T) -> Int { return shape.sides() }
func all<T: gamma.Solid>(_ solid: T) -> Int { return solid.sides() + solid.depth() }
struct Brick { let height: Int }
impl alpha.Shape for Brick {
    func sides() -> Int { return 6 }
}
impl gamma.Solid for Brick {
    func depth() -> Int { return self.height }
}
func main() {
    print(sides(gamma.Tile(edge: 1)))
    print(gamma.depthOf(Brick(height: 2)))
    print(gamma.depthOfAny(Brick(height: 3)))
}
"#;
    // A bound that the summary itself writes on its own trait is that trait:
    // `Tile` has `alpha.Shape` and no `gamma.Solid`.
    let own_bound = r#"
import alpha
import beta
import gamma
func main() { print(gamma.depthOf(gamma.Tile(edge: 1))) }
"#;
    let rejected = r#"
import alpha
import beta
import gamma
func corners<T: beta.Shape>(_ shape: T) -> Int { return shape.corners() }
func main() { print(corners(gamma.Tile(edge: 1))) }
"#;
    for externals in [
        vec![alpha.clone(), beta.clone(), gamma.clone()],
        vec![beta, alpha, gamma],
    ] {
        let out = check(accepted, externals.clone());
        assert!(out.is_ok(), "{:#?}", out.diagnostics.diagnostics());

        for (source, message, place) in [
            (
                rejected,
                "type `Tile` does not satisfy required bound `Shape` for parameter `T` of `corners(_:)`",
                "corners(gamma.Tile(edge: 1))",
            ),
            (
                own_bound,
                "type `Tile` does not satisfy required bound `Solid` for parameter `T` of `depthOf(_:)`",
                "gamma.depthOf(gamma.Tile(edge: 1))",
            ),
        ] {
            let out = check(source, externals.clone());
            let found: Vec<_> = out
                .diagnostics
                .diagnostics()
                .iter()
                .map(|d| {
                    let at = d.labels.first().map(|label| {
                        &source[label.span.start.0 as usize..label.span.end.0 as usize]
                    });
                    (d.code.as_ref().map(|c| c.0), d.message.as_str(), at)
                })
                .collect();
            assert_eq!(found, [(Some("E0368"), message, Some(place))]);
        }
    }
}
