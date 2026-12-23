//! Structured [`MirBuilder`] and canonical control-flow lowering templates for
//! `scoped(acquire:_:onExit:)` and `par let` (`?` and plain)
//! (`guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`,
//! `guide/src/green-threads.md`;
//! internal MIR lowering in historical design archive `book/mir.md`).

use finch_abi::symbols;
use finch_diagnostics::Span;

use crate::ir::{
    BlockId, ExitActionId, FuncId, HandoffArg, HandoffMeta, LocalId, LocalKind, MirCallee,
    MirConst, MirFunction, MirModule, MirType, Operand, Place, Rvalue, ScopeId, Statement,
    StatementKind, Terminator, TerminatorKind, TrapReason,
};

/// Stateful MIR function builder tracking the active insertion block and lexical scope.
#[derive(Debug)]
pub struct MirBuilder {
    func: MirFunction,
    current_block: BlockId,
    current_scope: ScopeId,
}

impl MirBuilder {
    /// Creates a new `MirBuilder` positioned at `bb0` in `ScopeId::ROOT`.
    pub fn new(func: MirFunction) -> Self {
        Self {
            func,
            current_block: BlockId::ENTRY,
            current_scope: ScopeId::ROOT,
        }
    }

    /// Creates a new function and builder directly.
    pub fn new_function(
        id: FuncId,
        symbol: impl Into<String>,
        params: Vec<(Option<String>, MirType, Span)>,
        return_ty: MirType,
        span: Span,
    ) -> Self {
        Self::new(MirFunction::new(id, symbol, params, return_ty, span))
    }

    /// Consumes the builder and returns the completed [`MirFunction`].
    pub fn finish(self) -> MirFunction {
        self.func
    }

    /// Immutable reference to the function being built.
    pub fn func(&self) -> &MirFunction {
        &self.func
    }

    /// Mutable reference to the function being built.
    pub fn func_mut(&mut self) -> &mut MirFunction {
        &mut self.func
    }

    /// Returns the currently active basic block.
    pub const fn current_block(&self) -> BlockId {
        self.current_block
    }

    /// Returns the currently active lexical scope.
    pub const fn current_scope(&self) -> ScopeId {
        self.current_scope
    }

    /// Switches insertion to `block`.
    pub fn switch_to_block(&mut self, block: BlockId) {
        self.current_block = block;
    }

    /// Allocates a new basic block without switching to it.
    pub fn new_block(&mut self) -> BlockId {
        self.func.add_block()
    }

    /// Enters a new child lexical scope under the current scope.
    pub fn push_scope(&mut self, span: Span) -> ScopeId {
        let child = self.func.add_scope(self.current_scope, span);
        self.current_scope = child;
        child
    }

    /// Pops back to the parent lexical scope (no-op at `ScopeId::ROOT`).
    pub fn pop_scope(&mut self) {
        if let Some(parent) = self.func.scope(self.current_scope).and_then(|s| s.parent) {
            self.current_scope = parent;
        }
    }

    /// Allocates a user local slot in the current scope.
    pub fn new_local(
        &mut self,
        ty: MirType,
        is_mutable: bool,
        name: Option<String>,
        span: Span,
    ) -> LocalId {
        self.func.add_local(
            ty,
            LocalKind::User,
            is_mutable,
            name,
            span,
            self.current_scope,
        )
    }

    /// Allocates a mutable compiler temporary in the current scope.
    pub fn new_temp(&mut self, ty: MirType, name: Option<String>, span: Span) -> LocalId {
        self.func
            .add_local(ty, LocalKind::Temp, true, name, span, self.current_scope)
    }

    /// Allocates a boolean `DropFlag` local tracking `tracked`.
    pub fn new_drop_flag(&mut self, tracked: LocalId, span: Span) -> LocalId {
        self.func.add_local(
            MirType::Bool,
            LocalKind::DropFlag { tracked },
            true,
            Some(format!("drop_flag_{}", tracked.raw())),
            span,
            self.current_scope,
        )
    }

    /// Appends a [`Statement`] to the current basic block.
    pub fn emit(&mut self, kind: StatementKind, span: Span) {
        self.func.blocks[self.current_block.index()]
            .statements
            .push(Statement::new(kind, span));
    }

    /// Emits `dest = value`.
    pub fn assign(&mut self, dest: impl Into<Place>, value: Rvalue, span: Span) {
        self.emit(
            StatementKind::Assign {
                dest: dest.into(),
                value,
            },
            span,
        );
    }

