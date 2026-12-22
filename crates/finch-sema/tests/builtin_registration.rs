//! Tests for the tables shared by lookup, effect analysis and the editor.
use finch_sema::collect::SemaContext;
use finch_sema::module_loader::load_package;
use finch_sema::{
    CallableKey, DefId, DiagnosticBag, FuncKind, MaxInvocations, PackageInput, SemaConfig,
    WellKnown, target_env_for,
};

fn builtins() -> SemaContext {
    let input = PackageInput::single_file(
        "metadata.finch",
        "import tasks\nimport sync\nimport streams\nimport json\nimport fs\nimport io\n\
         import time\nimport term\nimport process\nfunc main() {}",
    );
    let mut bag = DiagnosticBag::new();
    let loaded = load_package(
        &input,
        target_env_for(SemaConfig::default().target),
        &mut bag,
    );
    assert!(!bag.has_errors());
    SemaContext::new(&loaded)
}

fn assert_indexed_once(index: &[DefId], id: DefId) {
    assert_eq!(index.iter().filter(|&&i| i == id).count(), 1, "{id:?}");
}

#[test]
fn every_builtin_is_reachable_by_its_declared_owner_and_labels() {
    let ctx = builtins();
    for (&id, sig) in &ctx.funcs {
        let def = &ctx.defs[&id];
        assert_eq!(id, sig.def_id);
        assert_eq!(sig.name, def.name);
        assert_eq!(sig.vis, def.vis);
        assert_eq!(sig.module_id, def.module_id);
        let labels = sig.params.iter().map(|p| p.ext_label.clone()).collect();
        assert_eq!(sig.callable_key, CallableKey::new(&sig.name, labels));
        if let Some(owner) = sig.trait_def {
            assert_indexed_once(&ctx.traits[&owner].methods, id);
            continue;
        }
        assert_eq!(ctx.callback_summaries[&id].len(), sig.params.len());
        assert!(ctx.exit_summaries.contains_key(&id));
        if let Some(owner) = sig.owner_def {
            assert_indexed_once(&ctx.inherent_methods[&owner], id);
        } else if sig.kind == FuncKind::Free {
            let module = &ctx.modules[&sig.module_id];
            assert_indexed_once(&module.funcs[&sig.callable_key], id);
            assert_indexed_once(&module.funcs_by_base[&sig.name], id);
        } else {
            assert_eq!(sig.kind, FuncKind::InherentMethod);
            let entries = ctx.builtin_methods.values().flatten();
            assert_eq!(entries.filter(|&&item| item == id).count(), 1, "{id:?}");
        }
    }
}

#[test]
fn callback_effects_follow_the_argument_past_defaulted_limits() {
    let ctx = builtins();
    for method in [
        WellKnown::StreamParMapMethod,
        WellKnown::StreamParMapOrderedMethod,
    ] {
        let id = method.def_id();
        let sig = &ctx.funcs[&id];
        let usage = &ctx.callback_summaries[&id];
        for (p, effect) in sig.params[..2].iter().zip(usage) {
            assert!(p.default_const.is_some());
            assert!(!effect.crosses_task);
        }
        assert_eq!(sig.params[2].int_name, "transform");
        assert!(usage[2].crosses_task && usage[2].escapes);
        assert_eq!(usage[2].max_invocations, MaxInvocations::Many);
    }
    let append = &ctx.callback_summaries[&WellKnown::ArrayAppendingMethod.def_id()][0];
    assert!(append.retains_env_in_return && !append.crosses_task);
    let spawn = &ctx.callback_summaries[&WellKnown::ScopeSpawnMethod.def_id()][0];
    assert!(spawn.crosses_task && !spawn.retains_env_in_return);
}

/// `can_spawn` drives the ownership check. The declaration drives the check of
/// the element type. A stage that is missing from one of them loses a check.
#[test]
fn both_tables_agree_on_what_starts_a_task() {
    let ctx = builtins();
    let mut checked = 0;
    for id in (0..WellKnown::FIRST_USER_DEF).map(DefId) {
        let (Some(wk), Some(effects)) = (WellKnown::from_def_id(id), ctx.exit_summaries.get(&id))
        else {
            continue;
        };
        assert_eq!(effects.can_spawn, wk.can_spawn(), "{wk:?}");
        checked += usize::from(effects.can_spawn);
    }
    assert!(checked > 25, "only {checked} declarations start a task");
}
