//! The stack of scopes that a function leaves: what each exit drains or closes,
//! and the edges that a cancelled task takes.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::Ty;

use super::fn_lower::{CleanupFrame, FnLowerer};
use super::types::RES_ERR_TAG;
use crate::ir::{BinaryOp, BlockId, EnumId, LocalId, MirCallee, MirType, Operand, Place, Rvalue};

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    /// If the current function returns `Result<T, E>`, returns `Some((result_enum_id, err_mir_ty))`.
    pub fn result_return_err_info(&mut self) -> Option<(EnumId, MirType)> {
        let ret_resolved = self.resolve_ty(&self.ret_ty);
        if let Ty::Result { err, .. } = &ret_resolved {
            let ret_mty = self.ctx.lower_ty(&ret_resolved);
            if let MirType::Enum(res_eid) = ret_mty {
                let err_mty = self.ctx.lower_ty(err);
                return Some((res_eid, err_mty));
            }
        }
        None
    }

    /// Emits teardown for a `par let` child scope. When `propagate_par_err` is true
    /// and this function returns `Result<T, E>`, a child's `par let ...?` failure
    /// returned by `rt_scope_drain` materializes `Result.err(e)` into `RETURN_PLACE`,
    /// drains `remaining_outer`, and returns cleanly (while ancestor cancellation
    /// still routes to `on_cancel`).
    pub fn emit_par_scope_drain(
        &mut self,
        scope_local: LocalId,
        cancel_first: bool,
        propagate_par_err: bool,
        remaining_outer: &[CleanupFrame],
        on_cancel: Option<BlockId>,
        span: Span,
    ) {
        let res_err_info = if propagate_par_err {
            self.result_return_err_info()
        } else {
            None
        };
        if cancel_first {
            self.b.call_next(
                MirCallee::runtime(symbols::RT_SCOPE_CANCEL),
                vec![Operand::copy_local(scope_local)],
                None,
                span,
            );
        }

        let Some((res_eid, err_mty)) = res_err_info else {
            self.b.emit_scope_drain(scope_local, None, on_cancel, span);
            return;
        };
        let err_box_local = self
            .b
            .new_temp(MirType::i64(), Some("par_scope_err_box".into()), span);
        let err_local = self.b.new_temp(err_mty, Some("par_scope_err".into()), span);
        let bb_ok = self.b.new_block();
        let bb_err = self.b.new_block();
        let bb_err_ret = self.b.new_block();

        self.b.emit_scope_drain(
            scope_local,
            Some(Place::local(err_box_local)),
            on_cancel,
            span,
        );
        self.b.switch_int(
            Operand::copy_local(err_box_local),
            vec![(0, bb_ok)],
            bb_err,
            span,
        );

        // The error box has left the scope. Drain the remaining outer
        // scopes, unpack `E` and return `.err(e)`.
        self.b.switch_to_block(bb_err);
        for outer in remaining_outer.iter().rev() {
            self.finish_cleanup(*outer, span);
        }
        self.b.call(
            MirCallee::runtime(symbols::RT_UNPACK_PAR_ERR),
            vec![Operand::copy_local(err_box_local)],
            Some(Place::local(err_local)),
            bb_err_ret,
            None,
            None,
            false,
            span,
        );
        self.b.switch_to_block(bb_err_ret);
        let err_res = self
            .b
            .new_temp(MirType::Enum(res_eid), Some("par_prop_err".into()), span);
        self.b.set_variant(
            err_res,
            res_eid,
            RES_ERR_TAG,
            vec![Operand::move_local(err_local)],
            span,
        );
        self.b.return_value(Operand::move_local(err_res), span);

        self.b.switch_to_block(bb_ok);
    }

    /// Emits cleanup drains for all active scope frames down to `target_depth` (innermost first).
    pub fn drain_child_scopes_to(&mut self, target_depth: usize, span: Span) {
        self.drain_child_scopes_to_with(target_depth, true, false, span);
    }

    /// Emits cleanup drains down to `target_depth` with explicit control over `ParScope` handling.
    pub fn drain_child_scopes_to_with(
        &mut self,
        target_depth: usize,
        cancel_par: bool,
        propagate_par_err: bool,
        span: Span,
    ) {
        let frames: Vec<CleanupFrame> = self.cleanup_stack[target_depth..].to_vec();
        self.drain_frames(&frames, cancel_par, propagate_par_err, span);
    }

    fn drain_frames(
        &mut self,
        frames: &[CleanupFrame],
        cancel_par: bool,
        propagate_par_err: bool,
        span: Span,
    ) {
        for idx in (0..frames.len()).rev() {
            if let CleanupFrame::ParScope { scope_local } = frames[idx] {
                // An explicit return can still be interrupted while waiting
                // for unread children. Only the outer frames remain live.
                let on_cancel = (!cancel_par && self.b.func().is_cancellable)
                    .then(|| self.cancel_block_for(&frames[..idx], span));
                self.emit_par_scope_drain(
                    scope_local,
                    cancel_par,
                    propagate_par_err,
                    &frames[..idx],
                    on_cancel,
                    span,
                );
            } else {
                self.finish_cleanup(frames[idx], span);
            }
        }
    }

    /// A propagated child failure has already selected its error. Outer
    /// scopes must still drain, without replacing that error with another.
    fn finish_cleanup(&mut self, frame: CleanupFrame, span: Span) {
        match frame {
            CleanupFrame::ChildScope { scope_local } | CleanupFrame::ParScope { scope_local } => {
                self.b.emit_scope_exit_drain(scope_local, span);
            }
            CleanupFrame::StreamCursor {
                cursor_local,
                scope_local,
            } => {
                self.emit_runtime_call(
                    symbols::RT_STREAM_CURSOR_CLOSE,
                    vec![Operand::copy_local(cursor_local)],
                    None,
                    span,
                );
                self.b.emit_scope_exit_drain(scope_local, span);
            }
            CleanupFrame::RuntimeCall { symbol, argument } => {
                self.emit_runtime_call(symbol, vec![Operand::copy_local(argument)], None, span);
            }
        }
    }

    /// Resume a scoped callback's error after its own exit action. The
    /// builder's default PropagateError is sufficient only at function
    /// depth. An enclosing traversal, pool or par scope still owns cleanup.
    pub fn scoped_error_target(&mut self, span: Span) -> Option<BlockId> {
        if self.cleanup_stack.is_empty() {
            return None;
        }
        let saved = self.b.current_block();
        let target = self.b.new_block();
        self.b.switch_to_block(target);
        self.drain_child_scopes_to(0, span);
        self.b.propagate_error(None, span);
        self.b.switch_to_block(saved);
        Some(target)
    }

    /// Poll every 64 iterations for loops whose body runs no Finch callback.
    pub(super) const SCALARS_PER_POLL: i64 = 64;

    /// Consume the status from the poll itself so a cancelled task runs its
    /// lexical cleanups even when no callback suspends. Drop cannot suspend.
    pub(super) fn poll_loop_back_edge(&mut self, header: BlockId, span: Span) {
        if self.ctx.options.holds_changes {
            let count = MirCallee::runtime(symbols::RT_CHANGE_ROUND);
            self.b.call_next(count, Vec::new(), None, span);
        }
        let cancel = self
            .b
            .func()
            .is_cancellable
            .then(|| self.cleanup_edge(span))
            .flatten();
        self.b.poll_or_cancel(header, cancel, span);
    }

    /// Batches cancellation polling on a non-callback loop whose `index` advances by 1.
    pub(super) fn poll_scalar_loop_back_edge(
        &mut self,
        index: LocalId,
        header: BlockId,
        span: Span,
    ) {
        if self.b.func().is_cancellable {
            let offset = self.b.compute(
                MirType::i64(),
                Rvalue::binary(
                    BinaryOp::BitAnd,
                    Operand::copy_local(index),
                    Operand::const_i64(Self::SCALARS_PER_POLL - 1),
                ),
                span,
            );
            let poll = self.b.new_block();
            self.b
                .switch_int(Operand::move_local(offset), vec![(0, poll)], header, span);
            self.b.switch_to_block(poll);
        }
        self.poll_loop_back_edge(header, span);
    }

    /// Creates a cancellation landing block that drains all active child scopes.
    /// If an active `ParScope` failed due to a child `par let ...?` error (rather than
    /// ancestor cancellation), returns `Result.err(e)` cleanly; otherwise propagates cancellation.
    pub fn make_cancel_block(&mut self, span: Span) -> BlockId {
        self.cancel_block_for(&self.cleanup_stack.clone(), span)
    }

    fn cancel_block_for(&mut self, frames: &[CleanupFrame], span: Span) -> BlockId {
        let saved_bb = self.b.current_block();
        let bb_cancel = self.b.new_block();
        self.b.switch_to_block(bb_cancel);
        self.drain_frames(frames, true, true, span);
        self.b.propagate_cancel(span);
        self.b.switch_to_block(saved_bb);
        bb_cancel
    }

    /// The edge for a call that a cancelled task leaves early. Code that
    /// runs masked, such as `Drop.drop`, has none.
    pub(super) fn cancel_edge(&mut self, span: Span) -> Option<BlockId> {
        self.b
            .func()
            .is_cancellable
            .then(|| self.make_cancel_block(span))
    }

    /// The cleanups that generated code has to run when a call inside it is
    /// cancelled. Without any, that code leaves the function by itself.
    pub(super) fn cleanup_edge(&mut self, span: Span) -> Option<BlockId> {
        (!self.cleanup_stack.is_empty()).then(|| self.make_cancel_block(span))
    }

    /// Open the scope of the `par let` children in a block.
    pub(super) fn enter_par_scope(&mut self, span: Span) -> LocalId {
        let scope_local = self
            .b
            .new_temp(MirType::RawPtr, Some("par_scope".into()), span);
        self.emit_runtime_call(
            symbols::RT_SCOPE_BEGIN,
            vec![Operand::NULL],
            Some(Place::local(scope_local)),
            span,
        );
        self.cleanup_stack
            .push(CleanupFrame::ParScope { scope_local });
        scope_local
    }
}