    /// Emits `RcInc(place)`.
    pub fn rc_inc(&mut self, place: impl Into<Place>, span: Span) {
        self.emit(StatementKind::RcInc(place.into()), span);
    }

    /// Emits `RcDec(place, cyclic)`.
    pub fn rc_dec(&mut self, place: impl Into<Place>, cyclic: bool, span: Span) {
        self.emit(
            StatementKind::RcDec {
                place: place.into(),
                cyclic,
            },
            span,
        );
    }

    /// Emits `MakeShared(place)`.
    pub fn make_shared(&mut self, place: impl Into<Place>, span: Span) {
        self.emit(StatementKind::MakeShared(place.into()), span);
    }

    /// Emits `MakeSharedLeaves(place)`.
    pub fn make_shared_leaves(&mut self, place: impl Into<Place>, span: Span) {
        self.emit(StatementKind::MakeSharedLeaves(place.into()), span);
    }

    /// Emits `FlushSuspects`.
    pub fn flush_suspects(&mut self, span: Span) {
        self.emit(StatementKind::FlushSuspects, span);
    }

    /// Emits `ArmExitAction(id)`.
    pub fn arm_exit_action(&mut self, id: ExitActionId, span: Span) {
        self.emit(StatementKind::ArmExitAction(id), span);
    }

    /// Emits `ConsumeExitAction(id)`.
    pub fn consume_exit_action(&mut self, id: ExitActionId, span: Span) {
        self.emit(StatementKind::ConsumeExitAction(id), span);
    }

    /// Emits `SetCancelMask(masked)`.
    pub fn set_cancel_mask(&mut self, masked: bool, span: Span) {
        self.emit(StatementKind::SetCancelMask(masked), span);
    }

    /// Emits `SetKeyCallback(begins)`.
    pub fn set_key_callback(&mut self, begins: bool, span: Span) {
        self.emit(StatementKind::SetKeyCallback(begins), span);
    }

    /// Emits `StorageDead(local)`.
    pub fn storage_dead(&mut self, local: LocalId, span: Span) {
        self.emit(StatementKind::StorageDead(local), span);
    }

    /// If no lexical cleanup is active, a cancelled call propagates directly.
    /// Even loops generated inside comparisons and formatting need this edge.
    pub(crate) fn propagate_cancel_block(&mut self, span: Span) -> BlockId {
        let block = self.new_block();
        self.func.blocks[block.index()].terminator =
            Some(Terminator::new(TerminatorKind::PropagateCancel, span));
        block
    }

    /// Give generated loops and source loops the same cancellation points.
    /// Non-suspending functions such as Drop cannot switch tasks.
    pub(crate) fn poll_or_cancel(&mut self, next: BlockId, cleanup: Option<BlockId>, span: Span) {
        if !self.func.is_cancellable {
            self.goto(next, span);
            return;
        }
        let cancel = cleanup.unwrap_or_else(|| self.propagate_cancel_block(span));
        self.call(
            MirCallee::runtime(symbols::RT_POLL_CHECK),
            // A null task selects the current worker's active task.
            vec![Operand::NULL],
            None,
            next,
            None,
            Some(cancel),
            false,
            span,
        );
    }

    /// Poll after arming a grant. The caller checks cancellation with
    /// `branch_on_cancellation` before entering the protected body.
    pub fn poll_check(&mut self, span: Span) {
        self.emit(StatementKind::PollCheck, span);
    }

    /// Test cancellation on the active task. The scheduler ABI takes a
    /// null task pointer here, just as it does for polling and yielding.
    pub(crate) fn branch_on_cancellation(
        &mut self,
        cancelled: BlockId,
        active: BlockId,
        span: Span,
    ) {
        let flag = self.new_temp(MirType::Bool, Some("cancel_pending".into()), span);
        self.call_next(
            MirCallee::runtime(symbols::RT_CANCEL_IS_REQUESTED),
            vec![Operand::NULL],
            Some(Place::local(flag)),
            span,
        );
        self.branch(Operand::move_local(flag), cancelled, active, span);
    }

    /// Sets the terminator of the current block.
    pub fn terminate(&mut self, kind: TerminatorKind, span: Span) {
        self.func.blocks[self.current_block.index()].terminator = Some(Terminator::new(kind, span));
    }

    /// Terminates the current block with `Goto(target)`.
    pub fn goto(&mut self, target: BlockId, span: Span) {
        self.terminate(TerminatorKind::Goto(target), span);
    }

