//! Actor method entry is an acquisition. Every method return, including a
//! cancelled or failed child, must hand back exactly the turn it acquired.
//! Keep this in MIR so the ARC pass sees the last use of the receiver.
use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::Ty;

use super::fn_lower::FnLowerer;
use crate::ir::{BlockId, ExitActionId, LocalId, MirCallee, Operand, ScopeId, TerminatorKind};

pub(super) struct Turn {
    guard: ExitActionId,
    denied: BlockId,
}

impl FnLowerer<'_, '_> {
    /// Only instance methods (including getters and specialized trait methods)
    /// can take a turn. An initializer builds an unpublished actor.
    pub(super) fn begin_turn(&mut self, span: Span) -> Option<Turn> {
        let Ty::Class { def, .. } = self.self_ty.as_ref()? else {
            return None;
        };
        if self.is_init || self.self_sema_local.is_none() || !self.ctx.classes.get(def)?.is_actor()
        {
            return None;
        }
        let params = self.b.func().params.clone();
        let (&receiver, arguments) = params.split_first()?;
        // A turn can retain any shareable argument after the caller resumes.
        for &p in arguments {
            if self.b.func().locals[p.index()]
                .ty
                .needs_arc(&self.ctx.module)
            {
                self.b.make_shared(p, span);
            }
        }
        let guard = self
            .b
            .func_mut()
            .add_exit_action(ScopeId::ROOT, Some(receiver), span);
        self.b.func_mut().actor_guard = Some(guard);
        let denied = self.b.new_block();
        let acquired = self.b.new_block();
        let body = self.b.new_block();
        let cancelled = self.b.new_block();
        self.b.call(
            MirCallee::runtime(symbols::RT_ACTOR_ENTER),
            vec![Operand::copy_local(receiver)],
            None,
            acquired,
            None,
            Some(denied),
            true,
            span,
        );
        self.b.switch_to_block(denied);
        self.b.propagate_cancel(span);
        self.b.switch_to_block(acquired);
        self.b.arm_exit_action(guard, span);
        self.b.poll_check(span);
        self.b.branch_on_cancellation(cancelled, body, span);
        self.b.switch_to_block(cancelled);
        self.b.propagate_cancel(span);
        self.b.switch_to_block(body);
        Some(Turn { guard, denied })
    }

    /// At this point the lexical cleanup paths are explicit. In particular
    /// the scope drain for an unread child can produce its own return block.
    pub(super) fn end_turn_on_all_exits(&mut self, turn: Option<Turn>) {
        let Some(turn) = turn else { return };
        let has_result = self.b.func().return_ty.needs_arc(&self.ctx.module);
        let blocks = self.b.func().blocks.len();
        for idx in 0..blocks {
            let block = &mut self.b.func_mut().blocks[idx];
            if block.id == turn.denied
                || !matches!(
                    block.terminator.as_ref().map(|t| &t.kind),
                    Some(
                        TerminatorKind::Return
                            | TerminatorKind::PropagateCancel
                            | TerminatorKind::PropagateError { .. }
                    )
                )
            {
                continue;
            }
            let id = block.id;
            let Some(exit) = block.terminator.take() else {
                continue;
            };
            let span = exit.span;
            self.b.switch_to_block(id);
            // A reply can point into a value also retained by the actor.
            // Publish before releasing exclusion to the next turn.
            if has_result && matches!(exit.kind, TerminatorKind::Return) {
                self.b.make_shared(LocalId::RETURN_PLACE, span);
            }
            self.b.set_cancel_mask(true, span);
            // ARC elaboration places the actual release after the last
            // private local, including branches guarded by drop flags.
            self.b.consume_exit_action(turn.guard, span);
            self.b.terminate(exit.kind, span);
        }
    }
}
