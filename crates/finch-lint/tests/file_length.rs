#![allow(clippy::unwrap_used, clippy::expect_used)]

use finch_lint::{ColorMode, LintCode, LintConfig, lint_package, lint_source};
use finch_sema::PackageInput;

fn comments(lines: usize) -> String {
    "// A line of documentation 🐦\n".repeat(lines)
}

#[test]
fn at_the_limit_with_or_without_a_final_newline() {
    for newline in ["\n", "\r\n"] {
        let text = format!("{}func main() {{}}", comments(499)).replace('\n', newline);
        for ending in ["", newline] {
            let report = lint_source("at_limit.finch", text.clone() + ending, &LintConfig::new());
            assert!(
                report.diagnostics.is_empty(),
                "{}",
                report.render(ColorMode::Plain)
            );
        }
    }
}

#[test]
fn one_warning_at_the_first_excess_line_in_each_requested_file() {
    let mut input = PackageInput::single_file(
        "first.finch",
        format!("{}\nfunc first() {{}}", comments(499)),
    );
    input.modules[0].files.extend([
        ("second.finch".into(), comments(810).replace('\n', "\r\n")),
        (
            "third.finch".into(),
            "import http\nfunc status(_ r: http.Response) -> Bool { r.isSuccess() }\n".into(),
        ),
    ]);
    let report = lint_package(&input, &LintConfig::new());
    let rendered = report.render(ColorMode::Plain);
    assert!(!report.has_errors(), "{rendered}");
    assert_eq!(report.warning_count, 2, "{rendered}");
    for needle in [
        "L0014",
        "file-too-long",
        "first.finch:501:1",
        "501 lines",
        "second.finch:501:1",
        "810 lines",
        "500",
        "sibling .finch file",
    ] {
        assert!(rendered.contains(needle), "expected {needle} in {rendered}");
    }
    assert_eq!(report.exit_code(false), 0);
    assert_eq!(report.exit_code(true), 1);
}

#[test]
fn allow_by_name_code_or_file_header_but_not_a_local_statement() {
    let long = format!("{}func main() {{}}", comments(501));
    let header = format!("// finch-lint: allow(file-too-long)\n\n{long}");
    assert!(
        lint_source("header.finch", header, &LintConfig::new())
            .diagnostics
            .is_empty()
    );
    for token in ["L0014", "file-too-long", "file_too_long"] {
        let mut config = LintConfig::new();
        assert!(config.allow_by_name(token));
        assert!(config.is_allowed(LintCode::L0014));
        assert!(
            lint_source("long.finch", &long, &config)
                .diagnostics
                .is_empty()
        );
    }

    let local = format!(
        "func main() {{\n{}    // finch-lint: allow(all)\n    print(1)\n}}\n",
        comments(498)
    );
    let report = lint_source("local.finch", local, &LintConfig::new());
    assert_eq!(
        report.warning_count,
        1,
        "{}",
        report.render(ColorMode::Plain)
    );
}
