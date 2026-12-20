//! L0016 uses semantic identity. Only direct reads of different positions
//! count, and a whole-tuple use makes the original binding useful.

use finch_lint::{ColorMode, LintCode, LintConfig, lint_source};

fn lint(source: &str) -> (usize, String) {
    let report = lint_source("pair.finch", source, &LintConfig::new());
    let output = report.render(ColorMode::Plain);
    assert!(!report.has_errors(), "{output}");
    (
        report
            .diagnostics
            .diagnostics()
            .iter()
            .filter(|d| d.code.is_some_and(|c| c.as_str() == LintCode::L0016.code()))
            .count(),
        output,
    )
}

#[test]
fn aliases_follow_tuple_order_and_keep_propagation() {
    let source = r#"
func open() -> Result<(String, Int), String> { .ok(("session", 3)) }
func main() -> Result<Void, String> {
    let start = open()?
    let count = start.1
    let session = start.0
    print(session)
    print(count)
    return .ok(())
}"#;
    let (count, output) = lint(source);
    assert_eq!(count, 1, "{output}");
    assert!(
        output.contains("let (session, count) = open()?"),
        "{output}"
    );
    assert!(output.contains("pair.finch:4:9"), "{output}");
    let fixed = source.replace(
        "let start = open()?\n    let count = start.1\n    let session = start.0",
        "let (session, count) = open()?",
    );
    assert_eq!(lint(&fixed).0, 0);
}

#[test]
fn uses_in_calls_interpolation_and_closures_count_once() {
    let src = r#"func main() {
    let point = (1, 2)
    let show = { print(point.0) }
    print("\(point.1) \(point.1)")
    show()
}"#;
    let (n, msg) = lint(src);
    assert_eq!(n, 1, "{msg}");
    for name in ["L0016", "prefer-tuple-destructuring"] {
        let suppressed = src.replace(
            "let point",
            &format!("// finch-lint: allow({name})\n    let point"),
        );
        assert_eq!(lint(&suppressed).0, 0);
    }
}

#[test]
fn single_position_whole_value_mutation_and_shadowing_are_quiet() {
    for body in [
        "let p = (1,2)\nprint(p.0 + p.0)",
        "let p = (1,2)\nprint(p.0 + p.1)\nlet (x, y) = p\nprint(x + y)",
        "var p = (1,2)\nprint(p.0)\np = (3,4)\nprint(p.1)",
        "let p = (1,2)\nprint(p.0)\nif true { let p = (3,4)\nprint(p.1) }",
        "let (x, y) = (1,2)\nprint(x + y)",
        "print((1,2).0 + (3,4).1)",
    ] {
        let (n, msg) = lint(&format!("func main() {{\n{body}\n}}"));
        assert_eq!(n, 0, "{body}\n{msg}");
    }
}
