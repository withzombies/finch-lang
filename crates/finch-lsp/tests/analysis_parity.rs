//! Editor overlays and compiler inputs must agree on language rules.

use finch_diagnostics::Diagnostic;
use finch_lsp::workspace::{PackageLoadExtras, run_full_analysis, run_full_analysis_with_extras};
use finch_sema::{ModuleId, PackageInput, SemaConfig, SupportedTarget, check_package};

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
        assert!(desk.is_actor && editor.ctx.type_facts[&desk.def_id].is_send);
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
            .any(|d| d.code == Some("E0432".into()))
    );

    let mut extras = PackageLoadExtras::default();
    extras.rust_binding_errors.insert(
        "broken".into(),
        Diagnostic::error("fixture failed").with_code("E0906"),
    );
    let with_extras = run_full_analysis_with_extras(&input, config, &Default::default(), &extras);
    let binding_error = with_extras
        .diagnostics
        .diagnostics()
        .iter()
        .find(|d| d.code == Some("E0906".into()))
        .and_then(|d| d.primary_span())
        .and_then(|span| with_extras.source_map.snippet(span));
    assert_eq!(binding_error, Some("broken"));
}