    /// Terminates the current block with `SwitchInt`.
    pub fn switch_int(
        &mut self,
        discr: Operand,
        targets: Vec<(i128, BlockId)>,
        otherwise: BlockId,
        span: Span,
    ) {
        self.terminate(
            TerminatorKind::SwitchInt {
                discr,
                targets,
                otherwise,
            },
            span,
        );
    }

    /// Terminates the current block with `Return`.
    pub fn ret(&mut self, span: Span) {
        self.terminate(TerminatorKind::Return, span);
    }

    /// Terminates the current block with `PropagateError`.
    pub fn propagate_error(&mut self, error: Option<Operand>, span: Span) {
        self.terminate(TerminatorKind::PropagateError { error }, span);
    }

    /// Terminates the current block with `PropagateCancel`.
    pub fn propagate_cancel(&mut self, span: Span) {
        self.terminate(TerminatorKind::PropagateCancel, span);
    }

    /// Terminates the current block with `Trap`.
    pub fn trap(&mut self, reason: TrapReason, span: Span) {
        self.terminate(TerminatorKind::Trap { reason }, span);
    }

    /// Terminates the current block with a three-way `Call`.
    #[allow(clippy::too_many_arguments)]
    pub fn call(
        &mut self,
        callee: MirCallee,
        args: Vec<Operand>,
        dest: Option<Place>,
        ok: BlockId,
        err: Option<BlockId>,
        cancel: Option<BlockId>,
        commits_grant: bool,
        span: Span,
    ) {
        self.terminate(
            TerminatorKind::Call {
                callee,
                args,
                dest,
                ok,
                err,
                cancel,
                commits_grant,
                handoff: None,
            },
            span,
        );
    }

    /// A call that publishes arguments to another task. When metadata is
    /// omitted, runtime publication calls infer it from the argument operands.
    #[allow(clippy::too_many_arguments)]
    pub fn publish(
        &mut self,
        callee: MirCallee,
        args: Vec<Operand>,
        dest: Option<Place>,
        ok: BlockId,
        err: Option<BlockId>,
        cancel: Option<BlockId>,
        handoff: Option<HandoffMeta>,
        span: Span,
    ) {
        self.terminate(
            TerminatorKind::Call {
                callee,
                args,
                dest,
                ok,
                err,
                cancel,
                commits_grant: false,
                handoff: handoff.map(Box::new),
            },
            span,
        );
    }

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

    // -----------------------------------------------------------------------
    // Canonical Lowering Template 1: `scoped(acquire:_:onExit:)`
    // -----------------------------------------------------------------------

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
            .map(|a| self.new_local(a.resource_ty.clone(), false, Some("acquired".into()), span));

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

    // -----------------------------------------------------------------------
    // Canonical Lowering Template 2: `par let` (`?` and plain)
    // -----------------------------------------------------------------------

