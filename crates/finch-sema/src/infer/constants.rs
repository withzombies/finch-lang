//! Constants: module bindings and the defaults of struct fields and
//! parameters. Every place checks an expression with the ordinary rules
//! first. The same evaluator then turns the checked expression into a value,
//! so each place accepts the same constants.

use std::collections::{BTreeMap, HashMap};

use finch_diagnostics::{Diagnostic, DiagnosticBag};

use super::check_standalone_expr;
use crate::collect::SemaContext;
use crate::hir::{FuncKind, HirExpr, HirModuleLet};
use crate::ids::{DefId, ModuleId, WellKnown};
use crate::ty::IntKind;

mod bindings;
pub(super) mod classes;
mod equality;
mod evaluate;
mod order;

use evaluate::{Fault, evaluate};

/// Checked expressions that later passes need. The values are in the context.
#[derive(Default)]
pub(super) struct Constants {
    pub lets: BTreeMap<ModuleId, Vec<HirModuleLet>>,
    /// One entry for each field of a struct, in the order of declaration.
    pub fields: HashMap<DefId, Vec<Option<HirExpr>>>,
}

pub(super) fn evaluate_all(ctx: &mut SemaContext, bag: &mut DiagnosticBag) -> Constants {
    let bindings = bindings::check(ctx, bag);
    let fields = check_fields(ctx, bag);
    order::evaluate_all(ctx, &bindings, &fields, bag);
    evaluate_parameters(ctx, bag);
    Constants {
        lets: bindings::finish(ctx, bindings),
        fields,
    }
}

/// The default of a struct field is checked in the declaring type. The
/// default of a class field is not a constant: it runs for each new object.
fn check_fields(
    ctx: &mut SemaContext,
    bag: &mut DiagnosticBag,
) -> HashMap<DefId, Vec<Option<HirExpr>>> {
    let ids: Vec<DefId> = ctx.structs.keys().copied().collect();
    let mut checked = HashMap::with_capacity(ids.len());
    for id in ids {
        let declared = &ctx.structs[&id];
        let module = declared.module_id;
        let fields: Vec<_> = declared
            .fields
            .iter()
            .map(|f| (f.default_expr.clone(), f.ty.clone()))
            .collect();
        let defaults = fields.into_iter().map(|(default, ty)| {
            let default = default?;
            Some(check_standalone_expr(ctx, module, &default, Some(&ty), bag))
        });
        checked.insert(id, defaults.collect());
    }
    checked
}

/// Check defaults where they are declared, even if no caller omits them.
/// A caller could otherwise shadow their names.
fn evaluate_parameters(ctx: &mut SemaContext, bag: &mut DiagnosticBag) {
    let ids: Vec<DefId> = ctx
        .funcs
        .values()
        // The memberwise operations reuse the defaults of the fields.
        .filter(|f| {
            f.def_id.raw() >= WellKnown::FIRST_USER_DEF
                && !matches!(
                    f.kind,
                    FuncKind::SynthesizedCopy | FuncKind::SynthesizedInit
                )
                && f.params.iter().any(|p| p.default_expr.is_some())
        })
        .map(|f| f.def_id)
        .collect();
    for id in ids {
        let sig = ctx.funcs[&id].clone();
        for (index, param) in sig.params.iter().enumerate() {
            let Some(default) = &param.default_expr else {
                continue;
            };
            let checked = check_standalone_expr(ctx, sig.module_id, default, Some(&param.ty), bag);
            let value = match evaluate(ctx, &checked) {
                Ok(value) => Some(value),
                Err(fault) => {
                    report(
                        &format!("default argument for parameter `{}`", param.int_name),
                        fault,
                        "make the parameter required, or add a second function that supplies the value",
                        "make the parameter required, or make the object inside the function",
                        bag,
                    );
                    None
                }
            };
            if let Some(slot) = ctx.funcs.get_mut(&id) {
                slot.params[index].default_const = value;
            }
        }
    }
}

/// `E0301` at the part of the expression that is not constant.
fn report(place: &str, fault: Fault, help: &str, object_help: &str, bag: &mut DiagnosticBag) {
    let Fault::Refused {
        span,
        reason,
        is_object,
    } = fault
    else {
        return;
    };
    bag.emit(
        Diagnostic::error(format!("{place} must be a compile-time constant: {reason}"))
            .with_code("E0301")
            .with_primary_label(span, reason)
            .with_help(if is_object { object_help } else { help }),
    );
}

pub(super) fn integer_literal(
    kind: IntKind,
    magnitude: u128,
    negative: bool,
) -> Result<i128, String> {
    kind.literal_value(magnitude, negative).ok_or_else(|| {
        let sign = if negative { "-" } else { "" };
        format!("integer literal `{sign}{magnitude}` overflows `{kind}`")
    })
}
