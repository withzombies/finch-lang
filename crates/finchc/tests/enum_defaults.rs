//! Defaults of the values of an enum case.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::process::Command;
use std::time::Duration;

/// The same output from both profiles and the interpreter.
fn output(source: &str) -> String {
    let dir = tempfile::tempdir().expect("scratch directory");
    let input = dir.path().join("cases.finch");
    std::fs::write(&input, source).expect("write testcase");
    let mut shown = Vec::new();
    for args in [&["run"][..], &["run", "--release"], &["interpret"]] {
        let output = common::try_run_bounded(
            Command::new(env!("CARGO_BIN_EXE_finchc"))
                .args(args)
                .arg(&input),
            Duration::from_secs(120),
        )
        .unwrap();
        let error = String::from_utf8_lossy(&output.stderr);
        // The interpreter has no codecs and no shared constants.
        if args[0] == "interpret" && error.contains("unsupported in the MIR interpreter") {
            continue;
        }
        assert_eq!(output.status.code(), Some(0), "{args:?}\n{source}\n{error}");
        shown.push(String::from_utf8_lossy(&output.stdout).into_owned());
    }
    assert!(shown.windows(2).all(|w| w[0] == w[1]), "{shown:?}");
    shown.remove(0)
}

/// One error with `code` whose label covers `part`. Returns its text.
fn refused(source: &str, code: &str, part: &str) -> String {
    let checked = finch_sema::check_source("cases.finch", source);
    let errors = checked.diagnostics.diagnostics();
    assert_eq!(errors.len(), 1, "{source}\n{errors:#?}");
    let error = &errors[0];
    assert_eq!(
        error.code.map(|c| c.to_string()).as_deref(),
        Some(code),
        "{source}\n{errors:#?}"
    );
    let label = error.labels.first().expect("a label");
    assert_eq!(
        source.get(label.span.range()),
        Some(part),
        "{source}\n{error:#?}"
    );
    format!("{error:?}")
}

#[test]
fn values_can_be_omitted_like_arguments() {
    let shown = output(
        r#"
enum Border: Equatable, Debug {
    case none
    case line(width: Int = 1, color: String = "black")
    case dashed(Int, gap: Int = 2, [Int] = [4, 4])
}
enum Slot<T: Debug>: Debug { case filled(T, copies: [T] = []); case empty(T? = nil) }
func show(_ border: Border = .line()) -> String { f"{border!r}" }
func main() {
    print(show())
    print(show(.line(width: 3)))
    print(show(.line(color: "red")))
    print(show(Border.line()))
    print(show(.dashed(1)))
    print(show(.dashed(1, [9])))
    print(show(.dashed(1, gap: 5)))
    let a: Slot<String> = .filled("x")
    let b: Slot<Int> = .empty()
    print(f"{a!r} {Slot.filled(4)!r} {b!r} {Slot<Bool>.empty()!r}")
    let borders: [Border] = [.none, .line(), .line(width: 2)]
    print(borders == [.none, .line(width: 1, color: "black"), .line(width: 2, color: "black")])
    // A pattern names every value or none, as before.
    match borders[1] {
        case .line(let width, let color) => print(f"{width} {color}")
        case _ => print("other")
    }
}
"#,
    );
    assert_eq!(
        shown,
        "Border.line(1, \"black\")\n\
         Border.line(3, \"black\")\n\
         Border.line(1, \"red\")\n\
         Border.line(1, \"black\")\n\
         Border.dashed(1, 2, [4, 4])\n\
         Border.dashed(1, 2, [9])\n\
         Border.dashed(1, 5, [4, 4])\n\
         Slot.filled(\"x\", []) Slot.filled(4, []) Slot.empty(nil) Slot.empty(nil)\n\
         true\n\
         1 black\n"
    );
}

