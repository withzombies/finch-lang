//! Body storage is temporary. Looking up a signature never needs a copied AST.

use finch_sema::collect::{SemaContext, collect_package};
use finch_sema::module_loader::load_package;
use finch_sema::{DiagnosticBag, PackageInput, SemaConfig, check_source, target_env_for};
use finch_syntax::ast::DeclKind;

const SOURCE: &str = r#"
func adjusted(_ x: Int, by delta: Int = 1) -> Int { x + delta }

trait Measure {
    func value() -> Int
    func incremented() -> Int { adjusted(self.value()) }
}

struct Item<T> {
    let stored: T
    var current: T { self.stored }
}

class Counter {
    var count: Int
    var next: Int { adjusted(self.count) }
}
impl Counter {
    init(count: Int) { self.count = count }
    func read() -> Int { self.next }
}

@Test(arguments: [1, 2])
func step(_ n: Int) {
    let counter = Counter(count: n)
    assert(counter.read() == adjusted(n))
}
"#;

#[test]
fn resolution_borrows_the_parsed_body_and_keeps_generated_rows() {
    let input = PackageInput::single_file("bodies.finch", SOURCE);
    let mut bag = DiagnosticBag::new();
    let loaded = load_package(
        &input,
        target_env_for(SemaConfig::default().target),
        &mut bag,
    );
    let mut ctx = SemaContext::new(&loaded);
    let bodies = collect_package(&mut ctx, &loaded, &mut bag);
    assert!(!bag.has_errors(), "{:?}", bag.diagnostics());
    let root = loaded.root_module;
    let scope = &ctx.modules[&root];
    let DeclKind::Func(first) = &loaded.modules[&root].files[0].decls[0].kind else {
        panic!("expected adjusted as the first declaration");
    };
    let id = scope.funcs_by_base["adjusted"][0];
    assert!(std::ptr::eq(
        bodies.get(id).unwrap(),
        first.body.as_ref().unwrap(),
    ));
    assert_eq!(scope.test_cases.len(), 2);
    for &row in &scope.test_cases {
        let body = bodies.get(row).unwrap();
        assert_eq!(body.span, ctx.funcs[&row].span);
        assert_eq!(body.stmts.len(), 1);
    }
}

#[test]
fn inference_keeps_requirements_distinct_from_source_bodies() {
    let output = check_source("bodies.finch", SOURCE);
    assert!(output.is_ok(), "{:?}", output.diagnostics.diagnostics());
    let module = &output.package.modules[&output.package.root_module];
    let methods = &module.traits[0].methods;
    assert!(methods[0].body.is_none());
    assert!(methods[1].body.is_some());
    assert_eq!(module.structs[0].computed_props[0].name, "current");
    assert_eq!(module.classes[0].computed_props[0].name, "next");
    assert_eq!(module.impls[0].methods.len(), 2);
    assert!(module.impls[0].methods.iter().all(|m| m.body.is_some()));
    assert_eq!(output.package.test_cases().len(), 2);
    assert!(module.functions.iter().all(|f| f.body.is_some()));
}

#[test]
fn all_nominal_types_reject_duplicate_getters_and_stored_properties() {
    for kind in ["struct", "class", "actor"] {
        for first in ["let x: Int", "var x: Int { 1 }"] {
            let source = format!("{kind} Item {{ {first} \n var x: Int {{ 2 }} }}");
            let output = check_source("duplicate.finch", source);
            let errors = output.diagnostics.diagnostics();
            assert!(
                errors
                    .iter()
                    .any(|d| d.code.is_some_and(|c| c.as_str() == "E0218")
                        && d.message.contains(&format!("in {kind}"))
                        && !d.labels.is_empty()),
                "{errors:?}"
            );
        }
    }
}
