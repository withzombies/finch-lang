//! `L0001` (`never-mutated-var`): detects `var` local bindings that are never
//! reassigned or mutated via compound, index, or field assignment.

use std::collections::{HashMap, HashSet};

use finch_diagnostics::Span;
use finch_sema::hir::{HirAssignTarget, HirCondition};
use finch_sema::{
    HirBlock, HirExpr, HirExprKind, HirLocal, HirPattern, HirPatternKind, HirStmt, HirStmtKind,
    LocalId,
};

use crate::rules::LintContext;
use crate::{CheckedModules, LintCode};

struct VarDecl {
    /// Bound locals belonging to this `var` statement (1 for simple `var x = ...`).
    locals: Vec<(LocalId, String)>,
    stmt_span: Span,
}

/// Runs `L0001` (`never-mutated-var`) across all non-synthesized HIR bodies in `modules`.
pub fn check_modules(modules: &CheckedModules, ctx: &mut LintContext<'_>) {
    if ctx.config.is_allowed(LintCode::L0001) {
        return;
    }
    ctx.for_each_body(modules, |func, body, ctx| {
        check_body(&func.locals, body, ctx)
    });
}

fn check_body(root_locals: &[HirLocal], body: &HirBlock, ctx: &mut LintContext<'_>) {
    let mut local_names: HashMap<LocalId, String> = HashMap::new();
    for local in root_locals {
        if local.is_var && !local.is_param && !local.is_self && local.name != "_" {
            local_names.insert(local.id, local.name.clone());
        }
    }

    let mut collector = MutabilityCollector {
        local_names,
        var_decls: Vec::new(),
        mutated: HashSet::new(),
    };
    collector.visit_block(body);

    for decl in collector.var_decls {
        if decl.locals.is_empty() || decl.stmt_span.is_dummy() {
            continue;
        }
        // Only flag a destructuring `var (a, b) = ...` if none of its bindings are mutated.
        let any_mutated = decl
            .locals
            .iter()
            .any(|(id, _)| collector.mutated.contains(id));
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

struct MutabilityCollector {
    local_names: HashMap<LocalId, String>,
    var_decls: Vec<VarDecl>,
    mutated: HashSet<LocalId>,
}

impl MutabilityCollector {
    fn visit_block(&mut self, block: &HirBlock) {
        for stmt in &block.stmts {
            self.visit_stmt(stmt);
        }
        if let Some(tail) = &block.tail_expr {
            self.visit_expr(tail);
        }
    }

    fn visit_stmt(&mut self, stmt: &HirStmt) {
        match &stmt.kind {
            HirStmtKind::Var { pattern, init } => {
                if let Some(expr) = init {
                    self.visit_expr(expr);
                    let mut bound = Vec::new();
                    self.collect_pattern_bindings(pattern, &mut bound);
                    if !bound.is_empty() {
                        self.var_decls.push(VarDecl {
                            locals: bound,
                            stmt_span: stmt.span,
                        });
                    }
                }
            }
            HirStmtKind::Let { init: Some(e), .. }
            | HirStmtKind::ParLet { init: e, .. }
            | HirStmtKind::Return(Some(e))
            | HirStmtKind::Expr(e) => self.visit_expr(e),
            HirStmtKind::Assign { target, value, .. } => {
                self.mark_assign_target(target);
                self.visit_expr(value);
            }
            HirStmtKind::Guard {
                conditions,
                else_body,
            } => {
                for c in conditions {
                    self.visit_condition(c);
                }
                self.visit_block(else_body);
            }
            HirStmtKind::While { conditions, body } => {
                for c in conditions {
                    self.visit_condition(c);
                }
                self.visit_block(body);
            }
            HirStmtKind::For { iterable, body, .. } => {
                self.visit_expr(iterable);
                self.visit_block(body);
            }
            HirStmtKind::Let { init: None, .. }
            | HirStmtKind::Return(None)
            | HirStmtKind::Break
            | HirStmtKind::Continue => {}
        }
    }

    fn visit_condition(&mut self, cond: &HirCondition) {
        match cond {
            HirCondition::Expr(e)
            | HirCondition::Let { value: e, .. }
            | HirCondition::Case { value: e, .. } => self.visit_expr(e),
        }
    }

    fn visit_expr(&mut self, expr: &HirExpr) {
        match &expr.kind {
            HirExprKind::Closure {
                locals,
                captures,
                body,
                ..
            } => {
                for local in locals {
                    if local.is_var && !local.is_param && !local.is_self && local.name != "_" {
                        self.local_names.insert(local.id, local.name.clone());
                    }
                }
                for cap in captures {
                    if cap.is_mutated {
                        self.mutated.insert(cap.local);
                    }
                }
                self.visit_block(body);
            }
            HirExprKind::Block(body) => self.visit_block(body),
            HirExprKind::InterpolatedString(parts) => {
                for part in parts {
                    for e in part.expressions() {
                        self.visit_expr(e);
                    }
                }
            }
            HirExprKind::FuncRef {
                receiver: Some(r), ..
            } => self.visit_expr(r),
            HirExprKind::Tuple(elems) | HirExprKind::ArrayLit(elems) => {
                for e in elems {
                    self.visit_expr(e);
                }
            }
            HirExprKind::DictLit(entries) => {
                for (k, v) in entries {
                    self.visit_expr(k);
                    self.visit_expr(v);
                }
            }
            HirExprKind::Unary { operand, .. }
            | HirExprKind::FieldAccess {
                receiver: operand, ..
            }
            | HirExprKind::ComputedPropAccess {
                receiver: operand, ..
            }
            | HirExprKind::TupleIndex {
                receiver: operand, ..
            }
            | HirExprKind::Propagate(operand)
            | HirExprKind::ForceUnwrap(operand)
            | HirExprKind::BoxExistential { inner: operand, .. }
            | HirExprKind::Expect { expr: operand, .. } => self.visit_expr(operand),
            HirExprKind::Binary { lhs, rhs, .. }
            | HirExprKind::Index {
                receiver: lhs,
                index: rhs,
                ..
            } => {
                self.visit_expr(lhs);
                self.visit_expr(rhs);
            }
            HirExprKind::Call {
                callee,
                receiver,
                args,
                ..
            } => {
                if let Some(c) = callee {
                    self.visit_expr(c);
                }
                if let Some(r) = receiver {
                    self.visit_expr(r);
                }
                for a in args {
                    self.visit_expr(a);
                }
            }
            HirExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } => {
                for c in conditions {
                    self.visit_condition(c);
                }
                self.visit_block(then_branch);
                if let Some(eb) = else_branch {
                    self.visit_expr(eb);
                }
            }
            HirExprKind::Match { subject, arms } => {
                self.visit_expr(subject);
                for arm in arms {
                    if let Some(g) = &arm.guard {
                        self.visit_expr(g);
                    }
                    self.visit_expr(&arm.body);
                }
            }
            HirExprKind::IntLit { .. }
            | HirExprKind::FloatLit(_)
            | HirExprKind::BoolLit(_)
            | HirExprKind::NilLit
            | HirExprKind::StringLit(_)
            | HirExprKind::Local(_)
            | HirExprKind::Move { .. }
            | HirExprKind::ModuleLet(_)
            | HirExprKind::FuncRef { receiver: None, .. }
            | HirExprKind::EnumUnit { .. }
            | HirExprKind::Error => {}
        }
    }

    fn collect_pattern_bindings(&self, pat: &HirPattern, out: &mut Vec<(LocalId, String)>) {
        match &pat.kind {
            HirPatternKind::Binding(id) => {
                if let Some(name) = self.local_names.get(id) {
                    out.push((*id, name.clone()));
                }
            }
            HirPatternKind::Tuple(elems) | HirPatternKind::Or(elems) => {
                for e in elems {
                    self.collect_pattern_bindings(e, out);
                }
            }
            HirPatternKind::EnumCase { args, .. } => {
                for a in args {
                    self.collect_pattern_bindings(a, out);
                }
            }
            HirPatternKind::Wildcard | HirPatternKind::Literal(_) | HirPatternKind::Error => {}
        }
    }

    fn mark_assign_target(&mut self, target: &HirAssignTarget) {
        match target {
            HirAssignTarget::Local(id) => {
                self.mutated.insert(*id);
            }
            HirAssignTarget::Field { receiver, .. } => {
                if let Some(root) = root_local(receiver) {
                    self.mutated.insert(root);
                }
                self.visit_expr(receiver);
            }
            HirAssignTarget::Index {
                receiver, index, ..
            } => {
                if let Some(root) = root_local(receiver) {
                    self.mutated.insert(root);
                }
                self.visit_expr(receiver);
                self.visit_expr(index);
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
