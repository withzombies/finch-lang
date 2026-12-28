//! Tests for the tables shared by lookup, effect analysis and the editor.
use std::collections::BTreeSet;

use finch_abi::lookup_runtime_symbol;
use finch_sema::collect::SemaContext;
use finch_sema::module_loader::load_package;
use finch_sema::{
    BuiltinOwner, CallableKey, DefId, DiagnosticBag, FuncKind, MaxInvocations, PackageInput,
    SemaConfig, WellKnown, target_env_for,
};

fn builtins() -> SemaContext {
    let input = PackageInput::single_file(
        "metadata.finch",
        "import tasks\nimport sync\nimport streams\nimport json\nimport fs\nimport io\n\
         import time\nimport term\nimport process\nimport iter\nimport ranges\nfunc main() {}",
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
            assert!(
                matches!(sig.kind, FuncKind::InherentMethod | FuncKind::StaticMethod),
                "{:?}: {:?}",
                id,
                sig.kind
            );
            let entries = ctx.builtin_methods.values().flatten();
            assert_eq!(entries.filter(|&&item| item == id).count(), 1, "{id:?}");
        }
    }
}

#[test]
fn every_builtin_owner_has_methods_and_is_found_by_its_name() {
    let ctx = builtins();
    for owner in BuiltinOwner::ALL {
        let methods = ctx.builtin_methods.get(&owner);
        assert!(methods.is_some_and(|m| !m.is_empty()), "{owner:?}");
        // Optional and Result are declared enums. A name finds their static
        // members through the declaration.
        let by_name =
            (!matches!(owner, BuiltinOwner::Optional | BuiltinOwner::Result)).then_some(owner);
        assert_eq!(BuiltinOwner::named(owner.type_name()), by_name);
    }
    assert_eq!(ctx.builtin_methods.len(), BuiltinOwner::ALL.len());
    assert_eq!(BuiltinOwner::named("Map"), Some(BuiltinOwner::Dict));
    assert_eq!(BuiltinOwner::named("UInt8"), Some(BuiltinOwner::Int));
    assert_eq!(BuiltinOwner::named("Dict"), None);
    assert_eq!(BuiltinOwner::Dict.key(), "Dict");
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

/// `ctx.exit_summaries` is the single source of truth for `can_spawn`, `can_park`,
/// and `audited_safe` across exit checking and ownership checking.
#[test]
fn declared_exit_summaries_cover_task_spawning_builtins() {
    let ctx = builtins();
    let checked = (0..WellKnown::FIRST_USER_DEF)
        .map(DefId)
        .filter(|id| {
            WellKnown::from_def_id(*id).is_some()
                && ctx.exit_summaries.get(id).is_some_and(|e| e.can_spawn)
        })
        .count();
    assert!(checked > 25, "only {checked} declarations start a task");
}

/// Methods and functions that MIR lowers with code of its own, in
/// `finch-mir/src/lower_hir/builtins.rs` and `search.rs`. Every other
/// built-in callable is one call of the runtime function that its row names.
const LOWERED_INLINE: &str = "
    ArrayAllSatisfyMethod ArrayAppendingContentsOfMethod ArrayAppendingMethod
    ArrayCompactMapMethod ArrayContainsMethod ArrayContainsWhereMethod ArrayCursorInMethod
    ArrayDropFirstMethod ArrayDropLastMethod ArrayEnumeratedMethod ArrayFilterMethod
    ArrayFirstIndexOfInMethod ArrayFirstIndexOfMethod ArrayFirstIndexWhereInMethod
    ArrayFirstIndexWhereMethod ArrayFirstWhereMethod ArrayFlatMapMethod ArrayForEachMethod
    ArrayGetMethod ArrayHasPrefixMethod ArrayHasSuffixMethod ArrayInsertingAtMethod
    ArrayLastIndexOfInMethod ArrayLastIndexOfMethod ArrayLastIndexWhereInMethod
    ArrayLastIndexWhereMethod ArrayLastWhereMethod ArrayMapMethod ArrayMaxMethod
    ArrayMinMethod ArrayParMapMethod ArrayParMapOrderedMethod ArrayPrefixMethod
    ArrayReduceMethod ArrayRemovingAtMethod ArrayRemovingFirstMethod ArrayRemovingLastMethod
    ArrayReplacingAtWithMethod ArrayReversedMethod ArraySliceMethod ArraySortedByKeyMethod
    ArraySortedByMethod ArraySortedMethod ArraySplitLastMethod ArraySplitOnceMethod
    ArrayStreamMethod ArraySuffixMethod ArraySumMethod Assert
    ClosedRangeContainsMethod ClosedRangeExactCountMethod ClosedRangeStreamMethod
    DictFilterMethod DictGetDefaultMethod DictInsertingForKeyMethod DictMapValuesMethod
    DictMergingCombineMethod DictMergingMethod DictRemovingMethod Float64FromBitsMethod
    Float64ToBitsMethod HasherCombineMethod HasherFinishMethod IntAbsMethod
    IntCheckedAddMethod IntCheckedDivMethod IntCheckedMulMethod IntCheckedSubMethod
    IntClampedToMethod IntMaxMethod IntMinMethod IntSatAbsMethod IntSatAddMethod
    IntSatDivMethod IntSatMulMethod IntSatNegMethod IntSatPowMethod IntSatSubMethod
    JsonDecode JsonDecodeInt JsonEncode JsonErrorPlace JsonQuote ListenerConnectionsMethod
    MutexReadMethod MutexUpdateMethod MutexWithLockMethod OptionalAndThenMethod
    OptionalMapMethod OptionalUnwrapOrMethod Precondition Print RangeContainsMethod
    RangeExactCountMethod RangePosition RangeStreamMethod RangeValue ResultAndThenMethod
    ResultErrMethod ResultMapErrorMethod ResultMapMethod ResultOkMethod ResultUnwrapOrMethod
    ScalarViewToArrayMethod ScopeServeMethod ScopeSpawnMethod Scoped ScopedAcquire
    SemaphoreTryAcquireMethod SemaphoreTryWithPermitMethod SemaphoreWithPermitMethod
    SemaphoreWithPermitWithinMethod ServiceCallMethod SetFilterMethod SetFromMethod
    SetInsertingMethod SetIsSupersetOfMethod SetRemovingMethod SetStreamMethod
    SetSubtractingMethod SetSymmetricDifferenceMethod SetUnionMethod StreamStreamMethod
    StreamsChain StreamsMerge StreamsMergeCollection StreamsWorklistDedup StreamsZip
    StringByteOffsetOfInMethod StringFilterMethod StringFirstWhereMethod
    StringFromScalarsMethod StringLastByteOffsetOfInMethod StringLastByteOffsetOfMethod
    StringLastWhereMethod StringMapMethod StringNormalizedMethod StringSliceUtf8Method
    StringSortedByMethod StringSortedMethod SyncWithLocks10 SyncWithLocks2 SyncWithLocks3
    SyncWithLocks4 SyncWithLocks5 SyncWithLocks6 SyncWithLocks7 SyncWithLocks8
    SyncWithLocks9 TasksSleep TasksWithPoolHandle TasksWithPoolLimit TasksYieldNow
    TestAfterwards
    UnicodeScalarFromIntMethod UnicodeScalarValueMethod Utf16ViewToArrayMethod
    Utf32ViewToArrayMethod Utf8ViewFirstIndexOfInMethod Utf8ViewFirstIndexOfMethod
    Utf8ViewFirstIndexWhereInMethod Utf8ViewFirstIndexWhereMethod
    Utf8ViewLastIndexOfInMethod Utf8ViewLastIndexOfMethod Utf8ViewLastIndexWhereInMethod
    Utf8ViewLastIndexWhereMethod Utf8ViewToArrayMethod WithScope
";

#[test]
fn every_builtin_callable_names_its_runtime_function_or_is_lowered_inline() {
    let ctx = builtins();
    let without_symbol: BTreeSet<_> = ctx
        .funcs
        .iter()
        .filter(|(id, sig)| {
            sig.trait_def.is_none() && !sig.has_body && !ctx.runtime_symbols.contains_key(id)
        })
        .filter_map(|(id, _)| WellKnown::from_def_id(*id))
        .map(|callable| format!("{callable:?}"))
        .collect();
    let inline = LOWERED_INLINE
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    assert_eq!(without_symbol, inline);
}

#[test]
fn a_private_row_has_the_name_of_the_runtime_function_that_it_calls() {
    let ctx = builtins();
    let mut private = 0;
    for (id, sig) in &ctx.funcs {
        if WellKnown::from_def_id(*id).is_some() && sig.name.starts_with("rt_") {
            assert_eq!(ctx.runtime_symbols.get(id), Some(&sig.name.as_str()));
            private += 1;
        }
    }
    assert!(private >= 18, "only {private} private rows");
}

/// A runtime function that can park the task makes its declaration park, so
/// an exit action cannot call it.
#[test]
fn a_declaration_parks_if_its_runtime_function_does() {
    use WellKnown::*;
    // These park only for the body that they run. All but the last start
    // tasks, which an exit action may not do either.
    let for_the_body = [
        ArrayParEachMethod,
        ArrayParReduceMethod,
        StreamParEachMethod,
        StreamParReduceMethod,
        TasksWithCancellation,
    ]
    .map(WellKnown::def_id);
    let ctx = builtins();
    let mut parking = 0;
    for (id, symbol) in &ctx.runtime_symbols {
        let found = lookup_runtime_symbol(symbol);
        let row = found.unwrap_or_else(|| panic!("`{symbol}` is not a runtime function"));
        if row.parks {
            let declared = ctx.exit_summaries[id].can_park;
            let excepted = for_the_body.contains(id);
            assert_ne!(declared, excepted, "{:?}", WellKnown::from_def_id(*id));
            parking += 1;
        }
    }
    assert!(parking > 45, "only {parking} declarations park");
}
