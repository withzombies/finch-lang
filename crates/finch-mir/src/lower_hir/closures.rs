//! Closure & bound-method lowering (`HirExprKind::Closure`, `HirExprKind::FuncRef`).
//!
//! Handles all four [`CaptureMode`] strategies (`ByValueSnapshot`, `SharedMutableBox`,
//! `LazyParLetJoin`, `ConsumingSend`), forces pending `par let` joins before closure
//! escape/handoff, and synthesizes `{ fn_ptr, env_ptr }` closure objects whose
//! environment layout matches `finch-codegen`'s `closure_env_layout`!

use finch_diagnostics::Span;
use finch_sema::{
    CaptureMode, ClosureId, DefId, HirBlock, HirClosureCapture, HirExpr, HirExprKind, HirLocal,
    HirParam, LocalId as SemaLocalId, Ty, WellKnown,
};

use crate::builder::MirBuilder;
use crate::ir::{FuncId, LocalId, MirType, Operand, Rvalue};

use super::LowerCtx;
use super::fn_lower::{FnLowerer, LocalBinding};
use super::monomorphize::{MonoKey, PendingMono};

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
        let mut cap_bindings_meta = Vec::with_capacity(captures.len());

        for cap in captures {
            let resolved_ty = self.resolve_ty(&cap.ty);
            let (operand, boxed) = match cap.mode {
                CaptureMode::SharedMutableBox => match self.ensure_local(cap.local, cap.span) {
                    LocalBinding::MutableBox { box_local, .. } => {
                        (Operand::copy_local(box_local), true)
                    }
                    LocalBinding::CapturedField {
                        env_local,
                        field_idx,
                        is_boxed: true,
                    } => {
                        let slot = self.load_captured_box(env_local, field_idx, cap.span);
                        (Operand::move_local(slot), true)
                    }
                    _ => (self.read_local(cap.local, cap.span), false),
                },
                CaptureMode::LazyParLetJoin { par_local } => {
                    (self.read_local(par_local, cap.span), false)
                }
                CaptureMode::ConsumingSend => (self.take_local(cap.local, cap.span), false),
                CaptureMode::ByValueSnapshot => (self.read_local(cap.local, cap.span), false),
            };
            let ty = self.ctx.lower_ty(&resolved_ty);
            cap_mir_tys.push(if boxed {
                MirType::Class(self.ctx.ensure_mutable_box_class(ty))
            } else {
                ty
            });
            cap_operands.push(operand);
            cap_bindings_meta.push((cap.local, boxed, resolved_ty));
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
            for (idx, (sema_lid, is_boxed, rty)) in cap_bindings_meta.into_iter().enumerate() {
                cfl.locals.insert(
                    sema_lid,
                    LocalBinding::CapturedField {
                        env_local,
                        field_idx: idx,
                        is_boxed,
                    },
                );
                cfl.local_tys.insert(sema_lid, rty);
            }

            for (i, hp) in params.iter().enumerate() {
                let mir_param = LocalId::new((i + 2) as u32);
                cfl.bind_parameter(hp, mir_param);
            }

            let tail = cfl.lower_block_contents(body);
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
        let resolved_targs = type_args.iter().map(|ty| self.resolve_ty(ty)).collect();
        let captures = receiver.into_iter().map(|r| self.lower_expr(r)).collect();
        if !self.is_live() {
            return Operand::const_void();
        }
        let receiver_ty = receiver.map(|r| self.resolve_ty(&r.ty));
        let func = if let Some(builtin) = WellKnown::from_def_id(def_id) {
            let Ty::Fn { params, ret, .. } = self.resolve_ty(expr_ty) else {
                return self.internal_error_operand(
                    "expected built-in function type",
                    expr_ty,
                    span,
                );
            };
            self.ctx.request_builtin_adapter(
                builtin,
                receiver_ty,
                resolved_targs,
                params,
                *ret,
                span,
            )
        } else {
            let env = receiver_ty.as_ref().map(|ty| self.ctx.lower_ty(ty));
            let target = self
                .ctx
                .request_function(def_id, receiver_ty, resolved_targs);
            self.ctx.request_func_ref_wrapper(target, env, span)
        };
        let ty = self.lower_ty(expr_ty);
        let dest = self.b.new_temp(ty, Some("fn_ref".into()), span);
        self.b
            .assign(dest, Rvalue::AllocClosure { func, captures }, span);
        Operand::move_local(dest)
    }
}

impl LowerCtx<'_> {
    /// The adapter is shared across references with the same concrete
    /// signature. Its environment belongs to just one reference.
    fn request_builtin_adapter(
        &mut self,
        builtin: WellKnown,
        receiver: Option<Ty>,
        type_args: Vec<Ty>,
        params: Vec<Ty>,
        ret: Ty,
        span: Span,
    ) -> FuncId {
        let key = MonoKey::BuiltinRef {
            builtin,
            receiver: receiver.clone(),
            type_args,
            params: params.clone(),
            ret: ret.clone(),
        };
        if let Some(&id) = self.mono_funcs.get(&key) {
            return id;
        }
        let env = if let Some(ty) = receiver {
            let ty = self.lower_ty(&ty);
            MirType::Class(self.ensure_closure_env_class(&[ty]))
        } else {
            MirType::RawPtr
        };
        let mut inputs = vec![(Some("_env".into()), env, span)];
        for (i, param) in params.iter().enumerate() {
            inputs.push((Some(format!("arg{i}")), self.lower_ty(param), span));
        }
        let output = self.lower_ty(&ret);
        let symbol = format!("$builtin_ref_{builtin:?}_{}", self.fresh_synthetic_id());
        let func_id = self.reserve_func(symbol, inputs, output, span);
        self.mono_funcs.insert(key.clone(), func_id);
        self.worklist.push_back(PendingMono { func_id, key });
        func_id
    }

    /// Bind the closure ABI to typed locals, then use exactly the same call
    /// lowering as `receiver.method(args)`, including its cancellation edges.
    pub(super) fn lower_builtin_adapter(
        &mut self,
        id: FuncId,
        builtin: WellKnown,
        receiver: Option<Ty>,
        type_args: &[Ty],
        params: Vec<Ty>,
        ret: Ty,
    ) {
        let template = self.module.functions[id.index()].clone();
        let span = template.span;
        let mut fl = FnLowerer::new(
            self,
            MirBuilder::new(template),
            Default::default(),
            None,
            ret.clone(),
            false,
        );
        fl.b.func_mut().is_cancellable = true;
        let recv = receiver.map(|ty| {
            let local = SemaLocalId::new(0);
            fl.locals.insert(
                local,
                LocalBinding::CapturedField {
                    env_local: LocalId::new(1),
                    field_idx: 0,
                    is_boxed: false,
                },
            );
            fl.local_tys.insert(local, ty.clone());
            (fl.read_local(local, span), ty)
        });
        let mut args = Vec::with_capacity(params.len());
        for (i, ty) in params.into_iter().enumerate() {
            let local = SemaLocalId::new((i + 1) as u32);
            let slot = LocalId::new((i + 2) as u32);
            fl.locals.insert(local, LocalBinding::Direct(slot));
            fl.local_tys.insert(local, ty.clone());
            args.push(HirExpr {
                kind: HirExprKind::Local(local),
                ty,
                span,
            });
        }
        let result = fl.lower_well_known_call(builtin, recv, &args, type_args, &ret, span);
        if fl.is_live() {
            fl.emit_return(Some(result), span);
        }
        self.module.functions[id.index()] = fl.finish();
    }
}
