//! A `*_tests.finch` file belongs to the tests as a whole.

use finch_sema::{
    ImportGraph, ModuleInput, PackageInput, SemaConfig, SemaOutput, check_package_for,
};

const GRAPHS: [ImportGraph; 2] = [ImportGraph::Production, ImportGraph::Tests];

/// `app` with an ordinary and a test file, and `kit`, a package for tests.
fn package(ordinary: &str, tests: &str) -> PackageInput {
    let mut input = PackageInput::single_file("src/pages.finch", ordinary);
    input.modules[0]
        .files
        .push(("src/pages_tests.finch".into(), tests.into()));
    input.modules.push(ModuleInput {
        name: "kit".into(),
        package_name: Some("kit".into()),
        files: vec![(
            "kit/lib.finch".into(),
            "pub struct Browser { pub let cookies: Int }
             pub func open() -> Browser { Browser(cookies: 0) }"
                .into(),
        )],
    });
    input
}

fn check(input: &PackageInput, graph: ImportGraph) -> SemaOutput {
    check_package_for(input, SemaConfig::default(), graph)
}

fn accepted(input: &PackageInput, graph: ImportGraph) -> SemaOutput {
    let out = check(input, graph);
    assert!(out.is_ok(), "{graph:?}: {:?}", out.diagnostics);
    out
}

/// The text of an error, which must have `code` and point at `at` in ordinary code.
fn refused(input: &PackageInput, graph: ImportGraph, code: &str, at: &str) -> String {
    let out = check(input, graph);
    let found = out.diagnostics.diagnostics().iter().find(|d| {
        d.code.map(|c| c.as_str()) == Some(code)
            && d.labels
                .iter()
                .any(|l| out.source_map.snippet(l.span) == Some(at))
    });
    assert!(
        found.is_some(),
        "{graph:?}: no {code} at `{at}`: {:?}",
        out.diagnostics
    );
    format!("{found:?}")
}

#[test]
fn helpers_types_and_imports_exist_only_for_tests() {
    let input = package(
        "pub func visits() -> Int { 1 }
         typealias Title = String
         struct Page { let title: Title }",
        "import kit
         struct Visitor { let browser: kit.Browser }
         let firstPage = \"home\"
         typealias Guest = Visitor
         trait Named { func shown() -> String }
         impl Named for Page { func shown() -> String { self.title } }
         impl Page { func twice() -> String { self.title + self.title } }
         func signedIn() -> Guest { Guest(browser: kit.open()) }
         @Test func startsWithoutCookies() {
             #expect(signedIn().browser.cookies + visits() == 1)
             let page = Page(title: firstPage)
             #expect(page.shown() + page.twice() == \"homehomehome\")
         }",
    );
    let tests = accepted(&input, ImportGraph::Tests);
    let root = &tests.package.modules[&tests.package.root_module];
    assert!(root.imports.is_empty(), "`kit` is an import for tests");
    let production = accepted(&input, ImportGraph::Production);
    let root = &production.package.modules[&production.package.root_module];
    assert_eq!(root.functions.len(), 1);
    assert_eq!((root.structs.len(), root.impls.len()), (1, 0));
    assert!(
        production
            .source_map
            .files()
            .iter()
            .all(|f| f.name() != "src/pages_tests.finch")
    );
}

