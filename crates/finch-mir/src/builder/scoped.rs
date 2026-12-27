//! The lowering template for `scoped(acquire:_:onExit:)` and the drain of a
//! task scope that its exits run first
//! (`guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`;
//! internal MIR lowering in historical design archive `book/mir.md`).

use finch_abi::symbols;
use finch_diagnostics::Span;

use super::MirBuilder;
use crate::ir::{
    BlockId, ExitActionId, LocalId, MirCallee, MirType, Operand, Place, Terminator, TerminatorKind,
};

impl MirBuilder {
    /// An abnormal exit already has a destination. Cancel the children and
    /// drain them before carrying on with the enclosing cleanup.
    pub fn emit_scope_exit_drain(&mut self, scope_local: LocalId, span: Span) -> BlockId {
        self.call_next(
            MirCallee::runtime(symbols::RT_SCOPE_CANCEL),
            vec![Operand::copy_local(scope_local)],
            None,
            span,
        );
        self.emit_scope_drain(scope_local, None, None, span)
    }

    /// Draining is a wait. An ancestor can cancel the caller even after
    /// the body has produced a value. Finish the scope and restore the mask
    /// on *both* edges before resuming either the caller or outer cleanup.
    /// The optional error slot receives a propagating `par let` failure.
    pub(crate) fn emit_scope_drain(
        &mut self,
        scope_local: LocalId,
        error_out: Option<Place>,
        on_cancel: Option<BlockId>,
        span: Span,
    ) -> BlockId {
        let completed = self.new_block();
        let interrupted = on_cancel.map(|_| self.new_block());
        self.set_cancel_mask(true, span);
        self.call(
            MirCallee::runtime(symbols::RT_SCOPE_DRAIN),
            vec![Operand::copy_local(scope_local)],
            error_out,
            completed,
            None,
            interrupted,
            false,
            span,
        );
        if let (Some(edge), Some(target)) = (interrupted, on_cancel) {
            self.switch_to_block(edge);
            self.end_masked_scope(scope_local, span);
            self.goto(target, span);
        }
        self.switch_to_block(completed);
        self.end_masked_scope(scope_local, span)
    }

    fn end_masked_scope(&mut self, scope_local: LocalId, span: Span) -> BlockId {
        self.call_next(
            MirCallee::runtime(symbols::RT_SCOPE_END),
            vec![Operand::move_local(scope_local)],
            None,
            span,
        );
        self.set_cancel_mask(false, span);
        self.current_block()
    }

    /// The enclosing cleanup block, or a new one that leaves the function.
    fn exit_block(&mut self, outer: Option<BlockId>, exit: TerminatorKind, span: Span) -> BlockId {
        outer.unwrap_or_else(|| {
            let block = self.new_block();
            self.func.blocks[block.index()].terminator = Some(Terminator::new(exit, span));
            block
        })
    }

