//! Closure & bound-method lowering (`HirExprKind::Closure`, `HirExprKind::FuncRef`).
//!
//! Handles all four [`CaptureMode`] strategies (`ByValueSnapshot`, `SharedMutableBox`,
//! `LazyParLetJoin`, `ConsumingSend`), forces pending `par let` joins before closure
//! escape/handoff, and synthesizes `{ fn_ptr, env_ptr }` closure objects whose
//! environment layout matches `finch-codegen`'s `closure_env_layout`!

use finch_diagnostics::Span;
use finch_sema::{
    CaptureMode, ClosureId, DefId, HirBlock, HirClosureCapture, HirExpr, HirLocal, HirParam,
    LocalId as SemaLocalId, Ty,
};

use crate::builder::MirBuilder;
use crate::ir::{LocalId, MirType, Operand, Place, Rvalue};

use super::fn_lower::{FnLowerer, LocalBinding};

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    /// Lowers a `HirExprKind::Closure` into a synthesized closure function in `MirModule`
    /// plus an `Rvalue::AllocClosure` expression in the enclosing function.
    #[allow(clippy::too_many_arguments)]
    pub fn lower_closure_expr(
        &mut self,
        id: ClosureId,
        params: &[HirParam],
        ret_ty: &Ty,
        closure_locals: &[HirLocal],
        captures: &[HirClosureCapture],
        body: &HirBlock,
        forced_par_joins: &[SemaLocalId],
        closure_ty: &Ty,
        span: Span,
    ) -> Operand {
        // 1. Force any pending `par let` joins required before closure creation/escape!
        for &par_lid in forced_par_joins {
            let _ = self.read_local(par_lid, span);
        }

        // 2. Evaluate capture operands and collect capture field types & box metadata.
        let mut cap_operands = Vec::with_capacity(captures.len());
        let mut cap_mir_tys = Vec::with_capacity(captures.len());
        let mut cap_bindings_meta: Vec<(SemaLocalId, bool, Ty, MirType)> =
            Vec::with_capacity(captures.len());

        for cap in captures {
            let resolved_ty = self.resolve_ty(&cap.ty);
            let inner_mty = self.ctx.lower_ty(&resolved_ty);

            match cap.mode {
                CaptureMode::SharedMutableBox => {
                    let binding = self.ensure_local(cap.local, cap.span);
                    match binding {
                        LocalBinding::MutableBox {
                            box_local,
                            box_class,
                            ..
                        } => {
                            cap_operands.push(Operand::copy_local(box_local));
                            cap_mir_tys.push(MirType::Class(box_class));
                            cap_bindings_meta.push((cap.local, true, resolved_ty, inner_mty));
                        }
                        LocalBinding::CapturedField {
                            env_local,
                            field_idx,
                            is_boxed: true,
                            ..
                        } => {
                            let box_tmp = self.load_captured_box(env_local, field_idx, cap.span);
                            let box_ty = self.b.func().locals[box_tmp.index()].ty.clone();
                            cap_operands.push(Operand::move_local(box_tmp));
                            cap_mir_tys.push(box_ty);
                            cap_bindings_meta.push((cap.local, true, resolved_ty, inner_mty));
                        }
                        _ => {
                            // Snapshot fallback if outer local wasn't boxed.
                            let op = self.read_local(cap.local, cap.span);
                            cap_operands.push(op);
                            cap_mir_tys.push(inner_mty.clone());
                            cap_bindings_meta.push((cap.local, false, resolved_ty, inner_mty));
                        }
                    }
                }
                CaptureMode::LazyParLetJoin { par_local } => {
                    let op = self.read_local(par_local, cap.span);
                    cap_operands.push(op);
                    cap_mir_tys.push(inner_mty.clone());
                    cap_bindings_meta.push((cap.local, false, resolved_ty, inner_mty));
                }
                CaptureMode::ConsumingSend => {
                    let binding = self.ensure_local(cap.local, cap.span);
                    let op = match binding {
                        LocalBinding::Direct(lid) => Operand::move_local(lid),
                        _ => self.read_local(cap.local, cap.span),
                    };
                    cap_operands.push(op);
                    cap_mir_tys.push(inner_mty.clone());
                    cap_bindings_meta.push((cap.local, false, resolved_ty, inner_mty));
                }
                CaptureMode::ByValueSnapshot => {
                    let op = self.read_local(cap.local, cap.span);
                    cap_operands.push(op);
                    cap_mir_tys.push(inner_mty.clone());
                    cap_bindings_meta.push((cap.local, false, resolved_ty, inner_mty));
                }
            }
        }

        // 3. Build closure MIR function signature: `(_env, params...) -> ret`.
        let env_ty = if cap_mir_tys.is_empty() {
            MirType::RawPtr
        } else {
            let env_cid = self.ctx.ensure_closure_env_class(&cap_mir_tys);
            MirType::Class(env_cid)
        };

        let resolved_ret = self.resolve_ty(ret_ty);
        let mir_ret = self.ctx.lower_ty(&resolved_ret);

        let mut mir_params = Vec::with_capacity(1 + params.len());
        mir_params.push((Some("_env".into()), env_ty, span));
        for p in params {
            let pty = self.resolve_ty(&p.ty);
            let mpty = self.ctx.lower_ty(&pty);
            mir_params.push((Some(p.int_name.clone()), mpty, p.span));
        }

        let symbol = format!(
            "{}$closure_{}_{}",
            self.b.func().symbol,
            id.raw(),
            self.ctx.fresh_synthetic_id()
        );
        let closure_fid = self.ctx.reserve_func(symbol, mir_params, mir_ret, span);

        // 4. Lower the closure body immediately using a nested `FnLowerer`.
        let template = self.ctx.module.functions[closure_fid.index()].clone();
        let cb = MirBuilder::new(template);
        let subst = self.subst.clone();
        let self_ty = self.self_ty.clone();

        {
            let mut cfl = FnLowerer::new(self.ctx, cb, subst, self_ty, resolved_ret, false);
            cfl.b.func_mut().is_cancellable = true;

            for hl in closure_locals {
                cfl.hir_locals_meta.insert(hl.id, hl.clone());
                let rty = cfl.resolve_ty(&hl.ty);
                cfl.local_tys.insert(hl.id, rty);
            }
            super::fn_lower::mark_shared_mutable_captures_in_block(body, &mut cfl.hir_locals_meta);

            let env_local = LocalId::new(1);
            for (idx, (sema_lid, is_boxed, rty, inner_mty)) in
                cap_bindings_meta.into_iter().enumerate()
            {
                cfl.locals.insert(
                    sema_lid,
                    LocalBinding::CapturedField {
                        env_local,
                        field_idx: idx,
                        is_boxed,
                        inner_ty: inner_mty,
                    },
                );
                cfl.local_tys.insert(sema_lid, rty);
            }

            for (i, hp) in params.iter().enumerate() {
                let mir_param = LocalId::new((i + 2) as u32);
                let needs_box = cfl
                    .hir_locals_meta
                    .get(&hp.local_id)
                    .is_some_and(|m| m.needs_mutable_box);
                if needs_box {
                    let mty = cfl.b.func().locals[mir_param.index()].ty.clone();
                    let box_class = cfl.ctx.ensure_mutable_box_class(mty.clone());
                    let box_local = cfl.b.new_local(
                        MirType::Class(box_class),
                        false,
                        Some(hp.int_name.clone()),
                        hp.span,
                    );
                    cfl.b.assign(
                        box_local,
                        Rvalue::AllocClass {
                            class_id: box_class,
                            fields: vec![Operand::copy_local(mir_param)],
                        },
                        hp.span,
                    );
                    cfl.locals.insert(
                        hp.local_id,
                        LocalBinding::MutableBox {
                            box_local,
                            box_class,
                            inner_ty: mty,
                        },
                    );
                } else {
                    cfl.locals
                        .insert(hp.local_id, LocalBinding::Direct(mir_param));
                }
            }

            let tail = cfl.lower_block_value(body);
            if cfl.is_live() {
                cfl.emit_return(tail, body.span);
            }
            let finished = cfl.finish();
            self.ctx.module.functions[closure_fid.index()] = finished;
        }

        // 5. Emit `AllocClosure` into a temporary local of type `MirType::Closure`.
        let closure_mty = self.lower_ty(closure_ty);
        let dest = self.b.new_temp(closure_mty, Some("closure".into()), span);
        self.b.assign(
            dest,
            Rvalue::AllocClosure {
                func: closure_fid,
                captures: cap_operands,
            },
            span,
        );
        Operand::move_local(dest)
    }

    /// Lowers a function or bound-method value reference (`FuncRef`) into a `MirType::Closure`.
    pub fn lower_func_ref(
        &mut self,
        def_id: DefId,
        receiver: Option<&HirExpr>,
        type_args: &[Ty],
        expr_ty: &Ty,
        span: Span,
    ) -> Operand {
        let resolved_targs: Vec<Ty> = type_args.iter().map(|t| self.resolve_ty(t)).collect();
        let closure_mty = self.lower_ty(expr_ty);

        if let Some(rec_expr) = receiver {
            // Bound method value (`obj.method`): capture receiver in a 1-field closure env!
            let rec_op = self.lower_expr(rec_expr);
            let rec_ty = self.resolve_ty(&rec_expr.ty);
            let rec_mty = self.ctx.lower_ty(&rec_ty);
            let target_fid =
                self.ctx
                    .request_function(def_id, Some(rec_ty.clone()), resolved_targs);
            let target_fn = self.ctx.module.functions[target_fid.index()].clone();

            let env_cid = self.ctx.ensure_closure_env_class(&[rec_mty]);
            let mut wrap_params = vec![(Some("_env".into()), MirType::Class(env_cid), span)];
            for &p in target_fn.params.iter().skip(1) {
                let d = &target_fn.locals[p.index()];
                wrap_params.push((d.name.clone(), d.ty.clone(), d.span));
            }
            let wrap_sym = format!(
                "{}$bound_{}",
                target_fn.symbol,
                self.ctx.fresh_synthetic_id()
            );
            let wrap_fid =
                self.ctx
                    .reserve_func(wrap_sym, wrap_params, target_fn.return_ty.clone(), span);
            let mut wb = MirBuilder::new(self.ctx.module.functions[wrap_fid.index()].clone());
            wb.func_mut().is_cancellable = true;
            let mut call_args = vec![Operand::Copy(Place::local(LocalId::new(1)).class_field(0))];
            for &p in wb.func().params.iter().skip(1) {
                call_args.push(Operand::copy_local(p));
            }
            let bb_ok = wb.new_block();
            let bb_cancel = wb.new_block();
            let dest = if wb.func().return_ty.is_void() {
                None
            } else {
                Some(Place::local(LocalId::RETURN_PLACE))
            };
            wb.call(
                crate::ir::MirCallee::Direct(target_fid),
                call_args,
                dest,
                bb_ok,
                None,
                Some(bb_cancel),
                false,
                span,
            );
            wb.switch_to_block(bb_ok);
            if wb.func().return_ty.is_void() {
                wb.assign(
                    LocalId::RETURN_PLACE,
                    Rvalue::Use(Operand::const_void()),
                    span,
                );
            }
            wb.ret(span);
            wb.switch_to_block(bb_cancel);
            wb.propagate_cancel(span);
            self.ctx.module.functions[wrap_fid.index()] = wb.finish();

            let dest = self.b.new_temp(closure_mty, Some("bound_fn".into()), span);
            self.b.assign(
                dest,
                Rvalue::AllocClosure {
                    func: wrap_fid,
                    captures: vec![rec_op],
                },
                span,
            );
            return Operand::move_local(dest);
        }

        // Special callable entry for indirect `scoped(_:onExit:)` / `scoped(acquire:_:onExit:)`
        // (`guide/src/actors-locks-and-cleanup.md#scoped-cleanup-with-scoped--onexit`; historical design archive `book/mir.md#scoped-operations`: keep cleanup paths on the standard declaration's callable entry!).
        if let Some(wk) = finch_sema::WellKnown::from_def_id(def_id)
            && matches!(
                wk,
                finch_sema::WellKnown::Scoped | finch_sema::WellKnown::ScopedAcquire
            )
        {
            let is_acq = wk == finch_sema::WellKnown::ScopedAcquire;
            let (param_tys, ret_mty) = match &closure_mty {
                MirType::Closure { params, ret } => (params.clone(), (**ret).clone()),
                _ => (Vec::new(), MirType::Void),
            };
            let mut wrap_params = vec![(Some("_env".into()), MirType::RawPtr, span)];
            for (i, pty) in param_tys.iter().enumerate() {
                wrap_params.push((Some(format!("arg{i}")), pty.clone(), span));
            }
            let sym = format!("$scoped_indirect_{}", self.ctx.fresh_synthetic_id());
            let wrap_fid = self
                .ctx
                .reserve_func(sym, wrap_params, ret_mty.clone(), span);
            let mut wb = MirBuilder::new(self.ctx.module.functions[wrap_fid.index()].clone());
            wb.func_mut().is_cancellable = true;

            let (acq_spec, body_param, exit_param) = if is_acq && param_tys.len() >= 3 {
                let res_ty = match &param_tys[0] {
                    MirType::Closure { ret, .. } => (**ret).clone(),
                    _ => MirType::Void,
                };
                (
                    Some(crate::builder::AcquireSpec {
                        callee: crate::ir::MirCallee::Closure(Place::local(LocalId::new(2))),
                        args: Vec::new(),
                        resource_ty: res_ty,
                        commits_grant: true,
                    }),
                    LocalId::new(3),
                    LocalId::new(4),
                )
            } else {
                (None, LocalId::new(2), LocalId::new(3))
            };

            let sres = wb.lower_scoped(
                crate::builder::ScopedSpec {
                    acquire: acq_spec,
                    result_ty: ret_mty.clone(),
                    child_scope_local: None,
                    outer_err: None,
                    outer_cancel: None,
                    span,
                },
                |b, rloc, targets| {
                    let mut cargs = Vec::new();
                    if let Some(rl) = rloc {
                        cargs.push(Operand::copy_local(rl));
                    }
                    let dest = if ret_mty.is_void() {
                        None
                    } else {
                        Some(Place::local(targets.result_local))
                    };
                    b.call(
                        crate::ir::MirCallee::Closure(Place::local(body_param)),
                        cargs,
                        dest,
                        targets.ok_block,
                        Some(targets.err_block),
                        Some(targets.cancel_block),
                        false,
                        span,
                    );
                },
                |b, rloc| {
                    let mut eargs = Vec::new();
                    if let Some(rl) = rloc {
                        eargs.push(Operand::copy_local(rl));
                    }
                    let bb_after = b.new_block();
                    let bb_unreach_cancel = b.new_block();
                    b.call(
                        crate::ir::MirCallee::Closure(Place::local(exit_param)),
                        eargs,
                        None,
                        bb_after,
                        None,
                        Some(bb_unreach_cancel),
                        false,
                        span,
                    );
                    b.switch_to_block(bb_unreach_cancel);
                    b.trap(crate::ir::TrapReason::Unreachable, span);
                    b.switch_to_block(bb_after);
                },
            );
            if ret_mty.is_void() {
                wb.assign(
                    LocalId::RETURN_PLACE,
                    Rvalue::Use(Operand::const_void()),
                    span,
                );
            } else {
                wb.assign(
                    LocalId::RETURN_PLACE,
                    Rvalue::Use(Operand::move_local(sres.result_local)),
                    span,
                );
            }
            wb.ret(span);
            self.ctx.module.functions[wrap_fid.index()] = wb.finish();

            let dest = self
                .b
                .new_temp(closure_mty, Some("scoped_fn_ref".into()), span);
            self.b.assign(
                dest,
                Rvalue::AllocClosure {
                    func: wrap_fid,
                    captures: Vec::new(),
                },
                span,
            );
            return Operand::move_local(dest);
        }

        // Unbound free function or static method reference.
        let wrap_fid = self
            .ctx
            .request_func_ref_wrapper(def_id, None, resolved_targs);
        let dest = self.b.new_temp(closure_mty, Some("fn_ref".into()), span);
        self.b.assign(
            dest,
            Rvalue::AllocClosure {
                func: wrap_fid,
                captures: Vec::new(),
            },
            span,
        );
        Operand::move_local(dest)
    }
}
