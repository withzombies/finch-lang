//! `import ranges` adds method spelling for the standard library's lazy
//! functions. Resolve declarations in the imported toolchain module only.
//! The resulting call is ordinary typed HIR, including defaults, associated
//! types, constraints, capture summaries and monomorphization.

use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::traits::satisfies_trait;
use crate::{DefId, ModuleId, Ty, WellKnown};

/// The receiver supplies the first argument of the returned free function.
pub fn extension(
    ctx: &SemaContext,
    env: &WhereEnv,
    module: ModuleId,
    receiver: &Ty,
    name: &str,
    expected: Option<&Ty>,
) -> Option<DefId> {
    let home = ctx.modules.get(&module)?;
    if module != ModuleId::STD_RANGES && !home.imports.contains(&ModuleId::STD_RANGES) {
        return None;
    }
    resolve(ctx, env, receiver, name, expected)
}

/// Public spellings for editor queries. Resolve each against the actual
/// receiver and toolchain declarations, including test-only imports.
pub fn extensions<'a>(
    ctx: &'a SemaContext,
    env: &'a WhereEnv,
    module: ModuleId,
    receiver: &'a Ty,
    in_test: bool,
) -> impl Iterator<Item = (&'static str, DefId)> + 'a {
    const NAMES: &[&str] = &[
        "view",
        "reversed",
        "first",
        "contains",
        "any",
        "all",
        "reduce",
        "count",
        "toArray",
        "join",
        "sorted",
        "map",
        "filter",
        "compactMap",
        "enumerated",
        "take",
        "drop",
        "takeWhile",
        "dropWhile",
        "stepBy",
        "chunked",
        "windows",
        "chain",
        "zip",
        "flatMap",
    ];
    let visible = module == ModuleId::STD_RANGES
        || ctx.modules.get(&module).is_some_and(|home| {
            home.imports.contains(&ModuleId::STD_RANGES)
                || in_test && home.test_imports.contains(&ModuleId::STD_RANGES)
        });
    NAMES.iter().copied().filter_map(move |name| {
        if !visible {
            return None;
        }
        Some((name, resolve(ctx, env, receiver, name, None)?))
    })
}

fn resolve(
    ctx: &SemaContext,
    env: &WhereEnv,
    receiver: &Ty,
    name: &str,
    expected: Option<&Ty>,
) -> Option<DefId> {
    let ranges = ctx.modules.get(&ModuleId::STD_RANGES)?;
    let stream = receiver.nominal_def() == Some(WellKnown::Stream.def_id());
    let is_view = |ty: &Ty, kind: &str| {
        ty.nominal_def()
            .is_some_and(|d| ranges.types.get(kind) == Some(&d))
    };
    let view = is_view(receiver, "View") || is_view(receiver, "ReversibleView");
    let mut owner = ModuleId::STD_RANGES;
    let function = match name {
        "view" if satisfies_trait(ctx, receiver, WellKnown::Sequence.def_id(), env) => {
            match receiver {
                _ if expected.is_some_and(|t| is_view(t, "View")) => "view",
                Ty::Array(_) => "arrayView",
                Ty::Opaque { def, args }
                    if *def == WellKnown::Range.def_id() && args.first() == Some(&Ty::int()) =>
                {
                    "halfOpenView"
                }
                Ty::Opaque { def, args }
                    if *def == WellKnown::ClosedRange.def_id()
                        && args.first() == Some(&Ty::int()) =>
                {
                    "closedView"
                }
                _ => "view",
            }
        }
        "reversed" if receiver.nominal_def() == Some(WellKnown::Range.def_id()) => {
            "reverseHalfOpen"
        }
        "reversed" if receiver.nominal_def() == Some(WellKnown::ClosedRange.def_id()) => {
            "reverseClosed"
        }
        "any" if view || stream => "anyMatch",
        "first" | "contains" | "all" | "reduce" | "count" | "toArray" | "join" | "sorted"
            if view || stream =>
        {
            name
        }
        "map" | "filter" | "compactMap" | "enumerated" | "take" | "drop" | "takeWhile"
        | "dropWhile" | "stepBy" | "chunked" | "windows" | "chain" | "zip" | "flatMap"
            if view =>
        {
            name
        }
        "compactMap" if stream => {
            owner = ModuleId::STD_ITER;
            "streamCompactMap"
        }
        "enumerated" if stream => {
            owner = ModuleId::STD_ITER;
            "streamEnumerate"
        }
        "take" if stream => "streamTake",
        "drop" if stream => "streamDrop",
        "takeWhile" if stream => {
            owner = ModuleId::STD_ITER;
            "streamTakeWhile"
        }
        "dropWhile" if stream => {
            owner = ModuleId::STD_ITER;
            "streamDropWhile"
        }
        "stepBy" if stream => {
            owner = ModuleId::STD_ITER;
            "streamStepBy"
        }
        "chunked" if stream => {
            owner = ModuleId::STD_ITER;
            "streamChunked"
        }
        "windows" if stream => {
            owner = ModuleId::STD_ITER;
            "streamWindows"
        }
        "chain" if stream => "streamChain",
        "zip" if stream => "streamZip",
        "flatMap" if stream => {
            owner = ModuleId::STD_ITER;
            "streamFlatMap"
        }
        _ => return None,
    };
    ctx.modules
        .get(&owner)?
        .funcs_by_base
        .get(function)?
        .iter()
        .copied()
        .find(|id| {
            ctx.funcs
                .get(id)
                .is_some_and(|sig| sig.vis.is_pub() && sig.module_id == owner)
        })
}
