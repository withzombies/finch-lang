//! Eliminate direct self calls that only forward a result. A recursive
//! `par let` still starts its first child. Further children would only park
//! their parents, so let that child iterate on the scalar arguments.
//!
//! The proof is deliberately local. No user calls, outstanding siblings,
//! ownership changes, cleanups or task-dependent operations can occur on
//! the way to the next iteration. Other functions use ordinary lowering.
use finch_sema::hir::HirCondition;
use finch_sema::{
    CallTarget, FuncKind, HirBlock, HirExpr, HirExprKind, HirFunction, HirParam, HirPatternKind,
    HirStmt, HirStmtKind, Ty,
};

use super::LowerCtx;
use super::fn_lower::{FnLowerer, LocalBinding};
use crate::ir::{LocalId, Operand, Rvalue};

#[derive(Clone, Copy)]
pub(super) struct TailCall<'a> {
    params: &'a [HirParam],
    prefix: &'a [HirStmt],
    args: &'a [HirExpr],
    call: &'a HirExpr,
    pub parallel: bool,
}

impl<'a> TailCall<'a> {
    pub fn recognize(ctx: &LowerCtx<'_>, f: &'a HirFunction, body: &'a HirBlock) -> Option<Self> {
        if f.kind != FuncKind::Free || !f.generics.is_empty() {
            return None;
        }
        let (result, before) = if let Some(tail) = &body.tail_expr {
            (tail.as_ref(), body.stmts.as_slice())
        } else {
            let (last, rest) = body.stmts.split_last()?;
            let HirStmtKind::Return(Some(value)) = &last.kind else {
                return None;
            };
            (value, rest)
        };
        let (call, prefix, parallel) = if let HirExprKind::Local(id) = &result.kind {
            let (last, rest) = before.split_last()?;
            let HirStmtKind::ParLet {
                local,
                init,
                propagates: false,
                ..
            } = &last.kind
            else {
                return None;
            };
            if local != id {
                return None;
            }
            (init, rest, true)
        } else {
            (result, before, false)
        };
        let HirExprKind::Call {
            target: CallTarget::Direct { def_id, .. },
            callee: None,
            receiver: None,
            args,
        } = &call.kind
        else {
            return None;
        };
        if *def_id != f.def_id
            || result.ty != f.ret_ty
            || call.ty != f.ret_ty
            || args.len() != f.params.len()
            || !args
                .iter()
                .zip(&f.params)
                .all(|(arg, param)| !param.is_sending && arg.ty == param.ty && scalar(arg))
            || !prefix.iter().all(|stmt| step(ctx, stmt))
        {
            return None;
        }
        Some(Self {
            params: &f.params,
            prefix,
            args,
            call,
            parallel,
        })
    }
}

fn scalar(expr: &HirExpr) -> bool {
    matches!(expr.ty, Ty::Bool | Ty::Int(_) | Ty::Float64)
        && match &expr.kind {
            HirExprKind::IntLit { .. }
            | HirExprKind::FloatLit(_)
            | HirExprKind::BoolLit(_)
            | HirExprKind::Local(_) => true,
            HirExprKind::Unary { operand, .. } => scalar(operand),
            HirExprKind::Binary { lhs, rhs, .. } => scalar(lhs) && scalar(rhs),
            _ => false,
        }
}

fn step(ctx: &LowerCtx<'_>, stmt: &HirStmt) -> bool {
    match &stmt.kind {
        HirStmtKind::Let {
            pattern,
            init: Some(value),
        } => {
            matches!(pattern.kind, HirPatternKind::Binding(_))
                && pattern.ty == value.ty
                && scalar(value)
        }
        HirStmtKind::Expr(HirExpr {
            kind:
                HirExprKind::If {
                    conditions,
                    then_branch: branch,
                    else_branch: None,
                },
            ..
        })
        | HirStmtKind::Guard {
            conditions,
            else_body: branch,
        } => {
            conditions
                .iter()
                .all(|condition| matches!(condition, HirCondition::Expr(expr) if scalar(expr)))
                && branch.tail_expr.is_none()
                && branch.stmts.iter().all(|s| step(ctx, s))
        }
        // A complete memberwise construction cannot run a default initializer.
        HirStmtKind::Return(Some(value)) => match &value.kind {
            HirExprKind::Tuple(items) => items.iter().all(scalar),
            HirExprKind::Call {
                target: CallTarget::StructInit { struct_def, .. },
                args,
                ..
            } => {
                ctx.structs
                    .get(struct_def)
                    .is_some_and(|s| s.fields.len() == args.len())
                    && args.iter().all(scalar)
            }
            _ => scalar(value),
        },
        _ => false,
    }
}

impl FnLowerer<'_, '_> {
    pub(super) fn lower_tail_loop(&mut self, plan: TailCall<'_>) {
        let span = plan.call.span;
        // The first iteration starts with the function's parameters for
        // a normal call, or the evaluated initializer arguments for a child.
        let slots: Vec<_> = plan
            .params
            .iter()
            .map(|param| {
                let ty = self.lower_ty(&param.ty);
                self.b
                    .new_temp(ty, Some(param.int_name.clone()), param.span)
            })
            .collect();
        if plan.parallel {
            self.tail_arguments(plan.args, &slots);
            // The child received captures from the original prefix. It will
            // now compute its own prefix bindings for every iteration.
            self.locals.clear();
        } else {
            for (param, &slot) in plan.params.iter().zip(&slots) {
                let value = self.read_local(param.local_id, param.span);
                self.b.assign(slot, Rvalue::Use(value), param.span);
            }
        }
        for (param, &slot) in plan.params.iter().zip(&slots) {
            self.locals
                .insert(param.local_id, LocalBinding::Direct(slot));
        }

        let header = self.b.new_block();
        self.b.goto(header, span);
        self.b.switch_to_block(header);
        for stmt in plan.prefix {
            if !self.is_live() {
                return;
            }
            self.lower_stmt(stmt, None);
        }
        if self.is_live() {
            let advance = self.b.new_block();
            self.poll_loop_back_edge(advance, span);
            self.b.switch_to_block(advance);
            self.tail_arguments(plan.args, &slots);
            self.b.goto(header, span);
        }
    }

    fn tail_arguments(&mut self, args: &[HirExpr], slots: &[LocalId]) {
        // Snapshot *all* inputs before overwriting any slot. In particular
        // `flip(n - 1, right, left)` must swap the two values on every turn.
        let mut values = Vec::with_capacity(args.len());
        for arg in args {
            let value = self.lower_expr(arg);
            let ty = self.lower_ty(&arg.ty);
            let tmp = self.b.new_temp(ty, None, arg.span);
            self.b.assign(tmp, Rvalue::Use(value), arg.span);
            values.push(tmp);
        }
        for ((&slot, tmp), arg) in slots.iter().zip(values).zip(args) {
            self.b
                .assign(slot, Rvalue::Use(Operand::move_local(tmp)), arg.span);
        }
    }
}
