//! An import holds for its whole module, and its last part names one module.

use finch_diagnostics::Span;
use finch_sema::{
    ExternalModuleSummary, ImportGraph, ModuleInput, PackageInput, SemaConfig, SemaOutput,
    check_package_for,
};

const PAGES: &str = "pub struct Page { pub let id: Int }\npub func open() -> Page { Page(id: 1) }";

fn module(name: &str, files: &[(&str, &str)]) -> ModuleInput {
    ModuleInput {
        name: name.into(),
        package_name: None,
        files: files
            .iter()
            .map(|(file, text)| ((*file).into(), (*text).into()))
            .collect(),
    }
}

/// `files` form the root module, beside `shop.pages`, `admin.pages` and `shop.log`.
fn package(files: &[(&str, &str)]) -> PackageInput {
    let mut input = PackageInput::single_file("main.finch", "");
    input.modules = vec![
        module("main", files),
        module("shop.pages", &[("shop/pages/pages.finch", PAGES)]),
        module("admin.pages", &[("admin/pages/pages.finch", PAGES)]),
        module("shop.log", &[("shop/log/log.finch", PAGES)]),
    ];
    input
}

fn check(input: &PackageInput, graph: ImportGraph) -> SemaOutput {
    check_package_for(input, SemaConfig::default(), graph)
}

/// File and text of the second and the first import of every `E0283`.
fn clashes(out: &SemaOutput) -> Vec<[(String, String); 2]> {
    let place = |span: Span| {
        let file = out.source_map.get(span.file).map_or("", |f| f.name());
        let text = out.source_map.snippet(span).unwrap_or_default();
        (file.to_owned(), text.to_owned())
    };
    let found = out.diagnostics.diagnostics().iter();
    found
        .filter(|d| d.code.map(|c| c.as_str()) == Some("E0283"))
        .map(|d| [place(d.labels[0].span), place(d.labels[1].span)])
        .collect()
}

fn places(second: (&str, &str), first: (&str, &str)) -> Vec<[(String, String); 2]> {
    let own = |(file, text): (&str, &str)| (file.to_owned(), text.to_owned());
    vec![[own(second), own(first)]]
}

fn accepted(input: &PackageInput) {
    for graph in [ImportGraph::Production, ImportGraph::Tests] {
        let out = check(input, graph);
        assert!(out.is_ok(), "{graph:?}: {:?}", out.diagnostics);
    }
}

#[test]
fn two_files_cannot_give_one_name_to_two_modules() {
    let input = package(&[
        (
            "main.finch",
            "import shop.pages\nfunc main() { print(pages.open().id) }",
        ),
        (
            "report.finch",
            "import admin.pages\nfunc report() -> Int { pages.open().id }",
        ),
        (
            "third.finch",
            "import admin.pages\nfunc third() -> Int { pages.open().id }",
        ),
    ]);
    let out = check(&input, ImportGraph::Production);
    assert_eq!(
        clashes(&out),
        places(
            ("report.finch", "import admin.pages"),
            ("main.finch", "import shop.pages")
        )
    );
    let error = &out.diagnostics.diagnostics()[0];
    assert_eq!(
        error.message,
        "`shop.pages` and `admin.pages` are both imported as `pages`"
    );
    // Nothing else is wrong, so the first import keeps its meaning.
    assert_eq!(out.diagnostics.diagnostics().len(), 1);
}

#[test]
fn one_file_cannot_give_one_name_to_two_modules() {
    for [first, second] in [
        ["import shop.pages", "import admin.pages"],
        ["import admin.pages", "import shop.pages"],
        ["import shop.log", "import log"],
        ["import log", "import shop.log"],
    ] {
        let text = format!("{first}\n{second}\nfunc main() {{}}");
        let out = check(&package(&[("main.finch", &text)]), ImportGraph::Production);
        assert_eq!(
            clashes(&out),
            places(("main.finch", second), ("main.finch", first))
        );
    }
}

#[test]
fn a_test_import_clashes_only_in_the_tests() {
    let main = (
        "main.finch",
        "import shop.pages\nfunc main() { print(pages.open().id) }",
    );
    let body = "@Test func opens() { #expect(pages.open().id == 1) }";
    for (file, import) in [
        ("other.finch", "@Test import admin.pages"),
        ("main_tests.finch", "import admin.pages"),
    ] {
        let input = package(&[main, (file, &format!("{import}\n{body}"))]);
        let out = check(&input, ImportGraph::Production);
        assert!(out.is_ok(), "{:?}", out.diagnostics);
        assert_eq!(
            clashes(&check(&input, ImportGraph::Tests)),
            places((file, import), (main.0, "import shop.pages"))
        );
    }
    let input = package(&[
        ("a_tests.finch", "import shop.pages"),
        ("b_tests.finch", &format!("import admin.pages\n{body}")),
    ]);
    assert_eq!(
        clashes(&check(&input, ImportGraph::Tests)),
        places(
            ("b_tests.finch", "import admin.pages"),
            ("a_tests.finch", "import shop.pages")
        )
    );
}

#[test]
fn a_compiled_library_follows_the_same_rule() {
    let mut input = package(&[(
        "main.finch",
        "import shop.pages\nimport kit.pages\nfunc main() {}",
    )]);
    input.external_modules.push(ExternalModuleSummary {
        package_name: "kit".into(),
        module_name: "kit.pages".into(),
        is_rust_binding: false,
        rust_abi: None,
        types: Vec::new(),
        traits: Vec::new(),
        functions: Vec::new(),
        unselected_hints: Vec::new(),
    });
    assert_eq!(
        clashes(&check(&input, ImportGraph::Production)),
        places(
            ("main.finch", "import kit.pages"),
            ("main.finch", "import shop.pages")
        )
    );
}

#[test]
fn a_module_can_be_imported_again_and_each_module_has_its_own_names() {
    let main = "import shop.pages\nfunc main() { print(pages.open().id + again()) }";
    for again in [
        "import shop.pages\nfunc again() -> Int { pages.open().id }",
        "@Test import shop.pages\nfunc again() -> Int { pages.open().id }",
        "func again() -> Int { pages.open().id }",
    ] {
        accepted(&package(&[("main.finch", main), ("again.finch", again)]));
    }

    let mut input = package(&[(
        "main.finch",
        "import shop.pages\nimport staff\nfunc main() { print(pages.open().id + staff.first()) }",
    )]);
    input.modules.push(module(
        "staff",
        &[(
            "staff/staff.finch",
            "import admin.pages\npub func first() -> Int { pages.open().id }",
        )],
    ));
    accepted(&input);

    // A folder with the name of a standard module is fine on its own.
    let own_log = "import shop.log\nfunc main() { print(log.open().id) }";
    accepted(&package(&[("main.finch", own_log)]));
}