    /// Lowers a `par let x = callee(args...)` (or `par let x = callee(args...)?`)
    /// declaration following `guide/src/green-threads.md#structured-parallelism-with-par-let`
    /// (internal MIR lowering in historical design archive `book/mir.md#lowering-a-parallel-initializer`):
    ///
    /// - Synthesizes the child entry thunk in `module`:
    ///   - When `propagate_err == true`: inspects the `Result` discriminant inside
    ///     the child thunk and immediately calls `rt_scope_signal_err` on `.err`
    ///     before finishing child cleanup!
    ///   - When `propagate_err == false`: publishes the entire result value
    ///     without signalling failure.
    /// - In the parent function: allocates a lazy first-read `ParLetSlot`
    ///   (`resolved_flag`, `task_handle`, `value_local`) and spawns the child
    ///   via `rt_scope_spawn` (recording `HandoffMeta` on the spawn block).
    pub fn lower_par_let(&mut self, module: &mut MirModule, spec: ParLetSpec) -> ParLetSlot {
        let span = spec.span;

        // 1. Build child entry thunk function in `module`.
        let thunk_id = module.next_func_id();
        let thunk_symbol = format!("{}$par_thunk_{}", self.func.symbol, thunk_id.raw());

        let mut thunk_params = Vec::with_capacity(1 + spec.arg_tys.len());
        thunk_params.push((Some("scope".into()), MirType::RawPtr, span));
        for (i, ty) in spec.arg_tys.iter().enumerate() {
            thunk_params.push((Some(format!("arg{i}")), ty.clone(), span));
        }

        let mut tb = MirBuilder::new_function(
            thunk_id,
            thunk_symbol,
            thunk_params,
            spec.resolved_ty.clone(),
            span,
        );
        tb.func.parent_waits = spec.parent_waits;
        let thunk_scope_param = LocalId::new(1);
        let forwarded_args: Vec<Operand> = (0..spec.arg_tys.len())
            .map(|i| Operand::move_local(LocalId::new((i + 2) as u32)))
            .collect();

        if let Some(err_spec) = spec.propagate_err {
            // The typed failure travels in the scope's error slot. Keep the
            // thunk's Err status visible to the scheduler so a failing child
            // can interrupt an owner blocked on a different dependency.
            tb.func.error_ty = Some(MirType::Void);
            // `par let x = f()?`: evaluate f(), inspect Result inside child thunk,
            // and call `rt_scope_signal_err` immediately on `.err`!
            let raw_res = tb.new_temp(err_spec.result_enum_ty, Some("par_raw_res".into()), span);
            let discr = tb.new_temp(MirType::i64(), Some("par_tag".into()), span);
            let err_val = tb.new_temp(err_spec.err_ty, Some("par_err".into()), span);

            let bb_check = tb.new_block();
            let bb_ok = tb.new_block();
            let bb_err = tb.new_block();
            let bb_err_done = tb.new_block();
            let bb_cancel = tb.new_block();

            tb.call(
                spec.callee,
                forwarded_args,
                Some(Place::local(raw_res)),
                bb_check,
                None,
                Some(bb_cancel),
                false,
                span,
            );

            tb.switch_to_block(bb_check);
            tb.assign(discr, Rvalue::Discriminant(Place::local(raw_res)), span);
            tb.switch_int(
                Operand::move_local(discr),
                vec![(i128::from(err_spec.ok_tag), bb_ok)],
                bb_err,
                span,
            );

            tb.switch_to_block(bb_ok);
            tb.assign(
                LocalId::RETURN_PLACE,
                Rvalue::Use(Operand::Copy(
                    Place::local(raw_res).variant_payload(err_spec.ok_tag, 0),
                )),
                span,
            );
            tb.ret(span);

            tb.switch_to_block(bb_err);
            tb.assign(
                err_val,
                Rvalue::Use(Operand::Copy(
                    Place::local(raw_res).variant_payload(err_spec.err_tag, 0),
                )),
                span,
            );
            tb.call(
                MirCallee::runtime(symbols::RT_SCOPE_SIGNAL_ERR),
                vec![
                    Operand::copy_local(thunk_scope_param),
                    Operand::move_local(err_val),
                ],
                None,
                bb_err_done,
                None,
                None,
                false,
                span,
            );

            tb.switch_to_block(bb_err_done);
            tb.propagate_error(None, span);

            tb.switch_to_block(bb_cancel);
            tb.propagate_cancel(span);
        } else {
            // Plain `par let x = f()`: publish entire result value without signalling failure.
            let bb_ok = tb.new_block();
            let bb_cancel = tb.new_block();
            tb.call(
                spec.callee,
                forwarded_args,
                Some(Place::local(LocalId::RETURN_PLACE)),
                bb_ok,
                None,
                Some(bb_cancel),
                false,
                span,
            );
            tb.switch_to_block(bb_ok);
            tb.ret(span);

            tb.switch_to_block(bb_cancel);
            tb.propagate_cancel(span);
        }

        let actual_thunk_id = module.add_function(tb.finish());
        debug_assert_eq!(actual_thunk_id, thunk_id);

        // 2. In parent: allocate lazy JoinSlot fields & spawn child via `rt_scope_spawn`.
        let value_local = self.new_local(
            spec.resolved_ty,
            true,
            Some(spec.binding_name.clone()),
            span,
        );
        // Starting a new child invalidates the cache. ARC still owns the
        // previous value until it is replaced or the function exits.
        let resolved_flag = self.func.add_local(
            MirType::Bool,
            LocalKind::JoinFlag {
                tracked: value_local,
            },
            true,
            Some(format!("{}_resolved", spec.binding_name)),
            span,
            self.current_scope,
        );
        let task_handle = self.new_temp(
            MirType::RawPtr,
            Some(format!("{}_task", spec.binding_name)),
            span,
        );

        self.set(resolved_flag, Operand::const_bool(false), span);

        let bb_after_spawn = self.new_block();

        let mut spawn_args = Vec::with_capacity(2 + spec.args.len());
        spawn_args.push(Operand::copy_local(spec.scope_local));
        spawn_args.push(Operand::Const(MirConst::FnPtr(actual_thunk_id)));
        spawn_args.extend(spec.args);

        // The runtime prefixes the user arguments with the scope and thunk.
        let mut args = spec.handoff_args;
        for arg in &mut args {
            arg.arg_index += 2;
        }
        self.publish(
            MirCallee::runtime(symbols::RT_SCOPE_SPAWN),
            spawn_args,
            Some(Place::local(task_handle)),
            bb_after_spawn,
            None,
            Some(spec.outer_cancel),
            (!args.is_empty()).then_some(HandoffMeta { args }),
            span,
        );

        self.switch_to_block(bb_after_spawn);

        ParLetSlot {
            thunk_id: actual_thunk_id,
            scope_local: spec.scope_local,
            resolved_flag,
            task_handle,
            value_local,
        }
    }

