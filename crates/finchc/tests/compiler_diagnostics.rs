//! Check complete compiler processes. A stack overflow aborts the process
//! before an in-process harness has a chance to identify the offending edit.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
#[allow(dead_code)]
mod common;

use std::process::Command;
use std::time::Duration;

fn verify(source: &str, rejection: Option<(&str, &str)>) {
    let dir = tempfile::tempdir().expect("scratch directory");
    let input = dir.path().join("edit.finch");
    std::fs::write(&input, source).expect("write testcase");
    let output = common::try_run_bounded(
        Command::new(env!("CARGO_BIN_EXE_finchc"))
            .arg("dump-clif")
            .arg(input),
        Duration::from_secs(20),
    )
    .unwrap_or_else(|error| panic!("{error}\n{source}"));
    let error = String::from_utf8_lossy(&output.stderr);
    let expected = i32::from(rejection.is_some());
    assert_eq!(output.status.code(), Some(expected), "{source}\n{error}");
    assert!(
        !error.contains("error[E9") && !error.contains("panicked"),
        "{source}\n{error}"
    );
    if let Some((code, message)) = rejection {
        assert!(
            error.contains(code) && error.contains(message) && error.contains("edit.finch:"),
            "{source}\n{error}"
        );
        assert!(
            output.stdout.is_empty(),
            "emitted code after rejecting {source}"
        );
    }
}

#[test]
fn incomplete_expressions_are_diagnosed_before_lowering() {
    for source in [
        "func main() { let _ = 1 + _ }",
        "func main() { let _ = _(4) }",
        "func take(_ v:Int) {}\nfunc main() { take(_) }",
    ] {
        verify(source, Some(("E0107", "cannot be read")));
    }
    for source in [
        "func main() { let f = { y in y + 1 } }",
        "func main() { let _ = (3) { y in y + 1 } }",
    ] {
        verify(source, Some(("E0367", "closure parameter `y`")));
    }
    verify(
        "func main(){ let f: (Int) -> Int = { y in y + 1 }\n_ = f(3) }",
        None,
    );
}

#[test]
fn annotations_cannot_silently_leave_unbound_layouts() {
    for source in [
        "typealias Pair<T> = Result<Int,>\nfunc f()->Pair<String>{.ok(42)}",
        "typealias Pair<T> = Result<Int,T>\nfunc f()->Pair<>{.ok(42)}",
        "typealias Bad = Optional",
        "func f(_ x: Box) {}\nstruct Box<T> { let x: T }",
        "typealias Score = Int<String>",
        "typealias Bad = Result<Int, String, Bool>",
    ] {
        verify(
            &format!("{source}\nfunc main() {{}}"),
            Some(("E0367", "number of generic arguments")),
        );
    }
}

#[test]
fn alias_and_supertrait_cycles_report_the_declarations() {
    for source in [
        "typealias A = A",
        "typealias A = [A?]",
        "typealias A = B\ntypealias B = Result<Int, A>",
        "typealias A<T> = (T) -> B<T>\ntypealias B<U> = A<U>",
    ] {
        verify(
            &format!("{source}\nfunc main() {{}}"),
            Some(("E0375", "recursive type alias")),
        );
    }
    verify(
        "trait Root: Other { associatedtype Item }\ntrait Other: Root {}\nfunc useIt<T: Root>(_ v: T.Item) {}\nfunc main() {}",
        Some(("E0376", "cycle in supertraits")),
    );
    verify(
        "trait Loop: Loop {}\nfunc main() {}",
        Some(("E0376", "cycle in supertraits")),
    );
}

#[test]
fn aliases_expand_before_use_independent_of_declaration_order() {
    use std::fmt::Write;
    let mut program = String::new();
    for i in 0..512 {
        writeln!(program, "typealias T{i} = T{}", i + 1).expect("append");
    }
    program.push_str("typealias T512 = Int\nfunc main(){ let n: T0 = 7\nprint(n) }");
    verify(&program, None);
    verify(
        "typealias A = Box<Int>\ntypealias Box<A> = Result<A, String>\nfunc main() {let a:A = .ok(3)\nprint(a.isOk)}",
        None,
    );
}
