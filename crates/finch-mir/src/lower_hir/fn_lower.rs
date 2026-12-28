//! Lowering of one function: its state (`FnLowerer`), blocks and the bindings that
//! they end, `return`, conversions, and the entry points for functions and computed
//! properties. Scope exits are in `cleanup.rs`, variables in `locals.rs` and the
//! fields of an initializer in `init_self.rs`.

use std::collections::{HashMap, HashSet};

use finch_diagnostics::Span;
use finch_sema::visit::visit_block;
use finch_sema::{
    DefId, FuncKind, HirBlock, HirExpr, HirExprKind, HirLocal, LocalId as SemaLocalId, Ty,
    TypeParamId, WellKnown,
};
use finch_syntax::places::Point;

use crate::builder::{MirBuilder, ParLetSlot};
use crate::ir::{
    BlockId, ClassId, FuncId, LocalId, MirCallee, MirType, Operand, Place, Rvalue, StatementKind,
    TerminatorKind,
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

    /// Note that a test came to this point, if it is one of a place.
    pub(super) fn mark(&mut self, point: Point, span: Span) {
        let place = self.ctx.marks.and_then(|marks| marks.at(point, span));
        if let Some(place) = place
            && self.is_live()
        {
            self.b.emit(StatementKind::Mark(place), span);
        }
    }

    pub(super) fn lower_statements(&mut self, block: &HirBlock, par_scope: Option<LocalId>) {
        for (index, stmt) in block.stmts.iter().enumerate() {
            if !self.is_live() {
                break;
            }
            self.mark(Point::Before, stmt.span);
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
        self.mark(Point::Body, block.span);
        let par_scope_local = block
            .has_par_let()
            .then(|| self.enter_par_scope(block.span));
        self.lower_statements(block, par_scope_local);

        if let Some(tail) = &block.tail_expr {
            self.mark(Point::Before, tail.span);
        }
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
