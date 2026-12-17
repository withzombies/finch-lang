//! Statement and control-flow lowering: `let`, `var`, `par let`, assignments &
//! tuple swaps, `guard`, `while`, `for` (direct `Range`/`Array` SROA cursors +
//! general `Iterable.cursor(in:)`), `break`, `continue`, `return`.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::hir::HirAssignTarget;
use finch_sema::{
    CallTarget, HirBlock, HirExpr, HirExprKind, HirPattern, HirPatternKind, HirStmt, HirStmtKind,
    LocalId as SemaLocalId, Ty, WellKnown,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AssignOp {
    Assign,
    AddAssign,
    SubAssign,
    MulAssign,
    DivAssign,
    RemAssign,
}

fn decode_assign_op(op: &impl core::fmt::Debug) -> AssignOp {
    match format!("{op:?}").as_str() {
        "AddAssign" => AssignOp::AddAssign,
        "SubAssign" => AssignOp::SubAssign,
        "MulAssign" => AssignOp::MulAssign,
        "DivAssign" => AssignOp::DivAssign,
        "RemAssign" => AssignOp::RemAssign,
        _ => AssignOp::Assign,
    }
}

use crate::builder::{ForLoopSpec, ParLetPropagateErr, ParLetSpec};
use crate::ir::{
    BinaryOp, HandoffArg, HandoffMode, LocalId, MirCallee, MirConst, MirType, Operand, Place,
    Rvalue, StatementKind,
};

use super::fn_lower::{CleanupFrame, FnLowerer, LocalBinding, LoopFrame};
use super::types::{OPT_SOME_TAG, RES_ERR_TAG, RES_OK_TAG};

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    /// Lowers a single `HirStmt`.
    pub fn lower_stmt(&mut self, stmt: &HirStmt, active_par_scope: Option<LocalId>) {
        let span = stmt.span;
        match &stmt.kind {
            HirStmtKind::Let { pattern, init } | HirStmtKind::Var { pattern, init } => {
                if let Some(init_expr) = init {
                    let raw_val = self.lower_expr(init_expr);
                    if !self.is_live() {
                        return;
                    }
                    let val = self.coerce_to_expected(raw_val, &init_expr.ty, &pattern.ty, span);
                    if let HirPatternKind::Binding(local_id) = pattern.kind {
                        self.init_local(local_id, val, span);
                    } else {
                        let mty = self.lower_ty(&pattern.ty);
                        let tmp = self.b.new_temp(mty, Some("pat_init".into()), span);
                        self.b.assign(tmp, Rvalue::Use(val), span);
                        self.bind_irrefutable_pattern(pattern, Place::local(tmp));
                    }
                } else if let HirPatternKind::Binding(local_id) = pattern.kind {
                    let _ = self.ensure_local(local_id, span);
                }
            }

            HirStmtKind::ParLet {
                local,
                init,
                propagates,
                ..
            } => {
                self.lower_par_let_stmt(*local, init, *propagates, active_par_scope, span);
            }

            HirStmtKind::Assign { target, op, value } => {
                self.lower_assign_stmt(target, decode_assign_op(op), value, span);
            }

            HirStmtKind::Return(expr_opt) => {
                let val = expr_opt.as_ref().map(|e| {
                    let raw = self.lower_expr(e);
                    let ret_ty = self.ret_ty.clone();
                    self.coerce_to_expected(raw, &e.ty, &ret_ty, span)
                });
                if self.is_live() {
                    self.emit_return(val, span);
                }
            }

            HirStmtKind::Guard {
                conditions,
                else_body,
            } => {
                let bb_cont = self.b.new_block();
                let bb_else = self.b.new_block();
                self.lower_conditions(conditions, bb_cont, bb_else, span);

                self.b.switch_to_block(bb_else);
                let _ = self.lower_block_value(else_body);
                if self.is_live() {
                    self.b
                        .trap(crate::ir::TrapReason::Unreachable, else_body.span);
                }

                self.b.switch_to_block(bb_cont);
            }

            HirStmtKind::While { conditions, body } => {
                let bb_header = self.b.new_block();
                let bb_body = self.b.new_block();
                let bb_continue = self.b.new_block();
                let bb_after = self.b.new_block();

                self.b.goto(bb_header, span);
                self.b.switch_to_block(bb_header);
                self.lower_conditions(conditions, bb_body, bb_after, span);

                let cleanup_depth = self.cleanup_stack.len();
                self.loop_stack.push(LoopFrame {
                    continue_block: bb_continue,
                    break_block: bb_after,
                    cleanup_depth,
                });

                self.b.switch_to_block(bb_body);
                let _ = self.lower_block_value(body);
                if self.is_live() {
                    self.b.goto(bb_continue, body.span);
                }

                self.loop_stack.pop();

                self.b.switch_to_block(bb_continue);
                self.b.poll_check(span);
                self.b.goto(bb_header, span);

                self.b.switch_to_block(bb_after);
            }

            HirStmtKind::For {
                pattern,
                iterable,
                iterable_conformance,
                cursor_ty,
                item_ty,
                body,
            } => {
                self.lower_for_stmt(
                    pattern,
                    iterable,
                    *iterable_conformance,
                    cursor_ty,
                    item_ty,
                    body,
                    span,
                );
            }

            HirStmtKind::Break => {
                if let Some(&lf) = self.loop_stack.last() {
                    self.drain_child_scopes_to(lf.cleanup_depth, span);
                    self.b.goto(lf.break_block, span);
                }
            }

            HirStmtKind::Continue => {
                if let Some(&lf) = self.loop_stack.last() {
                    self.drain_child_scopes_to(lf.cleanup_depth, span);
                    self.b.goto(lf.continue_block, span);
                }
            }

            HirStmtKind::Expr(expr) => {
                let _ = self.lower_expr(expr);
            }
        }
    }

    /// Lowers `par let x = f(args...)` or `par let x = f(args...)?` via `MirBuilder::lower_par_let`.
    fn lower_par_let_stmt(
        &mut self,
        local: SemaLocalId,
        init: &HirExpr,
        propagates: bool,
        active_par_scope: Option<LocalId>,
        span: Span,
    ) {
        let scope_local = active_par_scope.unwrap_or_else(|| {
            let s = self
                .b
                .new_temp(MirType::RawPtr, Some("par_scope".into()), span);
            self.emit_runtime_call(
                symbols::RT_SCOPE_BEGIN,
                vec![Operand::Const(MirConst::NullPtr)],
                Some(Place::local(s)),
                span,
            );
            self.cleanup_stack
                .push(CleanupFrame::ParScope { scope_local: s });
            s
        });

        let init_ty = self.resolve_ty(&init.ty);
        let binding_name = self
            .hir_locals_meta
            .get(&local)
            .map(|m| m.name.clone())
            .unwrap_or_else(|| format!("par_{}", local.raw()));

        // Determine resolved type `T` and optional `ParLetPropagateErr` spec.
        let (resolved_ty, propagate_err) = if propagates {
            if let Ty::Result { ok, err } = &init_ty {
                let res_mty = self.ctx.lower_ty(&init_ty);
                let ok_ty = (**ok).clone();
                let err_mty = self.ctx.lower_ty(err);
                (
                    ok_ty,
                    Some(ParLetPropagateErr {
                        result_enum_ty: res_mty,
                        err_ty: err_mty,
                        ok_tag: RES_OK_TAG,
                        err_tag: RES_ERR_TAG,
                    }),
                )
            } else {
                (init_ty.clone(), None)
            }
        } else {
            (init_ty.clone(), None)
        };
        let resolved_mty = self.ctx.lower_ty(&resolved_ty);

        // Extract direct callee & evaluated arguments if `init` is a direct/trait/IO-builtin call;
        // otherwise evaluate `init` via a synthesized child helper.
        let (callee, args, arg_tys, handoff_args) = if let HirExprKind::Call {
            receiver,
            target,
            args: call_args,
            ..
        } = &init.kind
        {
            if let Some((fid, rec_op, rec_ty)) = self.try_resolve_direct_call_for_par(
                receiver.as_deref(),
                target,
                call_args,
                &init_ty,
                span,
            ) {
                let mut eval_args = Vec::new();
                let mut eval_tys = Vec::new();
                let mut handoffs = Vec::new();
                if let (Some(ro), Some(rt)) = (rec_op, rec_ty) {
                    let rmty = self.ctx.lower_ty(&rt);
                    if rmty.needs_arc(&self.ctx.module) {
                        handoffs.push(HandoffArg {
                            arg_index: eval_args.len(),
                            mode: HandoffMode::ShareCopy,
                            aliases: Vec::new(),
                            relies_on_drain: false,
                        });
                    }
                    eval_args.push(ro);
                    eval_tys.push(rmty);
                }
                for a in call_args {
                    let op = self.lower_expr(a);
                    let aty = self.lower_ty(&a.ty);
                    if aty.needs_arc(&self.ctx.module) {
                        handoffs.push(HandoffArg {
                            arg_index: eval_args.len(),
                            mode: HandoffMode::ShareCopy,
                            aliases: Vec::new(),
                            relies_on_drain: false,
                        });
                    }
                    eval_args.push(op);
                    eval_tys.push(aty);
                }
                (MirCallee::Direct(fid), eval_args, eval_tys, handoffs)
            } else {
                // Fallback: evaluate value and pass through identity thunk.
                let val = self.lower_expr(init);
                let init_mty = self.ctx.lower_ty(&init_ty);
                let id_fid = self.ensure_identity_thunk(init_mty.clone(), span);
                let mut handoffs = Vec::new();
                if init_mty.needs_arc(&self.ctx.module) {
                    handoffs.push(HandoffArg {
                        arg_index: 0,
                        mode: HandoffMode::ShareCopy,
                        aliases: Vec::new(),
                        relies_on_drain: false,
                    });
                }
                (
                    MirCallee::Direct(id_fid),
                    vec![val],
                    vec![init_mty],
                    handoffs,
                )
            }
        } else {
            let val = self.lower_expr(init);
            let init_mty = self.ctx.lower_ty(&init_ty);
            let id_fid = self.ensure_identity_thunk(init_mty.clone(), span);
            let mut handoffs = Vec::new();
            if init_mty.needs_arc(&self.ctx.module) {
                handoffs.push(HandoffArg {
                    arg_index: 0,
                    mode: HandoffMode::ShareCopy,
                    aliases: Vec::new(),
                    relies_on_drain: false,
                });
            }
            (
                MirCallee::Direct(id_fid),
                vec![val],
                vec![init_mty],
                handoffs,
            )
        };

        let outer_cancel = if self.b.func().is_cancellable {
            Some(self.make_cancel_block(span))
        } else {
            None
        };

        let slot = self.b.lower_par_let(
            &mut self.ctx.module,
            ParLetSpec {
                binding_name,
                scope_local,
                callee,
                args,
                arg_tys,
                handoff_args,
                resolved_ty: resolved_mty,
                propagate_err,
                outer_cancel,
                span,
            },
        );

        self.locals.insert(local, LocalBinding::ParLet { slot });
        self.local_tys.insert(local, resolved_ty);
    }

    fn try_resolve_direct_call_for_par(
        &mut self,
        receiver: Option<&HirExpr>,
        target: &CallTarget,
        call_args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<(crate::ir::FuncId, Option<Operand>, Option<Ty>)> {
        match target {
            CallTarget::Direct { def_id, type_args } => {
                if let Some(wk) = WellKnown::from_def_id(*def_id) {
                    let rt_sym = match wk {
                        WellKnown::ListenerBindMethod => Some("rt_finch_listener_bind"),
                        WellKnown::ListenerAcceptMethod => Some("rt_finch_listener_accept"),
                        WellKnown::SocketConnectMethod => Some("rt_finch_socket_connect"),
                        WellKnown::SocketReadMethod => Some("rt_finch_socket_read"),
                        WellKnown::SocketReadByteMethod => Some("rt_finch_socket_read_byte"),
                        WellKnown::SocketReadLineMethod => Some("rt_finch_socket_read_line"),
                        WellKnown::SocketWriteAllMethod => Some("rt_finch_socket_write_all"),
                        WellKnown::SocketWriteBytesMethod => Some("rt_finch_socket_write_bytes"),
                        WellKnown::FileOpenMethod => Some("rt_finch_file_open"),
                        WellKnown::FileReadLineMethod => Some("rt_finch_file_read_line"),
                        WellKnown::FileReadAllMethod => Some("rt_finch_file_read_all"),
                        WellKnown::FileWriteAllMethod => Some("rt_finch_file_write_all"),
                        WellKnown::FileWriteBytesMethod => Some("rt_finch_file_write_bytes"),
                        WellKnown::FileReaderMethod => Some("rt_finch_file_reader"),
                        WellKnown::ReaderReadLineMethod => Some("rt_finch_reader_read_line"),
                        WellKnown::ReaderReadBytesMethod => Some("rt_finch_reader_read_bytes"),
                        _ => None,
                    }?;
                    let (rec_op, rec_ty) = if let Some(r) = receiver {
                        let op = self.lower_expr(r);
                        let rty = self.resolve_ty(&r.ty);
                        (Some(op), Some(rty))
                    } else {
                        (None, None)
                    };
                    let mut params = Vec::new();
                    if let Some(rt) = &rec_ty {
                        params.push((Some("self".into()), self.ctx.lower_ty(rt), span));
                    }
                    for (i, a) in call_args.iter().enumerate() {
                        let aty = self.lower_ty(&a.ty);
                        params.push((Some(format!("a{i}")), aty, span));
                    }
                    let ret_mty = self.ctx.lower_ty(ret_ty);
                    let sym = format!("$par_io_{}", self.ctx.fresh_synthetic_id());
                    let param_count = params.len();
                    let fid = self.ctx.reserve_func(sym, params, ret_mty.clone(), span);
                    let mut tb = crate::builder::MirBuilder::new(
                        self.ctx.module.functions[fid.index()].clone(),
                    );
                    tb.func_mut().is_cancellable = true;
                    let bb_ok = tb.new_block();
                    let bb_cancel = tb.new_block();
                    let fwd_args: Vec<Operand> = (0..param_count)
                        .map(|i| Operand::move_local(LocalId::new((i + 1) as u32)))
                        .collect();
                    let dest = if ret_mty.is_void() {
                        None
                    } else {
                        Some(Place::local(LocalId::RETURN_PLACE))
                    };
                    tb.call(
                        MirCallee::runtime(rt_sym),
                        fwd_args,
                        dest,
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
                    self.ctx.module.functions[fid.index()] = tb.finish();
                    return Some((fid, rec_op, rec_ty));
                }
                if !self.ctx.functions.contains_key(def_id) {
                    return None;
                }
                let targs: Vec<Ty> = type_args.iter().map(|t| self.resolve_ty(t)).collect();
                let (rec_op, rec_ty) = if let Some(r) = receiver {
                    let op = self.lower_expr(r);
                    let rty = self.resolve_ty(&r.ty);
                    (Some(op), Some(rty))
                } else {
                    (None, None)
                };
                let fid = self.ctx.request_function(*def_id, rec_ty.clone(), targs);
                Some((fid, rec_op, rec_ty))
            }
            CallTarget::TraitConformance {
                trait_def,
                method_def,
                type_args,
                ..
            }
            | CallTarget::GenericTrait {
                trait_def,
                method_def,
                type_args,
            } => {
                let r = receiver?;
                let rec_op = self.lower_expr(r);
                let rec_ty = self.resolve_ty(&r.ty);
                let targs: Vec<Ty> = type_args.iter().map(|t| self.resolve_ty(t)).collect();
                let fid =
                    self.ctx
                        .resolve_trait_method_func(*trait_def, *method_def, &rec_ty, &targs)?;
                Some((fid, Some(rec_op), Some(rec_ty)))
            }
            _ => None,
        }
    }

    fn ensure_identity_thunk(&mut self, ty: MirType, span: Span) -> crate::ir::FuncId {
        let sym = format!("$par_id_{}", self.ctx.fresh_synthetic_id());
        let fid = self.ctx.reserve_func(
            sym.clone(),
            vec![(Some("v".into()), ty.clone(), span)],
            ty,
            span,
        );
        let mut tb =
            crate::builder::MirBuilder::new(self.ctx.module.functions[fid.index()].clone());
        tb.assign(
            LocalId::RETURN_PLACE,
            Rvalue::Use(Operand::move_local(LocalId::new(1))),
            span,
        );
        tb.ret(span);
        self.ctx.module.functions[fid.index()] = tb.finish();
        fid
    }

    /// Lowers assignments, compound assignments (`+=`, `-=`, `*=`, `/=`, `%=`),
    /// `weak var` stores, CoW array/dict index updates, and simultaneous tuple swaps!
    fn lower_assign_stmt(
        &mut self,
        target: &HirAssignTarget,
        op: AssignOp,
        value: &HirExpr,
        span: Span,
    ) {
        if op == AssignOp::Assign {
            let rhs = self.lower_expr(value);
            if !self.is_live() {
                return;
            }
            let rhs_ty = self.resolve_ty(&value.ty);
            self.write_assign_target(target, rhs, &rhs_ty, span);
        } else {
            // Compound assignment: evaluate target's current value, evaluate RHS, apply op, write back.
            let val_ty = self.resolve_ty(&value.ty);
            let cur_val = self.read_assign_target(target, &val_ty, span);
            let rhs = self.lower_expr(value);
            if !self.is_live() {
                return;
            }
            let combined = self.apply_compound_op(op, cur_val, rhs, &val_ty, span);
            self.write_assign_target(target, combined, &val_ty, span);
        }
    }

    fn apply_compound_op(
        &mut self,
        op: AssignOp,
        lhs: Operand,
        rhs: Operand,
        ty: &Ty,
        span: Span,
    ) -> Operand {
        if *ty == Ty::String && op == AssignOp::AddAssign {
            let out = self.b.new_temp(MirType::String, None, span);
            self.emit_runtime_call(
                symbols::RT_STRING_CONCAT,
                vec![lhs, rhs],
                Some(Place::local(out)),
                span,
            );
            return Operand::move_local(out);
        }
        let mty = self.ctx.lower_ty(ty);
        let is_float = *ty == Ty::Float64;
        let bin_op = match op {
            AssignOp::AddAssign => {
                if is_float {
                    BinaryOp::FAdd
                } else {
                    BinaryOp::Add
                }
            }
            AssignOp::SubAssign => {
                if is_float {
                    BinaryOp::FSub
                } else {
                    BinaryOp::Sub
                }
            }
            AssignOp::MulAssign => {
                if is_float {
                    BinaryOp::FMul
                } else {
                    BinaryOp::Mul
                }
            }
            AssignOp::DivAssign => {
                if is_float {
                    BinaryOp::FDiv
                } else {
                    BinaryOp::Div
                }
            }
            AssignOp::RemAssign => BinaryOp::Rem,
            AssignOp::Assign => return rhs,
        };
        let out = self.b.new_temp(mty, None, span);
        self.b.assign(
            out,
            Rvalue::BinaryOp {
                op: bin_op,
                lhs,
                rhs,
            },
            span,
        );
        Operand::move_local(out)
    }

    fn read_assign_target(&mut self, target: &HirAssignTarget, ty: &Ty, span: Span) -> Operand {
        match target {
            HirAssignTarget::Local(lid) => self.read_local(*lid, span),
            HirAssignTarget::Field {
                receiver,
                field_index,
                is_class_field,
                is_weak,
                ..
            } => {
                // Check explicit `init` `self.field` slot redirection.
                if let HirExprKind::Local(lid) = receiver.kind
                    && let Some(LocalBinding::InitSelf {
                        field_locals,
                        materialized: None,
                        ..
                    }) = self.locals.get(&lid).cloned()
                    && let Some(&fl) = field_locals.get(*field_index)
                {
                    return Operand::copy_local(fl);
                }
                let rec = self.lower_expr(receiver);
                let rec_mty = self.lower_ty(&receiver.ty);
                let rec_tmp = self.b.new_temp(rec_mty, None, span);
                self.b.assign(rec_tmp, Rvalue::Use(rec), span);
                let place = if *is_class_field {
                    Place::local(rec_tmp).class_field(*field_index)
                } else {
                    Place::local(rec_tmp).field(*field_index)
                };
                let mty = self.ctx.lower_ty(ty);
                let out = self.b.new_temp(mty, None, span);
                if *is_weak {
                    self.b.assign(out, Rvalue::WeakLoad(place), span);
                } else {
                    self.b.assign(out, Rvalue::Use(Operand::Copy(place)), span);
                }
                Operand::move_local(out)
            }
            HirAssignTarget::Index {
                receiver,
                index,
                is_dict,
            } => {
                let rec = self.lower_expr(receiver);
                let idx = self.lower_expr(index);
                let rec_mty = self.lower_ty(&receiver.ty);
                let rec_tmp = self.b.new_temp(rec_mty, None, span);
                self.b.assign(rec_tmp, Rvalue::Use(rec), span);
                let idx_mty = self.lower_ty(&index.ty);
                let idx_tmp = self.b.new_temp(idx_mty, None, span);
                self.b.assign(idx_tmp, Rvalue::Use(idx), span);
                let mty = self.ctx.lower_ty(ty);
                let out = self.b.new_temp(mty, None, span);
                if *is_dict {
                    self.emit_runtime_call(
                        symbols::RT_DICT_GET,
                        vec![Operand::copy_local(rec_tmp), Operand::copy_local(idx_tmp)],
                        Some(Place::local(out)),
                        span,
                    );
                } else {
                    self.b.assign(
                        out,
                        Rvalue::Use(Operand::Copy(Place::local(rec_tmp).index(idx_tmp))),
                        span,
                    );
                }
                Operand::move_local(out)
            }
            HirAssignTarget::Wildcard | HirAssignTarget::Tuple(_) => {
                let mty = self.ctx.lower_ty(ty);
                self.ctx.default_const_operand(&mty)
            }
        }
    }

    fn write_assign_target(
        &mut self,
        target: &HirAssignTarget,
        val: Operand,
        val_ty: &Ty,
        span: Span,
    ) {
        match target {
            HirAssignTarget::Wildcard => {}
            HirAssignTarget::Local(lid) => {
                self.write_local(*lid, val, span);
            }
            HirAssignTarget::Tuple(targets) => {
                // Store the entire RHS tuple in a temporary first so `(a, b) = (b, a)`
                // evaluates both sides before mutating either target!
                let mty = self.ctx.lower_ty(val_ty);
                let tup_tmp = self.b.new_temp(mty, Some("swap_rhs".into()), span);
                self.b.assign(tup_tmp, Rvalue::Use(val), span);
                let elem_tys: Vec<Ty> = match val_ty {
                    Ty::Tuple(fs) => fs.iter().map(|f| f.ty.clone()).collect(),
                    _ => vec![Ty::Void; targets.len()],
                };
                for (i, sub_target) in targets.iter().enumerate() {
                    let ety = elem_tys.get(i).cloned().unwrap_or(Ty::Void);
                    let emty = self.ctx.lower_ty(&ety);
                    let elem_tmp = self.b.new_temp(emty, None, span);
                    self.b.assign(
                        elem_tmp,
                        Rvalue::Use(Operand::Copy(Place::local(tup_tmp).field(i))),
                        span,
                    );
                    self.write_assign_target(sub_target, Operand::move_local(elem_tmp), &ety, span);
                }
            }
            HirAssignTarget::Field {
                receiver,
                field_index,
                is_class_field,
                is_weak,
                ..
            } => {
                // Handle explicit `init` `self.field = val` via per-field slots!
                if let HirExprKind::Local(lid) = receiver.kind
                    && let Some(LocalBinding::InitSelf {
                        field_locals,
                        materialized: None,
                        ..
                    }) = self.locals.get(&lid).cloned()
                    && let Some(&fl) = field_locals.get(*field_index)
                {
                    self.b.assign(fl, Rvalue::Use(val), span);
                    return;
                }

                if *is_class_field {
                    let rec = self.lower_expr(receiver);
                    let rec_mty = self.lower_ty(&receiver.ty);
                    let rec_tmp = self.b.new_temp(rec_mty, None, span);
                    self.b.assign(rec_tmp, Rvalue::Use(rec), span);
                    let dest_place = Place::local(rec_tmp).class_field(*field_index);
                    if *is_weak {
                        self.b.emit(
                            StatementKind::WeakStore {
                                dest: dest_place,
                                value: val,
                            },
                            span,
                        );
                    } else {
                        self.b.assign(dest_place, Rvalue::Use(val), span);
                    }
                } else if let Some(base_place) = self.try_mutable_place(receiver, span) {
                    let dest_place = base_place.field(*field_index);
                    self.b.assign(dest_place, Rvalue::Use(val), span);
                } else {
                    let rec = self.lower_expr(receiver);
                    let rec_mty = self.lower_ty(&receiver.ty);
                    let rec_tmp = self.b.new_temp(rec_mty, None, span);
                    self.b.assign(rec_tmp, Rvalue::Use(rec), span);
                    self.b.assign(
                        Place::local(rec_tmp).field(*field_index),
                        Rvalue::Use(val),
                        span,
                    );
                }
            }
            HirAssignTarget::Index {
                receiver,
                index,
                is_dict,
            } => {
                if *is_dict {
                    // CoW dict update (`dict[k] = v`) returning updated handle.
                    let rec = self.lower_expr(receiver);
                    let idx = self.lower_expr(index);
                    let rec_mty = self.lower_ty(&receiver.ty);
                    let updated = self.b.new_temp(rec_mty, Some("cow_updated".into()), span);
                    self.emit_runtime_call(
                        symbols::RT_DICT_INSERT,
                        vec![rec, idx, val, Operand::Const(MirConst::NullPtr)],
                        Some(Place::local(updated)),
                        span,
                    );
                    if let HirExprKind::Local(lid) = receiver.kind {
                        self.write_local(lid, Operand::move_local(updated), span);
                    } else if let Some(p) = self.try_mutable_place(receiver, span) {
                        self.b
                            .assign(p, Rvalue::Use(Operand::move_local(updated)), span);
                    }
                } else {
                    // Array element write (`arr[i] = v` / `obj.items[i] = v`):
                    // lower to `Place::index(idx_tmp)` assignment so `finch-codegen` passes
                    // `&val_tmp` to `rt_array_set(buf, idx, elem_ptr)` and writes back the CoW handle!
                    let idx_op = self.lower_expr(index);
                    let idx_mty = self.lower_ty(&index.ty);
                    let idx_tmp = self.b.new_temp(idx_mty, Some("arr_set_idx".into()), span);
                    self.b.assign(idx_tmp, Rvalue::Use(idx_op), span);
                    if let Some(base_place) = self.try_mutable_place(receiver, span) {
                        self.b
                            .assign(base_place.index(idx_tmp), Rvalue::Use(val), span);
                    } else {
                        let rec = self.lower_expr(receiver);
                        let rec_mty = self.lower_ty(&receiver.ty);
                        let rec_tmp = self.b.new_temp(rec_mty, None, span);
                        self.b.assign(rec_tmp, Rvalue::Use(rec), span);
                        self.b
                            .assign(Place::local(rec_tmp).index(idx_tmp), Rvalue::Use(val), span);
                    }
                }
            }
        }
    }

    /// Resolves a mutable l-value expression (`x`, `x.f`, `obj.f`) to a MIR `Place`.
    fn try_mutable_place(&mut self, expr: &HirExpr, span: Span) -> Option<Place> {
        match &expr.kind {
            HirExprKind::Local(lid) => match self.ensure_local(*lid, span) {
                LocalBinding::Direct(ml) => Some(Place::local(ml)),
                LocalBinding::MutableBox { box_local, .. } => {
                    Some(Place::local(box_local).class_field(0))
                }
                LocalBinding::CapturedField {
                    env_local,
                    field_idx,
                    is_boxed,
                    ..
                } => {
                    if is_boxed {
                        let box_tmp = self.load_captured_box(env_local, field_idx, span);
                        Some(Place::local(box_tmp).class_field(0))
                    } else {
                        Some(Place::local(env_local).class_field(field_idx))
                    }
                }
                LocalBinding::InitSelf { .. } => {
                    let lid_mat = self.materialize_init_self(*lid, span);
                    Some(Place::local(lid_mat))
                }
                LocalBinding::ParLet { slot } => Some(Place::local(slot.value_local)),
            },
            HirExprKind::FieldAccess {
                receiver,
                field_index,
                is_class_field,
                ..
            } => {
                let base = self.try_mutable_place(receiver, span)?;
                if *is_class_field {
                    Some(base.class_field(*field_index))
                } else {
                    Some(base.field(*field_index))
                }
            }
            HirExprKind::TupleIndex { receiver, index } => {
                let base = self.try_mutable_place(receiver, span)?;
                Some(base.field(*index as usize))
            }
            _ => None,
        }
    }

    /// Lowers `for pattern in iterable { body }`:
    /// - Direct `Range<Int>` / `ClosedRange<Int>` -> inline `ClassKind::RangeCursor` (SROA-eligible!)
    /// - Direct `Array<T>` -> inline `ClassKind::ArrayCursor` (SROA-eligible!)
    /// - Direct `String` -> grapheme cluster cursor via `rt_string_cluster_count` / `rt_string_prefix`
    /// - General `Iterable.cursor(in:)` -> `MirBuilder::lower_for_loop`!
    #[allow(clippy::too_many_arguments)]
    fn lower_for_stmt(
        &mut self,
        pattern: &HirPattern,
        iterable: &HirExpr,
        iterable_conformance: Option<finch_sema::ConformanceId>,
        cursor_ty: &Ty,
        item_ty: &Ty,
        body: &HirBlock,
        span: Span,
    ) {
        let iter_resolved = self.resolve_ty(&iterable.ty);

        // Fast path 1: `Range<Int>` or `ClosedRange<Int>` (`a..<b` / `a...b`) with SROA cursor!
        if let Ty::Opaque { def, .. } = &iter_resolved
            && (*def == WellKnown::Range.def_id() || *def == WellKnown::ClosedRange.def_id())
        {
            let inclusive = *def == WellKnown::ClosedRange.def_id();
            self.lower_for_range(pattern, iterable, inclusive, body, span);
            return;
        }

        // Fast path 2: `Array<T>` with SROA `ArrayCursor<T>`!
        if let Ty::Array(elem_ty) = &iter_resolved {
            let elem = (**elem_ty).clone();
            self.lower_for_array(pattern, iterable, &elem, body, span);
            return;
        }

        // Fast path 3: `String` extended grapheme cluster iteration!
        if iter_resolved == Ty::String {
            self.lower_for_string(pattern, iterable, body, span);
            return;
        }

        // Fast path 4: `Stream<T>` (real runtime pull cursor via `rt_stream_open_cursor`).
        if let Ty::Opaque { def, args } = &iter_resolved
            && *def == WellKnown::Stream.def_id()
            && let Some(elem_ty) = args.first()
        {
            self.lower_for_stream(pattern, iterable, elem_ty, body, span);
            return;
        }

        // General path: `Iterable.cursor(in:)` + `Cursor.next()` via `MirBuilder::lower_for_loop`!
        let src_op = self.lower_expr(iterable);
        if !self.is_live() {
            return;
        }

        let resolved_cursor_ty = self.resolve_ty(cursor_ty);
        let resolved_item_ty = self.resolve_ty(item_ty);
        let mcursor_ty = self.ctx.lower_ty(&resolved_cursor_ty);
        let mitem_ty = self.ctx.lower_ty(&resolved_item_ty);
        let opt_item_eid = self.ctx.ensure_optional_enum(&resolved_item_ty);
        let opt_item_mty = MirType::Enum(opt_item_eid);

        // Resolve `Iterable.cursor(in:)` and `Cursor.next()` implementations.
        let cursor_fid = iterable_conformance
            .and_then(|cid| self.ctx.package.conformances.iter().find(|c| c.id == cid))
            .and_then(|c| c.method_impls.values().next().copied())
            .map(|mdef| {
                self.ctx
                    .request_function(mdef, Some(iter_resolved.clone()), Vec::new())
            })
            .or_else(|| {
                self.ctx.resolve_trait_method_func(
                    WellKnown::Iterable.def_id(),
                    WellKnown::IterableCursorMethod.def_id(),
                    &iter_resolved,
                    &[],
                )
            });

        let next_fid = self.ctx.resolve_trait_method_func(
            WellKnown::Cursor.def_id(),
            WellKnown::CursorNextMethod.def_id(),
            &resolved_cursor_ty,
            &[],
        );

        let (Some(cfid), Some(nfid)) = (cursor_fid, next_fid) else {
            // Fallback for built-in collections (`Dict`, `Set`, streams) without user HIR cursor body:
            // emit a minimal scope-managed empty traversal so MIR still verifies cleanly.
            let loop_scope = self
                .b
                .new_temp(MirType::RawPtr, Some("for_scope".into()), span);
            self.emit_runtime_call(
                symbols::RT_SCOPE_BEGIN,
                vec![Operand::Const(MirConst::NullPtr)],
                Some(Place::local(loop_scope)),
                span,
            );
            let _ = self.b.emit_scope_exit_drain(loop_scope, span);
            return;
        };

        let outer_cancel = if self.b.func().is_cancellable {
            Some(self.make_cancel_block(span))
        } else {
            None
        };

        // Use `MirBuilder::lower_for_loop`!
        let cleanup_depth = self.cleanup_stack.len();
        let spec = ForLoopSpec {
            source: src_op,
            cursor_factory: MirCallee::Direct(cfid),
            next_callee: MirCallee::Direct(nfid),
            cursor_ty: mcursor_ty,
            optional_item_ty: opt_item_mty,
            some_tag: OPT_SOME_TAG,
            item_ty: mitem_ty,
            outer_err: None,
            outer_cancel,
            span,
        };

        // We need `&mut self` inside the body callback; construct the loop blocks using `lower_for_loop`
        // with an empty placeholder body, then populate the body block with full `FnLowerer` access!
        let mut body_entry = None;
        let mut loop_targets = None;
        let mut item_local_out = None;
        let res = self.b.lower_for_loop(spec, |b, item_local, targets| {
            let bb_user_body = b.new_block();
            b.goto(bb_user_body, span);
            body_entry = Some(bb_user_body);
            loop_targets = Some(targets);
            item_local_out = Some(item_local);
            // Switch to an empty block so `lower_for_loop` doesn't clobber `bb_user_body`.
            b.switch_to_block(targets.continue_block);
        });

        let (Some(bb_user_body), Some(targets), Some(item_local)) =
            (body_entry, loop_targets, item_local_out)
        else {
            self.emit_internal_error("for-loop builder did not invoke body callback", span);
            self.b.switch_to_block(res.after_block);
            return;
        };

        // Switch into `bb_user_body` to lower the user's pattern binding and loop body!
        self.b.switch_to_block(bb_user_body);
        self.cleanup_stack.push(CleanupFrame::ChildScope {
            scope_local: res.scope_local,
        });
        self.loop_stack.push(LoopFrame {
            continue_block: targets.continue_block,
            break_block: targets.break_block,
            cleanup_depth: cleanup_depth + 1,
        });

        self.bind_irrefutable_pattern(pattern, Place::local(item_local));
        let _ = self.lower_block_value(body);
        if self.is_live() {
            self.b.goto(targets.continue_block, body.span);
        }

        self.loop_stack.pop();
        self.cleanup_stack.pop();
        self.b.switch_to_block(res.after_block);
    }

    /// Lowers `for pat in lo..<hi` / `for pat in lo...hi` using `ClassKind::RangeCursor`
    /// so `run_cursor_sroa` eliminates the cursor allocation and unused traversal scope!
    fn lower_for_range(
        &mut self,
        pattern: &HirPattern,
        iterable: &HirExpr,
        inclusive: bool,
        body: &HirBlock,
        span: Span,
    ) {
        let range_op = self.lower_expr(iterable);
        if !self.is_live() {
            return;
        }
        let range_mty = self.lower_ty(&iterable.ty);
        let range_tmp = self.b.new_temp(range_mty, Some("range_val".into()), span);
        self.b.assign(range_tmp, Rvalue::Use(range_op), span);

        // Unused traversal scope (automatically elided by `run_cursor_sroa` when `optimize == true`!).
        let loop_scope = self
            .b
            .new_temp(MirType::RawPtr, Some("loop_scope".into()), span);
        self.emit_runtime_call(
            symbols::RT_SCOPE_BEGIN,
            vec![Operand::Const(MirConst::NullPtr)],
            Some(Place::local(loop_scope)),
            span,
        );

        let range_cid = self.ctx.ensure_range_cursor_class(inclusive);
        let cur = self.b.new_local(
            MirType::Class(range_cid),
            false,
            Some("range_cur".into()),
            span,
        );
        self.b.assign(
            cur,
            Rvalue::AllocClass {
                class_id: range_cid,
                fields: vec![
                    Operand::Copy(Place::local(range_tmp).field(0)),
                    Operand::Copy(Place::local(range_tmp).field(1)),
                ],
            },
            span,
        );

        let bb_header = self.b.new_block();
        let bb_body = self.b.new_block();
        let bb_continue = self.b.new_block();
        let bb_done = self.b.new_block();
        let bb_after = self.b.new_block();

        self.b.goto(bb_header, span);
        self.b.switch_to_block(bb_header);
        let has_next = self
            .b
            .new_temp(MirType::Bool, Some("has_next".into()), span);
        let cmp_op = if inclusive {
            BinaryOp::Le
        } else {
            BinaryOp::Lt
        };
        self.b.assign(
            has_next,
            Rvalue::BinaryOp {
                op: cmp_op,
                lhs: Operand::Copy(Place::local(cur).class_field(0)),
                rhs: Operand::Copy(Place::local(cur).class_field(1)),
            },
            span,
        );
        self.b.switch_int(
            Operand::move_local(has_next),
            vec![(1, bb_body)],
            bb_done,
            span,
        );

        self.b.switch_to_block(bb_body);
        let item_tmp = self
            .b
            .new_temp(MirType::i64(), Some("range_item".into()), span);
        self.b.assign(
            item_tmp,
            Rvalue::Use(Operand::Copy(Place::local(cur).class_field(0))),
            span,
        );
        self.b.assign(
            Place::local(cur).class_field(0),
            Rvalue::BinaryOp {
                op: BinaryOp::WrapAdd,
                lhs: Operand::copy_local(item_tmp),
                rhs: Operand::const_i64(1),
            },
            span,
        );

        let cleanup_depth = self.cleanup_stack.len();
        self.cleanup_stack.push(CleanupFrame::ChildScope {
            scope_local: loop_scope,
        });
        self.loop_stack.push(LoopFrame {
            continue_block: bb_continue,
            break_block: bb_done,
            cleanup_depth: cleanup_depth + 1,
        });

        self.bind_irrefutable_pattern(pattern, Place::local(item_tmp));
        let _ = self.lower_block_value(body);
        if self.is_live() {
            self.b.goto(bb_continue, body.span);
        }

        self.loop_stack.pop();
        self.cleanup_stack.pop();

        self.b.switch_to_block(bb_continue);
        self.b.poll_check(span);
        self.b.goto(bb_header, span);

        self.b.switch_to_block(bb_done);
        let _ = self.b.emit_scope_exit_drain(loop_scope, span);
        self.b.goto(bb_after, span);

        self.b.switch_to_block(bb_after);
    }

    /// Lowers `for pat in stream` using a scope-owned runtime pull cursor
    /// (`rt_stream_open_cursor` / `rt_stream_cursor_next` / `rt_stream_cursor_close`).
    fn lower_for_stream(
        &mut self,
        pattern: &HirPattern,
        iterable: &HirExpr,
        elem_ty: &Ty,
        body: &HirBlock,
        span: Span,
    ) {
        let stream_op = self.lower_expr(iterable);
        if !self.is_live() {
            return;
        }
        let elem_mty = self.ctx.lower_ty(elem_ty);
        let stream_mty = MirType::stream(elem_mty.clone());
        let stream_tmp = self.b.new_temp(stream_mty, Some("stream_src".into()), span);
        self.b.assign(stream_tmp, Rvalue::Use(stream_op), span);

        let loop_scope = self
            .b
            .new_temp(MirType::RawPtr, Some("stream_scope".into()), span);
        self.emit_runtime_call(
            symbols::RT_SCOPE_BEGIN,
            vec![Operand::Const(MirConst::NullPtr)],
            Some(Place::local(loop_scope)),
            span,
        );

        let cursor_oid = self.ctx.ensure_stream_cursor_opaque();
        let cursor_local = self.b.new_temp(
            MirType::OpaqueHandle(cursor_oid),
            Some("stream_cursor".into()),
            span,
        );
        self.emit_runtime_call(
            symbols::RT_STREAM_OPEN_CURSOR,
            vec![
                Operand::copy_local(stream_tmp),
                Operand::copy_local(loop_scope),
            ],
            Some(Place::local(cursor_local)),
            span,
        );

        let opt_eid = self.ctx.ensure_optional_enum(elem_ty);
        let opt_mty = MirType::Enum(opt_eid);

        let bb_header = self.b.new_block();
        let bb_check = self.b.new_block();
        let bb_body = self.b.new_block();
        let bb_continue = self.b.new_block();
        let bb_done = self.b.new_block();
        let bb_after = self.b.new_block();

        let cleanup_depth = self.cleanup_stack.len();
        self.cleanup_stack.push(CleanupFrame::StreamCursor {
            cursor_local,
            scope_local: loop_scope,
        });

        self.b.goto(bb_header, span);
        self.b.switch_to_block(bb_header);

        let opt_item = self.b.new_temp(opt_mty, Some("stream_next".into()), span);
        let cancel_bb = if self.b.func().is_cancellable {
            Some(self.make_cancel_block(span))
        } else {
            None
        };
        self.b.call(
            MirCallee::runtime(symbols::RT_STREAM_CURSOR_NEXT),
            vec![Operand::copy_local(cursor_local)],
            Some(Place::local(opt_item)),
            bb_check,
            None,
            cancel_bb,
            false,
            span,
        );

        self.b.switch_to_block(bb_check);
        let discr = self.b.new_temp(MirType::i64(), None, span);
        self.b
            .assign(discr, Rvalue::Discriminant(Place::local(opt_item)), span);
        self.b.switch_int(
            Operand::move_local(discr),
            vec![(i128::from(OPT_SOME_TAG), bb_body)],
            bb_done,
            span,
        );

        self.b.switch_to_block(bb_body);
        let item_tmp = self
            .b
            .new_temp(elem_mty.clone(), Some("stream_item".into()), span);
        if elem_mty.is_void() {
            self.b
                .assign(item_tmp, Rvalue::Use(Operand::const_void()), span);
        } else {
            self.b.assign(
                item_tmp,
                Rvalue::Use(Operand::Copy(
                    Place::local(opt_item).variant_payload(OPT_SOME_TAG, 0),
                )),
                span,
            );
        }

        self.loop_stack.push(LoopFrame {
            continue_block: bb_continue,
            break_block: bb_done,
            cleanup_depth: cleanup_depth + 1,
        });
        self.bind_irrefutable_pattern(pattern, Place::local(item_tmp));
        let _ = self.lower_block_value(body);
        if self.is_live() {
            self.b.goto(bb_continue, body.span);
        }

        self.loop_stack.pop();
        self.cleanup_stack.pop();

        self.b.switch_to_block(bb_continue);
        self.b.poll_check(span);
        self.b.goto(bb_header, span);

        self.b.switch_to_block(bb_done);
        self.emit_runtime_call(
            symbols::RT_STREAM_CURSOR_CLOSE,
            vec![Operand::copy_local(cursor_local)],
            None,
            span,
        );
        let _ = self.b.emit_scope_exit_drain(loop_scope, span);
        self.b.goto(bb_after, span);

        self.b.switch_to_block(bb_after);
    }

    /// Lowers `for pat in array` using `ClassKind::ArrayCursor` so `run_cursor_sroa`
    /// eliminates the heap cursor while preserving snapshot ARC ownership and back-edge `PollCheck`!
    fn lower_for_array(
        &mut self,
        pattern: &HirPattern,
        iterable: &HirExpr,
        elem_ty: &Ty,
        body: &HirBlock,
        span: Span,
    ) {
        let arr_op = self.lower_expr(iterable);
        if !self.is_live() {
            return;
        }
        let elem_mty = self.ctx.lower_ty(elem_ty);
        let arr_mty = MirType::array(elem_mty.clone());
        let arr_tmp = self.b.new_temp(arr_mty, Some("arr_src".into()), span);
        self.b.assign(arr_tmp, Rvalue::Use(arr_op), span);

        // Unused traversal scope (elided by `run_cursor_sroa`).
        let loop_scope = self
            .b
            .new_temp(MirType::RawPtr, Some("loop_scope".into()), span);
        self.emit_runtime_call(
            symbols::RT_SCOPE_BEGIN,
            vec![Operand::Const(MirConst::NullPtr)],
            Some(Place::local(loop_scope)),
            span,
        );

        let arr_len = self
            .b
            .new_temp(MirType::i64(), Some("arr_len".into()), span);
        self.emit_runtime_call(
            symbols::RT_ARRAY_LEN,
            vec![Operand::copy_local(arr_tmp)],
            Some(Place::local(arr_len)),
            span,
        );

        let cur_cid = self.ctx.ensure_array_cursor_class(elem_mty.clone());
        let cur = self
            .b
            .new_local(MirType::Class(cur_cid), false, Some("arr_cur".into()), span);
        self.b.assign(
            cur,
            Rvalue::AllocClass {
                class_id: cur_cid,
                fields: vec![
                    Operand::copy_local(arr_tmp),
                    Operand::const_i64(0),
                    Operand::move_local(arr_len),
                ],
            },
            span,
        );

        let bb_header = self.b.new_block();
        let bb_body = self.b.new_block();
        let bb_continue = self.b.new_block();
        let bb_done = self.b.new_block();
        let bb_after = self.b.new_block();

        self.b.goto(bb_header, span);
        self.b.switch_to_block(bb_header);
        let has_next = self
            .b
            .new_temp(MirType::Bool, Some("has_next".into()), span);
        self.b.assign(
            has_next,
            Rvalue::BinaryOp {
                op: BinaryOp::Lt,
                lhs: Operand::Copy(Place::local(cur).class_field(1)),
                rhs: Operand::Copy(Place::local(cur).class_field(2)),
            },
            span,
        );
        self.b.switch_int(
            Operand::move_local(has_next),
            vec![(1, bb_body)],
            bb_done,
            span,
        );

        self.b.switch_to_block(bb_body);
        let idx_val = self.b.new_temp(MirType::i64(), Some("idx".into()), span);
        self.b.assign(
            idx_val,
            Rvalue::Use(Operand::Copy(Place::local(cur).class_field(1))),
            span,
        );
        let item_tmp = self.b.new_temp(elem_mty, Some("arr_item".into()), span);
        self.b.assign(
            item_tmp,
            Rvalue::Use(Operand::Copy(
                Place::local(cur).class_field(0).index(idx_val),
            )),
            span,
        );
        self.b.assign(
            Place::local(cur).class_field(1),
            Rvalue::BinaryOp {
                op: BinaryOp::Add,
                lhs: Operand::move_local(idx_val),
                rhs: Operand::const_i64(1),
            },
            span,
        );

        let cleanup_depth = self.cleanup_stack.len();
        self.cleanup_stack.push(CleanupFrame::ChildScope {
            scope_local: loop_scope,
        });
        self.loop_stack.push(LoopFrame {
            continue_block: bb_continue,
            break_block: bb_done,
            cleanup_depth: cleanup_depth + 1,
        });

        self.bind_irrefutable_pattern(pattern, Place::local(item_tmp));
        let _ = self.lower_block_value(body);
        if self.is_live() {
            self.b.goto(bb_continue, body.span);
        }

        self.loop_stack.pop();
        self.cleanup_stack.pop();

        self.b.switch_to_block(bb_continue);
        self.b.poll_check(span);
        self.b.goto(bb_header, span);

        self.b.switch_to_block(bb_done);
        let _ = self.b.emit_scope_exit_drain(loop_scope, span);
        self.b.goto(bb_after, span);

        self.b.switch_to_block(bb_after);
    }

    /// Lowers `for ch in str` iterating extended grapheme clusters (`guide/src/strings-and-collections.md#grapheme-clusters-scalars-and-utf-8-bytes`).
    fn lower_for_string(
        &mut self,
        pattern: &HirPattern,
        iterable: &HirExpr,
        body: &HirBlock,
        span: Span,
    ) {
        let s_op = self.lower_expr(iterable);
        if !self.is_live() {
            return;
        }
        let s_tmp = self
            .b
            .new_temp(MirType::String, Some("str_src".into()), span);
        self.b.assign(s_tmp, Rvalue::Use(s_op), span);

        let total_clusters = self
            .b
            .new_temp(MirType::i64(), Some("cluster_len".into()), span);
        self.emit_runtime_call(
            symbols::RT_STRING_CLUSTER_COUNT,
            vec![Operand::copy_local(s_tmp)],
            Some(Place::local(total_clusters)),
            span,
        );

        let idx = self
            .b
            .new_local(MirType::i64(), true, Some("cluster_idx".into()), span);
        self.b.assign(idx, Rvalue::Use(Operand::const_i64(0)), span);

        let bb_header = self.b.new_block();
        let bb_body = self.b.new_block();
        let bb_continue = self.b.new_block();
        let bb_after = self.b.new_block();

        self.b.goto(bb_header, span);
        self.b.switch_to_block(bb_header);
        let has_next = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            has_next,
            Rvalue::BinaryOp {
                op: BinaryOp::Lt,
                lhs: Operand::copy_local(idx),
                rhs: Operand::copy_local(total_clusters),
            },
            span,
        );
        self.b.switch_int(
            Operand::move_local(has_next),
            vec![(1, bb_body)],
            bb_after,
            span,
        );

        self.b.switch_to_block(bb_body);
        // Extract single grapheme cluster via `rt_string_prefix` + `rt_string_suffix`.
        let next_idx = self.b.new_temp(MirType::i64(), None, span);
        self.b.assign(
            next_idx,
            Rvalue::BinaryOp {
                op: BinaryOp::Add,
                lhs: Operand::copy_local(idx),
                rhs: Operand::const_i64(1),
            },
            span,
        );
        let pref = self.b.new_temp(MirType::String, None, span);
        self.emit_runtime_call(
            symbols::RT_STRING_PREFIX,
            vec![Operand::copy_local(s_tmp), Operand::copy_local(next_idx)],
            Some(Place::local(pref)),
            span,
        );
        let cluster = self
            .b
            .new_temp(MirType::String, Some("cluster".into()), span);
        self.emit_runtime_call(
            symbols::RT_STRING_SUFFIX,
            vec![Operand::move_local(pref), Operand::const_i64(1)],
            Some(Place::local(cluster)),
            span,
        );
        self.b
            .assign(idx, Rvalue::Use(Operand::move_local(next_idx)), span);

        let cleanup_depth = self.cleanup_stack.len();
        self.loop_stack.push(LoopFrame {
            continue_block: bb_continue,
            break_block: bb_after,
            cleanup_depth,
        });

        self.bind_irrefutable_pattern(pattern, Place::local(cluster));
        let _ = self.lower_block_value(body);
        if self.is_live() {
            self.b.goto(bb_continue, body.span);
        }

        self.loop_stack.pop();

        self.b.switch_to_block(bb_continue);
        self.b.poll_check(span);
        self.b.goto(bb_header, span);

        self.b.switch_to_block(bb_after);
    }
}
