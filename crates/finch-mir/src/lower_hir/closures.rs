//! Closure & bound-method lowering (`HirExprKind::Closure`, `HirExprKind::FuncRef`).
//!
//! Handles the three [`CaptureMode`] strategies (`ByValueSnapshot`, `SharedMutableBox`,
//! `ConsumingSend`), forces pending `par let` joins before closure
//! escape/handoff, and synthesizes `{ fn_ptr, env_ptr }` closure objects. The
//! environment is a `ClassKind::ClosureEnv` class and the first parameter of
//! the entry. The back end allocates and reads it by that one class.

use std::collections::BTreeSet;

use finch_diagnostics::Span;
use finch_sema::{
    CaptureMode, ClosureId, DefId, HirBlock, HirClosureCapture, HirExpr, HirExprKind, HirLocal,
    HirParam, LocalId as SemaLocalId, Ty, WellKnown,
};

use super::types::{OPT_NONE_TAG, OPT_SOME_TAG};
use crate::ir::{EnumId, FuncId, LocalId, MirType, Operand, Place, Rvalue, TrapReason};

use super::LowerCtx;
use super::fn_lower::{BlockUse, FnLowerer, LocalBinding};
use super::monomorphize::MonoKey;
use super::owners::Held;

/// Where a function called through a closure finds its arguments. The
/// environment comes first, and its fields are the captures.
pub(super) struct ClosureEntry;

impl ClosureEntry {
    pub(super) const ENV: LocalId = LocalId::new(1);

    pub(super) fn input(index: usize) -> LocalId {
        LocalId::new((index + 2) as u32)
    }

    pub(super) fn capture(index: usize) -> Place {
        Place::local(Self::ENV).class_field(index)
    }
}

/// A closure as it stands in the source.
#[derive(Clone, Copy)]
struct Written<'h> {
    id: ClosureId,
    params: &'h [HirParam],
    ret_ty: &'h Ty,
    locals: &'h [HirLocal],
    captures: &'h [HirClosureCapture],
    body: &'h HirBlock,
    forced_par_joins: &'h [SemaLocalId],
    span: Span,
}

impl<'h> Written<'h> {
    fn new(expr: &'h HirExpr) -> Option<Self> {
        let HirExprKind::Closure {
            id,
            params,
            ret_ty,
            locals,
            captures,
            body,
            forced_par_joins,
            ..
        } = &expr.kind
        else {
            return None;
        };
        Some(Self {
            id: *id,
            params,
            ret_ty,
            locals,
            captures,
            body,
            forced_par_joins,
            span: expr.span,
        })
    }
}

/// Whether [`FnLowerer::lower_called_closure`] can lower this expression.
pub(super) fn needs_no_object(expr: &HirExpr) -> bool {
    Written::new(expr)
        .is_some_and(|closure| !closure.captures.iter().any(HirClosureCapture::is_taken))
}

