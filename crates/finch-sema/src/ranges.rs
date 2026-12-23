//! `import ranges` adds method spelling for the standard library's lazy
//! functions. Resolve declarations in the imported toolchain module only.
//! The resulting call is ordinary typed HIR, including defaults, associated
//! types, constraints, capture summaries and monomorphization.

use crate::assoc::WhereEnv;
use crate::collect::SemaContext;
use crate::traits::satisfies_trait;
use crate::{DefId, Diagnostic, DiagnosticBag, ModuleId, Span, Ty, WellKnown};

/// Reports a range that is no `Iterable` or `Sequence`, so that every form
/// of walking it is refused in the same words. `ty` is the range itself or
/// one of its associated types, such as `Range<T>.Item`. Returns `false` if
/// the missing trait has another cause.
pub(crate) fn report_walk(
    ctx: &SemaContext,
    ty: &Ty,
    required: DefId,
    span: Span,
    bag: &mut DiagnosticBag,
) -> bool {
    let mut range = ty;
    while let Ty::AssocProj { base, .. } = range {
        range = base;
    }
    let walks = [WellKnown::Iterable, WellKnown::Sequence].map(WellKnown::def_id);
    let Some(element) = range.range_element() else {
        return false;
    };
    if range.walked_range_element().is_some() || ty.is_range() && !walks.contains(&required) {
        return false;
    }
    let name = ctx.display_ty(element);
    let (reason, help) = match element {
        Ty::Param { .. } | Ty::SelfTy | Ty::AssocProj { .. } => (
            format!("only an integer has a next value, and `{name}` can be another type"),
            "take the values as a parameter of a type `S: Sequence`. A caller can pass a range of any integer type",
        ),
        Ty::Float64 => (
            "`Float64` has no next value. Only integers do".to_owned(),
            "walk a range of integers and compute each number from it, or use a `while` loop",
        ),
        _ => (
            format!("`{name}` has no next value. Only integers do"),
            "walk an array of the values, or use a `while` loop with a `var`",
        ),
    };
    let error = Diagnostic::error(format!("`{}` cannot be walked", ctx.display_ty(range)))
        .with_code("E0334")
        .with_primary_label(span, reason)
        .with_help(help);
    // One call can need the same range for several bounds.
    if !bag.diagnostics().contains(&error) {
        bag.emit(error);
    }
    true
}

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
    let mut in_iter = |function| {
        owner = ModuleId::STD_ITER;
        function
    };
    let function = match name {
        "view" if satisfies_trait(ctx, receiver, WellKnown::Sequence.def_id(), env) => {
            match receiver {
                _ if expected.is_some_and(|t| is_view(t, "View")) => "view",
                Ty::Array(_) => "arrayView",
                Ty::Opaque { def, .. } if *def == WellKnown::Range.def_id() => "halfOpenView",
                Ty::Opaque { def, .. } if *def == WellKnown::ClosedRange.def_id() => "closedView",
                _ => "view",
            }
        }
        "reversed" if receiver.walked_range_element().is_some() => {
            if receiver.nominal_def() == Some(WellKnown::Range.def_id()) {
                "reverseHalfOpen"
            } else {
                "reverseClosed"
            }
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
        "compactMap" if stream => in_iter("streamCompactMap"),
        "enumerated" if stream => in_iter("streamEnumerate"),
        "take" if stream => "streamTake",
        "drop" if stream => "streamDrop",
        "takeWhile" if stream => in_iter("streamTakeWhile"),
        "dropWhile" if stream => in_iter("streamDropWhile"),
        "stepBy" if stream => in_iter("streamStepBy"),
        "chunked" if stream => in_iter("streamChunked"),
        "windows" if stream => in_iter("streamWindows"),
        "chain" if stream => "streamChain",
        "zip" if stream => "streamZip",
        "flatMap" if stream => in_iter("streamFlatMap"),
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