#[test]
fn defaults_can_use_other_defaults() {
    let shown = output(
        r#"
let wide = 4
enum Edge: Debug { case line(Int = wide, Style = Style()) }
struct Style: Debug { let shade: Shade = .gray(); let next: Shade? = .some(.gray(1)) }
enum Shade: Debug { case gray(Int = 40, of: Int = 100) }
func main() { print(f"{Edge.line()!r}") }
"#,
    );
    assert_eq!(
        shown,
        "Edge.line(4, Style(shade: Shade.gray(40, 100), next: some(Shade.gray(1, 100))))\n"
    );
}

#[test]
fn a_trailing_closure_and_arguments_follow_the_rules_of_calls() {
    let shown = output(
        r#"
enum Job { case run(times: Int = 2, (Int) -> Int); case stop }
func total(_ job: Job) -> Int {
    match job { case .run(let n, let f) => f(n) case .stop => 0 }
}
func main() {
    print(total(.run { x in x * 10 }))
    print(total(.run(times: 5) { x in x * 10 }))
}
"#,
    );
    assert_eq!(shown, "20\n50\n");
}

#[test]
fn missing_and_unknown_values_are_reported() {
    let types = "enum Border { case line(Int, width: Int = 1); case none }\n";
    for (body, code, part) in [
        ("let _ = Border.line()", "E0351", "Border.line()"),
        (
            "let _: Border = .line(1, hight: 2)",
            "E0236",
            ".line(1, hight: 2)",
        ),
    ] {
        let text = refused(&format!("{types}func main() {{ {body} }}\n"), code, part);
        if code == "E0236" {
            assert!(
                text.contains("expected `.line(Int, width: Int = ...)`"),
                "{text}"
            );
        }
    }
    // Without parentheses nothing says that a value is left out.
    let text = refused(
        "enum Border { case line(width: Int = 1) }\nfunc main() { let _: Border = .line }\n",
        "E0351",
        ".line",
    );
    assert!(text.contains(".line()"), "{text}");
}

#[test]
fn a_default_of_a_case_cannot_need_itself() {
    let text = refused(
        "enum List { case more(Int, [List] = [List.more(1)]) }",
        "E0302",
        "List.more(1)",
    );
    assert!(text.contains("value 2 of `.more`"), "{text}");
    let text = refused(
        "struct A { let b: B = .made() }\nenum B { case made(items: [A] = [A()]) }",
        "E0302",
        ".made()",
    );
    assert!(text.contains("needs this default again"), "{text}");
    let text = refused(
        "func now() -> Int { 1 }\nenum B { case made(at: Int = now()) }",
        "E0301",
        "now()",
    );
    assert!(text.contains("value `at` of `.made`"), "{text}");
}

#[test]
fn old_messages_get_the_defaults() {
    let shown = output(
        r#"
import json
enum Event: Encode, Decode, Equatable, Debug {
    case started(at: Int = 7, tags: [String] = ["new"])
    case moved(Int, speed: Int? = nil)
    case ended
}
func read(_ text: String) {
    let event: Result<Event, JsonError> = json.decode(text)
    match event {
        case .ok(let event) => {
            print(f"{event!r}")
            // Writing never leaves a value out.
            print(json.encode(event).unwrapOr("?"))
        }
        case .err(_) => print("refused")
    }
}
func main() {
    read("{\"case\":\"started\"}")
    read("{\"case\":\"started\",\"data\":{\"at\":1}}")
    read("{\"case\":\"started\",\"data\":{}}")
    read("{\"case\":\"started\",\"data\":null}")
    read("{\"case\":\"moved\"}")
    read("{\"case\":\"ended\"}")
}
"#,
    );
    let started = |at: i32, tag: &str| {
        format!(
            "Event.started({at}, [\"{tag}\"])\n\
             {{\"case\":\"started\",\"data\":{{\"at\":{at},\"tags\":[\"{tag}\"]}}}}\n"
        )
    };
    let (old, given) = (started(7, "new"), started(1, "new"));
    assert_eq!(
        shown,
        format!("{old}{given}{old}refused\nrefused\nEvent.ended\n{{\"case\":\"ended\"}}\n")
    );
}
