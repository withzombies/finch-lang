//! The compiler knows a few functions of the standard library by module and
//! name. A rename there would only make a feature or a hint disappear, so the
//! unit test beside each use asks here whether the library has the names.

use crate::collect::{SemaContext, collect_package};
use crate::module_loader::{embedded_stdlib_sources, load_package};
use crate::{DiagnosticBag, ModuleId, PackageInput, SemaConfig, WellKnown, target_env_for};

/// The declarations of a program that imports `owner`.
fn collected(owner: ModuleId) -> SemaContext {
    let (module, _) = embedded_stdlib_sources(owner).unwrap();
    let input = PackageInput::single_file("names.finch", format!("import {module}\n"));
    let mut bag = DiagnosticBag::new();
    let target = target_env_for(SemaConfig::default().target);
    let loaded = load_package(&input, target, &mut bag);
    let mut ctx = SemaContext::new(&loaded);
    collect_package(&mut ctx, &loaded, &mut bag);
    assert!(!bag.has_errors(), "{:?}", bag.diagnostics());
    ctx
}

/// Fails unless `owner` declares a public function or method of each name.
pub(crate) fn assert_public(owner: ModuleId, names: &[&str]) -> SemaContext {
    let ctx = collected(owner);
    for name in names {
        let mut own = ctx.funcs.values().filter(|sig| sig.module_id == owner);
        assert!(
            own.any(|sig| sig.name == *name && sig.vis.is_pub()),
            "the standard library has no public `{name}` in {owner:?}"
        );
    }
    ctx
}

#[test]
#[cfg_attr(miri, ignore = "loading a package looks its paths up on disk")]
fn every_type_with_a_fixed_identity_is_declared() {
    for &(owner, name, known) in WellKnown::DECLARED_IN_FINCH {
        let ctx = collected(owner);
        assert_eq!(
            ctx.modules[&owner].types.get(name),
            Some(&known.def_id()),
            "{name}"
        );
        assert!(ctx.defs[&known.def_id()].vis.is_pub(), "{name}");
    }
}
