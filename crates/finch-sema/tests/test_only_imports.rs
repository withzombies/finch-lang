//! Inline test imports stay out of ordinary declarations and downstream packages.

use finch_sema::{
    ImportGraph, ModuleId, ModuleInput, PackageInput, SemaConfig, SemaOutput, check_package_for,
    check_source,
};

fn check(input: &PackageInput, graph: ImportGraph) -> SemaOutput {
    check_package_for(input, SemaConfig::default(), graph)
}

fn has_code(out: &SemaOutput, code: &str) -> bool {
    out.diagnostics
        .diagnostics()
        .iter()
        .any(|d| d.code.map(|c| c.as_str()) == Some(code))
}

#[test]
fn time_never_imports_json_for_a_consumer() {
    let out = check_source(
        "main.finch",
        "import time\nfunc main() { print(Duration.seconds(2).asMilliseconds()) }",
    );
    assert!(out.is_ok(), "{:?}", out.diagnostics);
    let time = &out.package.modules[&ModuleId::STD_TIME];
    assert!(!time.imports.contains(&ModuleId::STD_JSON));
    assert!(time.test_imports.is_empty());
    assert!(time.functions.iter().all(|f| !f.is_test));
    let bad = check_source(
        "main.finch",
        "import time\nfunc main() { let _ = json.encode(Duration.seconds(2)) }",
    );
    assert!(has_code(&bad, "E0214"), "{:?}", bad.diagnostics);
}

#[test]
fn inline_tests_share_an_import_across_files_without_leaking_it() {
    let mut input = PackageInput::single_file("imports.finch", "@Test import json");
    input.modules[0].files.push(("tests.finch".into(),
        "@Test func roundTrip() { let result: Result<Int, JsonError> = json.decode(\"2\")\n#expect(result.isOk) }".into()));
    let tests = check(&input, ImportGraph::Tests);
    assert!(tests.is_ok(), "{:?}", tests.diagnostics);
    let module = &tests.package.modules[&tests.package.root_module];
    assert!(module.imports.is_empty());
    assert_eq!(module.test_imports, [ModuleId::STD_JSON]);
    assert!(module.functions.iter().any(|f| f.is_test));
    let prod = check(&input, ImportGraph::Production);
    assert!(prod.is_ok(), "{:?}", prod.diagnostics);
    let module = &prod.package.modules[&prod.package.root_module];
    assert!(module.functions.is_empty());
    assert!(module.imports.is_empty() && module.test_imports.is_empty());

    for use_site in [
        "func helper() { let _ = json.encode(2) }",
        "func helper(_ error: json.JsonError) {}",
        "func helper(_ delay: Duration) {}",
        "func helper() { let _ = encode(2) }",
    ] {
        let mut broken = input.clone();
        let import = if use_site.contains("Duration") {
            "@Test import time"
        } else {
            "@Test import json"
        };
        if import.ends_with("time") {
            broken.modules[0].files[0].1.push_str("\n@Test import time");
        }
        broken.modules[0]
            .files
            .push(("helper.finch".into(), use_site.into()));
        for graph in [ImportGraph::Tests, ImportGraph::Production] {
            let out = check(&broken, graph);
            assert!(
                out.diagnostics.diagnostics().iter().any(|d| {
                    d.code.map(|c| c.as_str()) == Some("E0214")
                        && d.labels
                            .iter()
                            .any(|l| out.source_map.snippet(l.span) == Some(import))
                        && d.labels.iter().any(|l| {
                            out.source_map
                                .get(l.span.file)
                                .is_some_and(|file| file.name() == "helper.finch")
                        })
                }),
                "{graph:?} {use_site}: {:?}",
                out.diagnostics
            );
        }
    }
}

#[test]
fn unknown_imports_and_cycles_only_fail_for_the_selected_test_graph() {
    let mut input = PackageInput::single_file("main.finch", "@Test import missing");
    assert!(check(&input, ImportGraph::Production).is_ok());
    assert!(has_code(&check(&input, ImportGraph::Tests), "E0203"));
    input.modules[0].files[0].1 = "@Test import other".into();
    input.modules.push(ModuleInput {
        name: "other".into(),
        package_name: None,
        files: vec![("other.finch".into(), "import main".into())],
    });
    assert!(check(&input, ImportGraph::Production).is_ok());
    let out = check(&input, ImportGraph::Tests);
    assert!(has_code(&out, "E0204"), "{:?}", out.diagnostics);
}

#[test]
fn upstream_tests_and_their_imports_do_not_enter_the_selected_test_graph() {
    let mut input = PackageInput::single_file(
        "app.finch",
        "import helper\n@Test func appTest() { #expect(helper.value() == 2) }",
    );
    input.modules.push(ModuleInput {
        name: "helper".into(),
        package_name: Some("other".into()),
        files: vec![("other.finch".into(),
            "@Test import missing\n@Test import main\n@Test func upstream() { missing.run() }\npub func value() -> Int { 2 }".into())],
    });
    let out = check(&input, ImportGraph::Tests);
    assert!(out.is_ok(), "{:?}", out.diagnostics);
    let helper = out.package.modules.values().find(|m| m.name == "helper");
    assert!(helper.is_some_and(|m| m.imports.is_empty()
        && m.test_imports.is_empty()
        && m.functions.iter().all(|f| !f.is_test)));
}
