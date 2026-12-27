//! Constants: module bindings and the defaults of struct fields and
//! parameters. Every place checks an expression with the ordinary rules
//! first. The same evaluator then turns the checked expression into a value,
//! so each place accepts the same constants.

use std::collections::{BTreeMap, HashMap};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use super::check_default;
use crate::collect::SemaContext;
use crate::hir::{CallTarget, FuncKind, HirExpr, HirExprKind, HirModuleLet};
use crate::ids::{DefId, ModuleId, WellKnown};
use crate::ty::{IntKind, Ty};
use crate::visit::mutable::visit_expr;

mod bindings;
pub(super) mod classes;
mod equality;
mod evaluate;
mod order;

use evaluate::{Fault, evaluate};
use order::Node;

/// Checked expressions that later passes need. The values are in the context.
#[derive(Default)]
pub(super) struct Constants {
    pub lets: BTreeMap<ModuleId, Vec<HirModuleLet>>,
    /// One entry for each field of a struct, in the order of declaration.
    pub fields: HashMap<DefId, Vec<Option<HirExpr>>>,
}

pub(super) fn evaluate_all(ctx: &mut SemaContext, bag: &mut DiagnosticBag) -> Constants {
    let mut bindings = bindings::check(ctx, bag);
    let mut fields = check_fields(ctx, bag);
    let payloads = check_payloads(ctx, bag);

    let mut values: BTreeMap<Node, &HirExpr> = payloads.iter().map(|(n, e)| (*n, e)).collect();
    values.extend(bindings.iter().map(|(id, e)| (Node::Binding(*id), e)));
    for (&id, defaults) in &fields {
        let defaults = defaults.iter().enumerate();
        values.extend(defaults.filter_map(|(i, e)| Some((Node::Field(id, i), e.as_ref()?))));
    }
    order::evaluate_all(ctx, &values, bag);

    let bound = bindings.iter_mut().map(|(_, init)| init);
    for expr in bound.chain(fields.values_mut().flatten().flatten()) {
        supply_payloads(ctx, expr);
    }
    evaluate_parameters(ctx, bag);
    Constants {
        lets: bindings::finish(ctx, bindings),
        fields,
    }
}

/// Stands for an omitted value of an enum case while the constants are
/// checked. An ordinary error has the error type.
pub(super) const fn missing_payload(ty: Ty, span: Span) -> HirExpr {
    HirExpr {
        kind: HirExprKind::Error,
        ty,
        span,
    }
}

const fn is_missing(value: &HirExpr) -> bool {
    matches!(value.kind, HirExprKind::Error) && !matches!(value.ty, Ty::Error)
}

/// Every default has its value now, or an error was reported.
fn supply_payloads(ctx: &SemaContext, expr: &mut HirExpr) {
    visit_expr(expr, &mut |expr: &mut HirExpr| {
        if let HirExprKind::Call {
            target: CallTarget::EnumVariant { enum_def, tag },
            args,
            ..
        } = &mut expr.kind
        {
            for (i, arg) in args.iter_mut().enumerate().filter(|(_, a)| is_missing(a)) {
                let case = ctx.enums.get(enum_def).and_then(|e| {
                    let mut cases = e.cases.iter();
                    cases.find(|c| c.tag == *tag)
                });
                if let Some(value) = case.and_then(|c| c.default_at(i)?.value.as_ref()) {
                    *arg = HirExpr::from_const(value, arg.ty.clone(), arg.span);
                }
            }
        }
        true
    });
}

fn check_payloads(ctx: &mut SemaContext, bag: &mut DiagnosticBag) -> Vec<(Node, HirExpr)> {
    let mut found = Vec::new();
    for e in ctx.enums.values() {
        if ctx.external_module_ids.contains(&e.module_id) {
            continue;
        }
        let bounds = (e.generics.clone(), e.where_predicates.clone());
        for case in &e.cases {
            for (i, ty) in case.payload.iter().enumerate() {
                if let Some(default) = case.default_at(i)
                    && default.value.is_none()
                {
                    let node = Node::Payload(e.def_id, case.tag, i);
                    found.push((
                        node,
                        e.module_id,
                        bounds.clone(),
                        default.expr.clone(),
                        ty.clone(),
                    ));
                }
            }
        }
    }
    found.sort_unstable_by_key(|(node, ..)| *node);
    found
        .into_iter()
        .map(|(node, module, (generics, conditions), default, ty)| {
            let bounds = (&generics[..], &conditions[..]);
            let value = check_default(ctx, module, bounds, (&default, &ty), bag);
            (node, value)
        })
        .collect()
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
        let (generics, conditions) = (declared.generics.clone(), declared.where_predicates.clone());
        let fields: Vec<_> = declared
            .fields
            .iter()
            .map(|f| (f.default_expr.clone(), f.ty.clone()))
            .collect();
        let defaults = fields.into_iter().map(|(default, ty)| {
            let default = default?;
            let bounds = (&generics[..], &conditions[..]);
            Some(check_default(ctx, module, bounds, (&default, &ty), bag))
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
        let (mut generics, mut conditions) = (sig.generics, sig.where_predicates);
        if let Some(owner) = sig.impl_id.and_then(|owner| ctx.impls.get(&owner)) {
            generics.extend(owner.generics.iter().cloned());
            conditions.extend(owner.where_predicates.iter().cloned());
        }
        for (index, param) in sig.params.iter().enumerate() {
            let Some(default) = &param.default_expr else {
                continue;
            };
            let bounds = (&generics[..], &conditions[..]);
            let checked = check_default(ctx, sig.module_id, bounds, (default, &param.ty), bag);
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