/// The same mistake has the same explanation in a build and in a test run.
#[test]
fn ordinary_code_cannot_use_what_a_test_file_declares() {
    let tests = "func sample() -> Int { 41 }
         func same<T>(_ value: T) -> T { value }
         struct Visitor { let name: String }
         let limit = 3
         @Test func works() { #expect(sample() + limit + same(1) == 45) }";
    for (ordinary, at) in [
        ("pub func visits() -> Int { sample() + 1 }", "sample()"),
        ("pub func visits() -> Int { same(1) }", "same(1)"),
        ("pub func visits() -> Int { limit }", "limit"),
        ("func visits(_ by: Visitor) {}", "Visitor"),
        ("struct Log { let last: Visitor? }", "Visitor"),
        ("typealias Guest = Visitor", "Visitor"),
        ("let most = limit", "limit"),
        ("struct Log { let most: Int = limit }", "limit"),
    ] {
        for graph in GRAPHS {
            let text = refused(&package(ordinary, tests), graph, "E0207", at);
            assert!(text.contains("exists only for tests"), "{text}");
            assert!(text.contains("`pages_tests.finch`"), "{text}");
        }
    }
}

#[test]
fn ordinary_code_cannot_rely_on_an_implementation_for_tests() {
    let shared = "struct Point { let x: Int }
         trait Shown { func shown() -> String }
         func show<T: Shown>(_ value: T) -> String { value.shown() }
         pub func text() -> String { ";
    let tests = "impl Shown for Point { func shown() -> String { \"p\" } }
         impl Point { func twice() -> Int { self.x * 2 }
                      static let origin = Point(x: 0) }
         @Test func shows() {
             #expect(show(Point(x: 1)) == \"p\")
             #expect(Point.origin.twice() == 0)
         }";
    for body in [
        "show(Point(x: 1))",
        "Point(x: 1).shown()",
        "f\"{Point(x: 1).twice()}\"",
        "f\"{Point.origin.x}\"",
    ] {
        let input = package(&format!("{shared}{body} }}"), tests);
        for graph in GRAPHS {
            assert!(!check(&input, graph).is_ok(), "{graph:?}: {body}");
        }
    }
    accepted(
        &package(&format!("{shared}\"\" }}"), tests),
        ImportGraph::Tests,
    );
    // A requirement of an ordinary declaration needs an ordinary answer.
    let input = package(
        "trait Base { func base() -> Int }
         trait More: Base {}
         struct Point {}
         impl More for Point {}",
        "impl Base for Point { func base() -> Int { 1 } }",
    );
    for graph in GRAPHS {
        refused(&input, graph, "E0266", "impl More for Point {}");
    }
}

#[test]
fn an_import_of_a_test_file_does_not_serve_ordinary_code() {
    let input = package(
        "pub func visits() -> Bool { json.encode(1).isOk }",
        "import json\n@Test func works() { #expect(json.encode(1).isOk) }",
    );
    refused(&input, ImportGraph::Production, "E0214", "json.encode(1)");
    let text = refused(&input, ImportGraph::Tests, "E0214", "json");
    assert!(text.contains("add `import json` to this file"), "{text}");
}

#[test]
fn a_test_file_cannot_change_how_ordinary_code_makes_or_releases_a_value() {
    for (tests, at) in [
        (
            "impl Page { init(empty: Int) { self.size = empty } }",
            "init(empty: Int) { self.size = empty }",
        ),
        (
            "impl Drop for Page { func drop() {} }",
            "impl Drop for Page { func drop() {} }",
        ),
    ] {
        let input = package("class Page { let size: Int }", tests);
        refused(&input, ImportGraph::Tests, "E0208", at);
    }
    let own = "class Own { let size: Int }\nimpl Own { init(empty: Int) { self.size = empty } }";
    accepted(&package("", own), ImportGraph::Tests);
}

#[test]
fn tests_share_public_helpers_inside_their_package() {
    let mut input = package(
        "import kit\npub func cookies() -> Int { kit.open().cookies }",
        "@Test func none() { #expect(cookies() == 0) }",
    );
    input.modules[1].files.push((
        "kit/lib_tests.finch".into(),
        "import missing\npub func upstream() -> Int { missing.run() }".into(),
    ));
    for graph in GRAPHS {
        accepted(&input, graph);
    }
    input.modules.push(ModuleInput {
        name: "sub".into(),
        package_name: None,
        files: vec![(
            "src/sub/sub_tests.finch".into(),
            "pub struct Bird {}\npub func helper() -> Int { 2 }\nfunc own() -> Int { 3 }".into(),
        )],
    });
    let test = |body| format!("import sub\n@Test func other() {{ #expect({body} == 2) }}");
    input.modules[0].files[1].1 = test("sub.helper()");
    for graph in GRAPHS {
        accepted(&input, graph);
    }
    input.modules[0].files[1].1 = test("sub.own()");
    refused(&input, ImportGraph::Tests, "E0234", "sub.own()");

    input.modules[0].files[1].1 = String::new();
    for (ordinary, at) in [
        ("func two() -> Int { sub.helper() }", "sub.helper()"),
        ("func fly(_ bird: sub.Bird) {}", "Bird"),
    ] {
        input.modules[0].files[0].1 = format!("import sub\n{ordinary}");
        for graph in GRAPHS {
            let text = refused(&input, graph, "E0207", at);
            assert!(text.contains("`sub_tests.finch`"), "{text}");
        }
    }
}

/// A suite in `tests/` is a program of its own, whatever its name is.
#[test]
fn a_program_of_one_file_is_not_a_test_file() {
    let source = "func two() -> Int { 2 }\nfunc main() { print(two()) }";
    let input = PackageInput::single_file("tests/pages_tests.finch", source);
    for graph in GRAPHS {
        let out = accepted(&input, graph);
        let root = &out.package.modules[&out.package.root_module];
        assert_eq!(root.functions.len(), 2);
    }
}

/// Files can come in any order, and two declarations of one name still clash.
#[test]
fn a_name_is_declared_once_in_all_files_of_a_module() {
    for (ordinary, tests, code) in [
        ("struct Page {}", "struct Page {}", "E0210"),
        ("let limit = 1", "let limit = 2", "E0224"),
        ("func one() {}", "func one() {}", "E0230"),
    ] {
        let mut input = package(ordinary, tests);
        for _ in 0..2 {
            let out = check(&input, ImportGraph::Tests);
            let codes: Vec<_> = out
                .diagnostics
                .diagnostics()
                .iter()
                .map(|d| d.code)
                .collect();
            assert!(
                codes.iter().any(|c| c.is_some_and(|c| c.as_str() == code)),
                "{codes:?}"
            );
            input.modules[0].files.reverse();
        }
        accepted(&input, ImportGraph::Production);
    }
}
