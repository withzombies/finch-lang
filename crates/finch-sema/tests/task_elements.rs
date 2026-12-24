//! Which elements may enter a stage that runs on another task.
//!
//! A stage hands its elements to a task while the caller can still hold them.
//! The elements must be `Send`, and so must everything that produces them.

use finch_diagnostics::render_plain;
use finch_sema::check_source;

const TYPES: &str = r#"import streams
import time
class Box { var text: String }
struct Label { let text: String }
actor Counter { var n: Int }
func touch(_ b: Box) -> Int { b.text = "changed"; return 1 }
"#;

/// The code and the position of each error, and the rendered diagnostics.
fn errors(body: &str) -> (Vec<(String, usize, usize)>, String) {
    let source = format!("{TYPES}{body}");
    let out = check_source("elements.finch", &source);
    let mut rendered = String::new();
    let mut found = Vec::new();
    for diag in out.diagnostics.diagnostics() {
        let text = render_plain(&out.source_map, diag);
        let at = text
            .lines()
            .find_map(|line| line.trim().strip_prefix("--> "))
            .and_then(|line| {
                let mut parts = line.rsplitn(3, ':');
                let column = parts.next()?.parse().ok()?;
                let line = parts.next()?.parse::<usize>().ok()?;
                Some((line - TYPES.lines().count(), column))
            })
            .unwrap_or_default();
        let code = diag.code.map(|c| c.as_str().to_owned()).unwrap_or_default();
        found.push((code, at.0, at.1));
        rendered.push_str(&text);
    }
    (found, rendered)
}

#[track_caller]
fn accepts(body: &str) {
    let (found, rendered) = errors(body);
    assert!(found.is_empty(), "{body}\n{rendered}");
}

/// Every stage that gives its elements to another task, on a value `items`.
const STAGES: &[&str] = &[
    "items.parMap { b in 1 }",
    "items.parMapOrdered { b in 1 }",
    "items.parEach { b in }",
    "items.parReduce(identity: { 0 }, fold: { n, b in n + 1 }, merge: { a, b in a + b })",
    "items.buffer(capacity: 1)",
    "items.latest()",
    "items.stream().parMap { b in 1 }",
    "items.stream().parMapOrdered { b in 1 }",
    "items.stream().parEach { b in }",
    "items.stream().parReduce(identity: { 0 }, fold: { n, b in n + 1 }, merge: { a, b in a + b })",
    "items.stream().buffer(capacity: 1)",
    "items.stream().latest()",
    "items.stream().batched(size: 2, flushAfter: time.Duration.milliseconds(5))",
    "items.stream().batched(size: 2, flushAfter: time.Duration.zero())",
    "streams.merge(items, items)",
    "streams.merge([items, items])",
];

fn stage(element: &str, stage: &str) -> String {
    format!("func run(items: [{element}]) {{\n    let _ = {stage}\n}}\n")
}

#[test]
fn a_stage_refuses_an_element_that_belongs_to_one_task() {
    for call in STAGES {
        let (found, rendered) = errors(&stage("Box", call));
        // `merge` also needs sources that may cross, which is E0368.
        let expected = if call.starts_with("streams.merge") {
            found.iter().filter(|error| error.0 == "E0369").count()
        } else {
            found.len()
        };
        assert_eq!(expected, 1, "{call}\n{rendered}");
        let error = found
            .last()
            .map(|(code, line, column)| (code.as_str(), *line, *column));
        assert_eq!(error, Some(("E0369", 2, 13)), "{call}\n{rendered}");
        for part in [
            "`Box`) does not conform to `Send`",
            "class `Box` has mutable field `text`",
            "this field keeps it in one task",
            "or do this work in one task",
        ] {
            assert!(rendered.contains(part), "{call}: {part}\n{rendered}");
        }
    }
}

