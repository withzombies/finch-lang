//! Evaluate module bindings and field defaults after the values they use.
//! Making a struct needs the default of each field that is left out, and a
//! default can name a binding, so both share one graph. The native stack
//! depends only on the nesting of one expression.

use std::collections::{BTreeMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use super::super::making::{path_in, required_arguments};
use super::bindings::{fail, report_cycle};
use super::evaluate::{Fault, evaluate};
use super::{is_missing, report};
use crate::collect::{ConstantError, SemaContext};
use crate::graph::Dependencies;
use crate::hir::{CallTarget, ConstValue, HirExpr, HirExprKind};
use crate::ids::{DefId, WellKnown};
use crate::ty::Ty;
use crate::visit::visit_expr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(super) enum Node {
    Binding(DefId),
    /// A field of a struct, by its index.
    Field(DefId, usize),
    /// A value of an enum case, by the tag and its index.
    Payload(DefId, u32, usize),
}

type Edges = BTreeMap<Node, Vec<(Node, Span)>>;

/// The bindings that `value` names and the defaults that it takes.
fn needs(ctx: &SemaContext, value: &HirExpr) -> Vec<(Node, Span)> {
    let mut edges = Vec::new();
    visit_expr(value, &mut |expr: &HirExpr| {
        match &expr.kind {
            HirExprKind::ModuleLet(id) => edges.push((Node::Binding(*id), expr.span)),
            HirExprKind::Call {
                target:
                    CallTarget::StructInit {
                        struct_def,
                        supplied_fields,
                        ..
                    },
                ..
            } => {
                let fields = ctx.structs.get(struct_def).map(|s| s.fields.len());
                let omitted = (0..fields.unwrap_or(0)).filter(|i| !supplied_fields.contains(i));
                edges.extend(omitted.map(|i| (Node::Field(*struct_def, i), expr.span)));
            }
            HirExprKind::Call {
                target: CallTarget::EnumVariant { enum_def, tag },
                args,
                ..
            } => {
                let omitted = args.iter().enumerate().filter(|(_, arg)| is_missing(arg));
                edges.extend(omitted.map(|(i, _)| (Node::Payload(*enum_def, *tag, i), expr.span)));
            }
            _ => {}
        }
        !matches!(expr.kind, HirExprKind::Closure { .. })
    });
    edges
}

pub(super) fn evaluate_all(
    ctx: &mut SemaContext,
    values: &BTreeMap<Node, &HirExpr>,
    bag: &mut DiagnosticBag,
) {
    let edges: Edges = values
        .iter()
        .map(|(&node, value)| (node, needs(ctx, value)))
        .collect();
    let (graph, order) = Dependencies::in_order(edges.keys().copied(), |node| {
        edges.get(&node).into_iter().flatten().map(|&(to, _)| to)
    });
    let mut cyclic = HashSet::new();
    for cycle in graph.cycles {
        report_value_cycle(ctx, &cycle, &edges, bag);
        cyclic.extend(cycle);
    }
    for node in order {
        let Some(value) = values.get(&node) else {
            continue;
        };
        if cyclic.contains(&node) {
            if let Node::Binding(id) = node {
                fail(ctx, id, ConstantError::Reported);
            }
            continue;
        }
        match node {
            Node::Binding(id) => evaluate_binding(ctx, id, value),
            _ => evaluate_default(ctx, node, value, bag),
        }
    }
}

fn evaluate_binding(ctx: &mut SemaContext, id: DefId, init: &HirExpr) {
    let binding = &ctx.module_lets[&id];
    if binding.failed_dependency() {
        return;
    }
    // State of the process has one place, the top level of a module.
    let state = if binding.owner.is_none() {
        process_state(ctx, init, &binding.ty)
    } else {
        None
    };
    let result = match state {
        Some(value) => Ok(value),
        None => evaluate(ctx, init),
    };
    let Some(slot) = ctx.module_lets.get_mut(&id) else {
        return;
    };
    match result {
        Ok(value) => slot.const_val = Some(value),
        Err(Fault::Reported) => slot.const_error = Some(ConstantError::Reported),
        Err(Fault::Refused { span, reason, .. }) => {
            slot.const_error = Some(ConstantError::Rejected(span, reason));
        }
    }
}

/// `Atomic(n)` and `Service<State>()` directly in a module binding. They are
/// recognized by identity, so a function called `Atomic` is only a function.
fn process_state(ctx: &SemaContext, init: &HirExpr, ty: &Ty) -> Option<ConstValue> {
    let HirExprKind::Call {
        target: CallTarget::Direct { def_id, .. },
        args,
        ..
    } = &init.kind
    else {
        return None;
    };
    match (WellKnown::from_def_id(*def_id)?, args.as_slice(), ty) {
        (WellKnown::Atomic, [input], _) => match evaluate(ctx, input) {
            Ok(ConstValue::Int { value, .. }) => Some(ConstValue::ModuleAtomic {
                init: i64::try_from(value).ok()?,
            }),
            _ => None,
        },
        (WellKnown::Service, _, Ty::Opaque { args, .. }) => match args.as_slice() {
            [state_ty] => Some(ConstValue::ModuleService {
                state_ty: state_ty.clone(),
            }),
            _ => None,
        },
        _ => None,
    }
}

fn evaluate_default(ctx: &mut SemaContext, node: Node, default: &HirExpr, bag: &mut DiagnosticBag) {
    let Some(name) = name(ctx, node) else { return };
    match evaluate(ctx, default) {
        Ok(value) => store(ctx, node, value),
        Err(fault) => report(
            &format!("default value for {name}"),
            fault,
            &without_arguments(ctx, node, default).unwrap_or_else(|| {
                "remove the default and pass the value when you build it, for example from a `static func`".to_string()
            }),
            "remove the default and pass the object when you build the struct",
            bag,
        ),
    }
}

/// `Line<Int>()` for `[]`, if every field of the type has a default. That is a
/// constant, and the function behind the literal is not.
fn without_arguments(ctx: &SemaContext, node: Node, default: &HirExpr) -> Option<String> {
    let HirExprKind::Call { target, args, .. } = &default.kind else {
        return None;
    };
    let CallTarget::TraitConformance { trait_def, .. } = target else {
        return None;
    };
    let is_empty = match &args.first()?.kind {
        HirExprKind::ArrayLit(items) => items.is_empty(),
        HirExprKind::DictLit(entries) => entries.is_empty(),
        _ => false,
    };
    let (Node::Binding(owner) | Node::Field(owner, _) | Node::Payload(owner, ..)) = node;
    let def = default.ty.nominal_def()?;
    let module = ctx.def_module(owner)?;
    if !is_empty
        || !ctx.form_trait(*trait_def)?.is_literal()
        || !ctx.structs.contains_key(&def)
        || ctx.structs[&def].has_explicit_init
        || !required_arguments(ctx, module, def)?.is_empty()
    {
        return None;
    }
    let ty = path_in(ctx, module, &default.ty)?;
    Some(format!("write `{ty}()`, which runs no function"))
}

fn store(ctx: &mut SemaContext, node: Node, value: ConstValue) {
    let (owner, index) = match node {
        Node::Binding(_) => return,
        Node::Field(owner, index) => (Some(owner), index),
        Node::Payload(owner, tag, index) => {
            let info = ctx.enums.get_mut(&owner);
            let Some(case) = info.and_then(|e| e.cases.iter_mut().find(|c| c.tag == tag)) else {
                return;
            };
            if let Some(Some(default)) = case.defaults.get_mut(index) {
                default.value = Some(value.clone());
            }
            // The codecs read and write the values of a case as this struct.
            (case.data_record, index)
        }
    };
    if let Some(field) = owner
        .and_then(|id| ctx.structs.get_mut(&id))
        .and_then(|s| s.fields.get_mut(index))
    {
        field.default_const = Some(value);
    }
}

/// `field `size`` or `value `size` of `.gray``.
fn name(ctx: &SemaContext, node: Node) -> Option<String> {
    match node {
        Node::Binding(id) => Some(format!("`{}`", ctx.binding_name(id))),
        Node::Field(id, index) => {
            let field = ctx.structs.get(&id)?.fields.get(index)?;
            Some(format!("field `{}`", field.name))
        }
        Node::Payload(id, tag, index) => {
            let case = ctx.enums.get(&id)?.cases.iter().find(|c| c.tag == tag)?;
            Some(match case.labels.get(index).cloned().flatten() {
                Some(label) => format!("value `{label}` of `.{}`", case.name),
                None => format!("value {} of `.{}`", index + 1, case.name),
            })
        }
    }
}

fn report_value_cycle(ctx: &SemaContext, cycle: &[Node], edges: &Edges, bag: &mut DiagnosticBag) {
    let binding = cycle.iter().find_map(|node| match node {
        Node::Binding(id) => Some(*id),
        Node::Field(..) | Node::Payload(..) => None,
    });
    if let Some(root) = binding {
        let site = cycle
            .iter()
            .flat_map(|node| &edges[node])
            .find_map(|&(to, span)| (to == Node::Binding(root)).then_some(span));
        report_cycle(ctx, root, site, bag);
        return;
    }
    let Some(&root) = cycle.iter().min() else {
        return;
    };
    let Some(&(to, site)) = edges[&root].iter().find(|(to, _)| cycle.contains(to)) else {
        return;
    };
    let (Node::Binding(made) | Node::Field(made, _) | Node::Payload(made, ..)) = to;
    let (Some(name), made) = (name(ctx, root), ctx.def_name(made)) else {
        return;
    };
    let name = name.trim_start_matches("field ");
    bag.emit(
        Diagnostic::error(format!(
            "making the default of {name} needs a `{made}`, which needs this default again"
        ))
        .with_code("E0302")
        .with_primary_label(site, "this value never ends")
        .with_help("remove this default, or write a value that does not use it"),
    );
}
