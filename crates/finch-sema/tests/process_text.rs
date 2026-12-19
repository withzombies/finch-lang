//! Check the resolved process APIs and the exact source highlight.
use finch_diagnostics::render_plain;
use finch_sema::check_source;

#[test]
fn process_interpolation_warns_only_at_command_and_shell_sinks() {
    let source = r#"import process
func shell(_ source: String) -> String { source }
func main() {
    let name = "May notes"
    let _ = process.run("echo \(name)")
    let _ = process.runText("printf " + "\(name)")
    let _ = process.runChecked(("echo \(name)"))
    let _ = process.Command.parse("ls \(name)")
    let _ = process.Command.shell("ls \(name)")
    let _ = process.shellChecked("ls \(name)")
    let _ = process.shell("ls \(name)", args: [name])
    let _ = process.run("echo", args: ["\(name)"])
    let _ = process.run("\(name)", args: [])
    let _ = process.shell("printf '%s' \"$1\"", args: ["\(name)"])
    let _ = process.Command.new("echo").arg("\(name)")
    let _ = process.run(f"printf {name}")
    let _ = process.Command.shellWith("ls \(name)", shell: .posixSh)
    let _ = shell("ls \(name)")
}"#;
    let out = check_source("process_warnings.finch", source);
    let diagnostics = out.diagnostics.diagnostics();
    let text: String = diagnostics
        .iter()
        .map(|d| render_plain(&out.source_map, d))
        .collect();
    assert!(out.is_ok(), "{text}");
    assert_eq!(out.diagnostics.warning_count(), 9, "{text}");
    assert_eq!(text.matches("W0001").count(), 9, "{text}");
    assert_eq!(
        text.matches("interpolation becomes shell source").count(),
        4,
        "{text}"
    );
    assert!(text.contains(".arg(value)") && text.contains("args: [value]"));
    for diagnostic in diagnostics {
        let span = diagnostic.primary_span().unwrap();
        assert_eq!(&source[span.start.0 as usize..span.end.0 as usize], "name");
    }
}

#[test]
fn command_branches_warn_for_dynamic_interpolation_only() {
    let source = r#"import process
func main() {
    let item = "two words"
    let _ = process.run(if item.isEmpty { "echo" } else { "echo \(item)" })
    let _ = process.shell(match item { case "" => "echo" case _ => f"echo {item}" })
    let _ = process.run("echo \("one") \(-1) \(1 + 2) \((2 + 3) * 4)")
    let _ = process.run("echo", args: [if item.isEmpty { "" } else { "\(item)" }])
}"#;
    let out = check_source("command_branches.finch", source);
    let diagnostics = out.diagnostics.diagnostics();
    let text: String = diagnostics
        .iter()
        .map(|d| render_plain(&out.source_map, d))
        .collect();
    assert!(out.is_ok(), "{text}");
    assert_eq!(out.diagnostics.warning_count(), 2, "{text}");
    assert_eq!(
        text.matches("interpolation becomes shell source").count(),
        1,
        "{text}"
    );
    for diagnostic in diagnostics {
        let span = diagnostic.primary_span().unwrap();
        assert_eq!(&source[span.start.0 as usize..span.end.0 as usize], "item");
    }
}
