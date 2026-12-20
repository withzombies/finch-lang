#![allow(clippy::expect_used, clippy::unwrap_used)]
use std::{fs, process::Command};

#[test]
fn preview_then_execute_a_rewritten_fallible_program() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("demo.finch");
    let original = r#"func open() -> Result<(String, Int), String> { .ok(("hi", 5)) }
func main() -> Result<Void, String> {
    let response = open()?
    let text = response.0
    let count = response.1
    var left = 2
    var right = 3
    let old = left
    left = right
    right = old
    precondition(left == 3 && right == 2)
    precondition((text.count != 0) == true)
    print("\(text) \(count)")
    return .ok(())
}
"#;
    fs::write(&path, original).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_finchc"))
            .current_dir(dir.path())
            .args(args)
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    assert!(String::from_utf8_lossy(&run(&["lint", "--list"]).stdout).contains("manual-swap"));
    let preview = run(&["lint", "--dry-run", "demo.finch"]);
    assert!(String::from_utf8_lossy(&preview.stderr).contains("let (text, count) = open()?"));
    assert_eq!(fs::read_to_string(&path).unwrap(), original);
    run(&["lint", "--fix", "-Dwarnings", "demo.finch"]);
    let fixed = fs::read_to_string(&path).unwrap();
    assert!(fixed.contains("let (text, count) = open()?"));
    assert!(fixed.contains("(left, right) = (right, left)"));
    assert!(fixed.contains("!text.isEmpty"));
    run(&["lint", "--deny-warnings", "demo.finch"]);
    let out = run(&["run", "demo.finch", "--no-cache"]);
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "hi 5");
}
#[test]
fn extended_rules_are_available_on_the_compiler_driver() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lookup.finch");
    fs::write(
        &path,
        "func find(_ s: String, _ found: Bool) -> (String, Bool) { (s, found) }\n",
    )
    .unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_finchc"))
        .args(["lint", "--extended", "-Dwarnings"])
        .arg(&path)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("L0027"));
}
