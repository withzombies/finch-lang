//! Type hints pair source bindings with the types from the same checked snapshot.
//! A spelling can be shadowed, so match by source span rather than by name.

use std::collections::{BTreeMap, HashMap};

use finch_diagnostics::Span;
use finch_sema::{HirExpr, HirExprKind, HirLocal, Ty, visit};
use finch_syntax::ast::{
    self, DeclKind, ExprKind, IfCondition, PatternKind, StmtKind, visit::Visitor,
};

use crate::position::byte_pos_to_utf16;
use crate::protocol::{InlayHint, Range};
use crate::workspace::AnalysisSnapshot;

/// Map each inferred binding's HIR span to the end of its identifier.
/// Module declarations and closure parameters can span more than the name.
#[derive(Default)]
struct Bindings(HashMap<Span, Span>);

impl Bindings {
    fn record(&mut self, span: Span, name: &ast::Ident) {
        if name.name != "_" && !name.name.is_empty() {
            self.0.insert(span, name.span);
        }
    }
}

impl<'ast> Visitor<'ast> for Bindings {
    fn visit_decl(&mut self, decl: &'ast ast::Decl) {
        if let DeclKind::ModuleLet(binding) = &decl.kind
            && binding.ty.is_none()
        {
            self.record(binding.span, &binding.name);
        }
        if let DeclKind::Impl(block) = &decl.kind {
            for item in &block.items {
                if let ast::ImplItem::Constant(binding) = item
                    && binding.ty.is_none()
                {
                    self.record(binding.span, &binding.name);
                }
            }
        }
        ast::visit::walk_decl(self, decl);
    }

    fn visit_stmt(&mut self, stmt: &'ast ast::Stmt) {
        match &stmt.kind {
            StmtKind::Let {
                ty: Some(_), init, ..
            }
            | StmtKind::Var {
                ty: Some(_), init, ..
            } => {
                // An annotation covers the entire pattern, even a nested tuple.
                // Closures inside the initializer can still have inferred bindings.
                if let Some(init) = init {
                    self.visit_expr(init);
                }
                return;
            }
            StmtKind::ParLet { name, ty: None, .. } => self.record(name.span, name),
            _ => {}
        }
        ast::visit::walk_stmt(self, stmt);
    }

    fn visit_condition(&mut self, condition: &'ast IfCondition) {
        if let IfCondition::Let {
            ty: Some(_), value, ..
        } = condition
        {
            if let Some(value) = value {
                self.visit_expr(value);
            }
            return;
        }
        ast::visit::walk_condition(self, condition);
    }

    fn visit_pattern(&mut self, pattern: &'ast ast::Pattern) {
        if let PatternKind::Binding { name, .. } = &pattern.kind {
            self.record(name.span, name);
        }
        ast::visit::walk_pattern(self, pattern);
    }

    fn visit_expr(&mut self, expr: &'ast ast::Expr) {
        if let ExprKind::Closure { params, .. } = &expr.kind {
            for param in params.iter().filter(|p| p.ty.is_none()) {
                self.record(param.span, &param.name);
            }
        }
        ast::visit::walk_expr(self, expr);
    }
}

pub fn type_hints(snap: &AnalysisSnapshot, uri: &str, range: Range) -> Vec<InlayHint> {
    let Some(id) = snap.file_id_for_uri(uri) else {
        return Vec::new();
    };
    let (Some(file), Some(ast), Some(module)) = (
        snap.source_map.get(id),
        snap.ast_files.get(&id),
        snap.module_for_file(id)
            .and_then(|mid| snap.hir_modules.get(&mid)),
    ) else {
        return Vec::new();
    };
    let mut bindings = Bindings::default();
    bindings.visit_source_file(ast);
    let mut hints = BTreeMap::new();
    let mut add = |span: Span, ty: &Ty| {
        let Some(name) = bindings.0.get(&span) else {
            return;
        };
        let position = byte_pos_to_utf16(file, name.end);
        if range.start <= position
            && position < range.end
            && !ty.contains_error()
            && !ty.contains_infer()
        {
            hints.entry(position).or_insert_with(|| InlayHint {
                position,
                label: format!(": {}", snap.ctx.display_ty(ty)),
                kind: InlayHint::TYPE,
            });
        }
    };
    for binding in &module.module_lets {
        add(binding.span, &binding.ty);
    }
    let mut locals = |locals: &[HirLocal]| {
        for local in locals {
            if !local.is_temporary && !local.is_self {
                add(local.span, &local.ty);
            }
        }
    };
    for func in module.callables() {
        if func.span.file != id {
            continue;
        }
        locals(&func.locals);
        if let Some(body) = func.written_body() {
            visit::visit_block(body, &mut |expr: &HirExpr| {
                if let HirExprKind::Closure { locals: nested, .. } = &expr.kind {
                    locals(nested);
                }
                true
            });
        }
    }
    hints.into_values().collect()
}