    /// Emits a lazy first-read join for a [`ParLetSlot`]:
    /// if `resolved_flag` is `false`, calls `rt_task_join(task_handle)`,
    /// installs the value into `value_local`, and marks `resolved_flag = true`;
    /// subsequent reads bypass the join and reuse `value_local` (`guide/src/green-threads.md#structured-parallelism-with-par-let`).
    pub fn emit_par_let_read(
        &mut self,
        slot: &ParLetSlot,
        outer_err: Option<BlockId>,
        outer_cancel: Option<BlockId>,
        span: Span,
    ) -> LocalId {
        let bb_join = self.new_block();
        let bb_store = self.new_block();
        let bb_ready = self.new_block();

        self.branch(
            Operand::copy_local(slot.resolved_flag),
            bb_ready,
            bb_join,
            span,
        );

        self.switch_to_block(bb_join);
        self.call(
            MirCallee::runtime(symbols::RT_TASK_JOIN),
            vec![Operand::copy_local(slot.task_handle)],
            Some(Place::local(slot.value_local)),
            bb_store,
            outer_err,
            outer_cancel,
            false,
            span,
        );

        self.switch_to_block(bb_store);
        self.set(slot.resolved_flag, Operand::const_bool(true), span);
        self.goto(bb_ready, span);

        self.switch_to_block(bb_ready);
        slot.value_local
    }
}

// ---------------------------------------------------------------------------
// Configuration & Result Structs for Lowering Templates
// ---------------------------------------------------------------------------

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

/// Error-propagation specification for `par let x = f()?`.
#[derive(Debug, Clone)]
pub struct ParLetPropagateErr {
    /// Full `Result<T, E>` enum type returned by `f()`.
    pub result_enum_ty: MirType,
    /// Error payload type `E`.
    pub err_ty: MirType,
    /// Discriminant tag for `.ok(T)`.
    pub ok_tag: u32,
    /// Discriminant tag for `.err(E)`.
    pub err_tag: u32,
}

/// Configuration for [`MirBuilder::lower_par_let`].
#[derive(Debug, Clone)]
pub struct ParLetSpec {
    /// Source binding name (e.g. `"left"`, `"user"`).
    pub binding_name: String,
    /// Enclosing runtime scope handle local (`rt_scope_begin`).
    pub scope_local: LocalId,
    /// Child target callee (`f`).
    pub callee: MirCallee,
    /// Evaluated argument operands transferred/copied to the child thunk.
    pub args: Vec<Operand>,
    /// Concrete types of `args` (for generating thunk parameters).
    pub arg_tys: Vec<MirType>,
    /// Handoff metadata for `args` (0-indexed relative to `args`).
    pub handoff_args: Vec<HandoffArg>,
    /// Type `T` stored in the parent's `ParLetSlot` once resolved.
    pub resolved_ty: MirType,
    /// `Some(...)` for `par let x = f()?` (signals `rt_scope_signal_err` inside child thunk);
    /// `None` for plain `par let x = f()`.
    pub propagate_err: Option<ParLetPropagateErr>,
    /// The parent has no work of its own before it reads this child.
    pub parent_waits: bool,
    /// Cleanup block that drains this scope if admission is interrupted.
    pub outer_cancel: BlockId,
    /// Source span of the `par let` declaration.
    pub span: Span,
}

/// Shared lazy first-read join slot produced by [`MirBuilder::lower_par_let`].
#[derive(Debug, Clone, Copy)]
pub struct ParLetSlot {
    /// Generated child entry thunk [`FuncId`] inside `MirModule`.
    pub thunk_id: FuncId,
    /// Enclosing scope handle local.
    pub scope_local: LocalId,
    /// Boolean local recording whether `rt_task_join` has already completed.
    pub resolved_flag: LocalId,
    /// Runtime child task handle local returned by `rt_scope_spawn`.
    pub task_handle: LocalId,
    /// Local holding the resolved value once joined.
    pub value_local: LocalId,
}
