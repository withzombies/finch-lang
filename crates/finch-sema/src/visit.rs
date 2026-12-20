//! Structural, pre-order traversal of typed Finch bodies. Keep these matches
//! exhaustive so adding syntax cannot silently skip nested calls in a pass.
//! Passes that model control flow or evaluation order need their own analysis.

// A single set of exhaustive matches defines both walks. Only the HIR
// borrow and the interpolated-string iterator differ between them.
macro_rules! traversal {
    ($expressions:ident $(, $access:tt)?) => {
        use crate::hir::{
            HirAssignTarget, HirBlock, HirCondition, HirExpr, HirExprKind, HirStmt, HirStmtKind,
        };

        pub trait Visitor {
            /// Inspect adjacent statements before descending into a block.
            fn enter_block(&mut self, _block: &$($access)? HirBlock) {}

            fn statement(&mut self, _statement: &$($access)? HirStmt) {}

            /// Return false to skip a nested loop body. Its conditions or iterable
            /// are visited first, while control still belongs to the enclosing loop.
            fn loop_body(&mut self, _body: &$($access)? HirBlock) -> bool {
                true
            }

            /// Return false to skip the children of this expression, for example
            /// when a nested closure belongs to a separate frame.
            fn expression(&mut self, _expr: &$($access)? HirExpr) -> bool {
                true
            }
        }

        impl<F: FnMut(&$($access)? HirExpr) -> bool> Visitor for F {
            fn expression(&mut self, expr: &$($access)? HirExpr) -> bool {
                self(expr)
            }
        }

        pub fn visit_block(block: &$($access)? HirBlock, visitor: &mut impl Visitor) {
            visitor.enter_block(block);
            for stmt in &$($access)? block.stmts {
                visit_stmt(stmt, visitor);
            }
            if let Some(tail) = &$($access)? block.tail_expr {
                visit_expr(tail, visitor);
            }
        }

        fn visit_stmt(stmt: &$($access)? HirStmt, visitor: &mut impl Visitor) {
            visitor.statement(stmt);
            match &$($access)? stmt.kind {
                HirStmtKind::Let { init, .. } | HirStmtKind::Var { init, .. } => {
                    if let Some(e) = init {
                        visit_expr(e, visitor);
                    }
                }
                HirStmtKind::ParLet { init, .. } => visit_expr(init, visitor),
                HirStmtKind::Assign { target, value, .. } => {
                    visit_target(target, visitor);
                    visit_expr(value, visitor);
                }
                HirStmtKind::Expr(e) => visit_expr(e, visitor),
                HirStmtKind::Return(Some(e)) => visit_expr(e, visitor),
                HirStmtKind::Guard {
                    conditions,
                    else_body,
                } => {
                    for c in conditions {
                        visit_cond(c, visitor);
                    }
                    visit_block(else_body, visitor);
                }
                HirStmtKind::While { conditions, body } => {
                    for c in conditions {
                        visit_cond(c, visitor);
                    }
                    if visitor.loop_body(body) {
                        visit_block(body, visitor);
                    }
                }
                HirStmtKind::For { iterable, body, .. } => {
                    visit_expr(iterable, visitor);
                    if visitor.loop_body(body) {
                        visit_block(body, visitor);
                    }
                }
                HirStmtKind::Return(None) | HirStmtKind::Break | HirStmtKind::Continue => {}
            }
        }

        fn visit_target(target: &$($access)? HirAssignTarget, visitor: &mut impl Visitor) {
            match target {
                HirAssignTarget::Field { receiver, .. } => visit_expr(receiver, visitor),
                HirAssignTarget::Index {
                    receiver, index, ..
                } => {
                    visit_expr(receiver, visitor);
                    visit_expr(index, visitor);
                }
                HirAssignTarget::Tuple(parts) => {
                    for part in parts {
                        visit_target(part, visitor);
                    }
                }
                HirAssignTarget::Local(_) | HirAssignTarget::Wildcard => {}
            }
        }

        fn visit_cond(cond: &$($access)? HirCondition, visitor: &mut impl Visitor) {
            match cond {
                HirCondition::Expr(e)
                | HirCondition::Let { value: e, .. }
                | HirCondition::Case { value: e, .. } => {
                    visit_expr(e, visitor);
                }
            }
        }

        pub fn visit_expr(expr: &$($access)? HirExpr, visitor: &mut impl Visitor) {
            if !visitor.expression(expr) {
                return;
            }
            match &$($access)? expr.kind {
                HirExprKind::Closure { body, .. } => visit_block(body, visitor),
                HirExprKind::Call {
                    callee,
                    receiver,
                    args,
                    ..
                } => {
                    if let Some(c) = callee {
                        visit_expr(c, visitor);
                    }
                    if let Some(r) = receiver {
                        visit_expr(r, visitor);
                    }
                    for a in args {
                        visit_expr(a, visitor);
                    }
                }
                HirExprKind::Binary { lhs, rhs, .. } => {
                    visit_expr(lhs, visitor);
                    visit_expr(rhs, visitor);
                }
                HirExprKind::Unary { operand, .. }
                | HirExprKind::Propagate(operand)
                | HirExprKind::ForceUnwrap(operand)
                | HirExprKind::BoxExistential { inner: operand, .. }
                | HirExprKind::FieldAccess {
                    receiver: operand, ..
                }
                | HirExprKind::ComputedPropAccess {
                    receiver: operand, ..
                }
                | HirExprKind::TupleIndex {
                    receiver: operand, ..
                }
                | HirExprKind::Expect { expr: operand, .. } => {
                    visit_expr(operand, visitor);
                }
                HirExprKind::FuncRef {
                    receiver: Some(r), ..
                } => {
                    visit_expr(r, visitor);
                }
                HirExprKind::Index {
                    receiver, index, ..
                } => {
                    visit_expr(receiver, visitor);
                    visit_expr(index, visitor);
                }
                HirExprKind::Tuple(items) | HirExprKind::ArrayLit(items) => {
                    for e in items {
                        visit_expr(e, visitor);
                    }
                }
                HirExprKind::InterpolatedString(parts) => {
                    for p in parts {
                        for e in p.$expressions() {
                            visit_expr(e, visitor);
                        }
                    }
                }
                HirExprKind::DictLit(entries) => {
                    for (k, v) in entries {
                        visit_expr(k, visitor);
                        visit_expr(v, visitor);
                    }
                }
                HirExprKind::Block(b) => visit_block(b, visitor),
                HirExprKind::If {
                    conditions,
                    then_branch,
                    else_branch,
                } => {
                    for c in conditions {
                        visit_cond(c, visitor);
                    }
                    visit_block(then_branch, visitor);
                    if let Some(eb) = else_branch {
                        visit_expr(eb, visitor);
                    }
                }
                HirExprKind::Match { subject, arms } => {
                    visit_expr(subject, visitor);
                    for arm in arms {
                        if let Some(g) = &$($access)? arm.guard {
                            visit_expr(g, visitor);
                        }
                        visit_expr(&$($access)? arm.body, visitor);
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
    };
}

traversal!(expressions);

pub(crate) mod mutable {
    traversal!(expressions_mut, mut);
}
