//! Structural, pre-order traversal of typed Finch bodies. Keep these matches
//! exhaustive so adding syntax cannot silently skip nested calls in a pass.
//! Passes that model control flow or evaluation order need their own analysis.

// A single set of exhaustive matches defines both walks. Only the HIR
// borrow and the interpolated-string iterator differ between them. A shared
// walk can keep references to what it finds.
macro_rules! traversal {
    ([$($life:lifetime)?] $expressions:ident $(, $access:tt)?) => {
        use crate::hir::{
            HirAssignTarget, HirBlock, HirCondition, HirExpr, HirExprKind, HirPattern, HirStmt,
            HirStmtKind,
        };

        pub trait Visitor<$($life)?> {
            /// Inspect adjacent statements before descending into a block.
            fn enter_block(&mut self, _block: &$($life)? $($access)? HirBlock) {}

            fn statement(&mut self, _statement: &$($life)? $($access)? HirStmt) {}

            /// Return false to skip a nested loop body. Its conditions or iterable
            /// are visited first, while control still belongs to the enclosing loop.
            fn loop_body(&mut self, _body: &$($life)? $($access)? HirBlock) -> bool {
                true
            }

            /// Inspect the whole pattern of a declaration, loop, condition or arm.
            fn pattern(&mut self, _pattern: &$($life)? $($access)? HirPattern) {}

            /// Return false to skip the children of this expression, for example
            /// when a nested closure belongs to a separate frame. A visitor that
            /// has work to do after the children calls [`walk_expr`] and
            /// returns false.
            fn expression(&mut self, _expr: &$($life)? $($access)? HirExpr) -> bool {
                true
            }
        }

        impl<$($life,)? F: FnMut(&$($life)? $($access)? HirExpr) -> bool> Visitor<$($life)?> for F {
            fn expression(&mut self, expr: &$($life)? $($access)? HirExpr) -> bool {
                self(expr)
            }
        }

        pub fn visit_block<$($life)?>(block: &$($life)? $($access)? HirBlock, visitor: &mut impl Visitor<$($life)?>) {
            visitor.enter_block(block);
            for stmt in &$($access)? block.stmts {
                visit_stmt(stmt, visitor);
            }
            if let Some(tail) = &$($access)? block.tail_expr {
                visit_expr(tail, visitor);
            }
        }

        pub fn visit_stmt<$($life)?>(stmt: &$($life)? $($access)? HirStmt, visitor: &mut impl Visitor<$($life)?>) {
            visitor.statement(stmt);
            match &$($access)? stmt.kind {
                HirStmtKind::Let { pattern, init } | HirStmtKind::Var { pattern, init } => {
                    visitor.pattern(pattern);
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
                HirStmtKind::For { pattern, iterable, body, .. } => {
                    visitor.pattern(pattern);
                    visit_expr(iterable, visitor);
                    if visitor.loop_body(body) {
                        visit_block(body, visitor);
                    }
                }
                HirStmtKind::Return(None) | HirStmtKind::Break | HirStmtKind::Continue => {}
            }
        }

        fn visit_target<$($life)?>(target: &$($life)? $($access)? HirAssignTarget, visitor: &mut impl Visitor<$($life)?>) {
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

        fn visit_cond<$($life)?>(cond: &$($life)? $($access)? HirCondition, visitor: &mut impl Visitor<$($life)?>) {
            match cond {
                HirCondition::Expr(e) | HirCondition::Let { value: e, .. } => {
                    visit_expr(e, visitor);
                }
                HirCondition::Case { pattern, value } => {
                    visitor.pattern(pattern);
                    visit_expr(value, visitor);
                }
            }
        }

        pub fn visit_expr<$($life)?>(expr: &$($life)? $($access)? HirExpr, visitor: &mut impl Visitor<$($life)?>) {
            if visitor.expression(expr) {
                walk_expr(expr, visitor);
            }
        }

        /// Visit the parts of an expression, but not the expression itself.
        pub fn walk_expr<$($life)?>(expr: &$($life)? $($access)? HirExpr, visitor: &mut impl Visitor<$($life)?>) {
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
                | HirExprKind::ConvertFunction(operand)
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
                | HirExprKind::Check { expr: operand, .. } => {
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
                        visitor.pattern(&$($access)? arm.pattern);
                        if let Some(g) = &$($access)? arm.guard {
                            visit_expr(g, visitor);
                        }
                        visit_expr(&$($access)? arm.body, visitor);
                    }
                }
                HirExprKind::IntLit { .. }
                | HirExprKind::FloatLit(_)
                | HirExprKind::BoolLit(_)
                | HirExprKind::IsQuiet(_)
                | HirExprKind::NilLit
                | HirExprKind::StringLit(_)
                | HirExprKind::Constant(_)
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

traversal!(['hir] expressions);

pub mod mutable {
    traversal!([] expressions_mut, mut);
}

/// A statement that cannot reach the next statement also cannot contribute
/// a value to a surrounding expression. Nested branches carry this fact in
/// their type. A `guard` can succeed and a `par let` runs in a child.
pub(crate) fn statement_diverges(stmt: &HirStmt) -> bool {
    match &stmt.kind {
        HirStmtKind::Return(_) | HirStmtKind::Break | HirStmtKind::Continue => true,
        HirStmtKind::Let { init, .. } | HirStmtKind::Var { init, .. } => {
            init.as_ref().is_some_and(|expr| expr.ty.is_never())
        }
        HirStmtKind::Assign { value, .. } | HirStmtKind::Expr(value) => value.ty.is_never(),
        HirStmtKind::While { conditions, body } => {
            is_endless_condition(conditions) && !block_contains_break(body)
        }
        HirStmtKind::ParLet { .. } | HirStmtKind::Guard { .. } | HirStmtKind::For { .. } => false,
    }
}

/// `while true`: the loop ends only by leaving it from inside. Inference,
/// the initialization check and lowering to MIR all read the shape here.
pub fn is_endless_condition(conditions: &[HirCondition]) -> bool {
    matches!(
        conditions,
        [HirCondition::Expr(HirExpr {
            kind: HirExprKind::BoolLit(true),
            ..
        })]
    )
}

fn block_contains_break(blk: &HirBlock) -> bool {
    struct BreakFinder {
        found: bool,
    }

    impl Visitor<'_> for BreakFinder {
        fn statement(&mut self, stmt: &HirStmt) {
            self.found |= matches!(stmt.kind, HirStmtKind::Break);
        }

        fn loop_body(&mut self, _body: &HirBlock) -> bool {
            false
        }

        fn expression(&mut self, expr: &HirExpr) -> bool {
            !self.found && !matches!(expr.kind, HirExprKind::Closure { .. })
        }
    }

    let mut finder = BreakFinder { found: false };
    visit_block(blk, &mut finder);
    finder.found
}