#[test]
fn a_stage_accepts_values_and_shareable_references() {
    for element in ["Int", "String", "Label", "Counter", "[Label]", "Label?"] {
        for call in STAGES {
            accepts(&stage(element, call));
        }
    }
}

#[test]
fn a_fallible_stage_names_the_parameter_that_cannot_cross() {
    for call in ["tryParMap", "tryParMapOrdered"] {
        let run = |element: &str| {
            errors(&format!(
                "func run(items: Stream<Result<{element}, Int>>) {{\n    \
                 let _ = items.{call} {{ b -> Result<Int, Int> in .ok(1) }}\n}}\n"
            ))
        };
        let (found, rendered) = run("Label");
        assert!(found.is_empty(), "{rendered}");
        let (found, rendered) = run("Box");
        assert_eq!(found, [("E0368".to_owned(), 2, 13)], "{rendered}");
        assert!(rendered.contains("has mutable field `text`"), "{rendered}");
    }
}

#[test]
fn work_in_the_calling_task_accepts_every_element() {
    for call in [
        "items.map { b in touch(b) }",
        "items.stream().map { b in touch(b) }.toArray()",
        "items.stream().filter { b in touch(b) == 1 }.toArray()",
        "items.stream().batched(size: 2).toArray()",
        "streams.chain(items, items).toArray()",
        "streams.zip(items, items).toArray()",
    ] {
        accepts(&stage("Box", call));
    }
    accepts(
        "func run(items: [Box]) {\n    items.forEach { b in _ = touch(b) }\n    \
         for b in items.stream() { _ = touch(b) }\n}\n",
    );
}

#[test]
fn the_reason_names_the_path_to_the_field() {
    for (declaration, element, reason) in [
        ("", "[Box]", "class `Box` has mutable field `text`"),
        ("", "(Int, Box)", "class `Box` has mutable field `text`"),
        (
            "",
            "Result<Int, Box>",
            "class `Box` has mutable field `text`",
        ),
        (
            "struct Crate { let box: Box }",
            "Crate",
            "field `Crate.box`: class `Box` has mutable field `text`",
        ),
        (
            "struct Pair<T> { let value: T }",
            "Pair<Box>",
            "field `Pair.value`: class `Box` has mutable field `text`",
        ),
        (
            "enum Slot { case empty; case full(Box) }",
            "Slot",
            "class `Box` has mutable field `text`",
        ),
        (
            "struct Job { let run: (Int) -> Int }",
            "Job",
            "field `Job.run`: `(Int) -> Int` can capture values that it changes",
        ),
        (
            "trait Shape { func area() -> Int }",
            "any Shape",
            "the value behind `any Shape` may belong to one task",
        ),
    ] {
        let body = format!(
            "{declaration}\n{}",
            stage(element, "items.buffer(capacity: 1)")
        );
        let (found, rendered) = errors(&body);
        assert_eq!(
            found,
            [("E0369".to_owned(), 3, 13)],
            "{element}\n{rendered}"
        );
        assert!(rendered.contains(reason), "{element}\n{rendered}");
    }
}

#[test]
fn an_erased_value_can_promise_to_be_shareable() {
    accepts(&format!(
        "trait Shape {{ func area() -> Int }}\n{}",
        stage("any Shape & Send", "items.buffer(capacity: 1)")
    ));
}

#[test]
fn a_generic_function_states_the_bound_for_its_callers() {
    let forward = |bound: &str| {
        format!(
            "func each<T{bound}>(_ items: [T]) {{\n    items.parEach {{ item in }}\n}}\n\
             func run(items: [Box]) {{ each(items) }}\n"
        )
    };
    let (found, rendered) = errors(&forward(""));
    assert_eq!(found, [("E0369".to_owned(), 2, 5)], "{rendered}");
    assert!(
        rendered.contains("nothing requires `T` to be `Send`"),
        "{rendered}"
    );
    let (found, rendered) = errors(&forward(": Send"));
    assert_eq!(found, [("E0368".to_owned(), 4, 26)], "{rendered}");
    accepts(&forward(": Send").replace("[Box]", "[Label]"));
}

