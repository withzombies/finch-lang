//! Check module bindings. A binding without a written type gets the type of
//! its initializer, so the names in it have to be checked first.

use std::collections::BTreeMap;

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span};
use finch_syntax::ast::visit::{self, Visitor};
use finch_syntax::ast::{Expr, ExprKind};

use crate::collect::{ConstantError, ModuleScope, SemaContext};
use crate::graph::Dependencies;
use crate::hir::{HirExpr, HirModuleLet};
use crate::ids::{DefId, ModuleId};
use crate::infer::check_standalone_expr;

/// Checked initializers, dependencies first.
pub(super) type Bindings = Vec<(DefId, HirExpr)>;

struct References<'a> {
    ctx: &'a SemaContext,
    module: &'a ModuleScope,
    edges: Vec<(DefId, Span)>,
}

impl References<'_> {
    /// `name` in this module, or `module.name`.
    fn binding(&self, expr: &Expr) -> Option<(DefId, Span)> {
        let (module, name) = match &expr.kind {
            ExprKind::Ident(name) => (self.module, name),
            ExprKind::FieldAccess { receiver, field } => {
                let ExprKind::Ident(module) = &receiver.kind else {
                    return None;
                };
                let id = self.module.imported_names.get(&module.name)?;
                (self.ctx.modules.get(id)?, field)
            }
            _ => return None,
        };
        module.values.get(&name.name).map(|&id| (id, name.span))
    }
}

impl<'ast> Visitor<'ast> for References<'_> {
    fn visit_expr(&mut self, expr: &'ast Expr) {
        if let Some(edge) = self.binding(expr) {
            self.edges.push(edge);
            return;
        }
        match &expr.kind {
            // Only descend into possible constant expressions. In particular,
            // a closure or block can introduce its own names.
            ExprKind::Grouped(_)
            | ExprKind::Tuple(_)
            | ExprKind::ArrayLit(_)
            | ExprKind::DictLit(_)
            | ExprKind::Unary { .. }
            | ExprKind::Binary { .. }
            | ExprKind::FieldAccess { .. }
            | ExprKind::Call { .. } => visit::walk_expr(self, expr),
            _ => {}
        }
    }
}

pub(super) fn check(ctx: &mut SemaContext, bag: &mut DiagnosticBag) -> Bindings {
    let mut edges = BTreeMap::new();
    for (&id, binding) in &ctx.module_lets {
        let Some(module) = ctx.modules.get(&binding.module_id) else {
            continue;
        };
        let mut refs = References {
            ctx,
            module,
            edges: Vec::new(),
        };
        refs.visit_expr(&binding.ast_init);
        // A written type is known before its value.
        refs.edges
            .retain(|(id, _)| ctx.module_lets[id].annotated_ty.is_none());
        edges.insert(id, refs.edges);
    }
    let (graph, order) = Dependencies::in_order(edges.keys().copied(), |id| {
        edges.get(&id).into_iter().flatten().map(|&(to, _)| to)
    });
    for cycle in graph.cycles {
        let Some(&root) = cycle.first() else { continue };
        let site = cycle
            .iter()
            .flat_map(|id| &edges[id])
            .find_map(|&(id, span)| (id == root).then_some(span));
        report_cycle(ctx, root, site, bag);
        for id in cycle {
            fail(ctx, id, ConstantError::Reported);
        }
    }

    let mut checked = Vec::with_capacity(order.len());
    for id in order {
        let binding = &ctx.module_lets[&id];
        // Do not reconstruct an oversized type or emit another error at
        // each use of a binding that is already known to be invalid.
        let failed = binding.failed_dependency()
            || edges[&id]
                .iter()
                .any(|(dep, _)| ctx.module_lets[dep].failed_dependency());
        if failed {
            let span = binding.ast_init.span;
            fail(ctx, id, ConstantError::Reported);
            checked.push((id, HirExpr::error(span)));
            continue;
        }
        let (module, init) = (binding.module_id, binding.ast_init.clone());
        let expected = binding.annotated_ty.clone();
        let errors = bag.error_count();
        let value = check_standalone_expr(ctx, module, &init, expected.as_ref(), bag);
        // This includes a tuple that has doubled too often. No other binding
        // may expand it again.
        if value.ty.is_error() && bag.error_count() > errors {
            fail(ctx, id, ConstantError::Reported);
        }
        if let Some(slot) = ctx.module_lets.get_mut(&id) {
            slot.ty = expected.unwrap_or_else(|| value.ty.clone());
        }
        checked.push((id, value));
    }
    checked
}

pub(super) fn fail(ctx: &mut SemaContext, id: DefId, error: ConstantError) {
    if let Some(slot) = ctx.module_lets.get_mut(&id) {
        slot.const_error = Some(error);
    }
}

pub(super) fn report_cycle(
    ctx: &SemaContext,
    root: DefId,
    site: Option<Span>,
    bag: &mut DiagnosticBag,
) {
    let binding = &ctx.module_lets[&root];
    bag.emit(
        Diagnostic::error("cyclic module binding initialization")
            .with_code("E0302")
            .with_primary_label(
                site.unwrap_or(binding.span),
                format!("evaluating `{}` needs its own value", binding.name),
            )
            .with_secondary_label(binding.span, "binding declared here")
            .with_help("break the cycle by giving one binding an independent value"),
    );
}

pub(super) fn finish(
    ctx: &SemaContext,
    bindings: Bindings,
) -> BTreeMap<ModuleId, Vec<HirModuleLet>> {
    let mut modules = BTreeMap::<ModuleId, Vec<HirModuleLet>>::new();
    for (id, init) in bindings {
        let binding = &ctx.module_lets[&id];
        modules
            .entry(binding.module_id)
            .or_default()
            .push(HirModuleLet {
                def_id: id,
                module_id: binding.module_id,
                name: binding.name.clone(),
                vis: binding.vis,
                ty: binding.ty.clone(),
                const_val: binding.const_val.clone(),
                init,
                span: binding.span,
            });
    }
    modules
}
