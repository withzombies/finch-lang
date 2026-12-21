//! Check the lifetime of actual Scope values, including inside aggregates.
use finch_diagnostics::render_plain;
use finch_sema::check_source;

fn check(source: &str, escapes: bool) {
    let out = check_source("supervisor.finch", source);
    let diagnostics = out.diagnostics.diagnostics();
    let rendered: String = diagnostics
        .iter()
        .map(|d| render_plain(&out.source_map, d))
        .collect();
    if escapes {
        assert!(
            diagnostics
                .iter()
                .any(|d| d.code.is_some_and(|c| c.as_str() == "E0420")),
            "expected E0420 for\n{source}\n{rendered}"
        );
    } else {
        assert!(
            out.is_ok(),
            "unexpected rejection for\n{source}\n{rendered}"
        );
    }
}

#[test]
fn supervisor_cannot_escape_via_aggregates_helpers_or_stored_callbacks() {
    for body in [
        "[s]",
        "[0: [s]]",
        "[s].stream()",
        "[s].iter()",
        "(s, 2)",
        "Group(supervisor: s)",
        "Saved(supervisor: s)",
        "Envelope.active(s)",
        "Holder(value: Holder(value: s))",
        "let maybe: Scope? = .some(s)\nreturn maybe",
        "relay(s)",
        "let saved = { count(s) }\nreturn saved",
        "let all = [s]\nlet saved = { count(all[0]) }\nreturn saved",
    ] {
        check(
            &format!(
                r#"
struct Group {{ let supervisor: Scope }}
enum Envelope {{ case active(Scope) }}
struct Holder<T> {{ let value: T }}
class Saved {{ let supervisor: Scope }}
func relay<T>(_ x: T) -> [T] {{ [x] }}
func count(_ s: Scope) -> Int {{ 1 }}
func main() {{
    let answer = withScope {{ s in
        {body}
    }}
}}
"#
            ),
            true,
        );
    }
}

#[test]
fn a_child_that_captures_a_scope_gets_one_actionable_error() {
    for (body, name) in [
        ("outer.spawn { outer.spawn {} }", "outer"),
        ("let alias = outer\nouter.spawn { alias.spawn {} }", "alias"),
        (
            "let alias = outer\npar let n = run(alias)\nprint(n)",
            "alias",
        ),
    ] {
        let source = format!(
            "func run(_ group: Scope) -> Int {{ group.spawn {{}}\nreturn 1 }}\n\
             func test() {{ withScope {{ outer in {body} }} }}"
        );
        let out = check_source("child.finch", &source);
        let errors = out.diagnostics.diagnostics();
        assert_eq!(errors.len(), 1, "{source}\n{errors:#?}");
        let error = &errors[0];
        assert_eq!(error.code.map(|c| c.as_str()), Some("E0420"));
        assert!(
            error
                .labels
                .iter()
                .any(|l| l.style == finch_diagnostics::LabelStyle::Primary
                    && Some(l.span.start.to_usize()) == source.rfind(name))
        );
        assert!(render_plain(&out.source_map, error).contains("nested `withScope`"));
    }
}

#[test]
fn writes_to_surviving_storage_cannot_save_a_scope() {
    for write in [
        "slot = .some(s)",
        "slots[0] = .some(s)",
        "box.value = .some(s)",
    ] {
        check(
            &format!(
                r#"
class Box {{ var value: Scope? }}
func main() {{
    var slot: Scope? = nil
    var slots: [Scope?] = [nil]
    let box = Box(value: nil)
    withScope {{ s in {write} }}
}}
"#
            ),
            true,
        );
    }
}

#[test]
fn borrowers_and_signatures_do_not_retain_the_supervisor() {
    check(
        r#"
struct Action<T> { let run: (T) -> Int }
func count(_ s: Scope) -> Int {
    s.spawn { print("done") }
    return 1
}
func ordinary(_ s: Scope) -> Int { count(s) }
func runner(_ s: Scope, _ body: (Scope) -> Int) -> Int { body(s) }
func main() {
    let n = withScope { s in
        let list = [s]
        return ordinary(list[0]) + runner(s, count)
    }
    let action = withScope { s in
        s.spawn { print("done") }
        return Action<Scope>(run: count)
    }
    let borrowed = withScope { s in
        let f = { count(s) }
        return f()
    }
    let cb: (Scope) -> Int = withScope { s in count }
    let owner = withScope { s in
        let pair = (s, Service<Scope>())
        return pair.1
    }
}
"#,
        false,
    );
}
