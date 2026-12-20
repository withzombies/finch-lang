//! Order module constants without recursing from an identifier into another
//! initializer. The native stack should depend only on expression nesting.

use std::collections::{BTreeMap, HashMap};

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};
use finch_syntax::ast::visit::{self, Visitor};
use finch_syntax::ast::{Expr, ExprKind};

use super::{const_val_ty, eval_const_expr};
use crate::collect::{ConstantError, SemaContext};
use crate::graph::Dependencies;
use crate::ids::{DefId, ModuleId};

struct References<'a> {
    names: &'a HashMap<String, DefId>,
    edges: Vec<(DefId, Span)>,
}

impl<'ast> Visitor<'ast> for References<'_> {
    fn visit_expr(&mut self, expr: &'ast Expr) {
        match &expr.kind {
            ExprKind::Ident(name) => {
                if let Some(&id) = self.names.get(&name.name) {
                    self.edges.push((id, name.span));
                }
            }
            // Only descend into possible constant expressions. In particular,
            // a closure or block can introduce its own names.
            ExprKind::Grouped(_)
            | ExprKind::Tuple(_)
            | ExprKind::Unary { .. }
            | ExprKind::Binary { .. }
            | ExprKind::FieldAccess { .. }
            | ExprKind::Call { .. } => visit::walk_expr(self, expr),
            _ => {}
        }
    }
}

pub(super) fn evaluate(
    ctx: &mut SemaContext,
    bag: &mut DiagnosticBag,
) -> BTreeMap<ModuleId, Vec<DefId>> {
    let mut edges = BTreeMap::new();
    for (&id, binding) in &ctx.module_lets {
        let Some(module) = ctx.modules.get(&binding.module_id) else {
            continue;
        };
        let mut refs = References {
            names: &module.values,
            edges: Vec::new(),
        };
        refs.visit_expr(&binding.ast_init);
        edges.insert(id, refs.edges);
    }
    let (graph, order) = Dependencies::in_order(edges.keys().copied(), |id| {
        edges.get(&id).into_iter().flatten().map(|&(to, _)| to)
    });
    for cycle in graph.cycles {
        let Some(&root) = cycle.first() else { continue };
        let binding = &ctx.module_lets[&root];
        let site = cycle
            .iter()
            .flat_map(|id| &edges[id])
            .find_map(|&(id, span)| (id == root).then_some(span))
            .unwrap_or(binding.span);
        bag.emit(
            Diagnostic::error("cyclic module binding initialization")
                .with_code("E0302")
                .with_primary_label(
                    site,
                    format!("evaluating `{}` needs its own value", binding.name),
                )
                .with_secondary_label(binding.span, "binding declared here")
                .with_help("break the cycle by giving one binding an independent value"),
        );
        for id in cycle {
            if let Some(slot) = ctx.module_lets.get_mut(&id) {
                slot.const_error = Some(ConstantError::Reported);
            }
        }
    }

    let mut modules = BTreeMap::<ModuleId, Vec<DefId>>::new();
    for id in order {
        let binding = &ctx.module_lets[&id];
        modules.entry(binding.module_id).or_default().push(id);
        if binding.failed_dependency() {
            continue;
        }
        // Do not reconstruct an oversized type or emit another error at
        // each use of a binding that is already known to be invalid.
        if edges[&id]
            .iter()
            .any(|(dep, _)| ctx.module_lets[dep].failed_dependency())
        {
            if let Some(slot) = ctx.module_lets.get_mut(&id) {
                slot.const_error = Some(ConstantError::Reported);
            }
            continue;
        }
        let initializer = binding.ast_init.clone();
        let expected = binding.annotated_ty.clone();
        let result = eval_const_expr(ctx, binding.module_id, &initializer, expected.as_ref());
        let Some(slot) = ctx.module_lets.get_mut(&id) else {
            continue;
        };
        match result {
            Ok(value) => {
                // Stop duplicated tuple values before another binding can
                // expand them again. Apply the same bound as local inference.
                let ty = const_val_ty(&value);
                if !ty.fits_expansion(None, None) {
                    bag.emit(crate::ty::expansion_error(slot.ast_init.span));
                    slot.const_error = Some(ConstantError::Reported);
                    continue;
                }
                if slot.ty.is_error() {
                    slot.ty = ty;
                }
                slot.const_val = Some(value);
            }
            Err(reason) => slot.const_error = Some(ConstantError::Rejected(reason)),
        }
    }
    modules
}