const COUNTDOWN: &str = r#"class Countdown { var left: Int }
impl Cursor for Countdown {
    func next() -> Int? {
        if self.left <= 0 { return nil }
        self.left -= 1
        return .some(self.left)
    }
}
"#;

/// The producer of a stage also runs its source and every earlier closure.
#[test]
fn a_stage_refuses_a_source_that_belongs_to_one_task() {
    let stages = [
        "buffer(capacity: 1)",
        "latest()",
        "batched(size: 2, flushAfter: time.Duration.milliseconds(5))",
        "parMap { n in n }",
        "parMapOrdered { n in n }",
        "parEach { n in }",
        "parReduce(identity: { 0 }, fold: { a, b in a + b }, merge: { a, b in a + b })",
    ];
    let sources = [
        "[1].stream().map { n in n + touch(box) }",
        "[1].stream().filter { n in touch(box) == n }",
        "streams.chain(cursor, cursor)",
        "streams.zip(cursor, [1]).map { pair in pair.0 }",
        "streams.chain([1], cursor).map { n in n + 1 }",
    ];
    for source in sources {
        for stage in stages {
            let body = format!(
                "{COUNTDOWN}func run(box: Box, cursor: Countdown) {{\n    \
                 let _ = {source}.{stage}\n}}\n"
            );
            let (found, rendered) = errors(&body);
            assert!(
                found
                    .iter()
                    .any(|(code, line, _)| code == "E0445" && *line == 10),
                "{source}.{stage}\n{rendered}"
            );
        }
    }
}

/// A stream value carries what its earlier closures captured. Storing it or
/// passing it on must not lose that.
#[test]
fn a_task_local_source_stays_visible_through_other_code() {
    const LOCAL: &str = "[1].stream().map { n in n + touch(box) }";
    for (name, declarations, body) in [
        (
            "returned",
            format!("func make(box: Box) -> Stream<Int> {{ {LOCAL} }}\n"),
            "let _ = make(box: box).buffer(capacity: 1)".to_owned(),
        ),
        (
            "argument",
            "func start(_ s: Stream<Int>) -> Stream<Int> { s.buffer(capacity: 1) }\n".to_owned(),
            format!("let _ = start({LOCAL})"),
        ),
        (
            "field",
            "struct Holder { let source: Stream<Int> }\n".to_owned(),
            format!("let h = Holder(source: {LOCAL})\n    let _ = h.source.latest()"),
        ),
        (
            "array",
            String::new(),
            format!("let all = [{LOCAL}]\n    let _ = all[0].buffer(capacity: 1)"),
        ),
        (
            "merged",
            String::new(),
            format!("let _ = streams.merge([{LOCAL}])"),
        ),
        (
            "variable",
            String::new(),
            format!("var s = [1].stream()\n    s = {LOCAL}\n    let _ = s.parMap {{ n in n }}"),
        ),
        (
            "nested",
            String::new(),
            format!(
                "let _ = streams.chain([1], {LOCAL}).filter {{ n in n > 0 }}.buffer(capacity: 1)"
            ),
        ),
    ] {
        let source = format!("{declarations}func run(box: Box) {{\n    {body}\n}}\n");
        let (found, rendered) = errors(&source);
        assert!(
            found
                .iter()
                .any(|(code, ..)| code == "E0445" || code == "E0421"),
            "{name}: {found:?}\n{source}\n{rendered}"
        );
    }
}

/// `ranges.stream` opens its sequence in the task that reads the stream.
#[test]
fn a_custom_sequence_must_be_shareable_itself() {
    let run = |field: &str| {
        format!(
            "import ranges\n{COUNTDOWN}struct Numbers {{ let start: {field} }}\n\
             impl Sequence for Numbers {{ func iter() -> Countdown {{ Countdown(left: 3) }} }}\n\
             func run(items: Numbers) {{\n    \
             let _ = ranges.stream(items).buffer(capacity: 1)\n}}\n"
        )
    };
    accepts(&run("Int"));
    let (found, rendered) = errors(&run("Box"));
    assert!(!found.is_empty(), "{rendered}");
}

