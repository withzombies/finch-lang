//! Editor overlays and compiler inputs must agree on language rules.

use finch_diagnostics::{Diagnostic, codes};
use finch_lsp::workspace::{PackageLoadExtras, run_full_analysis, run_full_analysis_with_extras};
use finch_sema::{
    ModuleId, ModuleInput, PackageInput, SemaConfig, SendCondition, SupportedTarget, check_package,
};

#[test]
fn editor_and_compiler_share_the_target_test_graph_and_inferred_facts() {
    let mut input = PackageInput::single_file(
        "desk.finch",
        r#"
@Test import json
/// Holds the remaining seats.
actor Desk { var remaining: Int }
impl Desk {
    func available() -> Int { self.remaining }
}
func query(_ desk: Desk) -> Int {
    par let seats = desk.available()
    return seats
}
#if os(macOS)
func apple() {}
#endif
#if os(Linux) && arch(arm64)
func linuxArm() {}
#endif
#if arch(x64)
func linuxX64() {}
#endif
"#,
    );
    input.modules[0].files.push((
        "test.finch".into(),
        r#"@Test func decode() {
    let result: Result<Int, JsonError> = json.decode("2")
    #expect(result.isOk)
}"#
        .into(),
    ));

    for (target, expected) in [
        (SupportedTarget::MacOsArm64, "apple"),
        (SupportedTarget::LinuxArm64, "linuxArm"),
        (SupportedTarget::LinuxX64, "linuxX64"),
    ] {
        let config = SemaConfig { target };
        let batch = check_package(&input, config);
        assert!(batch.is_ok(), "{:?}", batch.diagnostics);
        let editor = run_full_analysis(&input, config, &Default::default());
        assert_eq!(editor.diagnostics, batch.diagnostics);
        let root = batch.package.root_module;
        let module = &editor.hir_modules[&root];
        assert_eq!(module.test_imports, [ModuleId::STD_JSON]);
        assert!(module.functions.iter().any(|f| f.name == expected));
        assert!(
            module
                .functions
                .iter()
                .any(|f| f.is_test && f.name == "decode")
        );
        let desk = &module.classes[0];
        let facts = &editor.ctx.type_facts[&desk.def_id];
        assert!(desk.is_actor() && *facts.send_condition() == SendCondition::Always);
        assert_eq!(
            editor.doc_for_span(desk.span),
            Some("Holds the remaining seats.")
        );
        for file in batch.source_map.files() {
            assert_eq!(editor.ast_files[&file.id()].file, file.id());
            assert!(editor.module_for_file(file.id()).is_some());
        }
        assert_eq!(editor.ctx.type_facts, batch.package.type_facts);
        assert_eq!(
            editor.ctx.ownership_summaries,
            batch.package.ownership_summaries
        );
        assert_eq!(editor.ctx.exit_summaries, batch.package.exit_summaries);
    }
}

#[test]
fn editor_keeps_late_pass_diagnostics_and_attaches_binding_errors_at_imports() {
    let input = PackageInput::single_file(
        "cleanup.finch",
        r#"
import broken
actor Desk {}
impl Desk { func touch() {} }
func helper(_ desk: Desk) { desk.touch() }
func run(_ desk: Desk) {
    scoped { print(1) } onExit: { helper(desk) }
}
"#,
    );
    let config = SemaConfig::default();
    let batch = check_package(&input, config);
    let editor = run_full_analysis(&input, config, &Default::default());
    assert_eq!(editor.diagnostics, batch.diagnostics);
    assert!(
        editor
            .diagnostics
            .diagnostics()
            .iter()
            .any(|d| d.code == Some(codes::E0432))
    );

    let mut extras = PackageLoadExtras::default();
    extras.rust_binding_errors.insert(
        "broken".into(),
        Diagnostic::error("fixture failed").with_code(codes::E0906),
    );
    let with_extras = run_full_analysis_with_extras(&input, config, &Default::default(), &extras);
    let binding_error = with_extras
        .diagnostics
        .diagnostics()
        .iter()
        .find(|d| d.code == Some(codes::E0906))
        .and_then(|d| d.primary_span())
        .and_then(|span| with_extras.source_map.snippet(span));
    assert_eq!(binding_error, Some("broken"));
}

#[test]
fn editor_reports_two_imported_modules_of_one_name() {
    let mut input = PackageInput::single_file("main.finch", "import shop.pages\nfunc main() {}");
    input.modules[0].files.push((
        "report.finch".into(),
        "import admin.pages\nfunc report() -> Int { pages.count() }".into(),
    ));
    for name in ["shop.pages", "admin.pages"] {
        input.modules.push(ModuleInput {
            name: name.into(),
            package_name: None,
            files: vec![(
                format!("{name}.finch"),
                "pub func count() -> Int { 1 }".into(),
            )],
        });
    }
    let config = SemaConfig::default();
    let editor = run_full_analysis(&input, config, &Default::default());
    assert_eq!(
        editor.diagnostics,
        check_package(&input, config).diagnostics
    );
    let [error] = editor.diagnostics.diagnostics() else {
        panic!("{:?}", editor.diagnostics);
    };
    assert_eq!(error.code, Some(codes::E0283));
    let at = error
        .primary_span()
        .and_then(|span| editor.source_map.snippet(span));
    assert_eq!(at, Some("import admin.pages"));
}
