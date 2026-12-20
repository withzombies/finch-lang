#![allow(clippy::unwrap_used, clippy::expect_used)]
//! The normal lint pass, CLI and editor consume the same source edits.

use finch_lint::{LintConfig, fixes::FixPlan};
use finch_sema::PackageInput;
use std::{collections::BTreeSet, fs};

fn fixed(src: &str, config: &LintConfig) -> (String, String, usize) {
    let mut input = PackageInput::single_file("edit.finch", src);
    let files = BTreeSet::from(["edit.finch".to_owned()]);
    let plan = FixPlan::prepare([(&input, &files)], config).unwrap();
    plan.overlay(&mut input);
    (
        input.modules[0].files[0].1.clone(),
        plan.preview(),
        plan.count(),
    )
}

#[test]
fn fixes_keep_tuple_order_contextual_types_labels_and_propagation() {
    let src = r#"func open(host: String) -> Result<(String, Int), String> { .ok((host, 200)) }
func get() -> Result<Void, String> {
    let start: (String, Int) = open(
        host: "https://finch.example"
    )?
    let status = start.1
    let session = start.0
    print("\(session) \(status)")
    return .ok(())
}
"#;
    let (out, preview, n) = fixed(src, &LintConfig::new());
    assert_eq!(n, 1, "{preview}");
    assert!(out.contains(
        "let (session, status): (String, Int) = open(\n        host: \"https://finch.example\"\n    )?"
    ));
    assert!(preview.contains("+    let (session, status)"));
    assert!(preview.contains("No files written"));
    assert_eq!(fixed(&out, &LintConfig::new()).2, 0);
}

#[test]
fn tuple_lint_never_invents_bindings_or_moves_code_across_comments() {
    for body in [
        "let x = p.0\n    print(x)\n    let y = p.1",
        "let x = p.0 // preserve me\n    let y = p.1",
        "let x = p.0\n    let y = p.1 // preserve me",
        "let x = p.0\n    let y = p.1\n    print(p.0)",
        "print(p.0 + p.1)",
        "if true { let x = p.0 }\n    if false { let x = p.1 }",
        "let x: Int = p.0\n    let y = p.1",
    ] {
        let source = format!("func main() {{\n    let p = (1, 2)\n    {body}\n}}\n");
        let (out, _, _) = fixed(&source, &LintConfig::new());
        assert_eq!(source, out);
    }
}

#[test]
fn fixes_compose_including_nested_and_same_line_expressions() {
    let src = r#"import json
func test(_ flag: Bool, _ list: [String], _ x: Int?) {
    var word = "🪶"
    print(word)
    print((list.count > 0) == true)
    print(!(!flag) && true)
    let chosen = if let inner = x { inner } else { 7 }
    print(chosen)
    var a = 1
    var b = 2
    let tmp = a
    a = b
    b = tmp
    print(a + b)
    print("\(flag != false) \(list.count == 0)")
}
"#;
    let (out, preview, _) = fixed(src, &LintConfig::new());
    for expected in [
        "let word = \"🪶\"",
        "!list.isEmpty",
        "print(flag)",
        "x ?? 7",
        "(a, b) = (b, a)",
        r#"print("\(flag) \(list.isEmpty)")"#,
    ] {
        assert!(out.contains(expected), "{expected}\n{out}\n{preview}");
    }
    assert_eq!(preview.matches("--- a/").count(), 1);
    assert!(
        preview.contains(r#"+    print("\(flag) \(list.isEmpty)")"#),
        "{preview}"
    );
    assert!(
        !preview.contains("+    print((!list.isEmpty) == true)"),
        "{preview}"
    );
    assert!(!out.contains("import json"));
    assert_eq!(fixed(&out, &LintConfig::new()).2, 0);
}

#[test]
fn import_removal_is_local_and_preserves_line_endings_and_comments() {
    let src = "import json\r\n@Test import json\r\nfunc main() {\r\n    var s = \"🦜\"\r\n    print(s)\r\n}\r\n";
    let (out, _, _) = fixed(src, &LintConfig::new());
    assert_eq!(
        out,
        "func main() {\r\n    let s = \"🦜\"\r\n    print(s)\r\n}\r\n"
    );
    let src = "import json // needed next\nfunc main() {}\n";
    assert_eq!(fixed(src, &LintConfig::new()).0, src);
}

#[test]
fn respect_inactive_branches_and_suppressions() {
    let code = r#"func main() {
    var x = 1
#if os(Linux)
    x += 1
#endif
    print(x)
}"#;
    let cfg = LintConfig::new().with_target(finch_lint::SupportedTarget::MacOsArm64);
    assert_eq!(fixed(code, &cfg).0, code);
    let src = "func f(_ x: [Int]) {\n    // finch-lint: allow(L0001)\n    var v = x.count > 0\n    print(v)\n}\n";
    let mut config = LintConfig::new();
    assert!(config.allow_by_name("prefer-is-empty"));
    assert_eq!(fixed(src, &config).0, src);
}

#[test]
fn stale_snapshot_aborts_the_batch_before_any_write() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.finch");
    let b = dir.path().join("b.finch");
    let one = "func one() { var x = 1\n print(x) }\n";
    let two = "func two() { var x = 2\n print(x) }\n";
    fs::write(&a, one).unwrap();
    fs::write(&b, two).unwrap();
    let input = finch_sema::load_directory_input(dir.path(), "demo").unwrap();
    let selected = BTreeSet::from([a.display().to_string(), b.display().to_string()]);
    let plan = FixPlan::prepare([(&input, &selected)], &LintConfig::new()).unwrap();
    assert_eq!(plan.count(), 2);
    fs::write(&b, "// another writer\n").unwrap();
    assert!(plan.write().unwrap_err().contains("changed since linting"));
    assert_eq!(fs::read_to_string(a).unwrap(), one);
    assert_eq!(fs::read_to_string(b).unwrap(), "// another writer\n");
}
#[test]
fn standalone_lint_cannot_delete_an_unchecked_siblings_import() {
    let dir = tempfile::tempdir().unwrap();
    let name = dir.path().join("api.finch").display().to_string();
    fs::write(&name, "import json\n").unwrap();
    fs::write(
        dir.path().join("test.finch"),
        "func test() { let _ = json.encode(42) }\n",
    )
    .unwrap();
    let input = PackageInput::single_file(&name, "import json\n");
    let files = BTreeSet::from([name]);
    assert_eq!(
        FixPlan::prepare([(&input, &files)], &LintConfig::new())
            .unwrap()
            .count(),
        0
    );
}
