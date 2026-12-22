//! The prelude, child scopes and values that go to another task.

use finch_abi::symbols::*;
use finch_diagnostics::Span;
use finch_sema::{HirExpr, HirExprKind, IntKind, Ty, WellKnown};

use super::super::fn_lower::{CleanupFrame, FnLowerer};
use super::super::types::int_const;
use crate::builder::{AcquireSpec, ScopedSpec};
use crate::ir::{HandoffMeta, HandoffMode, MirCallee, MirType, Operand, Place, Rvalue, TrapReason};

impl FnLowerer<'_, '_> {
    pub(super) fn lower_print(&mut self, arg: &HirExpr, span: Span) -> Option<Operand> {
        let value = self.eval(arg)?;
        let ty = self.resolve_ty(&arg.ty);
        let (symbol, value) = match &ty {
            Ty::Int(kind) => {
                let signed = kind.is_signed();
                let value = if kind.bits() == 64 {
                    value
                } else {
                    let wide = MirType::Int { bits: 64, signed };
                    let value = Rvalue::int_cast(64, signed, value);
                    Operand::move_local(self.b.compute(wide, value, span))
                };
                (if signed { RT_PRINT_I64 } else { RT_PRINT_U64 }, value)
            }
            Ty::Float64 => (RT_PRINT_F64, value),
            Ty::Bool => (RT_PRINT_BOOL, value),
            Ty::String => (RT_PRINT_STR, value),
            _ => {
                let text = self.emit_to_string(value, &ty, span);
                (RT_PRINT_STR, Operand::move_local(text))
            }
        };
        self.emit_runtime_call(symbol, vec![value], None, span);
        Some(Operand::const_void())
    }

    /// `assert` traps only with debug assertions and `precondition` always
    /// does. Both always evaluate their arguments.
    pub(super) fn lower_assert(
        &mut self,
        args: &[HirExpr],
        is_assert: bool,
        span: Span,
    ) -> Option<Operand> {
        let mut values = self.eval_all(Vec::new(), args)?.into_iter();
        let condition = values.next()?;
        if is_assert && !self.ctx.options.debug_assertions {
            return Some(Operand::const_void());
        }
        let (symbol, reason) = if is_assert {
            (RT_ASSERT_FAIL, TrapReason::AssertionFailed)
        } else {
            (RT_PRECONDITION_FAIL, TrapReason::PreconditionFailed)
        };
        let ok = self.b.new_block();
        let fail = self.b.new_block();
        self.b.branch(condition, ok, fail, span);
        self.b.switch_to_block(fail);
        if let Some(message) = values.next() {
            let message = self.b.save(message, MirType::String, span);
            let [start, length] = [
                (RT_STRING_BYTES_PTR, MirType::RawPtr),
                (RT_STRING_BYTE_LEN, MirType::i64()),
            ]
            .map(|(symbol, ty)| {
                let message = vec![Operand::copy_local(message)];
                Operand::move_local(self.b.runtime_value(symbol, message, ty, span))
            });
            let position = int_const(IntKind::UInt32, i128::from(span.start.raw()));
            let operands = vec![
                start,
                length,
                Operand::NULL,
                Operand::const_i64(0),
                position,
            ];
            self.emit_runtime_call(symbol, operands, None, span);
        } else {
            // The runtime already names the failed check and its line.
            self.emit_assert_fail_call(symbol, String::new(), span);
        }
        self.b.trap(reason, span);
        self.b.switch_to_block(ok);
        Some(Operand::const_void())
    }

    /// An ordinary exit waits for all children. Cancellation during that wait
    /// discards the saved result and continues with the caller's outer cleanup.
    pub(super) fn lower_with_scope(
        &mut self,
        body: &HirExpr,
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let ty = Ty::well_known_opaque(WellKnown::Scope, vec![]);
        let ty = self.lower_ty(&ty);
        let scope = self
            .b
            .runtime_value(RT_SCOPE_BEGIN, vec![Operand::NULL], ty, span);
        self.cleanup_stack
            .push(CleanupFrame::ChildScope { scope_local: scope });
        // `return` and `?` leave the closure with a result of `withScope` and
        // not the enclosing function.
        super::super::waits::last_spawns(body, &mut self.ctx.last_spawns);
        let body = self.save_expr(body);
        let result = body.map(|body| {
            let ty = self.lower_ty(ret_ty);
            let result = (!ty.is_void()).then(|| self.b.new_temp(ty, None, span));
            self.call_closure_into(body, vec![Operand::copy_local(scope)], result, span);
            result
        });
        self.cleanup_stack.pop();
        let result = result?;
        let cancel = self.make_cancel_block(span);
        self.b.emit_scope_drain(scope, None, Some(cancel), span);
        Some(result.map_or_else(Operand::const_void, Operand::move_local))
    }

