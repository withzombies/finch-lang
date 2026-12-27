#![allow(clippy::unwrap_used, clippy::expect_used)]
//! The normal lint pass, CLI and editor consume the same source edits.

use finch_lint::{ColorMode, LintConfig, fixes::FixPlan, lint_source};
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
fn a_warning_carries_its_edit_and_renders_only_its_note() {
    let src = "func main() {\n    var x = 2\n    print(x)\n}\n";
    let report = lint_source("edit.finch", src, &LintConfig::new());
    let [warning] = report.diagnostics.diagnostics() else {
        panic!("{:#?}", report.diagnostics);
    };
    let [edit] = warning.safe_edits().unwrap() else {
        panic!("{warning:#?}");
    };
    assert_eq!(report.source_map.snippet(edit.span), Some("var"));
    assert_eq!(edit.text, "let");
    let text = report.render(ColorMode::Plain);
    assert!(text.contains("= note: help: "), "{text}");
    assert!(!text.contains("= help:"), "{text}");

    // Another target can need the `var`, so the warning stays without an edit.
    let other = format!("{src}#if os(Linux)\nfunc other() {{}}\n#endif\n");
    let report = lint_source("edit.finch", other, &LintConfig::new());
    let [warning] = report.diagnostics.diagnostics() else {
        panic!("{:#?}", report.diagnostics);
    };
    assert_eq!(warning.safe_edits(), None);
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
    print(f"{session} {status}")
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
    print(f"{flag != false} {list.count == 0}")
}
"#;
    let (out, preview, _) = fixed(src, &LintConfig::new());
    for expected in [
        "let word = \"🪶\"",
        "!list.isEmpty",
        "print(flag)",
        "x ?? 7",
        "(a, b) = (b, a)",
        r#"print(f"{flag} {list.isEmpty}")"#,
    ] {
        assert!(out.contains(expected), "{expected}\n{out}\n{preview}");
    }
    assert_eq!(preview.matches("--- a/").count(), 1);
    assert!(
        preview.contains(r#"+    print(f"{flag} {list.isEmpty}")"#),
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

#[test]
fn a_guard_that_only_fails_the_test_becomes_require() {
    for (guard, short) in [
        (
            "guard let n = some else {\n        #expect(false)\n        return\n    }\n    print(n)",
            "let n = #require(some)\n    print(n)",
        ),
        (
            "guard let n = some else { return #expect(false) }\n    print(n)",
            "let n = #require(some)\n    print(n)",
        ),
        (
            "guard let n: Int = some else { #expect(false); return }\n    print(n)",
            "let n: Int = #require(some)\n    print(n)",
        ),
        (
            "guard case let .ok(n) = load(1) else { #expect(false); return }\n    print(n)",
            "let n = #require(load(1))\n    print(n)",
        ),
        (
            "guard case let .some((a, b)) = pair else { #expect(false); return }\n    print(a + b)",
            "let (a, b) = #require(pair)\n    print(a + b)",
        ),
        (
            "guard case .ok(_) = load(1) else { #expect(false); return }",
            "#require(load(1))",
        ),
        (
            "guard some == .some(3) else { #expect(false); return }",
            "#require(some == .some(3))",
        ),
        (
            "for _ in 0..<2 {\n        guard let n = some else { #expect(false); continue }\n        print(n)\n    }",
            "for _ in 0..<2 {\n        let n = #require(some)\n        print(n)\n    }",
        ),
    ] {
        let source = |body: &str| {
            format!(
                "func load(_ n: Int) -> Result<Int, String> {{ .ok(n) }}\n@Test\nfunc a() {{\n    let some: Int? = .some(3)\n    let pair: (Int, Int)? = .some((1, 2))\n    print(f\"{{some!r}} {{pair == nil}}\")\n    {body}\n}}\n"
            )
        };
        let (out, preview, count) = fixed(&source(guard), &LintConfig::new());
        assert_eq!(out, source(short), "{preview}");
        assert_eq!(count, 1);
    }
}

#[test]
fn a_guard_with_more_to_say_or_another_pattern_stays() {
    for guard in [
        "guard let n = some else { return }\n    print(n)",
        "guard let n = some else { print(\"no\"); #expect(false); return }\n    print(n)",
        "guard let n = some else { #expect(false); print(\"no\"); return }\n    print(n)",
        "guard let n = some else { #expect(some == nil); return }\n    print(n)",
        "guard let n = some, n > 1 else { #expect(false); return }",
        "guard case .err(_) = load(1) else { #expect(false); return }",
        "guard case .ok(3) = load(1) else { #expect(false); return }",
        "guard let n = some else {\n        // the first bird\n        #expect(false)\n        return\n    }\n    print(n)",
    ] {
        let source = format!(
            "func load(_ n: Int) -> Result<Int, String> {{ .ok(n) }}\n@Test\nfunc a() {{\n    let some: Int? = .some(3)\n    print(f\"{{some!r}}\")\n    {guard}\n}}\n"
        );
        let (out, _, _) = fixed(&source, &LintConfig::new());
        assert_eq!(out, source);
    }
}

/// `body` in a test with a `Result`, an optional, a constant and a class with a `Drop`.
fn in_a_test(body: &str) -> String {
    format!(
        "let limit = 3
class Lamp {{ let n: Int }}
impl Drop for Lamp {{ func drop() {{ _ = 1 }} }}
func load(_ n: Int) -> Result<Int, String> {{ .ok(n) }}
func lamp() -> Result<Lamp, String> {{ .ok(Lamp(n: 1)) }}
func size() -> Int {{ 1 }}
@Test
func a() {{
    let some: Int? = .some(3)
    var old = 1
    old += limit + size()
    print(f\"{{some!r}} {{old}}\")
{body}}}
"
    )
}

#[test]
fn a_match_whose_other_arm_only_fails_the_test_becomes_require() {
    for (long, short) in [
        (
            "    match load(1) {
        case let .ok(n) => #expect(n == 1)
        case .err(_) => #expect(false)
    }
",
            "    let n = #require(load(1))
    #expect(n == 1)
",
        ),
        // The inner match is the only statement, comments stay, and so does a
        // line inside a text.
        (
            "    match load(1) {
        case let .ok(n) => {
            // The first bird.
            match some {
                case let .some(m) => {
                    let text = \"\"\"
                        one
                            two
                        \"\"\"
                    #expect(n < m) // smaller
                    if n < m {
                        print(text)
                    }
                }
                case nil => { #expect(false) }
            }
        }
        case let .err(_) => { return #expect(false) }
    }
",
            "    let n = #require(load(1))
    // The first bird.
    let m = #require(some)
    let text = \"\"\"
                        one
                            two
                        \"\"\"
    #expect(n < m) // smaller
    if n < m {
        print(text)
    }
",
        ),
        // Every condition of a `guard` in the arm can bind names.
        (
            "    match load(1) {
        case let .ok(n) => {
            guard let m = some else { return }
            #expect(n < m)
        }
        case .err(_) => #expect(false)
    }
",
            "    let n = #require(load(1))
    guard let m = some else { return }
    #expect(n < m)
",
        ),
        // The failing arm first, the same name again, and a name that is not used.
        (
            "    match load(1) {
        case .err(_) => #expect(false)
        case let .ok(n) => #expect(n == 1)
    }
    match load(2) {
        case let .ok(n) => #expect(n == 2)
        case _ => #expect(false)
    }
    for n in 0..<2 { print(n) }
    match load(3) {
        case .ok(_) => {}
        case .err(_) => #expect(false)
    }
",
            "    let n = #require(load(1))
    #expect(n == 1)
    let n = #require(load(2))
    #expect(n == 2)
    for n in 0..<2 { print(n) }
    #require(load(3))
",
        ),
        // Nothing follows that could notice when the lamp ends.
        (
            "    match lamp() {
        case let .ok(found) => #expect(found.n == 1)
        case .err(_) => #expect(false)
    }
",
            "    let found = #require(lamp())
    #expect(found.n == 1)
",
        ),
    ] {
        let (out, preview, _) = fixed(&in_a_test(long), &LintConfig::new());
        assert_eq!(out, in_a_test(short), "{preview}");
    }
}