    /// Lowers `scoped(acquire:_:onExit:)` or `scoped(_:onExit:)` following
    /// `guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`
    /// (internal MIR lowering in historical design archive `book/mir.md#scoped-operations`):
    ///
    /// 1. If `acquire` is present: call `acquire` (`commits_grant`) ->
    ///    on `cancel` jump straight to `outer_cancel` (NO armed action!).
    /// 2. In handoff block: **immediately** emit `ArmExitAction(id)` **before**
    ///    any `PollCheck`!
    /// 3. Emit `PollCheck` + `rt_cancel_is_requested` check: if cancelled, skip
    ///    the body and route directly to mandatory cleanup.
    /// 4. Run `body`, routing `ok`, `err`, and `cancel` through optional child
    ///    scope drain and then masked `ConsumeExitAction` + `onExit`!
    /// 5. Resume the saved outcome (`ok` -> `after_block` with `result_local`,
    ///    `err` -> `outer_err` or `PropagateError`, `cancel` -> `outer_cancel` or
    ///    `PropagateCancel`).
    pub fn lower_scoped<B, E>(
        &mut self,
        spec: ScopedSpec,
        build_body: B,
        mut build_on_exit: E,
    ) -> ScopedResult
    where
        B: FnOnce(&mut Self, Option<LocalId>, ScopedBodyTargets),
        E: FnMut(&mut Self, Option<LocalId>),
    {
        let span = spec.span;
        let scoped_scope = self.push_scope(span);

        let result_local =
            self.new_temp(spec.result_ty.clone(), Some("scoped_result".into()), span);

        let resource_local = spec
            .acquire
            .as_ref()
            .map(|a| self.new_temp(a.resource_ty.clone(), Some("acquired".into()), span));

        let action_id = self
            .func
            .add_exit_action(scoped_scope, resource_local, span);

        let bb_handoff = self.new_block();
        let bb_body = self.new_block();
        let bb_body_ok = self.new_block();
        let bb_body_err = self.new_block();
        let bb_body_cancel = self.new_block();
        let bb_after = self.new_block();

        let cancel = TerminatorKind::PropagateCancel;
        let fail = TerminatorKind::PropagateError { error: None };
        let bb_acq_cancel = self.exit_block(spec.outer_cancel, cancel.clone(), span);
        let bb_resume_err = self.exit_block(spec.outer_err, fail, span);
        let bb_resume_cancel = self.exit_block(spec.outer_cancel, cancel, span);

        // Step 1: Acquire (if present) or jump directly to arming.
        if let Some(acq) = spec.acquire {
            let dest = resource_local.map(Place::local);
            self.call(
                acq.callee,
                acq.args,
                dest,
                bb_handoff,
                None,
                Some(bb_acq_cancel),
                acq.commits_grant,
                span,
            );
        } else {
            self.goto(bb_handoff, span);
        }

        // Step 2: Handoff — ARM exit action BEFORE PollCheck!
        self.switch_to_block(bb_handoff);
        self.arm_exit_action(action_id, span);
        self.poll_check(span);

        // Step 3: Skip body if cancellation was observed right after arming.
        self.branch_on_cancellation(bb_body_cancel, bb_body, span);

        // Step 4: Body block.
        self.switch_to_block(bb_body);
        build_body(
            self,
            resource_local,
            ScopedBodyTargets {
                result_local,
                ok_block: bb_body_ok,
                err_block: bb_body_err,
                cancel_block: bb_body_cancel,
            },
        );
        if !self.func.blocks[self.current_block.index()].is_terminated() {
            self.goto(bb_body_ok, span);
        }

        // Step 5: Outcome-preserving cleanup paths (drain dependent children outside
        // `onExit`, then run masked `ConsumeExitAction` + `onExit`, then resume outcome).
        for (cleanup_bb, resume_bb) in [
            (bb_body_ok, bb_after),
            (bb_body_err, bb_resume_err),
            (bb_body_cancel, bb_resume_cancel),
        ] {
            self.switch_to_block(cleanup_bb);
            if let Some(child_scope) = spec.child_scope_local {
                let _ = self.emit_scope_exit_drain(child_scope, span);
            }
            self.set_cancel_mask(true, span);
            self.consume_exit_action(action_id, span);
            build_on_exit(self, resource_local);
            if !self.func.blocks[self.current_block.index()].is_terminated() {
                self.set_cancel_mask(false, span);
                self.goto(resume_bb, span);
            }
        }

        self.pop_scope();
        self.switch_to_block(bb_after);

        ScopedResult {
            action_id,
            resource_local,
            result_local,
            after_block: bb_after,
        }
    }
}

/// Acquisition specification for `scoped(acquire:_:onExit:)`.
#[derive(Debug, Clone)]
pub struct AcquireSpec {
    /// Acquisition callee (e.g. `rt_mutex_lock`, `rt_semaphore_acquire`, `gate.enter`).
    pub callee: MirCallee,
    /// Arguments passed to `acquire`.
    pub args: Vec<Operand>,
    /// Type `R` returned by `acquire` and passed to both `body` and `onExit`.
    pub resource_ty: MirType,
    /// `true` if a normal return commits a grant that must be armed before any `PollCheck`.
    pub commits_grant: bool,
}

/// Configuration for [`MirBuilder::lower_scoped`].
#[derive(Debug, Clone)]
pub struct ScopedSpec {
    /// Optional `acquire:` call (`None` for two-closure `scoped { ... } onExit: { ... }`).
    pub acquire: Option<AcquireSpec>,
    /// Result type `T` produced by the body.
    pub result_ty: MirType,
    /// Optional child scope local that must be drained before `onExit` runs.
    pub child_scope_local: Option<LocalId>,
    /// Optional enclosing error cleanup block (`None` emits `PropagateError`).
    pub outer_err: Option<BlockId>,
    /// Optional enclosing cancel cleanup block (`None` emits `PropagateCancel`).
    pub outer_cancel: Option<BlockId>,
    /// Source span of the `scoped` invocation.
    pub span: Span,
}

/// Continuation blocks handed to the body builder callback of [`MirBuilder::lower_scoped`].
#[derive(Debug, Clone, Copy)]
pub struct ScopedBodyTargets {
    /// Local slot where the body stores its normal return value.
    pub result_local: LocalId,
    /// Block to jump to on normal body completion.
    pub ok_block: BlockId,
    /// Block to jump to on propagated body error.
    pub err_block: BlockId,
    /// Block to jump to on body cancellation.
    pub cancel_block: BlockId,
}

/// Artifacts returned by [`MirBuilder::lower_scoped`].
#[derive(Debug, Clone, Copy)]
pub struct ScopedResult {
    /// Registered `ExitActionId` armed/consumed by this `scoped` lowering.
    pub action_id: ExitActionId,
    /// Local holding the acquired resource (`None` when `acquire` was omitted).
    pub resource_local: Option<LocalId>,
    /// Local holding the body's result on normal completion.
    pub result_local: LocalId,
    /// Continuation block after `scoped` exits normally.
    pub after_block: BlockId,
}