    /// `scoped(_:onExit:)` and `scoped(acquire:_:onExit:)`. All closures exist
    /// before the acquisition. The exit action is armed before the first
    /// cancellation check and runs masked after the children have ended.
    pub(super) fn lower_scoped_call(
        &mut self,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let (acquire, body, on_exit) = match args {
            [acquire, body, on_exit] => (Some(acquire), body, on_exit),
            [body, on_exit] => (None, body, on_exit),
            _ => {
                self.emit_internal_error("invalid scoped call", span);
                return None;
            }
        };
        let acquire = if let Some(expr) = acquire {
            let acquire = self.save_expr(expr)?;
            let resource_ty = match self.resolve_ty(&expr.ty) {
                Ty::Fn { ret, .. } => self.ctx.lower_ty(&ret),
                other => self.ctx.lower_ty(&other),
            };
            Some(AcquireSpec {
                callee: MirCallee::Closure(Place::local(acquire)),
                args: Vec::new(),
                resource_ty,
                commits_grant: true,
            })
        } else {
            None
        };
        let body = self.save_expr(body)?;
        let on_exit = self.save_expr(on_exit)?;
        let result_ty = self.lower_ty(ret_ty);
        let is_void = result_ty.is_void();
        let spec = ScopedSpec {
            acquire,
            result_ty,
            child_scope_local: None,
            outer_cancel: (self.b.func().is_cancellable).then(|| self.make_cancel_block(span)),
            outer_err: self.scoped_error_target(span),
            span,
        };
        let scoped = self.b.lower_scoped(
            spec,
            |b, resource, exits| {
                b.call(
                    MirCallee::Closure(Place::local(body)),
                    resource.map(Operand::copy_local).into_iter().collect(),
                    (!is_void).then(|| Place::local(exits.result_local)),
                    exits.ok_block,
                    Some(exits.err_block),
                    Some(exits.cancel_block),
                    false,
                    span,
                );
            },
            |b, resource| {
                let next = b.new_block();
                let cancelled = b.new_block();
                b.call(
                    MirCallee::Closure(Place::local(on_exit)),
                    resource.map(Operand::copy_local).into_iter().collect(),
                    None,
                    next,
                    None,
                    Some(cancelled),
                    false,
                    span,
                );
                b.switch_to_block(cancelled);
                b.trap(TrapReason::Unreachable, span);
                b.switch_to_block(next);
            },
        );
        Some(if is_void {
            Operand::const_void()
        } else {
            Operand::move_local(scoped.result_local)
        })
    }

    pub(super) fn lower_with_pool(
        &mut self,
        create: bool,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let [pool, body] = args else { return None };
        let pool = self.eval(pool)?;
        let handle = MirType::OpaqueHandle(self.ctx.ensure_pool_opaque());
        let pool = if create {
            self.b
                .runtime_value(RT_POOL_NEW, vec![pool], handle.clone(), span)
        } else {
            self.b.save(pool, handle.clone(), span)
        };
        let body = self.save_expr(body)?;
        let pool = vec![Operand::copy_local(pool)];
        let previous = self
            .b
            .runtime_value(RT_POOL_PUSH_AMBIENT, pool, handle, span);
        self.cleanup_stack.push(CleanupFrame::RuntimeCall {
            symbol: RT_POOL_POP_AMBIENT,
            argument: previous,
        });
        let ty = self.lower_ty(ret_ty);
        let out = (!ty.is_void()).then(|| self.b.new_temp(ty, None, span));
        self.call_closure_into(body, Vec::new(), out, span);
        self.cleanup_stack.pop();
        let previous = vec![Operand::copy_local(previous)];
        self.emit_runtime_call(RT_POOL_POP_AMBIENT, previous, None, span);
        Some(out.map_or_else(Operand::const_void, Operand::move_local))
    }

    /// Give the last argument to another task.
    pub(super) fn lower_publication(
        &mut self,
        symbol: &str,
        receiver: Operand,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let callee = MirCallee::runtime(symbol);
        let index = args.len();
        let (Some(payload), Some(publication)) = (args.last(), callee.publication()) else {
            self.emit_internal_error("unknown publication operation", span);
            return None;
        };
        if publication.payload() != index {
            self.emit_internal_error("invalid publication argument list", span);
            return None;
        }
        let operands = self.eval_all(vec![receiver], args)?;
        let ty = self.lower_ty(&payload.ty);
        let handoff = ty.needs_arc(&self.ctx.module).then(|| {
            // Callback captures have already passed the task checks. Channel
            // elements can also carry private state via an exclusive move.
            let shareable = publication.is_callback(index) || ty.is_send(&self.ctx.module);
            let mode = if shareable
                && matches!(operands.last(), Some(Operand::Copy(_)))
                && !matches!(payload.kind, HirExprKind::Move { .. })
            {
                HandoffMode::ShareCopy
            } else {
                HandoffMode::Transfer
            };
            HandoffMeta::single(index, mode)
        });
        let result = self.lower_ty(ret_ty);
        let out = (!result.is_void()).then(|| self.b.new_temp(result, None, span));
        let next = self.b.new_block();
        let cancel = Some(self.make_cancel_block(span));
        let dest = out.map(Place::local);
        self.b
            .publish(callee, operands, dest, next, None, cancel, handoff, span);
        self.b.switch_to_block(next);
        Some(out.map_or_else(Operand::const_void, Operand::move_local))
    }
}
