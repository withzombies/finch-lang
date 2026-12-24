//! Evaluate module bindings and field defaults after the values they use.
//! Making a struct needs the default of each field that is left out, and a
//! default can name a binding, so both share one graph. The native stack
//! depends only on the nesting of one expression.

use std::collections::{BTreeMap, HashMap, HashSet};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};

use super::bindings::{Bindings, fail, report_cycle};
use super::evaluate::{Fault, evaluate};
use super::report;
use crate::collect::{ConstantError, SemaContext};
use crate::graph::Dependencies;
use crate::hir::{CallTarget, ConstValue, HirExpr, HirExprKind};
use crate::ids::{DefId, WellKnown};
use crate::ty::Ty;
use crate::visit::visit_expr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Node {
    Binding(DefId),
    /// A field of a struct, by its index.
    Field(DefId, usize),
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
            _ => {}
        }
        !matches!(expr.kind, HirExprKind::Closure { .. })
    });
    edges
}

pub(super) fn evaluate_all(
    ctx: &mut SemaContext,
    bindings: &Bindings,
    fields: &HashMap<DefId, Vec<Option<HirExpr>>>,
    bag: &mut DiagnosticBag,
) {
    let mut values: BTreeMap<Node, &HirExpr> = bindings
        .iter()
        .map(|(id, init)| (Node::Binding(*id), init))
        .collect();
    for (&id, defaults) in fields {
        let defaults = defaults.iter().enumerate();
        values.extend(defaults.filter_map(|(i, d)| Some((Node::Field(id, i), d.as_ref()?))));
    }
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
            Node::Field(id, index) => evaluate_field(ctx, id, index, value, bag),
        }
    }
}

fn evaluate_binding(ctx: &mut SemaContext, id: DefId, init: &HirExpr) {
    let binding = &ctx.module_lets[&id];
    if binding.failed_dependency() {
        return;
    }
    let result = match process_state(ctx, init, &binding.ty) {
        Some(value) => Ok(value),
        None => evaluate(ctx, init),
    };
    let Some(slot) = ctx.module_lets.get_mut(&id) else {
        return;
    };
    match result {
        Ok(value) => {
            if let Some(kind) = collection(&value) {
                // Other constants may still use the value, so that one
                // mistake has one message.
                slot.const_error = Some(ConstantError::Rejected(
                    collection_span(init).unwrap_or(init.span),
                    format!(
                        "{kind} would be built again at each read, so this is not possible yet"
                    ),
                ));
            }
            slot.const_val = Some(value);
        }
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

/// A list or dictionary anywhere in the value. An empty one costs nothing.
fn collection(value: &ConstValue) -> Option<&'static str> {
    match value {
        ConstValue::Array(items) if !items.is_empty() => Some("a list"),
        ConstValue::Dict(entries) if !entries.is_empty() => Some("a dictionary"),
        _ => value.children().into_iter().find_map(collection),
    }
}

fn collection_span(init: &HirExpr) -> Option<Span> {
    let mut found = None;
    visit_expr(init, &mut |expr: &HirExpr| {
        let filled = match &expr.kind {
            HirExprKind::ArrayLit(items) => !items.is_empty(),
            HirExprKind::DictLit(entries) => !entries.is_empty(),
            _ => false,
        };
        if filled {
            found.get_or_insert(expr.span);
        }
        found.is_none()
    });
    found
}

fn evaluate_field(
    ctx: &mut SemaContext,
    id: DefId,
    index: usize,
    default: &HirExpr,
    bag: &mut DiagnosticBag,
) {
    let result = evaluate(ctx, default);
    let Some(field) = ctx
        .structs
        .get_mut(&id)
        .and_then(|s| s.fields.get_mut(index))
    else {
        return;
    };
    match result {
        Ok(value) => field.default_const = Some(value),
        Err(fault) => report(
            &format!("default value for field `{}`", field.name),
            fault,
            "remove the default and pass the value when you build it, for example from a `static func`",
            "remove the default and pass the object when you build the struct",
            bag,
        ),
    }
}

fn report_value_cycle(ctx: &SemaContext, cycle: &[Node], edges: &Edges, bag: &mut DiagnosticBag) {
    let binding = cycle.iter().find_map(|node| match node {
        Node::Binding(id) => Some(*id),
        Node::Field(..) => None,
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
    let (Node::Field(owner, index), Some(&(Node::Field(made, _), site))) =
        (root, edges[&root].iter().find(|(to, _)| cycle.contains(to)))
    else {
        return;
    };
    let name = &ctx.structs[&owner].fields[index].name;
    let made = ctx.def_name(made);
    bag.emit(
        Diagnostic::error(format!(
            "making the default of `{name}` needs a `{made}`, which needs this default again"
        ))
        .with_code("E0302")
        .with_primary_label(site, "this value never ends")
        .with_help(format!(
            "remove the default of `{name}`, or write a value that does not use it"
        )),
    );
}
