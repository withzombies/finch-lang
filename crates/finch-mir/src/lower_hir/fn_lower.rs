//! Function-level lowering state (`FnLowerer`), scope & cleanup stack management,
//! explicit `init` field-slot tracking, and user function / computed property entry points.

use std::collections::{HashMap, HashSet};

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::visit::visit_block;
use finch_sema::{
    DefId, FuncKind, HirBlock, HirExpr, HirExprKind, HirLocal, HirParam, LocalId as SemaLocalId,
    Ty, TypeParamId, WellKnown,
};

use crate::builder::{MirBuilder, ParLetSlot};
use crate::ir::{
    AggregateKind, BinaryOp, BlockId, ClassId, EnumId, FuncId, LocalId, MirCallee, MirType,
    Operand, Place, Rvalue, StatementKind, TerminatorKind,
};

use super::LowerCtx;
use super::builtin_traits::Strategy;
use super::check_parts::Watched;
use super::owners::{Held, Owner};
use super::tail::TailCall;
use super::types::RES_ERR_TAG;

/// How a semantic `finch_sema::LocalId` maps to MIR storage inside the current function.
#[derive(Debug, Clone)]
pub enum LocalBinding {
    /// Ordinary stack local slot.
    Direct(LocalId),
    /// Shared mutable `var` boxed in a 1-field `MutableBox` class (`ClassField(0)`).
    MutableBox {
        box_local: LocalId,
        box_class: ClassId,
    },
    /// Lazy `par let` join slot.
    ParLet { slot: ParLetSlot },
    /// Closure capture loaded from `env_local->cap{field_idx}`.
    CapturedField {
        env_local: LocalId,
        field_idx: usize,
        is_boxed: bool,
    },
    /// `self` in an explicit `init`. Each field has a slot of its own until
    /// `whole` is built from them.
    InitSelf {
        whole: LocalId,
        field_locals: Vec<LocalId>,
        built: bool,
    },
}

/// Active cleanup obligation on the lexical scope stack.
#[derive(Debug, Clone, Copy)]
pub enum CleanupFrame {
    /// Active runtime child scope (`rt_scope_begin`) that must be drained on exit.
    ChildScope { scope_local: LocalId },
    /// Active `par let` child scope whose `rt_scope_drain` may return a child's
    /// propagated `Result.err(e)` payload to the enclosing `Result<T, E>` function.
    ParScope { scope_local: LocalId },
    /// Active pull-stream traversal cursor and its owning scope (`for item in stream`).
    StreamCursor {
        cursor_local: LocalId,
        scope_local: LocalId,
    },
    /// A non-parking runtime action such as restoring the ambient pool or
    /// releasing a JSON handle when a user-defined codec is cancelled.
    RuntimeCall {
        symbol: &'static str,
        argument: LocalId,
    },
}

/// Enclosing loop target metadata for `break` and `continue`.
#[derive(Debug, Clone, Copy)]
pub struct LoopFrame {
    pub continue_block: BlockId,
    pub break_block: BlockId,
    /// Depth of `cleanup_stack` at loop entry (frames above this depth belong to the loop body).
    pub cleanup_depth: usize,
    /// Bindings created by the conditions and the loop body end on either edge.
    pub binding_depth: usize,
}

/// What becomes of the value of a block.
#[derive(Clone, Copy, Default)]
pub(super) enum BlockUse {
    #[default]
    Value,
    /// The function returns it. See [`FnLowerer::lower_result`].
    Result,
    Unused,
}

