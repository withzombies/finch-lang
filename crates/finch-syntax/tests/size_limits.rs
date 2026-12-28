//! A file has at most 1,500 lines, and one function at most 800 statements
//! and `match` arms.

use finch_syntax::{DiagnosticBag, FileId, parse_source};

/// The text that each error points at, and its label.
fn errors(source: &str) -> Vec<(String, String)> {
    let mut bag = DiagnosticBag::new();
    parse_source(FileId::new(0), source, &mut bag);
    let describe = |d: &finch_syntax::Diagnostic| {
        let of_file = d.message.starts_with("a file");
        let code = if of_file { "E0132" } else { "E0131" };
        assert_eq!(d.code.map(|code| code.to_string()).as_deref(), Some(code));
        let at = d.primary_span().map(|span| source[span.range()].to_owned());
        let label = d.labels.first().and_then(|label| label.message.clone());
        (at.unwrap_or_default(), label.unwrap_or_default())
    };
    bag.diagnostics().iter().map(describe).collect()
}

fn rejects(source: &str, at: &str, count: usize) {
    let label = format!("this one has {count}, with its closures");
    assert_eq!(errors(source), [(at.to_owned(), label)]);
}

#[test]
fn the_error_points_at_the_name_of_a_function_with_one_statement_too_many() {
    let body = |count: usize| "f()\n".repeat(count);
    assert_eq!(errors(&format!("func long() {{ {} }}", body(800))), []);
    rejects(&format!("func long() {{ {} }}", body(801)), "long", 801);
    // Each function has a count of its own.
    let two = format!("func a() {{ {0} }}\nfunc b() {{ {0} }}", body(500));
    assert_eq!(errors(&two), []);
}

#[test]
fn arms_and_closures_count_for_the_function_around_them() {
    let arms: String = (0..800).map(|n| format!("case {n} => 1\n")).collect();
    rejects(
        &format!("func pick(_ n: Int) -> Int {{ match n {{ {arms} }} }}"),
        "pick",
        801,
    );
    // Each line is a statement, and the body of its closure is another one.
    let closures = "g({ 1 })\n".repeat(401);
    rejects(&format!("func all() {{ {closures} }}"), "all", 802);
}

#[test]
fn bodies_without_a_name_count_and_the_elements_of_a_literal_do_not() {
    let body = "f()\n".repeat(801);
    rejects(&format!("impl A {{ init() {{ {body} }} }}"), "", 801);
    let list = "1, ".repeat(20_000);
    assert_eq!(errors(&format!("func f() {{ let a = [{list}] }}")), []);
}

#[test]
fn the_error_for_a_file_points_at_its_first_line_too_many() {
    // A newline at the end does not start another line.
    for end in ["let last = 1", "let last = 1\n", "let last = 1\r\n"] {
        let fits = format!("{}{end}", "// note\n".repeat(1_499));
        assert_eq!(errors(&fits), []);
        let label = "line 1501 starts here, and the file has 1501".to_owned();
        let over = format!("\n{fits}");
        assert_eq!(errors(&over), [(String::new(), label)]);
    }
}
