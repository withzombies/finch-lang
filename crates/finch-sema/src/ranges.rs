//! `import ranges` adds method spelling for the standard library's lazy
//! functions. Resolve declarations in the imported toolchain module only.
//! The resulting call is ordinary typed HIR, including defaults, associated
//! types, constraints, capture summaries and monomorphization.

use finch_diagnostics::codes;

use crate::assoc::WhereEnv;
use crate::collect::{ModuleNames, SemaContext};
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
        .with_code(codes::E0334)
        .with_primary_label(span, reason)
        .with_help(help);
    // One call can need the same range for several bounds.
    if !bag.diagnostics().contains(&error) {
        bag.emit(error);
    }
    true
}

// The functions of `ranges` behind the method spelling.
const VIEW: &str = "view";
const ARRAY_VIEW: &str = "arrayView";
const HALF_OPEN_VIEW: &str = "halfOpenView";
const CLOSED_VIEW: &str = "closedView";
const REVERSE_HALF_OPEN: &str = "reverseHalfOpen";
const REVERSE_CLOSED: &str = "reverseClosed";
const ANY_MATCH: &str = "anyMatch";

/// Whether `caller` may use the method spelling of `ranges`: it imports the
/// module, or it is the module or source of it. `names` are the caller's, as
/// its tests or its ordinary code see them.
pub fn in_scope(ctx: &SemaContext, caller: ModuleId, names: &ModuleNames) -> bool {
    ranges_owner(ctx, caller, names).is_some()
}

fn ranges_owner(ctx: &SemaContext, caller: ModuleId, names: &ModuleNames) -> Option<ModuleId> {
    let home = ctx.modules.get(&caller)?;
    if caller == ModuleId::STD_RANGES || home.is_toolchain_source_of(ModuleId::STD_RANGES) {
        return Some(caller);
    }
    names
        .imports
        .contains(&ModuleId::STD_RANGES)
        .then_some(ModuleId::STD_RANGES)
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
    // Inference has already hidden the names of tests from ordinary code.
    let owner = ranges_owner(ctx, module, ctx.modules.get(&module)?)?;
    resolve(ctx, env, owner, receiver, name, expected)
}

/// Public entry/keyword bridges for editor queries (`Sequence.view()`, integer
/// `Range.reversed()`, and keyword `.any(_:)` -> `anyMatch`). All other
/// adapters and terminals on `View`, `ReversibleView`, and `Stream` are
/// ordinary inherent methods in `stdlib/ranges/views.finch`.
pub fn extensions<'a>(
    ctx: &'a SemaContext,
    env: &'a WhereEnv,
    module: ModuleId,
    receiver: &'a Ty,
    in_test: bool,
) -> impl Iterator<Item = (&'static str, DefId)> + 'a {
    const NAMES: &[&str] = &["view", "reversed", "any"];
    let home = ctx.modules.get(&module);
    let owner = home.and_then(|home| ranges_owner(ctx, module, home.names(in_test)));
    NAMES
        .iter()
        .copied()
        .filter_map(move |name| Some((name, resolve(ctx, env, owner?, receiver, name, None)?)))
}

fn resolve(
    ctx: &SemaContext,
    env: &WhereEnv,
    owner: ModuleId,
    receiver: &Ty,
    name: &str,
    expected: Option<&Ty>,
) -> Option<DefId> {
    let ranges = ctx.modules.get(&owner)?;
    let known = |ty: &Ty| ty.nominal_def().and_then(WellKnown::from_def_id);
    let function = match name {
        "view" if satisfies_trait(ctx, receiver, WellKnown::Sequence.def_id(), env) => {
            match receiver {
                _ if expected.and_then(known) == Some(WellKnown::View) => VIEW,
                Ty::Array(_) => ARRAY_VIEW,
                _ => match known(receiver) {
                    Some(WellKnown::Range) => HALF_OPEN_VIEW,
                    Some(WellKnown::ClosedRange) => CLOSED_VIEW,
                    _ => VIEW,
                },
            }
        }
        "reversed" if receiver.walked_range_element().is_some() => {
            if known(receiver) == Some(WellKnown::Range) {
                REVERSE_HALF_OPEN
            } else {
                REVERSE_CLOSED
            }
        }
        "any"
            if matches!(
                known(receiver),
                Some(WellKnown::View | WellKnown::ReversibleView | WellKnown::Stream)
            ) =>
        {
            ANY_MATCH
        }
        _ => return None,
    };
    ranges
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(miri, ignore = "loading a package looks its paths up on disk")]
    fn every_adapter_is_a_public_function_of_ranges() {
        crate::toolchain_names::assert_public(
            ModuleId::STD_RANGES,
            &[
                VIEW,
                ARRAY_VIEW,
                HALF_OPEN_VIEW,
                CLOSED_VIEW,
                REVERSE_HALF_OPEN,
                REVERSE_CLOSED,
                ANY_MATCH,
            ],
        );
    }
}