/// Stateful per-function HIR -> MIR lowerer.
pub(crate) struct FnLowerer<'a, 'pkg> {
    pub ctx: &'a mut LowerCtx<'pkg>,
    pub b: MirBuilder,
    pub subst: HashMap<TypeParamId, Ty>,
    pub self_ty: Option<Ty>,
    pub ret_ty: Ty,
    pub is_init: bool,
    pub self_sema_local: Option<SemaLocalId>,
    pub locals: HashMap<SemaLocalId, LocalBinding>,
    pub local_tys: HashMap<SemaLocalId, Ty>,
    pub hir_locals_meta: HashMap<SemaLocalId, HirLocal>,
    pub cleanup_stack: Vec<CleanupFrame>,
    pub loop_stack: Vec<LoopFrame>,
    /// Set only for a body with one self-recursive, immediately returned child.
    pub(super) par_tail: Option<TailCall<'pkg>>,
    /// The parent of the `par let` being lowered does nothing but wait.
    pub(super) parent_waits: bool,
    /// Owned source bindings in introduction order, including pattern subjects.
    /// Compiler scratch slots (such as the `self` that an initializer builds) need not
    /// belong to the lexical block where they were first used.
    bindings: Vec<LocalId>,
    /// Locals declared without a value, which an assignment can still find
    /// uninitialized.
    pub(super) declared_empty: HashSet<SemaLocalId>,
    /// Storage outside this function that the returned value replaces.
    pub(super) result_owners: Vec<Owner>,
    /// Parameters among `result_owners`.
    pub(super) held_values: Vec<LocalId>,
    /// The storage that a call inside the next expression empties.
    pub(super) hand: Option<super::handed::Hand>,
    pub(super) questions: super::handed::Questions,
    /// What becomes of the value of the next block.
    pub(super) block_use: BlockUse,
    /// Mutexes held around the next closure, which replaces their values.
    pub(super) held: Option<Held>,
    /// Parts of the running conditions of checks, innermost last.
    pub(super) watched: Vec<Watched>,
}

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    pub fn new(
        ctx: &'a mut LowerCtx<'pkg>,
        b: MirBuilder,
        subst: HashMap<TypeParamId, Ty>,
        self_ty: Option<Ty>,
        ret_ty: Ty,
        is_init: bool,
    ) -> Self {
        Self {
            ctx,
            b,
            subst,
            self_ty,
            ret_ty,
            is_init,
            self_sema_local: None,
            locals: HashMap::new(),
            local_tys: HashMap::new(),
            hir_locals_meta: HashMap::new(),
            cleanup_stack: Vec::new(),
            loop_stack: Vec::new(),
            par_tail: None,
            parent_waits: false,
            bindings: Vec::new(),
            declared_empty: HashSet::new(),
            result_owners: Vec::new(),
            held_values: Vec::new(),
            hand: None,
            questions: super::handed::Questions::default(),
            block_use: BlockUse::Value,
            held: None,
            watched: Vec::new(),
        }
    }

    /// Records the declaration and the concrete type of each local of a body.
    pub(super) fn register_locals(&mut self, locals: &[HirLocal]) {
        for local in locals {
            self.hir_locals_meta.insert(local.id, local.clone());
            let ty = self.resolve_ty(&local.ty);
            self.local_tys.insert(local.id, ty);
        }
    }

    /// Resolves a semantic `Ty` under the current function's substitution & `Self`.
    pub fn resolve_ty(&self, ty: &Ty) -> Ty {
        self.ctx.resolve_ty(ty, &self.subst, self.self_ty.as_ref())
    }

    /// Resolves and lowers a semantic `Ty` to concrete `MirType`.
    pub fn lower_ty(&mut self, ty: &Ty) -> MirType {
        let resolved = self.resolve_ty(ty);
        self.ctx.lower_ty(&resolved)
    }

    /// Returns `true` if the current basic block already has a terminator.
    pub fn is_terminated(&self) -> bool {
        let bb = self.b.current_block();
        self.b.func().blocks[bb.index()].is_terminated()
    }

    /// Ensures the current block is live; if already terminated, returns `false`.
    pub fn is_live(&self) -> bool {
        !self.is_terminated()
    }

    /// Records an internal MIR lowering diagnostic instead of panicking on an unexpected HIR shape.
    pub(crate) fn emit_internal_error(&mut self, message: impl Into<String>, span: Span) {
        self.ctx.emit_internal_error(message, span);
    }

    /// Produces a safe placeholder operand for `ret_ty` after emitting a lowering diagnostic.
    pub(crate) fn fallback_operand(&mut self, ret_ty: &Ty) -> Operand {
        let mty = self.lower_ty(ret_ty);
        self.ctx.default_const_operand(&mty)
    }

    /// Emits an internal lowering diagnostic and returns a safe placeholder operand for `ret_ty`.
    pub(crate) fn internal_error_operand(
        &mut self,
        message: impl Into<String>,
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        self.emit_internal_error(message, span);
        self.fallback_operand(ret_ty)
    }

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

    /// Formats `op` of type `ty` into a `String`, routing any `Display`/`Debug`
    /// call cancellation edge through `make_cancel_block` so active child scopes,
    /// `par let` scopes, stream cursors, and ambient pools are drained cleanly.
    pub fn emit_to_string(&mut self, op: Operand, ty: &Ty, span: Span) -> LocalId {
        let inline = self.ctx.builtin_lowering(WellKnown::Display, ty) == Some(Strategy::Inline);
        let cancel = if inline {
            None
        } else {
            self.cleanup_edge(span)
        };
        self.ctx
            .emit_to_string_with_cancel(&mut self.b, op, ty, cancel, span)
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

    pub(super) fn result_slot(
        &mut self,
        ty: MirType,
        name: Option<&str>,
        span: Span,
    ) -> Option<LocalId> {
        (!ty.is_void()).then(|| self.b.new_temp(ty, name.map(str::to_owned), span))
    }

    /// Call `callee` and return its result. `cancel` makes the edge for a
    /// cancelled call after the block that follows a completed one.
    pub(super) fn call_into(
        &mut self,
        callee: MirCallee,
        args: Vec<Operand>,
        dest: Option<LocalId>,
        cancel: impl FnOnce(&mut Self, Span) -> Option<BlockId>,
        span: Span,
    ) -> Operand {
        let next = self.b.new_block();
        let cancel = cancel(self, span);
        let place = dest.map(Place::local);
        self.b
            .call(callee, args, place, next, None, cancel, false, span);
        self.b.switch_to_block(next);
        Operand::result(dest)
    }

    pub(super) fn call_direct(
        &mut self,
        function: FuncId,
        args: Vec<Operand>,
        dest: Option<LocalId>,
        span: Span,
    ) -> Operand {
        self.call_into(
            MirCallee::Direct(function),
            args,
            dest,
            Self::cancel_edge,
            span,
        )
    }

    pub(super) fn call_closure_into(
        &mut self,
        closure: LocalId,
        args: Vec<Operand>,
        dest: Option<LocalId>,
        span: Span,
    ) -> Operand {
        let callee = MirCallee::Closure(Place::local(closure));
        let cancel = |this: &mut Self, span| Some(this.closure_cancel_block(span));
        self.call_into(callee, args, dest, cancel, span)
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

    /// Emits a call to a runtime C helper (non-cancellable fast path).
    pub fn emit_runtime_call(
        &mut self,
        symbol: &str,
        args: Vec<Operand>,
        dest: Option<Place>,
        span: Span,
    ) {
        self.b
            .call_next(MirCallee::runtime(symbol), args, dest, span);
    }

    /// Allocates MIR storage for a semantic local if not already bound.
    pub fn ensure_local(&mut self, sema_id: SemaLocalId, span: Span) -> LocalBinding {
        if let Some(existing) = self.locals.get(&sema_id).cloned() {
            return existing;
        }
        let meta = self.hir_locals_meta.get(&sema_id).cloned();
        let ty = self
            .local_tys
            .get(&sema_id)
            .cloned()
            .or_else(|| meta.as_ref().map(|m| self.resolve_ty(&m.ty)))
            .unwrap_or(Ty::Void);
        let mty = self.ctx.lower_ty(&ty);
        let needs_box = meta.as_ref().is_some_and(|m| m.needs_mutable_box);
        let name = meta.as_ref().map(|m| m.name.clone());

        let binding = if meta.as_ref().is_some_and(|m| m.is_temporary) {
            LocalBinding::Direct(self.b.new_temp(mty, name, span))
        } else if needs_box {
            let box_class = self.ctx.ensure_mutable_box_class(mty);
            let box_local = self
                .b
                .new_local(MirType::Class(box_class), false, name, span);
            LocalBinding::MutableBox {
                box_local,
                box_class,
            }
        } else {
            let lid = self.b.new_local(mty, true, name, span);
            LocalBinding::Direct(lid)
        };
        if let LocalBinding::Direct(slot)
        | LocalBinding::MutableBox {
            box_local: slot, ..
        } = binding
        {
            self.track_binding(slot);
        }
        self.locals.insert(sema_id, binding.clone());
        self.local_tys.insert(sema_id, ty);
        binding
    }

    /// Initializes a semantic local binding with an evaluated operand.
    pub fn init_local(&mut self, sema_id: SemaLocalId, val: Operand, span: Span) {
        let binding = self.ensure_local(sema_id, span);
        match binding {
            LocalBinding::Direct(lid) => {
                self.b.set(lid, val, span);
            }
            LocalBinding::MutableBox {
                box_local,
                box_class,
                ..
            } => {
                self.b.assign(
                    box_local,
                    Rvalue::AllocClass {
                        class_id: box_class,
                        fields: vec![val],
                    },
                    span,
                );
            }
            LocalBinding::CapturedField {
                env_local,
                field_idx,
                is_boxed,
            } => {
                let place = self.capture_place(env_local, field_idx, is_boxed, span);
                self.b.set(place, val, span);
            }
            LocalBinding::ParLet { slot } => {
                self.b.set(slot.value_local, val, span);
            }
            LocalBinding::InitSelf { .. } => {}
        }
    }

    /// Functions and closures use the same storage for a captured parameter.
    pub(super) fn bind_parameter(&mut self, param: &HirParam, source: LocalId) {
        if self
            .hir_locals_meta
            .get(&param.local_id)
            .is_some_and(|m| m.needs_mutable_box)
        {
            self.init_local(param.local_id, Operand::copy_local(source), param.span);
        } else {
            self.locals
                .insert(param.local_id, LocalBinding::Direct(source));
        }
    }

    /// Until an initializer has built the whole value, each field lives in
    /// its own slot. Accessing one cannot force a read of uninitialized siblings.
    pub(super) fn init_field_slot(&self, receiver: &HirExpr, index: usize) -> Option<LocalId> {
        let HirExprKind::Local(id) = receiver.kind else {
            return None;
        };
        let LocalBinding::InitSelf {
            field_locals,
            built: false,
            ..
        } = self.locals.get(&id)?
        else {
            return None;
        };
        field_locals.get(index).copied()
    }

    fn capture_place(&mut self, env: LocalId, field: usize, boxed: bool, span: Span) -> Place {
        let capture = Place::local(env).class_field(field);
        if !boxed {
            return capture;
        }
        // The environment owns this immutable link for the entire call.
        // Read and write a plain value through it without acquiring another
        // claim on the cell at every access, including across a suspended RHS.
        let value = capture.class_field(0);
        if self
            .ctx
            .module
            .place_ty_ref(self.b.func(), &value)
            .is_some_and(MirType::is_plain_scalar)
        {
            return value;
        }
        Place::local(self.load_captured_box(env, field, span)).class_field(0)
    }

    /// Resolve storage once for reads, writes and compound updates.
    pub(super) fn local_place(&mut self, id: SemaLocalId, span: Span) -> Place {
        match self.ensure_local(id, span) {
            LocalBinding::Direct(local) => Place::local(local),
            LocalBinding::MutableBox { box_local, .. } => Place::local(box_local).class_field(0),
            LocalBinding::CapturedField {
                env_local,
                field_idx,
                is_boxed,
            } => self.capture_place(env_local, field_idx, is_boxed, span),
            LocalBinding::ParLet { slot } => {
                let interrupted =
                    if self.b.func().is_cancellable || self.result_return_err_info().is_some() {
                        Some(self.make_cancel_block(span))
                    } else {
                        None
                    };
                Place::local(
                    self.b
                        .emit_par_let_read(&slot, interrupted, interrupted, span),
                )
            }
            LocalBinding::InitSelf { whole, built, .. } => {
                if !built && self.is_live() {
                    self.emit_internal_error("`self` is used before it is built", span);
                }
                Place::local(whole)
            }
        }
    }

    pub fn read_local(&mut self, id: SemaLocalId, span: Span) -> Operand {
        let place = self.local_place(id, span);
        if place.is_local() {
            return Operand::Copy(place);
        }
        let Some(ty) = self.ctx.module.place_ty(self.b.func(), &place) else {
            self.emit_internal_error("missing type for captured local", span);
            return Operand::const_void();
        };
        Operand::move_local(self.read_projected_place(place, ty, None, span))
    }

    /// Transfer the claim before ARC plans cleanup. A `par let` must first
    /// join its child, then move the resolved slot just like an ordinary let.
    /// Reads through a box or capture already produce an owned temporary.
    pub(super) fn take_local(&mut self, id: SemaLocalId, span: Span) -> Operand {
        let value = self.read_local(id, span);
        // A projected read owns a copy. The old mutable capture cell is
        // itself a sender alias. Sema also invalidates all closures still
        // holding that cell and marks subsequent assignments as fresh.
        if let Some(LocalBinding::MutableBox { box_local, .. }) = self.locals.get(&id)
            && self
                .hir_locals_meta
                .get(&id)
                .is_some_and(|local| local.cell_rebindings.is_some())
        {
            self.b.storage_dead(*box_local, span);
        }
        match value {
            Operand::Copy(place) if place.is_local() => Operand::Move(place),
            owned => owned,
        }
    }

    /// Route invalidated aliases through normal ARC elaboration. At a
    /// control-flow join, a sender slot can be empty on only some paths.
    /// StorageDead uses its drop flag and also prevents another release at
    /// the binding's original lexical exit. Never force a lazy join here.
    pub(super) fn retire_aliases(
        &mut self,
        aliases: impl IntoIterator<Item = SemaLocalId>,
        span: Span,
    ) -> bool {
        let mut cyclic = false;
        for alias in aliases {
            let slot = match self.locals.get(&alias) {
                Some(LocalBinding::Direct(slot))
                | Some(LocalBinding::MutableBox {
                    box_local: slot, ..
                }) => *slot,
                Some(LocalBinding::ParLet { slot }) => slot.value_local,
                _ => continue,
            };
            let ty = &self.b.func().locals[slot.index()].ty;
            if ty.needs_arc(&self.ctx.module) {
                cyclic |= ty.reaches_cycle(&self.ctx.module);
                self.b.storage_dead(slot, span);
            }
        }
        cyclic
    }

    pub fn load_captured_box(
        &mut self,
        env_local: LocalId,
        field_idx: usize,
        span: Span,
    ) -> LocalId {
        let box_place = Place::local(env_local).class_field(field_idx);
        let box_ty = self
            .ctx
            .module
            .place_ty(self.b.func(), &box_place)
            .unwrap_or(MirType::RawPtr);
        self.read_projected_place(box_place, box_ty, Some("cap_box".into()), span)
    }

    /// Put the fields of an initializer together in `whole`.
    fn assemble_self(&mut self, whole: LocalId, span: Span) {
        let Some(LocalBinding::InitSelf { field_locals, .. }) =
            self.self_sema_local.and_then(|id| self.locals.get(&id))
        else {
            return;
        };
        let field_locals = field_locals.clone();
        let mut fields = Vec::with_capacity(field_locals.len());
        for slot in field_locals {
            let decl = &self.b.func().locals[slot.index()];
            if decl.is_weak {
                let field_ty = decl.ty.clone();
                let loaded = self
                    .b
                    .compute(field_ty, Rvalue::WeakLoad(Place::local(slot)), span);
                fields.push(Operand::move_local(loaded));
            } else {
                fields.push(Operand::copy_local(slot));
            }
        }
        let value = match self.b.func().locals[whole.index()].ty {
            MirType::Class(class_id) => Rvalue::AllocClass { class_id, fields },
            MirType::Struct(id) => Rvalue::Aggregate {
                kind: AggregateKind::Struct(id),
                operands: fields,
            },
            _ => {
                self.emit_internal_error("an initializer needs a struct or a class", span);
                return;
            }
        };
        self.b.assign(whole, value, span);
    }

    /// End the temporary ownership taken to inspect a value. A weak read
    /// in particular must not pin the referent through the next statement.
    /// Cycle flags are not final yet, so ARC elaboration picks the release.
    pub(super) fn release_snapshot(&mut self, local: LocalId, ty: &MirType, span: Span) {
        if ty.needs_arc(&self.ctx.module) {
            self.b.rc_dec(Place::local(local), false, span);
            self.b.storage_dead(local, span);
        }
    }

    /// Reads a projected place into a clean temporary local, ensuring ARC field reads
    /// are never confused with displaced replacement-ordering stashes (`MIR011`).
    pub fn read_projected_place(
        &mut self,
        place: Place,
        mty: MirType,
        name: Option<String>,
        span: Span,
    ) -> LocalId {
        if !place.is_local() && mty.needs_arc(&self.ctx.module) {
            let raw = self.b.save(Operand::Copy(place), mty.clone(), span);
            let clean = self.b.new_temp(mty, name, span);
            self.b.set(clean, Operand::move_local(raw), span);
            clean
        } else {
            let out = self.b.new_temp(mty, name, span);
            self.b.set(out, Operand::Copy(place), span);
            out
        }
    }

    /// Coerces an evaluated operand of `actual_ty` to `expected_ty` (e.g. implicit
    /// `BoxExistential` boxing when assigning/passing a concrete type to `any Trait`).
    pub fn coerce_to_expected(
        &mut self,
        val: Operand,
        actual_ty: &Ty,
        expected_ty: &Ty,
        span: Span,
    ) -> Operand {
        let actual = self.resolve_ty(actual_ty);
        let expected = self.resolve_ty(expected_ty);
        if let Ty::Existential { traits, .. } = &expected {
            // The existing table is usable for a prefix of its bounds,
            // including erasure of Send. Other projections need new slots.
            if let Ty::Existential { traits: source, .. } = &actual
                && source.starts_with(traits)
            {
                return val;
            }
            let Some(witness) = self.ctx.ensure_witness_table(traits, &actual) else {
                let source = self.ctx.package.display_ty(&actual);
                let target = self.ctx.package.display_ty(&expected);
                return self.internal_error_operand(
                    format!("missing witness for conversion from `{source}` to `{target}`"),
                    &expected,
                    span,
                );
            };
            let ex_mty = self.ctx.lower_ty(&expected);
            let tmp = self.b.new_temp(ex_mty, Some("boxed_any".into()), span);
            self.b.assign(
                tmp,
                Rvalue::BoxExistential {
                    operand: val,
                    witness,
                },
                span,
            );
            return Operand::move_local(tmp);
        }
        val
    }

    /// Count the owners of the environment and everything it captures
    /// atomically before any other task can see the closure. The type then
    /// records that no later handoff has to.
    pub(super) fn convert_function(
        &mut self,
        value: Operand,
        actual: &Ty,
        expected: &Ty,
        span: Span,
    ) -> Operand {
        let adds_send = self.resolve_ty(actual).function_is_send() == Some(false)
            && self.resolve_ty(expected).function_is_send() == Some(true);
        if !adds_send {
            return value;
        }
        let plain = self.lower_ty(actual);
        let source = self.b.new_temp(plain, Some("closure".into()), span);
        self.b.assign(source, Rvalue::Use(value), span);
        let ty = self.lower_ty(expected);
        let shared = self.b.new_temp(ty, Some("sendable".into()), span);
        self.b.make_shared(source, span);
        self.b
            .assign(shared, Rvalue::Use(Operand::move_local(source)), span);
        Operand::move_local(shared)
    }

    /// Emits function return with full active scope draining and `InitSelf` handling.
    pub fn emit_return(&mut self, val: Option<Operand>, span: Span) {
        if self.is_init {
            match self.self_sema_local.and_then(|id| self.locals.get(&id)) {
                Some(&LocalBinding::InitSelf { whole, built, .. }) => {
                    if !built {
                        self.assemble_self(whole, span);
                    }
                    self.b
                        .set(LocalId::RETURN_PLACE, Operand::copy_local(whole), span);
                }
                Some(LocalBinding::Direct(whole)) => {
                    let whole = Operand::copy_local(*whole);
                    self.b.set(LocalId::RETURN_PLACE, whole, span);
                }
                _ => {}
            }
        } else if self.b.func().return_ty.is_void() {
            // The body can end with a call that returns something. Nobody gets it.
            if let Some(unused) = val {
                self.discard_result(unused, span);
            }
            self.b
                .set(LocalId::RETURN_PLACE, Operand::const_void(), span);
        } else if let Some(v) = val {
            self.b.set(LocalId::RETURN_PLACE, v, span);
        }

        // Drain any active child scopes before returning!
        // For `par let` scopes, wait for unread children without pre-cancelling so any
        // unread `par let ...?` failure still propagates `.err(e)`.
        self.drain_child_scopes_to_with(0, false, true, span);
        self.b.ret(span);
    }

    /// Propagates a `Result.err(err_op)` value out of the current function.
    pub fn emit_propagate_result_err(&mut self, err_op: Operand, span: Span) {
        let ret_resolved = self.resolve_ty(&self.ret_ty);
        let ret_mty = self.ctx.lower_ty(&ret_resolved);

        if let MirType::Enum(res_eid) = ret_mty {
            let err_result = self
                .b
                .new_temp(MirType::Enum(res_eid), Some("prop_err".into()), span);
            self.b
                .set_variant(err_result, res_eid, RES_ERR_TAG, vec![err_op], span);
            self.b
                .set(LocalId::RETURN_PLACE, Operand::move_local(err_result), span);
            self.drain_child_scopes_to(0, span);
            self.b.ret(span);
        } else {
            self.drain_child_scopes_to(0, span);
            self.b.propagate_error(Some(err_op), span);
        }
    }

    /// Finalizes any unreachable unterminated blocks and returns the finished `MirFunction`.
    pub fn finish(mut self) -> crate::ir::MirFunction {
        let span = self.b.func().span;
        for blk in &mut self.b.func_mut().blocks {
            if blk.terminator.is_none() {
                blk.terminator = Some(crate::ir::Terminator::new(
                    TerminatorKind::Unreachable,
                    span,
                ));
            }
        }
        self.b.finish()
    }
}

impl<'pkg> LowerCtx<'pkg> {
    /// Lowers a monomorphized user function, inherent method, trait impl method, trait default, or explicit `init`.
    pub fn lower_user_function(
        &mut self,
        func_id: FuncId,
        def_id: DefId,
        owner_ty: Option<Ty>,
        type_args: Vec<Ty>,
    ) {
        let Some(hf) = self.functions.get(&def_id).copied() else {
            return;
        };
        let eff_owner = owner_ty.or_else(|| hf.owner_ty.clone());
        let subst = self.build_fn_subst(hf, eff_owner.as_ref(), &type_args);
        let span = hf.span;

        let is_init = hf.kind == FuncKind::Init;
        let ret_ty = if is_init {
            eff_owner
                .clone()
                .unwrap_or_else(|| self.resolve_ty(&hf.ret_ty, &subst, None))
        } else {
            self.resolve_ty(&hf.ret_ty, &subst, eff_owner.as_ref())
        };

        let mut b = self.take_builder(func_id);
        let is_drop = hf.trait_def == Some(WellKnown::Drop.def_id());
        b.func_mut().is_exit_action = is_drop;
        b.func_mut().is_cancellable = !is_drop;

        // If `body` is absent (e.g. trait requirement without default), emit unreachable/void return.
        let Some(body) = &hf.body else {
            if b.func().return_ty.is_void() {
                b.return_value(Operand::const_void(), span);
            } else {
                b.terminate(TerminatorKind::Unreachable, span);
            }
            self.module.functions[func_id.index()] = b.finish();
            return;
        };

        let mut fl = FnLowerer::new(self, b, subst, eff_owner.clone(), ret_ty, is_init);

        fl.register_locals(&hf.locals);
        // Any local captured with `CaptureMode::SharedMutableBox` (including by non-escaping
        // closures such as `Array.forEach`) must be boxed in MIR so mutations inside the
        // closure propagate back to the enclosing scope.
        mark_shared_mutable_captures_in_block(body, &mut fl.hir_locals_meta);

        // Bind MIR parameter locals (`_1..=N`) to HIR locals.
        let mut next_param_idx = 0usize;
        if let Some(self_hl) = hf.locals.iter().find(|l| l.is_self) {
            fl.self_sema_local = Some(self_hl.id);
            if is_init {
                fl.setup_init_self(self_hl.id, eff_owner.as_ref(), span);
            } else if let Some(&mir_param) = fl.b.func().params.get(next_param_idx) {
                next_param_idx += 1;
                fl.locals
                    .insert(self_hl.id, LocalBinding::Direct(mir_param));
            }
        }

        for hp in &hf.params {
            if let Some(&mir_param) = fl.b.func().params.get(next_param_idx) {
                next_param_idx += 1;
                // Indirect witness calls retain a runtime pin on storage.
                // A known non-consuming function can borrow directly.
                if hp.ty.is_noncopyable() && !hp.is_sending && hf.trait_def.is_none() {
                    fl.b.func_mut().borrowed_params.insert(mir_param);
                }
                fl.bind_parameter(hp, mir_param);
            }
        }

        let turn = fl.begin_turn(span);
        fl.par_tail = TailCall::recognize(fl.ctx, hf, body);
        fl.block_use = BlockUse::Result;
        let tail_val = fl.lower_block_contents(body);
        if fl.is_live() {
            fl.emit_return(tail_val, body.span);
        }

        fl.end_turn_on_all_exits(turn);
        let finished = fl.finish();
        self.module.functions[func_id.index()] = finished;
    }
}

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    /// A default is a checked expression in its declaring type. The constant
    /// table alone cannot represent constructor calls or optional payloads.
    pub(super) fn declared_default(
        &mut self,
        field: &finch_sema::hir::HirField,
    ) -> Option<Operand> {
        if let Some(expr) = &field.default_expr {
            Some(self.lower_expr(expr))
        } else {
            field.default_const.as_ref().map(|value| {
                let ty = self.resolve_ty(&field.ty);
                self.lower_expr(&HirExpr::from_const(value, ty, field.span))
            })
        }
    }

    /// Explicit initializers see every declaration default before their body.
    /// The same slot setup applies to value types, classes and actors.
    fn setup_init_self(&mut self, self_id: SemaLocalId, owner_ty: Option<&Ty>, span: Span) {
        let Some(owner) = owner_ty else { return };
        let (ty, fields) = match owner {
            Ty::Struct { def, args } => (
                MirType::Struct(self.ctx.ensure_struct(*def, args)),
                self.ctx.structs.get(def).copied().map(|s| &s.fields),
            ),
            Ty::Class { def, args } => (
                MirType::Class(self.ctx.ensure_class(*def, args)),
                self.ctx.classes.get(def).copied().map(|c| &c.fields),
            ),
            _ => {
                let ty = self.ctx.lower_ty(owner);
                let lid = self.b.new_local(ty, true, Some("self".into()), span);
                self.locals.insert(self_id, LocalBinding::Direct(lid));
                return;
            }
        };
        let Some(fields) = fields else {
            self.emit_internal_error("missing field declarations for initializer", span);
            return;
        };
        let mut field_locals = Vec::with_capacity(fields.len());
        for field in fields {
            let field_ty = self.lower_ty(&field.ty);
            let local = self.b.new_local(
                field_ty,
                true,
                Some(format!("self_{}", field.name)),
                field.span,
            );
            if field.is_weak {
                self.b.func_mut().locals[local.index()].is_weak = true;
            }
            if let Some(op) = self.declared_default(field) {
                if !self.is_live() {
                    return;
                }
                if field.is_weak {
                    self.b.emit(
                        StatementKind::WeakStore {
                            dest: Place::local(local),
                            value: op,
                        },
                        field.span,
                    );
                } else {
                    self.b.set(local, op, field.span);
                }
            }
            field_locals.push(local);
        }
        self.locals.insert(
            self_id,
            LocalBinding::InitSelf {
                whole: self.b.new_local(ty, true, Some("self".into()), span),
                field_locals,
                built: false,
            },
        );
        self.build_self_at(span);
    }

    /// The front end has found the statements after which `self` has to be
    /// one value. They also come before every loop and branch that uses it.
    pub(super) fn build_self_at(&mut self, completion: Span) {
        if self.is_init
            && self.is_live()
            && let Some(id) = self.self_sema_local
            && !self.self_is_built()
            && let Some(meta) = self.hir_locals_meta.get(&id)
            && meta.first_stores.iter().any(|s| s.span == completion)
            && let Some(LocalBinding::InitSelf { whole, .. }) = self.locals.get(&id)
        {
            let whole = *whole;
            self.assemble_self(whole, completion);
            self.set_self_built(true);
        }
    }

    pub(super) fn self_is_built(&self) -> bool {
        self.self_sema_local
            .and_then(|id| self.locals.get(&id))
            .is_some_and(|binding| matches!(binding, LocalBinding::InitSelf { built: true, .. }))
    }

    /// Code is lowered in source order. A branch starts with the state
    /// before it, not with the one that the previous branch left.
    pub(super) fn set_self_built(&mut self, value: bool) {
        if let Some(LocalBinding::InitSelf { built, .. }) =
            self.self_sema_local.and_then(|id| self.locals.get_mut(&id))
        {
            *built = value;
        }
    }

    pub(super) fn binding_depth(&self) -> usize {
        self.bindings.len()
    }

    /// An unused result can own a fresh claim. A read of a named value
    /// (Copy) leaves its original claim with the binding.
    pub(super) fn discard_result(&mut self, value: Operand, span: Span) {
        if self.is_live()
            && let Operand::Move(place) = value
            && place.is_local()
            && self.b.func().locals[place.local.index()]
                .ty
                .needs_arc(&self.ctx.module)
        {
            self.b.storage_dead(place.local, span);
        }
    }

    pub(super) fn track_binding(&mut self, slot: LocalId) {
        if self.b.func().locals[slot.index()]
            .ty
            .needs_arc(&self.ctx.module)
        {
            self.bindings.push(slot);
        }
    }

    /// Emit one edge without losing the binding stack needed by alternate
    /// branches. ARC elaboration knows which slots are still initialized.
    pub(super) fn end_bindings_on_edge(&mut self, depth: usize, span: Span) {
        if self.is_live() {
            for &slot in self.bindings[depth..].iter().rev() {
                self.b.storage_dead(slot, span);
            }
        }
    }

    pub(super) fn leave_bindings(&mut self, depth: usize, span: Span) {
        self.end_bindings_on_edge(depth, span);
        self.bindings.truncate(depth);
    }

    /// A result can be a read of a local declared inside this block. Secure
    /// the result's own claim before the binding (or a captured box) expires.
    pub fn lower_block_value(&mut self, block: &HirBlock) -> Option<Operand> {
        let depth = self.binding_depth();
        let mut tail = self.lower_block_contents(block);
        if self.is_live()
            && let Some(place) = tail.as_ref().and_then(Operand::place)
            && self.bindings[depth..].contains(&place.local)
            && let Some(ty) = self.ctx.module.place_ty(self.b.func(), place)
            && let Some(value) = tail.take()
        {
            let slot = self.b.save_as("block_result", value, ty, block.span);
            tail = Some(Operand::move_local(slot));
        }
        self.leave_bindings(depth, block.span);
        tail
    }

    /// As [`Self::lower_block_value`], for a block whose value is the result of
    /// the function.
    pub(super) fn lower_block_result(&mut self, block: &HirBlock) -> Option<Operand> {
        self.block_use = BlockUse::Result;
        self.lower_block_value(block)
    }

    /// Lower a block whose value nobody uses.
    pub(super) fn lower_unused_block(&mut self, block: &HirBlock) {
        self.block_use = BlockUse::Unused;
        if let Some(unused) = self.lower_block_contents(block) {
            self.discard_result(unused, block.span);
        }
    }

    pub(super) fn lower_statements(&mut self, block: &HirBlock, par_scope: Option<LocalId>) {
        for (index, stmt) in block.stmts.iter().enumerate() {
            if !self.is_live() {
                break;
            }
            self.parent_waits = matches!(
                stmt.kind,
                finch_sema::HirStmtKind::ParLet { local, .. }
                    if super::waits::parent_only_waits(block, index, local)
            );
            self.lower_stmt(stmt, par_scope);
        }
    }

    /// Whether ending a binding since `depth` can run a user method.
    pub(super) fn bindings_are_observable(&self, depth: usize) -> bool {
        self.bindings[depth..].iter().any(|slot| {
            let ty = &self.b.func().locals[slot.index()].ty;
            ty.release_is_observable(&self.ctx.module)
        })
    }

    /// The caller owns the boundary, including any condition or pattern
    /// bindings that precede the first statement. Drain children before it.
    pub(super) fn lower_block_contents(&mut self, block: &HirBlock) -> Option<Operand> {
        let block_use = std::mem::take(&mut self.block_use);
        let has_par_let = block
            .stmts
            .iter()
            .any(|s| matches!(s.kind, finch_sema::HirStmtKind::ParLet { .. }));

        let par_scope_local = has_par_let.then(|| self.enter_par_scope(block.span));
        self.lower_statements(block, par_scope_local);

        let tail_op = if self.is_live() {
            block.tail_expr.as_ref().map(|e| match block_use {
                BlockUse::Unused if self.lower_discarded_update(e) => Operand::const_void(),
                BlockUse::Result => self.lower_result(e),
                BlockUse::Value | BlockUse::Unused => self.lower_expr(e),
            })
        } else {
            None
        };

        if let Some(scope_local) = par_scope_local {
            // Pop before draining so subsequent exits don't double-drain.
            if matches!(
                self.cleanup_stack.last(),
                Some(CleanupFrame::ParScope { scope_local: s }) if *s == scope_local
            ) {
                self.cleanup_stack.pop();
            }
            if self.is_live() {
                let remaining_outer = self.cleanup_stack.clone();
                let on_cancel = self.cancel_edge(block.span);
                self.emit_par_scope_drain(
                    scope_local,
                    false,
                    true,
                    &remaining_outer,
                    on_cancel,
                    block.span,
                );
            }
        }

        tail_op
    }
}

/// Walks an HIR block and marks every local captured with `CaptureMode::SharedMutableBox`
/// in any nested closure so MIR preserves a shared cell even for non-escaping
/// closures (such as `Array.forEach`).
pub(crate) fn mark_shared_mutable_captures_in_block(
    block: &HirBlock,
    meta: &mut HashMap<SemaLocalId, HirLocal>,
) {
    visit_block(block, &mut |expr: &HirExpr| {
        if let HirExprKind::Closure { captures, .. } = &expr.kind {
            for cap in captures {
                if cap.shares_cell()
                    && let Some(hl) = meta.get_mut(&cap.local)
                {
                    hl.needs_mutable_box = true;
                }
            }
            // Inference records the enclosing capture on each frame.
            // A consuming frame owns any further boxes in its children.
            return false;
        }
        true
    });
}