/// Library functions wrap a source in another stream. A generator and a pulled
/// position belong to one task, and so does the first state of `unfold`.
#[test]
fn a_library_stream_keeps_the_limits_of_its_source() {
    let sources = [
        "iter.unfold(initial: box, next: { b -> (Int, Box)? in .some((touch(b), b)) })",
        "iter.streamFlatMap([1].stream(), { n -> [Int] in [n + touch(box)] })",
        "iter.streamTakeWhile([1].stream(), { n in n > touch(box) })",
        "streams.chain(pulled, pulled)",
    ];
    for source in sources {
        let run = |stage: &str| {
            format!(
                "import iter\nfunc run(box: Box) {{\n    var n = 0\n    \
                 let pulled = iter.pull {{ () -> Int? in\n        n += 1\n        return .some(n)\n    }}\n    \
                 let _ = {source}.{stage}\n    _ = pulled.next()\n}}\n"
            )
        };
        accepts(&run("batched(size: 2)"));
        for stage in [
            "buffer(capacity: 1)",
            "parMap { n in n }",
            "batched(size: 2, flushAfter: time.Duration.milliseconds(1))",
        ] {
            let (found, rendered) = errors(&run(stage));
            assert!(
                found
                    .iter()
                    .any(|(code, line, _)| code == "E0445" && *line == 8),
                "{source}.{stage}\n{rendered}"
            );
        }
    }
}

/// The body of a generic function cannot see that its source belongs to one
/// task. Two tasks once advanced such a cursor at the same time.
#[test]
fn a_generic_function_refuses_a_private_source_at_the_call() {
    let bodies = [
        "func run<S: Iterable>(_ s: S) where S.Item: Send { STAGE }",
        "struct Held<S: Iterable> { let s: S }\n\
         func run<S: Iterable>(_ h: Held<S>) where S.Item: Send { let s = h.s; STAGE }",
        "func inner<S: Iterable>(_ s: S) where S.Item: Send { STAGE }\n\
         func run<S: Iterable>(_ s: S) where S.Item: Send { inner(s) }",
        "struct Held<S: Iterable> { let s: S }\n\
         impl<S: Iterable> Held<S> where S.Item: Send { func run() { let s = self.s; STAGE } }",
    ];
    let stages = [
        "_ = iter.asStream(s).parMap { n in n }",
        "_ = streams.chain(s, s).parMap { n in n }",
        "_ = streams.zip(s, [1]).buffer(capacity: 1)",
    ];
    for body in bodies {
        for stage in stages {
            let run = |source: &str| {
                let call = if body.contains("self.s") {
                    format!("Held(s: {source}).run()")
                } else if body.contains("Held") {
                    format!("run(Held(s: {source}))")
                } else {
                    format!("run({source})")
                };
                let body = body.replace("STAGE", stage);
                format!("import iter\n{body}\nfunc main() {{ {call} }}\n")
            };
            for shared in ["[1, 2]", "\"ab\"", "1...2", "[1: 2]"] {
                accepts(&run(shared));
            }
            for private in ["[1, 2].iter()", "iter.pull { () -> Int? in nil }"] {
                let (found, rendered) = errors(&run(private));
                let codes: Vec<_> = found.iter().map(|(code, ..)| code.as_str()).collect();
                assert_eq!(codes, ["E0445"], "{body} {stage}\n{rendered}");
            }
        }
    }
    // Reading in the task of the caller stays free.
    let local = "_ = streams.chain(s, s).toArray()";
    accepts(&format!(
        "{}\nfunc main() {{ run([1, 2].iter()) }}\n",
        bodies[0].replace("STAGE", local)
    ));
}