/// Each of these is reported, but the edit would change what the test does.
#[test]
fn a_match_that_the_code_after_it_depends_on_is_left_to_a_person() {
    let reported = |body: &str| {
        let source = in_a_test(body);
        let (out, _, _) = fixed(&source, &LintConfig::new());
        assert_eq!(out, source);
        let report = finch_lint::lint_source("a.finch", &source, &LintConfig::new());
        let shown = report.render(finch_lint::ColorMode::Plain);
        assert!(!report.has_errors(), "{shown}");
        shown.contains("L0032")
    };
    let arm = |name: &str, after: &str| {
        format!(
            "    match load(1) {{
        case let .ok({name}) => #expect({name} == 1)
        case .err(_) => #expect(false)
    }}
    {after}
"
        )
    };
    for body in [
        // An outer variable, read, in a text, in a closure and changed.
        arm("old", "print(old)"),
        arm("old", "print(f\"{old}\")"),
        arm("old", "print([1].map { n in n + old }.count)"),
        arm("old", "old = 2"),
        // A constant and a function of the module.
        arm("limit", "print(limit)"),
        arm("size", "print(size())"),
        // The same for a name that a `guard` in the arm binds.
        "    match load(1) {
        case let .ok(n) => {
            guard let old = some else { return }
            #expect(n < old)
        }
        case .err(_) => #expect(false)
    }
    print(old)
"
        .to_owned(),
        // The lamp would burn until the end of the test.
        "    match lamp() {
        case let .ok(found) => #expect(found.n == 1)
        case .err(_) => #expect(false)
    }
    print(old)
"
        .to_owned(),
        "    match load(1) {
        case let .ok(n) => {
            let found = lamp()
            #expect(found.isOk && n == 1)
        }
        case .err(_) => #expect(false)
    }
    print(old)
"
        .to_owned(),
        // The comment has no place in the new form.
        "    match load(1) {
        case let .ok(n) => #expect(n == 1)
        // There is always a bird.
        case .err(_) => #expect(false)
    }
"
        .to_owned(),
    ] {
        assert!(reported(&body), "{body}");
    }
    for body in [
        "    match load(1) {
        case let .ok(n) => #expect(n == 1)
        case let .err(text) => { print(text); #expect(false) }
    }
",
        "    match load(1) {
        case let .err(text) => #expect(text == \"no\")
        case _ => #expect(false)
    }
",
        "    match load(1) {
        case let .ok(n) if n > 0 => #expect(n == 1)
        case _ => #expect(false)
    }
",
        "    match load(1) {
        case .ok(1) => {}
        case _ => #expect(false)
    }
",
    ] {
        assert!(!reported(body), "{body}");
    }
}
