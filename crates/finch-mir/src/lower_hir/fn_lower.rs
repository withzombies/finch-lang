//! Function-level lowering state (`FnLowerer`), scope & cleanup stack management,
//! explicit `init` field-slot tracking, and user function / computed property entry points.

use std::collections::HashMap;

use finch_abi::symbols;
use finch_diagnostics::{Diagnostic, Span};
use finch_sema::hir::{HirCondition, HirStringPart};
use finch_sema::{
    CaptureMode, DefId, FuncKind, HirBlock, HirExpr, HirExprKind, HirLocal, HirStmt, HirStmtKind,
    LocalId as SemaLocalId, Ty, TypeParamId, WellKnown,
};

use crate::builder::{MirBuilder, ParLetSlot};
use crate::ir::{
    AggregateKind, BlockId, ClassId, EnumId, FuncId, LocalId, MirCallee, MirType, Operand, Place,
    Rvalue, StructId, TerminatorKind,
};

use super::LowerCtx;
use super::types::RES_ERR_TAG;

type InitFieldDef = (
    String,
    MirType,
    Option<finch_sema::ConstValue>,
    Option<HirExpr>,
    Span,
);

/// How a semantic `finch_sema::LocalId` maps to MIR storage inside the current function.
#[derive(Debug, Clone)]
pub enum LocalBinding {
    /// Ordinary stack local slot.
    Direct(LocalId),
    /// Shared mutable `var` boxed in a 1-field `MutableBox` class (`ClassField(0)`).
    MutableBox {
        box_local: LocalId,
        box_class: ClassId,
        inner_ty: MirType,
    },
    /// Lazy `par let` join slot.
    ParLet { slot: ParLetSlot },
    /// Closure capture loaded from `env_local->cap{field_idx}`.
    CapturedField {
        env_local: LocalId,
        field_idx: usize,
        is_boxed: bool,
        inner_ty: MirType,
    },
    /// Struct or class `self` during an explicit `init` before materialization.
    InitSelf {
        is_class: bool,
        struct_id: Option<StructId>,
        class_id: Option<ClassId>,
        field_locals: Vec<LocalId>,
        materialized: Option<LocalId>,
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
    /// Active ambient `tasks.Pool` guard whose previous pool handle must be restored.
    AmbientPool { prev_local: LocalId },
}

/// Enclosing loop target metadata for `break` and `continue`.
#[derive(Debug, Clone, Copy)]
pub struct LoopFrame {
    pub continue_block: BlockId,
    pub break_block: BlockId,
    /// Depth of `cleanup_stack` at loop entry (frames above this depth belong to the loop body).
    pub cleanup_depth: usize,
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
        let msg = message.into();
        let mut diag =
            Diagnostic::error(format!("internal MIR lowering error: {msg}")).with_code("E9001");
        if !span.is_dummy() {
            diag = diag.with_primary_label(span, msg);
        }
        self.ctx.diagnostics.emit(diag);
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
        let Some((res_eid, err_mty)) = res_err_info else {
            if cancel_first {
                let _ = self.b.emit_scope_exit_drain(scope_local, span);
            } else {
                self.b.set_cancel_mask(true, span);
                let bb_end = self.b.new_block();
                let bb_done = self.b.new_block();
                self.b.call(
                    MirCallee::runtime(symbols::RT_SCOPE_DRAIN),
                    vec![Operand::copy_local(scope_local)],
                    None,
                    bb_end,
                    None,
                    None,
                    false,
                    span,
                );
                self.b.switch_to_block(bb_end);
                self.b.call(
                    MirCallee::runtime(symbols::RT_SCOPE_END),
                    vec![Operand::copy_local(scope_local)],
                    None,
                    bb_done,
                    None,
                    None,
                    false,
                    span,
                );
                self.b.switch_to_block(bb_done);
                self.b.set_cancel_mask(false, span);
            }
            return;
        };
        if cancel_first {
            let bb_after_cancel = self.b.new_block();
            self.b.call(
                MirCallee::runtime(symbols::RT_SCOPE_CANCEL),
                vec![Operand::copy_local(scope_local)],
                None,
                bb_after_cancel,
                None,
                None,
                false,
                span,
            );
            self.b.switch_to_block(bb_after_cancel);
        }

