//! Structured [`MirBuilder`]: blocks, scopes, locals, statements and
//! terminators. `emit.rs` adds short spellings on top. The canonical
//! control-flow templates are child modules: `scoped` for
//! `scoped(acquire:_:onExit:)` and `par_let` for `par let`.

use finch_abi::symbols;
use finch_diagnostics::Span;

use crate::ir::{
    BlockId, ExitActionId, FuncId, HandoffMeta, LocalId, LocalKind, MirCallee, MirFunction,
    MirType, Operand, Place, Rvalue, ScopeId, Statement, StatementKind, Terminator, TerminatorKind,
    TrapReason,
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
}

mod par_let;
mod scoped;

pub use par_let::{ParLetPropagateErr, ParLetSlot, ParLetSpec};
pub use scoped::{AcquireSpec, ScopedBodyTargets, ScopedResult, ScopedSpec};
