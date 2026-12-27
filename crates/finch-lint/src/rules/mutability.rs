//! `L0001` (`never-mutated-var`): detects `var` local bindings that are never
//! reassigned or mutated via compound, index, or field assignment.

use std::collections::{HashMap, HashSet};

use finch_diagnostics::Span;
use finch_sema::hir::HirAssignTarget;
use finch_sema::visit::Visitor;
use finch_sema::{HirExpr, HirExprKind, HirLocal, HirStmt, HirStmtKind, LocalId};

use crate::LintCode;
use crate::rules::LintContext;

struct VarDecl {
    /// Bound locals belonging to this `var` statement (1 for simple `var x = ...`).
    locals: Vec<(LocalId, String)>,
    stmt_span: Span,
}

pub(crate) struct MutabilityCollector {
    local_names: HashMap<LocalId, String>,
    var_decls: Vec<VarDecl>,
    mutated: HashSet<LocalId>,
}

impl MutabilityCollector {
    pub(crate) fn new(root_locals: &[HirLocal]) -> Self {
        let mut collector = Self {
            local_names: HashMap::new(),
            var_decls: Vec::new(),
            mutated: HashSet::new(),
        };
        collector.declare(root_locals);
        collector
    }

    pub(crate) fn on_statement(&mut self, stmt: &HirStmt) {
        match &stmt.kind {
            HirStmtKind::Var {
                pattern,
                init: Some(_),
            } => {
                let mut locals = Vec::new();
                pattern.for_each_binding(&mut |id, _| {
                    locals.extend(self.local_names.get(&id).map(|name| (id, name.clone())));
                });
                if !locals.is_empty() {
                    self.var_decls.push(VarDecl {
                        locals,
                        stmt_span: stmt.span,
                    });
                }
            }
            HirStmtKind::Assign { target, .. } => self.mark_assign_target(target),
            _ => {}
        }
    }

    pub(crate) fn on_expression(&mut self, expr: &HirExpr) {
        if let HirExprKind::Closure {
            locals, captures, ..
        } = &expr.kind
        {
            self.declare(locals);
            let mutated = captures.iter().filter(|cap| cap.is_mutated);
            self.mutated.extend(mutated.map(|cap| cap.local));
        }
    }

    pub(crate) fn finish(self, ctx: &mut LintContext<'_>) {
        for decl in self.var_decls {
            if decl.locals.is_empty() || decl.stmt_span.is_dummy() {
                continue;
            }
            // Only flag a destructuring `var (a, b) = ...` if none of its bindings are mutated.
            let any_mutated = decl.locals.iter().any(|(id, _)| self.mutated.contains(id));
            if any_mutated {
                continue;
            }
            let label_name = if decl.locals.len() == 1 {
                decl.locals
                    .first()
                    .map(|(_, n)| n.as_str())
                    .unwrap_or("value")
            } else {
                "binding"
            };
            let (message, help) = if decl.locals.len() == 1 {
                (
                    format!("variable `{label_name}` does not need to be mutable"),
                    format!("replace `var {label_name}` with `let {label_name}`"),
                )
            } else {
                (
                    "mutable `var` binding is never reassigned or mutated".into(),
                    "replace `var` with `let`".into(),
                )
            };
            let span = decl.stmt_span;
            if ctx.emit_warning(
                LintCode::L0001,
                span,
                message,
                "never reassigned or mutated",
                help,
            ) && ctx
                .source_map
                .snippet(span)
                .is_some_and(|s| s.starts_with("var"))
            {
                ctx.fix(
                    LintCode::L0001,
                    span,
                    Span {
                        end: span.start.saturating_add(3),
                        ..span
                    },
                    "let",
                );
            }
        }
    }
}

impl Visitor<'_> for MutabilityCollector {
    fn statement(&mut self, stmt: &HirStmt) {
        self.on_statement(stmt);
    }

    fn expression(&mut self, expr: &HirExpr) -> bool {
        self.on_expression(expr);
        true
    }
}

impl MutabilityCollector {
    fn declare(&mut self, locals: &[HirLocal]) {
        for local in locals {
            if local.is_var && !local.is_param && !local.is_self && local.name != "_" {
                self.local_names.insert(local.id, local.name.clone());
            }
        }
    }

    fn mark_assign_target(&mut self, target: &HirAssignTarget) {
        match target {
            HirAssignTarget::Local(id) => {
                self.mutated.insert(*id);
            }
            HirAssignTarget::Field { receiver, .. } | HirAssignTarget::Index { receiver, .. } => {
                self.mutated.extend(root_local(receiver));
            }
            HirAssignTarget::Tuple(elems) => {
                for elem in elems {
                    self.mark_assign_target(elem);
                }
            }
            HirAssignTarget::Wildcard => {}
        }
    }
}

fn root_local(expr: &HirExpr) -> Option<LocalId> {
    match &expr.kind {
        HirExprKind::Local(id) => Some(*id),
        HirExprKind::FieldAccess { receiver, .. }
        | HirExprKind::TupleIndex { receiver, .. }
        | HirExprKind::Index { receiver, .. } => root_local(receiver),
        _ => None,
    }
}