/// The function of a closure, and the values of its captures.
struct ClosureFunction {
    id: FuncId,
    captures: Vec<(Operand, MirType)>,
    retired: BTreeSet<SemaLocalId>,
}

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    /// Lowers a `HirExprKind::Closure` into a synthesized closure function in `MirModule`
    /// plus an `Rvalue::AllocClosure` expression in the enclosing function.
    pub fn lower_closure_expr(&mut self, expr: &HirExpr) -> Operand {
        let span = expr.span;
        let Some(closure) = Written::new(expr) else {
            self.emit_internal_error("expected a closure", span);
            return Operand::const_void();
        };
        let held = self.held.take();
        let function = self.closure_function(closure, held.as_ref(), false);
        let mut closure_mty = self.lower_ty(&expr.ty);
        if let (MirType::Closure { params, .. }, Some(held)) = (&mut closure_mty, &held) {
            params.extend_from_slice(&held.mutexes);
        }
        let dest = self.b.new_temp(closure_mty, Some("closure".into()), span);
        self.b.assign(
            dest,
            Rvalue::AllocClosure {
                func: function.id,
                captures: function
                    .captures
                    .into_iter()
                    .map(|(value, _)| value)
                    .collect(),
            },
            span,
        );
        if self.retire_aliases(function.retired.into_iter().rev(), span) {
            self.b.flush_suspects(span);
        }
        Operand::move_local(dest)
    }

    /// Lower a closure that is only called here, and once, as a function that
    /// takes the captures after its other arguments. It needs no object.
    /// Returns nothing for another expression, and for a closure that consumes
    /// a capture, which has to be empty after the call.
    pub(super) fn lower_called_closure(
        &mut self,
        expr: &HirExpr,
        held: &Held,
    ) -> Option<(FuncId, Vec<Operand>)> {
        if !needs_no_object(expr) {
            return None;
        }
        let closure = Written::new(expr)?;
        let function = self.closure_function(closure, Some(held), true);
        let captures = function
            .captures
            .into_iter()
            .map(|(value, ty)| Operand::move_local(self.b.save(value, ty, closure.span)));
        Some((function.id, captures.collect()))
    }

    /// Build the function. It takes an environment with the captures, or if
    /// the closure is `called` in place, each of them as its last arguments.
    fn closure_function(
        &mut self,
        closure: Written<'_>,
        held: Option<&Held>,
        called: bool,
    ) -> ClosureFunction {
        let Written {
            id,
            params,
            ret_ty,
            locals: closure_locals,
            captures,
            body,
            forced_par_joins,
            span,
        } = closure;
        let mutexes = held.map_or(&[][..], |held| &held.mutexes);

        // 1. Force any pending `par let` joins required before closure creation/escape!
        for &par_lid in forced_par_joins {
            let _ = self.read_local(par_lid, span);
        }

        // 2. Evaluate capture operands and collect capture field types & box metadata.
        let mut cap_operands = Vec::with_capacity(captures.len());
        let mut cap_mir_tys = Vec::with_capacity(captures.len());
        let mut cap_bindings_meta = Vec::with_capacity(captures.len());
        let mut retired = BTreeSet::new();

        for cap in captures {
            let resolved_ty = self.resolve_ty(&cap.ty);
            if let Some(aliases) = &cap.transfer_aliases {
                retired.extend(aliases.iter().copied());
            }
            let consuming = cap.is_taken();
            let (operand, boxed) = if cap.transfer_aliases.is_some()
                && let Some(LocalBinding::MutableBox { box_local, .. }) =
                    self.locals.get(&cap.local)
            {
                // A second captured closure may still write the same cell.
                // Move their shared storage together, preserving that alias.
                (Operand::move_local(*box_local), true)
            } else if consuming {
                (self.take_local(cap.local, cap.span), false)
            } else if cap.mode == CaptureMode::SharedMutableBox {
                match self.ensure_local(cap.local, cap.span) {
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
                }
            } else {
                (self.read_local(cap.local, cap.span), false)
            };
            let mut ty = self.ctx.lower_ty(&resolved_ty);
            let cell = boxed.then(|| self.ctx.ensure_mutable_box_class(ty.clone()));
            if let Some(cell) = cell {
                ty = MirType::Class(cell);
            }
            let mut transfer = None;
            let (ty, operand) = if consuming && ty.needs_arc(&self.ctx.module) {
                let optional = if let Some(cell) = cell {
                    self.ctx.ensure_optional_mir(&MirType::Class(cell))
                } else {
                    self.ctx.ensure_optional_enum(&resolved_ty)
                };
                let storage = MirType::Enum(optional);
                let slot = self.b.compute(
                    storage.clone(),
                    Rvalue::variant(optional, OPT_SOME_TAG, vec![operand]),
                    cap.span,
                );
                transfer = Some((optional, ty));
                (storage, Operand::move_local(slot))
            } else {
                (ty, operand)
            };
            cap_mir_tys.push(ty);
            cap_operands.push(operand);
            cap_bindings_meta.push((cap.local, boxed, resolved_ty, transfer));
        }

        // 3. Build closure MIR function signature: `(_env, params...) -> ret`,
        //    or `(params..., captures...) -> ret`.
        let env_ty = if called || cap_mir_tys.is_empty() {
            MirType::RawPtr
        } else {
            let taken = cap_bindings_meta
                .iter()
                .map(|(.., transfer)| transfer.is_some());
            let fields: Vec<_> = cap_mir_tys.iter().cloned().zip(taken).collect();
            let env_cid = self.ctx.ensure_env_class(&fields);
            MirType::Class(env_cid)
        };

        let resolved_ret = self.resolve_ty(ret_ty);
        let mir_ret = self.ctx.lower_ty(&resolved_ret);

        let mut mir_params = Vec::with_capacity(1 + params.len());
        if !called {
            mir_params.push((Some("_env".into()), env_ty, span));
        }
        let first_param = 1 + mir_params.len();
        for p in params {
            let pty = self.resolve_ty(&p.ty);
            let mpty = self.ctx.lower_ty(&pty);
            mir_params.push((Some(p.int_name.clone()), mpty, p.span));
        }
        mir_params.extend(mutexes.iter().map(|mutex| (None, mutex.clone(), span)));
        let first_capture = 1 + mir_params.len();
        if called {
            mir_params.extend(cap_mir_tys.iter().map(|ty| (None, ty.clone(), span)));
        }

        let symbol = format!(
            "{}$closure_{}_{}",
            self.b.func().symbol,
            id.raw(),
            self.ctx.fresh_synthetic_id()
        );
        let closure_fid = self.ctx.reserve_func(symbol, mir_params, mir_ret, span);

        // 4. Lower the closure body immediately using a nested `FnLowerer`.
        let cb = self.ctx.take_builder(closure_fid);
        let subst = self.subst.clone();
        let self_ty = self.self_ty.clone();

        {
            let mut cfl = FnLowerer::new(self.ctx, cb, subst, self_ty, resolved_ret, false);
            cfl.b.func_mut().is_cancellable = true;

            cfl.register_locals(closure_locals);
            // A consumed variable is owned by the new frame. Only nested
            // closures in this frame can still require a shared cell.
            for (id, boxed, _, transfer) in &cap_bindings_meta {
                if transfer.is_some()
                    && let Some(mut local) = self.hir_locals_meta.get(id).cloned()
                {
                    local.needs_mutable_box = *boxed;
                    cfl.hir_locals_meta.insert(*id, local);
                }
            }
            super::fn_lower::mark_shared_mutable_captures_in_block(body, &mut cfl.hir_locals_meta);

            for (idx, (sema_lid, is_boxed, rty, transfer)) in
                cap_bindings_meta.into_iter().enumerate()
            {
                cfl.local_tys.insert(sema_lid, rty);
                if called {
                    let slot = LocalId::new((first_capture + idx) as u32);
                    let binding = match (is_boxed, &cap_mir_tys[idx]) {
                        (true, MirType::Class(box_class)) => LocalBinding::MutableBox {
                            box_local: slot,
                            box_class: *box_class,
                        },
                        _ => LocalBinding::Direct(slot),
                    };
                    cfl.locals.insert(sema_lid, binding);
                } else if let Some(slot) = transfer {
                    cfl.take_capture(sema_lid, slot, ClosureEntry::capture(idx), is_boxed, span);
                } else {
                    cfl.locals.insert(
                        sema_lid,
                        LocalBinding::CapturedField {
                            env_local: ClosureEntry::ENV,
                            field_idx: idx,
                            is_boxed,
                        },
                    );
                }
            }

            for (i, hp) in params.iter().enumerate() {
                let mir_param = LocalId::new((first_param + i) as u32);
                cfl.bind_parameter(hp, mir_param);
            }
            if let Some(held) = held {
                cfl.own_held_values(params, first_param + params.len(), held);
            }

            cfl.block_use = BlockUse::Result;
            let tail = cfl.lower_block_contents(body);
            if cfl.is_live() {
                cfl.emit_return(tail, body.span);
            }
            let finished = cfl.finish();
            self.ctx.module.functions[closure_fid.index()] = finished;
        }

        ClosureFunction {
            id: closure_fid,
            captures: cap_operands.into_iter().zip(cap_mir_tys).collect(),
            retired,
        }
    }

    /// Write a function that a closure over `captures` calls. `body` finds its
    /// arguments through [`ClosureEntry`] and returns as in
    /// [`LowerCtx::define_with`].
    pub(super) fn synthesize(
        &mut self,
        name: &str,
        captures: &[MirType],
        inputs: &[(&str, &Ty)],
        output: &Ty,
        span: Span,
        body: impl FnOnce(&mut FnLowerer<'_, 'pkg>) -> Option<Operand>,
    ) -> FuncId {
        let mut params = vec![(Some("_env".into()), self.ctx.env_param(captures), span)];
        for &(name, ty) in inputs {
            params.push((Some(name.into()), self.ctx.lower_ty(ty), span));
        }
        let ret = self.ctx.lower_ty(output);
        let symbol = format!("{name}_{}", self.ctx.fresh_synthetic_id());
        let func = self.ctx.reserve_func(symbol, params, ret, span);
        let subst = self.subst.clone();
        self.ctx
            .define_with(func, true, subst, None, output.clone(), body);
        func
    }

    /// The caller can hold the closure until after the child drains.
    /// A one-shot invocation must take the capture out of that environment
    /// before its body can pass the value on to another task. An inline
    /// Optional leaves valid empty storage for the eventual environment drop.
    fn take_capture(
        &mut self,
        id: SemaLocalId,
        (optional, ty): (EnumId, MirType),
        field: Place,
        boxed: bool,
        span: Span,
    ) {
        let saved = self.read_projected_place(field.clone(), MirType::Enum(optional), None, span);
        let (full, empty) = self.b.branch_on_tag(saved, OPT_SOME_TAG, span);
        self.b.switch_to_block(empty);
        self.b.trap(TrapReason::ConsumedClosure, span);
        self.b.switch_to_block(full);
        let value = self.take_payload(saved, OPT_SOME_TAG, ty, span);
        if boxed && let LocalBinding::MutableBox { box_local, .. } = self.ensure_local(id, span) {
            self.b.set(box_local, value, span);
        } else {
            self.init_local(id, value, span);
        }
        self.b
            .set_variant(field, optional, OPT_NONE_TAG, Vec::new(), span);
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
    /// The type of the environment of a closure that keeps its captures.
    pub(super) fn env_param(&mut self, captures: &[MirType]) -> MirType {
        if captures.is_empty() {
            MirType::RawPtr
        } else {
            MirType::Class(self.ensure_closure_env_class(captures))
        }
    }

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
        self.request(key, |ctx| {
            let receiver = receiver.map(|ty| ctx.lower_ty(&ty));
            let env = ctx.env_param(receiver.as_slice());
            let mut inputs = vec![(Some("_env".into()), env, span)];
            for (i, param) in params.iter().enumerate() {
                inputs.push((Some(format!("arg{i}")), ctx.lower_ty(param), span));
            }
            let output = ctx.lower_ty(&ret);
            let symbol = format!("$builtin_ref_{builtin:?}_{}", ctx.fresh_synthetic_id());
            (symbol, inputs, output, span)
        })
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
        let output = ret.clone();
        self.define_with(id, true, Default::default(), None, output, |fl| {
            let span = fl.b.func().span;
            let recv = receiver.map(|ty| {
                let local = SemaLocalId::new(0);
                fl.locals.insert(
                    local,
                    LocalBinding::CapturedField {
                        env_local: ClosureEntry::ENV,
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
                fl.locals
                    .insert(local, LocalBinding::Direct(ClosureEntry::input(i)));
                fl.local_tys.insert(local, ty.clone());
                args.push(HirExpr {
                    kind: HirExprKind::Local(local),
                    ty,
                    span,
                });
            }
            Some(fl.lower_well_known_call(builtin, recv, &args, type_args, &ret, span))
        });
    }
}
