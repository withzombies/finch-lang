//! Check module bindings. A binding without a written type gets the type of
//! its initializer, so the names in it have to be checked first.

use std::collections::BTreeMap;

use finch_diagnostics::{Diagnostic, DiagnosticBag, Span, codes};
use finch_syntax::ast::visit::{self, Visitor};
use finch_syntax::ast::{Expr, ExprKind};

use crate::collect::{ConstantError, ModuleScope, SemaContext};
use crate::graph::Dependencies;
use crate::hir::{HirExpr, HirModuleLet};
use crate::ids::{DefId, ModuleId};
use crate::infer::check_binding;

/// Checked initializers, dependencies first.
pub(super) type Bindings = Vec<(DefId, HirExpr)>;

struct References<'a> {
    ctx: &'a SemaContext,
    module: &'a ModuleScope,
    /// The type that `Self` names.
    owner: Option<DefId>,
    edges: Vec<(DefId, Span)>,
}

impl References<'_> {
    /// `name` or `Type.name` of this module. Those of other modules come
    /// first in any case, because imports have no cycles.
    fn binding(&self, expr: &Expr) -> Option<(DefId, Span)> {
        match &expr.kind {
            ExprKind::Ident(name) => {
                let id = self.module.values.get(&name.name)?;
                Some((*id, name.span))
            }
            ExprKind::FieldAccess { receiver, field } => {
                let owner = match &receiver.kind {
                    ExprKind::TypeApply { target, .. } => self.nominal(target),
                    _ => self.nominal(receiver),
                }?;
                let id = self.ctx.static_let(owner, &field.name)?;
                Some((id, expr.span))
            }
            _ => None,
        }
    }

    fn nominal(&self, expr: &Expr) -> Option<DefId> {
        match &expr.kind {
            ExprKind::SelfType => self.owner,
            ExprKind::Ident(name) if !self.module.values.contains_key(&name.name) => {
                let id = *self.module.types.get(&name.name)?;
                match self.ctx.type_aliases.get(&id) {
                    Some(alias) => alias.target.nominal_def(),
                    None => Some(id),
                }
            }
            _ => None,
        }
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
            | ExprKind::SetLit(_)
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
        if ctx.external_module_ids.contains(&binding.module_id) {
            continue;
        }
        let Some(module) = ctx.modules.get(&binding.module_id) else {
            continue;
        };
        let mut refs = References {
            ctx,
            module,
            owner: binding.owner.map(|o| o.nominal),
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
        let init = binding.ast_init.clone();
        let expected = binding.annotated_ty.clone();
        let errors = bag.error_count();
        let value = check_binding(ctx, id, &init, expected.as_ref(), bag);
        // This includes a tuple that has doubled too often. No other binding
        // may expand it again.
        if value.ty.is_error() && bag.error_count() > errors {
            fail(ctx, id, ConstantError::Reported);
        }
        if expected.is_none() {
            let b = &ctx.module_lets[&id];
            let owner_pub = b
                .owner
                .is_none_or(|o| ctx.defs.get(&o.nominal).is_none_or(|d| d.vis.is_pub()));
            if b.vis.is_pub() && owner_pub {
                crate::collect::check_ty_not_private(
                    ctx,
                    &value.ty,
                    b.module_id,
                    b.span,
                    &b.name,
                    bag,
                );
            }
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
        Diagnostic::error(if binding.owner.is_some() {
            "cyclic initialization of a `static let`"
        } else {
            "cyclic module binding initialization"
        })
        .with_code(codes::E0302)
        .with_primary_label(
            site.unwrap_or(binding.span),
            format!(
                "evaluating `{}` needs its own value",
                ctx.binding_name(root)
            ),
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
                owner: binding.owner.map(|o| o.nominal),
                ty: binding.ty.clone(),
                const_val: binding.const_val.clone(),
                init,
                span: binding.span,
            });
    }
    modules
}