        self.b.set_cancel_mask(true, span);
        let err_box_local = self
            .b
            .new_temp(MirType::i64(), Some("par_scope_err_box".into()), span);
        let err_local = self.b.new_temp(err_mty, Some("par_scope_err".into()), span);
        let bb_check = self.b.new_block();
        let bb_ok_end = self.b.new_block();
        let bb_ok_done = self.b.new_block();
        let bb_err_end = self.b.new_block();
        let bb_err_done = self.b.new_block();
        let bb_err_ret = self.b.new_block();
        let bb_cancel_end = on_cancel.map(|_| self.b.new_block());
        let bb_cancel_done = on_cancel.map(|_| self.b.new_block());

        self.b.call(
            MirCallee::runtime(symbols::RT_SCOPE_DRAIN),
            vec![Operand::copy_local(scope_local)],
            Some(Place::local(err_box_local)),
            bb_check,
            None,
            bb_cancel_end,
            false,
            span,
        );

        self.b.switch_to_block(bb_check);
        self.b.switch_int(
            Operand::copy_local(err_box_local),
            vec![(0, bb_ok_end)],
            bb_err_end,
            span,
        );

        // Error exit: end this scope, unmask, drain any remaining outer scopes, unpack `E`, and return `.err(e)`.
        self.b.switch_to_block(bb_err_end);
        self.b.call(
            MirCallee::runtime(symbols::RT_SCOPE_END),
            vec![Operand::copy_local(scope_local)],
            None,
            bb_err_done,
            None,
            None,
            false,
            span,
        );
        self.b.switch_to_block(bb_err_done);
        self.b.set_cancel_mask(false, span);
        for outer in remaining_outer.iter().rev() {
            match *outer {
                CleanupFrame::ChildScope { scope_local }
                | CleanupFrame::ParScope { scope_local } => {
                    let _ = self.b.emit_scope_exit_drain(scope_local, span);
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
                    let _ = self.b.emit_scope_exit_drain(scope_local, span);
                }
                CleanupFrame::AmbientPool { prev_local } => {
                    self.emit_runtime_call(
                        symbols::RT_POOL_POP_AMBIENT,
                        vec![Operand::copy_local(prev_local)],
                        None,
                        span,
                    );
                }
            }
        }
        self.b.call(
            MirCallee::runtime("rt_unpack_par_err"),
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
        self.b.assign(
            err_res,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: res_eid,
                    tag: RES_ERR_TAG,
                },
                operands: vec![Operand::move_local(err_local)],
            },
            span,
        );
        self.b.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::move_local(err_res)),
            span,
        );
        self.b.ret(span);

        // Ancestor-cancel exit: end this scope, unmask, and jump to `on_cancel`.
        if let (Some(bb_ce), Some(bb_cd), Some(cancel_target)) =
            (bb_cancel_end, bb_cancel_done, on_cancel)
        {
            self.b.switch_to_block(bb_ce);
            self.b.call(
                MirCallee::runtime(symbols::RT_SCOPE_END),
                vec![Operand::copy_local(scope_local)],
                None,
                bb_cd,
                None,
                None,
                false,
                span,
            );
            self.b.switch_to_block(bb_cd);
            self.b.set_cancel_mask(false, span);
            self.b.goto(cancel_target, span);
        }

        // Normal ok exit: end this scope, unmask, and continue.
        self.b.switch_to_block(bb_ok_end);
        self.b.call(
            MirCallee::runtime(symbols::RT_SCOPE_END),
            vec![Operand::copy_local(scope_local)],
            None,
            bb_ok_done,
            None,
            None,
            false,
            span,
        );
        self.b.switch_to_block(bb_ok_done);
        self.b.set_cancel_mask(false, span);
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
        for idx in (0..frames.len()).rev() {
            match frames[idx] {
                CleanupFrame::ChildScope { scope_local } => {
                    let _ = self.b.emit_scope_exit_drain(scope_local, span);
                }
                CleanupFrame::ParScope { scope_local } => {
                    let outer = &frames[..idx];
                    self.emit_par_scope_drain(
                        scope_local,
                        cancel_par,
                        propagate_par_err,
                        outer,
                        None,
                        span,
                    );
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
                    let _ = self.b.emit_scope_exit_drain(scope_local, span);
                }
                CleanupFrame::AmbientPool { prev_local } => {
                    self.emit_runtime_call(
                        symbols::RT_POOL_POP_AMBIENT,
                        vec![Operand::copy_local(prev_local)],
                        None,
                        span,
                    );
                }
            }
        }
    }

    /// Creates a cancellation landing block that drains all active child scopes.
    /// If an active `ParScope` failed due to a child `par let ...?` error (rather than
    /// ancestor cancellation), returns `Result.err(e)` cleanly; otherwise propagates cancellation.
    pub fn make_cancel_block(&mut self, span: Span) -> BlockId {
        let frames: Vec<CleanupFrame> = self.cleanup_stack.clone();

        let saved_bb = self.b.current_block();
        let bb_cancel = self.b.new_block();
        self.b.switch_to_block(bb_cancel);
        for idx in (0..frames.len()).rev() {
            match frames[idx] {
                CleanupFrame::ChildScope { scope_local } => {
                    let _ = self.b.emit_scope_exit_drain(scope_local, span);
                }
                CleanupFrame::ParScope { scope_local } => {
                    let outer = &frames[..idx];
                    self.emit_par_scope_drain(scope_local, true, true, outer, None, span);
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
                    let _ = self.b.emit_scope_exit_drain(scope_local, span);
                }
                CleanupFrame::AmbientPool { prev_local } => {
                    self.emit_runtime_call(
                        symbols::RT_POOL_POP_AMBIENT,
                        vec![Operand::copy_local(prev_local)],
                        None,
                        span,
                    );
                }
            }
        }
        self.b.propagate_cancel(span);
        self.b.switch_to_block(saved_bb);
        bb_cancel
    }

    /// Formats `op` of type `ty` into a `String`, routing any `Display`/`Debug`
    /// call cancellation edge through `make_cancel_block` so active child scopes,
    /// `par let` scopes, stream cursors, and ambient pools are drained cleanly.
    pub fn emit_to_string(&mut self, op: Operand, ty: &Ty, span: Span) -> LocalId {
        let cancel = if !self.cleanup_stack.is_empty()
            && !matches!(ty, Ty::String | Ty::Int(_) | Ty::Bool)
        {
            Some(self.make_cancel_block(span))
        } else {
            None
        };
        self.ctx
            .emit_to_string_with_cancel(&mut self.b, op, ty, cancel, span)
    }

    /// Emits a call to a direct MIR function with proper cancellation cleanup edge.
    pub fn emit_direct_call(
        &mut self,
        fid: FuncId,
        args: Vec<Operand>,
        dest: Option<Place>,
        span: Span,
    ) {
        let bb_ok = self.b.new_block();
        let bb_cancel = if self.b.func().is_cancellable {
            Some(self.make_cancel_block(span))
        } else {
            None
        };
        self.b.call(
            MirCallee::Direct(fid),
            args,
            dest,
            bb_ok,
            None,
            bb_cancel,
            false,
            span,
        );
        self.b.switch_to_block(bb_ok);
    }

    /// Emits a call to a runtime C helper (non-cancellable fast path).
    pub fn emit_runtime_call(
        &mut self,
        symbol: &str,
        args: Vec<Operand>,
        dest: Option<Place>,
        span: Span,
    ) {
        let bb_ok = self.b.new_block();
        self.b.call(
            MirCallee::runtime(symbol),
            args,
            dest,
            bb_ok,
            None,
            None,
            false,
            span,
        );
        self.b.switch_to_block(bb_ok);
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
        let is_var = meta.as_ref().is_some_and(|m| m.is_var);
        let needs_box = meta.as_ref().is_some_and(|m| m.needs_mutable_box);
        let name = meta.as_ref().map(|m| m.name.clone());

        let _ = is_var;
        let binding = if needs_box {
            let box_class = self.ctx.ensure_mutable_box_class(mty.clone());
            let box_local = self
                .b
                .new_local(MirType::Class(box_class), false, name, span);
            LocalBinding::MutableBox {
                box_local,
                box_class,
                inner_ty: mty,
            }
        } else {
            let lid = self.b.new_local(mty, true, name, span);
            LocalBinding::Direct(lid)
        };
        self.locals.insert(sema_id, binding.clone());
        self.local_tys.insert(sema_id, ty);
        binding
    }

    /// Initializes a semantic local binding with an evaluated operand.
    pub fn init_local(&mut self, sema_id: SemaLocalId, val: Operand, span: Span) {
        let binding = self.ensure_local(sema_id, span);
        match binding {
            LocalBinding::Direct(lid) => {
                self.b.assign(lid, Rvalue::Use(val), span);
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
                ..
            } => {
                if is_boxed {
                    let box_tmp = self.load_captured_box(env_local, field_idx, span);
                    self.b
                        .assign(Place::local(box_tmp).class_field(0), Rvalue::Use(val), span);
                } else {
                    self.b.assign(
                        Place::local(env_local).class_field(field_idx),
                        Rvalue::Use(val),
                        span,
                    );
                }
            }
            LocalBinding::ParLet { slot } => {
                self.b.assign(slot.value_local, Rvalue::Use(val), span);
            }
            LocalBinding::InitSelf { .. } => {}
        }
    }

    /// Writes a new value to an already-initialized semantic local.
    pub fn write_local(&mut self, sema_id: SemaLocalId, val: Operand, span: Span) {
        let binding = self.ensure_local(sema_id, span);
        match binding {
            LocalBinding::Direct(lid) => {
                self.b.assign(lid, Rvalue::Use(val), span);
            }
            LocalBinding::MutableBox { box_local, .. } => {
                self.b.assign(
                    Place::local(box_local).class_field(0),
                    Rvalue::Use(val),
                    span,
                );
            }
            LocalBinding::CapturedField {
                env_local,
                field_idx,
                is_boxed,
                ..
            } => {
                if is_boxed {
                    let box_tmp = self.load_captured_box(env_local, field_idx, span);
                    self.b
                        .assign(Place::local(box_tmp).class_field(0), Rvalue::Use(val), span);
                } else {
                    self.b.assign(
                        Place::local(env_local).class_field(field_idx),
                        Rvalue::Use(val),
                        span,
                    );
                }
            }
            LocalBinding::ParLet { slot } => {
                self.b.assign(slot.value_local, Rvalue::Use(val), span);
            }
            LocalBinding::InitSelf { .. } => {}
        }
    }

    /// Reads the value of a semantic local, handling `MutableBox`, `ParLet` lazy join,
    /// `CapturedField`, and `InitSelf` materialization.
    pub fn read_local(&mut self, sema_id: SemaLocalId, span: Span) -> Operand {
        let binding = self.ensure_local(sema_id, span);
        match binding {
            LocalBinding::Direct(lid) => Operand::copy_local(lid),
            LocalBinding::MutableBox {
                box_local,
                inner_ty,
                ..
            } => {
                let tmp = self.read_projected_place(
                    Place::local(box_local).class_field(0),
                    inner_ty,
                    None,
                    span,
                );
                Operand::move_local(tmp)
            }
            LocalBinding::ParLet { slot } => {
                let err_or_cancel =
                    if self.b.func().is_cancellable || self.result_return_err_info().is_some() {
                        Some(self.make_cancel_block(span))
                    } else {
                        None
                    };
                let val_local = self
                    .b
                    .emit_par_let_read(&slot, err_or_cancel, err_or_cancel, span);
                Operand::copy_local(val_local)
            }
            LocalBinding::CapturedField {
                env_local,
                field_idx,
                is_boxed,
                inner_ty,
            } => {
                if is_boxed {
                    let box_tmp = self.load_captured_box(env_local, field_idx, span);
                    let tmp = self.read_projected_place(
                        Place::local(box_tmp).class_field(0),
                        inner_ty,
                        None,
                        span,
                    );
                    Operand::move_local(tmp)
                } else {
                    let tmp = self.read_projected_place(
                        Place::local(env_local).class_field(field_idx),
                        inner_ty,
                        None,
                        span,
                    );
                    Operand::move_local(tmp)
                }
            }
            LocalBinding::InitSelf { .. } => {
                let lid = self.materialize_init_self(sema_id, span);
                Operand::copy_local(lid)
            }
        }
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

    /// Materializes `InitSelf` into a concrete struct or class local on `return` or first whole-`self` read.
    pub fn materialize_init_self(&mut self, sema_id: SemaLocalId, span: Span) -> LocalId {
        let binding = match self.locals.get(&sema_id).cloned() {
            Some(b) => b,
            None => return LocalId::RETURN_PLACE,
        };
        if let LocalBinding::InitSelf {
            is_class,
            struct_id,
            class_id,
            field_locals,
            materialized,
        } = binding
        {
            if let Some(lid) = materialized {
                return lid;
            }
            let ops: Vec<Operand> = field_locals
                .iter()
                .map(|&fl| Operand::copy_local(fl))
                .collect();
            let lid = match (is_class, class_id, struct_id) {
                (true, Some(cid), _) => {
                    let l = self
                        .b
                        .new_local(MirType::Class(cid), false, Some("self".into()), span);
                    self.b.assign(
                        l,
                        Rvalue::AllocClass {
                            class_id: cid,
                            fields: ops,
                        },
                        span,
                    );
                    l
                }
                (false, _, Some(sid)) => {
                    let l = self
                        .b
                        .new_local(MirType::Struct(sid), true, Some("self".into()), span);
                    self.b.assign(
                        l,
                        Rvalue::Aggregate {
                            kind: AggregateKind::Struct(sid),
                            operands: ops,
                        },
                        span,
                    );
                    l
                }
                _ => {
                    self.emit_internal_error("InitSelf binding missing target type id", span);
                    return LocalId::RETURN_PLACE;
                }
            };
            self.locals.insert(
                sema_id,
                LocalBinding::InitSelf {
                    is_class,
                    struct_id,
                    class_id,
                    field_locals,
                    materialized: Some(lid),
                },
            );
            lid
        } else {
            LocalId::RETURN_PLACE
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
            let raw = self.b.new_temp(mty.clone(), None, span);
            self.b.assign(raw, Rvalue::Use(Operand::Copy(place)), span);
            let clean = self.b.new_temp(mty, name, span);
            self.b
                .assign(clean, Rvalue::Use(Operand::move_local(raw)), span);
            clean
        } else {
            let out = self.b.new_temp(mty, name, span);
            self.b.assign(out, Rvalue::Use(Operand::Copy(place)), span);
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
        if let Ty::Existential { traits, .. } = &expected
            && !matches!(actual, Ty::Existential { .. })
        {
            let trait_def = traits
                .first()
                .copied()
                .unwrap_or_else(|| WellKnown::Display.def_id());
            let witness = self.ctx.ensure_witness_table(trait_def, &actual);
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

    /// Emits function return with full active scope draining and `InitSelf` handling.
    pub fn emit_return(&mut self, val: Option<Operand>, span: Span) {
        if self.is_init {
            if let Some(self_id) = self.self_sema_local {
                let self_lid = self.materialize_init_self(self_id, span);
                self.b.assign(
                    LocalId::RETURN_PLACE,
                    Rvalue::Use(Operand::copy_local(self_lid)),
                    span,
                );
            }
        } else if let Some(v) = val {
            self.b.assign(LocalId::RETURN_PLACE, Rvalue::Use(v), span);
        } else if self.b.func().return_ty.is_void() {
            self.b.assign(
                LocalId::RETURN_PLACE,
                Rvalue::Use(Operand::const_void()),
                span,
            );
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
            self.b.assign(
                err_result,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: res_eid,
                        tag: RES_ERR_TAG,
                    },
                    operands: vec![err_op],
                },
                span,
            );
            self.b.assign(
                LocalId::RETURN_PLACE,
                Rvalue::Use(Operand::move_local(err_result)),
                span,
            );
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
        let template = self.module.functions[func_id.index()].clone();
        let span = hf.span;

        let is_init = hf.kind == FuncKind::Init;
        let ret_ty = if is_init {
            eff_owner
                .clone()
                .unwrap_or_else(|| self.resolve_ty(&hf.ret_ty, &subst, None))
        } else {
            self.resolve_ty(&hf.ret_ty, &subst, eff_owner.as_ref())
        };

        let mut b = MirBuilder::new(template);
        let is_drop = hf.trait_def == Some(WellKnown::Drop.def_id());
        b.func_mut().is_exit_action = is_drop;
        b.func_mut().is_cancellable = !is_drop;

        // If `body` is absent (e.g. trait requirement without default), emit unreachable/void return.
        let Some(body) = &hf.body else {
            if b.func().return_ty.is_void() {
                b.assign(
                    LocalId::RETURN_PLACE,
                    Rvalue::Use(Operand::const_void()),
                    span,
                );
                b.ret(span);
            } else {
                b.terminate(TerminatorKind::Unreachable, span);
            }
            self.module.functions[func_id.index()] = b.finish();
            return;
        };

        let mut fl = FnLowerer::new(self, b, subst, eff_owner.clone(), ret_ty, is_init);

        // Register metadata for all HIR locals.
        for hl in &hf.locals {
            fl.hir_locals_meta.insert(hl.id, hl.clone());
            let rty = fl.resolve_ty(&hl.ty);
            fl.local_tys.insert(hl.id, rty);
        }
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
                let needs_box = fl
                    .hir_locals_meta
                    .get(&hp.local_id)
                    .is_some_and(|m| m.needs_mutable_box);
                if needs_box {
                    let mty = fl.b.func().locals[mir_param.index()].ty.clone();
                    let box_class = fl.ctx.ensure_mutable_box_class(mty.clone());
                    let box_local = fl.b.new_local(
                        MirType::Class(box_class),
                        false,
                        Some(hp.int_name.clone()),
                        hp.span,
                    );
                    fl.b.assign(
                        box_local,
                        Rvalue::AllocClass {
                            class_id: box_class,
                            fields: vec![Operand::copy_local(mir_param)],
                        },
                        hp.span,
                    );
                    fl.locals.insert(
                        hp.local_id,
                        LocalBinding::MutableBox {
                            box_local,
                            box_class,
                            inner_ty: mty,
                        },
                    );
                } else {
                    fl.locals
                        .insert(hp.local_id, LocalBinding::Direct(mir_param));
                }
            }
        }

        // Lower body block.
        let tail_val = fl.lower_block_value(body);
        if fl.is_live() {
            fl.emit_return(tail_val, body.span);
        }

        let finished = fl.finish();
        self.module.functions[func_id.index()] = finished;
    }

    /// Lowers a monomorphized computed property getter (`var area: Int { ... }`).
    pub fn lower_computed_prop(&mut self, func_id: FuncId, prop_def: DefId, owner_ty: Ty) {
        let Some(&(prop, owner_def, is_class)) = self.computed_props.get(&prop_def) else {
            return;
        };
        let subst = self.build_owner_subst(owner_def, is_class, &owner_ty);
        let ret_ty = self.resolve_ty(&prop.ty, &subst, Some(&owner_ty));
        let template = self.module.functions[func_id.index()].clone();
        let mut b = MirBuilder::new(template);
        b.func_mut().is_cancellable = true;

        let mut fl = FnLowerer::new(self, b, subst, Some(owner_ty), ret_ty, false);
        for hl in &prop.locals {
            fl.hir_locals_meta.insert(hl.id, hl.clone());
            let rty = fl.resolve_ty(&hl.ty);
            fl.local_tys.insert(hl.id, rty);
            if hl.is_self {
                fl.self_sema_local = Some(hl.id);
                fl.locals
                    .insert(hl.id, LocalBinding::Direct(LocalId::new(1)));
            }
        }

        let tail_val = fl.lower_block_value(&prop.body);
        if fl.is_live() {
            fl.emit_return(tail_val, prop.body.span);
        }

        let finished = fl.finish();
        self.module.functions[func_id.index()] = finished;
    }
}

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    /// Initializes per-field local slots for an explicit `struct` or `class` `init`,
    /// running any declaration defaults before the constructor body (`guide/src/structs-and-classes.md#pattern-2-explicit-init`; historical design archive: `book/mir.md`).
    fn setup_init_self(&mut self, self_id: SemaLocalId, owner_ty: Option<&Ty>, span: Span) {
        let Some(ot) = owner_ty else {
            return;
        };
        match ot {
            Ty::Struct { def, args } => {
                let sid = self.ctx.ensure_struct(*def, args);
                let field_defs: Vec<InitFieldDef> =
                    if let Some(hs) = self.ctx.structs.get(def).copied() {
                        hs.fields
                            .iter()
                            .map(|f| {
                                let mty = self.lower_ty(&f.ty);
                                (
                                    f.name.clone(),
                                    mty,
                                    f.default_const.clone(),
                                    f.default_expr.clone(),
                                    f.span,
                                )
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                let mut field_locals = Vec::with_capacity(field_defs.len());
                for (fname, mty, dconst, dexpr, fspan) in field_defs {
                    let lid =
                        self.b
                            .new_local(mty.clone(), true, Some(format!("self_{fname}")), fspan);
                    if let Some(expr) = dexpr {
                        let op = self.lower_expr(&expr);
                        self.b.assign(lid, Rvalue::Use(op), fspan);
                    } else if let Some(cv) = dconst {
                        let op = self.ctx.lower_const_value(&cv, &mty);
                        self.b.assign(lid, Rvalue::Use(op), fspan);
                    }
                    field_locals.push(lid);
                }
                self.locals.insert(
                    self_id,
                    LocalBinding::InitSelf {
                        is_class: false,
                        struct_id: Some(sid),
                        class_id: None,
                        field_locals,
                        materialized: None,
                    },
                );
            }
            Ty::Class { def, args } => {
                let cid = self.ctx.ensure_class(*def, args);
                let field_defs: Vec<InitFieldDef> =
                    if let Some(hc) = self.ctx.classes.get(def).copied() {
                        hc.fields
                            .iter()
                            .map(|f| {
                                let mty = self.lower_ty(&f.ty);
                                (
                                    f.name.clone(),
                                    mty,
                                    f.default_const.clone(),
                                    f.default_expr.clone(),
                                    f.span,
                                )
                            })
                            .collect()
                    } else {
                        Vec::new()
                    };
                let mut field_locals = Vec::with_capacity(field_defs.len());
                for (fname, mty, dconst, dexpr, fspan) in field_defs {
                    let lid =
                        self.b
                            .new_local(mty.clone(), true, Some(format!("self_{fname}")), fspan);
                    if let Some(expr) = dexpr {
                        let op = self.lower_expr(&expr);
                        self.b.assign(lid, Rvalue::Use(op), fspan);
                    } else if let Some(cv) = dconst {
                        let op = self.ctx.lower_const_value(&cv, &mty);
                        self.b.assign(lid, Rvalue::Use(op), fspan);
                    }
                    field_locals.push(lid);
                }
                self.locals.insert(
                    self_id,
                    LocalBinding::InitSelf {
                        is_class: true,
                        struct_id: None,
                        class_id: Some(cid),
                        field_locals,
                        materialized: None,
                    },
                );
            }
            _ => {
                let mty = self.ctx.lower_ty(ot);
                let lid = self.b.new_local(mty, true, Some("self".into()), span);
                self.locals.insert(self_id, LocalBinding::Direct(lid));
            }
        }
    }

    /// Lowers a block `{ stmts...; tail_expr? }`, automatically managing an implicit
    /// child scope if the block contains any `par let` statements!
    pub fn lower_block_value(&mut self, block: &HirBlock) -> Option<Operand> {
        let has_par_let = block
            .stmts
            .iter()
            .any(|s| matches!(s.kind, finch_sema::HirStmtKind::ParLet { .. }));

        let par_scope_local = if has_par_let {
            let scope_local =
                self.b
                    .new_temp(MirType::RawPtr, Some("par_scope".into()), block.span);
            self.emit_runtime_call(
                symbols::RT_SCOPE_BEGIN,
                vec![Operand::Const(crate::ir::MirConst::NullPtr)],
                Some(Place::local(scope_local)),
                block.span,
            );
            self.cleanup_stack
                .push(CleanupFrame::ParScope { scope_local });
            Some(scope_local)
        } else {
            None
        };

        for stmt in &block.stmts {
            if !self.is_live() {
                break;
            }
            self.lower_stmt(stmt, par_scope_local);
        }

        let tail_op = if self.is_live() {
            block.tail_expr.as_ref().map(|e| self.lower_expr(e))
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
                let on_cancel = if self.b.func().is_cancellable {
                    Some(self.make_cancel_block(block.span))
                } else {
                    None
                };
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
/// in any nested closure so MIR allocates a shared heap `MutableBox` even for non-escaping
/// closures (such as `Array.forEach`).
pub(crate) fn mark_shared_mutable_captures_in_block(
    block: &HirBlock,
    meta: &mut HashMap<SemaLocalId, HirLocal>,
) {
    for stmt in &block.stmts {
        mark_shared_mutable_captures_in_stmt(stmt, meta);
    }
    if let Some(tail) = &block.tail_expr {
        mark_shared_mutable_captures_in_expr(tail, meta);
    }
}

fn mark_shared_mutable_captures_in_stmt(stmt: &HirStmt, meta: &mut HashMap<SemaLocalId, HirLocal>) {
    match &stmt.kind {
        HirStmtKind::Let { init, .. } | HirStmtKind::Var { init, .. } => {
            if let Some(e) = init {
                mark_shared_mutable_captures_in_expr(e, meta);
            }
        }
        HirStmtKind::ParLet { init, .. } => mark_shared_mutable_captures_in_expr(init, meta),
        HirStmtKind::Assign { value, .. } => mark_shared_mutable_captures_in_expr(value, meta),
        HirStmtKind::Expr(e) => mark_shared_mutable_captures_in_expr(e, meta),
        HirStmtKind::Return(Some(e)) => mark_shared_mutable_captures_in_expr(e, meta),
        HirStmtKind::Guard {
            conditions,
            else_body,
        } => {
            for c in conditions {
                mark_shared_mutable_captures_in_cond(c, meta);
            }
            mark_shared_mutable_captures_in_block(else_body, meta);
        }
        HirStmtKind::While { conditions, body } => {
            for c in conditions {
                mark_shared_mutable_captures_in_cond(c, meta);
            }
            mark_shared_mutable_captures_in_block(body, meta);
        }
        HirStmtKind::For { iterable, body, .. } => {
            mark_shared_mutable_captures_in_expr(iterable, meta);
            mark_shared_mutable_captures_in_block(body, meta);
        }
        HirStmtKind::Return(None) | HirStmtKind::Break | HirStmtKind::Continue => {}
    }
}

fn mark_shared_mutable_captures_in_cond(
    cond: &HirCondition,
    meta: &mut HashMap<SemaLocalId, HirLocal>,
) {
    match cond {
        HirCondition::Expr(e)
        | HirCondition::Let { value: e, .. }
        | HirCondition::Case { value: e, .. } => {
            mark_shared_mutable_captures_in_expr(e, meta);
        }
    }
}

fn mark_shared_mutable_captures_in_expr(expr: &HirExpr, meta: &mut HashMap<SemaLocalId, HirLocal>) {
    match &expr.kind {
        HirExprKind::Closure { captures, body, .. } => {
            for cap in captures {
                if cap.mode == CaptureMode::SharedMutableBox
                    && let Some(hl) = meta.get_mut(&cap.local)
                {
                    hl.needs_mutable_box = true;
                }
            }
            mark_shared_mutable_captures_in_block(body, meta);
        }
        HirExprKind::Call {
            callee,
            receiver,
            args,
            ..
        } => {
            if let Some(c) = callee {
                mark_shared_mutable_captures_in_expr(c, meta);
            }
            if let Some(r) = receiver {
                mark_shared_mutable_captures_in_expr(r, meta);
            }
            for a in args {
                mark_shared_mutable_captures_in_expr(a, meta);
            }
        }
        HirExprKind::Binary { lhs, rhs, .. } => {
            mark_shared_mutable_captures_in_expr(lhs, meta);
            mark_shared_mutable_captures_in_expr(rhs, meta);
        }
        HirExprKind::Unary { operand, .. }
        | HirExprKind::Propagate(operand)
        | HirExprKind::ForceUnwrap(operand)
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
        | HirExprKind::OptionalChainField {
            receiver: operand, ..
        }
        | HirExprKind::OptionalChainTupleIndex {
            receiver: operand, ..
        }
        | HirExprKind::Expect { expr: operand, .. } => {
            mark_shared_mutable_captures_in_expr(operand, meta);
        }
        HirExprKind::FuncRef {
            receiver: Some(r), ..
        } => {
            mark_shared_mutable_captures_in_expr(r, meta);
        }
        HirExprKind::OptionalChainCall { receiver, args, .. } => {
            mark_shared_mutable_captures_in_expr(receiver, meta);
            for a in args {
                mark_shared_mutable_captures_in_expr(a, meta);
            }
        }
        HirExprKind::Index {
            receiver, index, ..
        } => {
            mark_shared_mutable_captures_in_expr(receiver, meta);
            mark_shared_mutable_captures_in_expr(index, meta);
        }
        HirExprKind::Tuple(items) | HirExprKind::ArrayLit(items) => {
            for e in items {
                mark_shared_mutable_captures_in_expr(e, meta);
            }
        }
        HirExprKind::InterpolatedString(parts) => {
            for p in parts {
                if let HirStringPart::Expr(e) = p {
                    mark_shared_mutable_captures_in_expr(e, meta);
                }
            }
        }
        HirExprKind::DictLit(entries) => {
            for (k, v) in entries {
                mark_shared_mutable_captures_in_expr(k, meta);
                mark_shared_mutable_captures_in_expr(v, meta);
            }
        }
        HirExprKind::Block(b) => mark_shared_mutable_captures_in_block(b, meta),
        HirExprKind::If {
            conditions,
            then_branch,
            else_branch,
        } => {
            for c in conditions {
                mark_shared_mutable_captures_in_cond(c, meta);
            }
            mark_shared_mutable_captures_in_block(then_branch, meta);
            if let Some(eb) = else_branch {
                mark_shared_mutable_captures_in_expr(eb, meta);
            }
        }
        HirExprKind::Match { subject, arms } => {
            mark_shared_mutable_captures_in_expr(subject, meta);
            for arm in arms {
                if let Some(g) = &arm.guard {
                    mark_shared_mutable_captures_in_expr(g, meta);
                }
                mark_shared_mutable_captures_in_expr(&arm.body, meta);
            }
        }
        _ => {}
    }
}
