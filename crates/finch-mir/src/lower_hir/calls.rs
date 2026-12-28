//! Calls: the arguments in source order, the function that a target names, the
//! default fields of a class, and the buffers that a foreign call borrows.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::hir::HirField;
use finch_sema::updates::{self, UpdateKind};
use finch_sema::{CallTarget, DefId, HirExpr, HirExprKind, Ty, WellKnown};

use super::fn_lower::FnLowerer;
use crate::ir::{LocalId, MirCallee, MirConst, MirType, Operand, Place, Rvalue};

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    /// Evaluate an expression. `None` means that it diverged.
    pub(super) fn eval(&mut self, expr: &HirExpr) -> Option<Operand> {
        let value = self.lower_expr(expr);
        self.is_live().then_some(value)
    }

    /// Append the values of `args` in source order.
    pub(super) fn eval_all(
        &mut self,
        mut operands: Vec<Operand>,
        args: &[HirExpr],
    ) -> Option<Vec<Operand>> {
        for (i, arg) in args.iter().enumerate() {
            operands.push(self.eval_before(arg, &args[i + 1..])?);
        }
        Some(operands)
    }

    /// Evaluate `expr`, the operand before `later`. The result can name the
    /// place of a variable, so it needs a copy if `later` assigns one. The
    /// caller can read the result more than once, as with a variable.
    pub(super) fn eval_before(&mut self, expr: &HirExpr, later: &[HirExpr]) -> Option<Operand> {
        self.eval_ahead(expr, || later.iter().any(updates::assigns_locals))
    }

    /// As [`Self::eval_before`], where `is_assigned` says whether a later operand
    /// assigns a local.
    pub(super) fn eval_ahead(
        &mut self,
        expr: &HirExpr,
        is_assigned: impl FnOnce() -> bool,
    ) -> Option<Operand> {
        let value = self.eval(expr)?;
        if !matches!(value, Operand::Copy(_)) || !is_assigned() {
            return Some(value);
        }
        let ty = self.lower_ty(&expr.ty);
        Some(Operand::copy_local(self.b.save(value, ty, expr.span)))
    }

    /// A part of a local whose value is needed after `later` is evaluated. The
    /// order cannot be observed, because nothing assigns a local meanwhile. If
    /// this is the last read, it can move the part, as in
    /// `self.items.appending(self.items.count)`.
    fn read_after(&mut self, expr: &HirExpr, later: &[HirExpr]) -> Option<Operand> {
        if later.is_empty() || later.iter().any(updates::assigns_locals) {
            return None;
        }
        updates::source(expr).filter(|found| !found.path.is_empty())?;
        let place = self.stored_place(expr)?;
        let ty = self.lower_ty(&expr.ty);
        (place.is_held() && ty.needs_arc(&self.ctx.module)).then_some(Operand::Copy(place))
    }

    /// Freeze the current value before evaluating any later side effects.
    pub(super) fn save_expr(&mut self, expr: &HirExpr) -> Option<LocalId> {
        let value = self.lower_expr(expr);
        if !self.is_live() {
            return None;
        }
        let ty = self.lower_ty(&expr.ty);
        let saved = self.b.save(value, ty, expr.span);
        Some(saved)
    }

    /// A cancellation edge uses the same cleanup stack as a parking call.
    /// All already evaluated operands and results are visible to ARC here.
    fn check_io_cancellation(&mut self, span: Span) {
        let cancelled = self.make_cancel_block(span);
        let next = self.b.new_block();
        self.b.branch_on_cancellation(cancelled, next, span);
        self.b.switch_to_block(next);
    }

    /// Lowers a `HirExprKind::Call`.
    pub fn lower_call_expr(
        &mut self,
        callee: Option<&HirExpr>,
        receiver: Option<&HirExpr>,
        target: &CallTarget,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        // An indirect reference to scoped still needs a cleanup edge.
        if matches!(target, CallTarget::Indirect)
            && let Some(c) = callee
            && let HirExprKind::FuncRef { def_id, .. } = c.kind
            && let Some(wk) = WellKnown::from_def_id(def_id)
            && matches!(wk, WellKnown::Scoped | WellKnown::ScopedAcquire)
        {
            return self.lower_well_known_call(wk, None, args, &[], ret_ty, span);
        }

        // Trusted private runtime declarations and optional accelerators
        // are selected by identity, before ordinary Finch dispatch.
        if let CallTarget::Direct { def_id, .. } = target
            && let Some(&id) = self.ctx.package.runtime_builtins.get(def_id)
            && (self.ctx.options.optimize
                && !self.ctx.options.holds_changes
                && self.ctx.marks.is_none()
                || id.declaration().lowering != finch_abi::builtins::Lowering::Popcount)
        {
            if id.declaration().lowering == finch_abi::builtins::Lowering::PackedFiles {
                return match args {
                    [
                        HirExpr {
                            kind: HirExprKind::StringLit(symbol),
                            ..
                        },
                    ] => Operand::Const(MirConst::PackedIndex(symbol.clone())),
                    _ => self.internal_error_operand(
                        "packed files need a name that is known now",
                        ret_ty,
                        span,
                    ),
                };
            }
            let Some(operands) = self.eval_all(Vec::new(), args) else {
                return Operand::const_void();
            };
            // Argument evaluation can exhaust the request budget. Never
            // start new I/O in that case. Release operations must still
            // consume their handle, and a successful acquisition must
            // reach its owner before any subsequent cancellation edge.
            use finch_abi::builtins::Effects;
            let effect = id.declaration().effects;
            if self.b.func().is_cancellable
                && matches!(effect, Effects::Blocking | Effects::Wait | Effects::Suspend)
            {
                self.check_io_cancellation(span);
            }
            let ty = self.lower_ty(ret_ty);
            let out = self
                .b
                .new_temp(ty, Some(id.declaration().symbol.into()), span);
            let suspends = effect == Effects::Suspend;
            let cancel = |this: &mut Self, span| suspends.then(|| this.cancel_edge(span)).flatten();
            let result = self.call_into(MirCallee::Builtin(id), operands, Some(out), cancel, span);
            if effect == Effects::Wait && self.b.func().is_cancellable {
                // Even a failed wait owns a byte buffer here.
                self.check_io_cancellation(span);
            }
            return result;
        }

        // Evaluate the receiver once before dispatch.
        let reads_receiver_last = match target {
            CallTarget::Direct { def_id, .. } => WellKnown::from_def_id(*def_id)
                .is_none_or(|known| UpdateKind::of_method(known).is_some()),
            CallTarget::TraitConformance { .. } => true,
            _ => false,
        };
        let eval_rec = receiver.and_then(|receiver| {
            let last = reads_receiver_last.then(|| self.read_after(receiver, args));
            let value = last
                .flatten()
                .or_else(|| self.eval_before(receiver, args))?;
            Some((value, self.resolve_ty(&receiver.ty)))
        });
        if !self.is_live() {
            return Operand::const_void();
        }
        self.lower_call_with_eval_receiver(eval_rec, callee, target, args, ret_ty, span)
    }

    pub fn lower_call_with_eval_receiver(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        callee: Option<&HirExpr>,
        target: &CallTarget,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        match target {
            CallTarget::Direct {
                def_id,
                type_args,
                static_receiver,
            } => {
                let targs: Vec<Ty> = type_args.iter().map(|t| self.resolve_ty(t)).collect();
                if let Some(wk) = WellKnown::from_def_id(*def_id) {
                    return self.lower_well_known_call(wk, eval_rec, args, &targs, ret_ty, span);
                }
                let Some(hf) = self.ctx.functions.get(def_id).copied() else {
                    let name = self.ctx.package.def_name(*def_id);
                    return self.internal_error_operand(
                        format!("missing Finch body for `{name}`"),
                        ret_ty,
                        span,
                    );
                };
                // The checker already inserts defaults and packs variadics.
                // Inventing a zero here would conceal an invalid call in HIR.
                if args.len() != hf.params.len() {
                    return self.internal_error_operand(
                        format!(
                            "wrong number of arguments for `{}`: expected {}, got {}",
                            hf.name,
                            hf.params.len(),
                            args.len()
                        ),
                        ret_ty,
                        span,
                    );
                }
                let mut call_args = Vec::with_capacity(args.len() + 1);
                let owner_ty = if let Some((rop, rty)) = eval_rec {
                    call_args.push(rop);
                    Some(rty)
                } else {
                    static_receiver.as_deref().map(|ty| self.resolve_ty(ty))
                };
                if !self.append_call_args(args, hf.params.iter().map(|p| &p.ty), &mut call_args) {
                    return Operand::const_void();
                }

                let fid = self.ctx.request_function(*def_id, owner_ty, targs);
                let ret_mty = self.lower_ty(ret_ty);
                let dest = self.result_slot(ret_mty, Some("call_res"), span);
                self.call_handing(MirCallee::Direct(fid), call_args, dest, ret_ty, span)
            }

            CallTarget::TraitConformance {
                trait_def,
                method_def,
                static_receiver,
                type_args,
                ..
            }
            | CallTarget::GenericTrait {
                trait_def,
                method_def,
                static_receiver,
                type_args,
            } => {
                let targs: Vec<Ty> = type_args.iter().map(|t| self.resolve_ty(t)).collect();
                let mut call_args = Vec::with_capacity(args.len() + 1);
                let concrete_self = match (eval_rec, static_receiver) {
                    (Some((rop, rty)), None) => {
                        call_args.push(rop);
                        rty
                    }
                    (None, Some(ty)) => self.resolve_ty(ty),
                    _ => {
                        return self.internal_error_operand(
                            "expected one value or type receiver for trait call",
                            ret_ty,
                            span,
                        );
                    }
                };
                let params = self
                    .ctx
                    .functions
                    .get(method_def)
                    .copied()
                    .into_iter()
                    .flat_map(|f| f.params.iter().map(|p| &p.ty));
                if !self.append_call_args(args, params, &mut call_args) {
                    return Operand::const_void();
                }

                if let Some(res) = self.try_lower_builtin_trait_call(
                    *trait_def,
                    *method_def,
                    &concrete_self,
                    &call_args,
                    ret_ty,
                    span,
                ) {
                    return res;
                }

                let selected = match target {
                    CallTarget::TraitConformance { conformance, .. } => Some(*conformance),
                    _ => None,
                };
                if let Some(fid) = self.ctx.resolve_trait_call(
                    selected,
                    *trait_def,
                    *method_def,
                    &concrete_self,
                    &targs,
                ) {
                    let ret_mty = self.lower_ty(ret_ty);
                    let dest = self.result_slot(ret_mty, Some("trait_res"), span);
                    self.call_handing(MirCallee::Direct(fid), call_args, dest, ret_ty, span)
                } else {
                    let method = self.ctx.package.def_name(*method_def);
                    let receiver = self.ctx.package.display_ty(&concrete_self);
                    self.internal_error_operand(
                        format!("no witness for `{receiver}.{method}`"),
                        ret_ty,
                        span,
                    )
                }
            }

            CallTarget::ExistentialWitness {
                trait_def,
                method_def,
            } => {
                let Some((rop, rty)) = eval_rec else {
                    return self.internal_error_operand(
                        "missing existential receiver",
                        ret_ty,
                        span,
                    );
                };
                let Some(slot) = self.ctx.witness_slot(&rty, *trait_def, *method_def) else {
                    return self.internal_error_operand(
                        "missing existential requirement",
                        ret_ty,
                        span,
                    );
                };
                let mut call_args = Vec::with_capacity(args.len() + 1);
                call_args.push(rop);
                let params = self
                    .ctx
                    .functions
                    .get(method_def)
                    .copied()
                    .into_iter()
                    .flat_map(|f| f.params.iter().map(|p| &p.ty));
                if !self.append_call_args(args, params, &mut call_args) {
                    return Operand::const_void();
                }
                let ret_mty = self.lower_ty(ret_ty);
                let dest = self.result_slot(ret_mty, Some("witness_res"), span);
                let callee = MirCallee::DynamicWitness {
                    slot,
                    requirement: method_def.raw(),
                };
                self.call_into(callee, call_args, dest, Self::cancel_edge, span)
            }

            CallTarget::NumericConversion(mode) => {
                self.lower_numeric_conversion(*mode, args, ret_ty, span)
            }
            CallTarget::Indirect => {
                let Some(expr) = callee else {
                    return self.internal_error_operand(
                        "indirect call without a callee",
                        ret_ty,
                        span,
                    );
                };
                let callee_op = self.lower_expr(expr);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let callee_ty = self.resolve_ty(&expr.ty);
                let callee_span = expr.span;
                let callee_mty = self.ctx.lower_ty(&callee_ty);
                let callee_local = self.b.save_as("callee", callee_op, callee_mty, callee_span);
                let mut call_args = Vec::with_capacity(args.len());
                let Ty::Fn { params, .. } = callee_ty else {
                    return self.internal_error_operand(
                        "indirect call to non-function",
                        ret_ty,
                        span,
                    );
                };
                if !self.append_call_args(args, params.iter(), &mut call_args) {
                    return Operand::const_void();
                }
                let ret_mty = self.lower_ty(ret_ty);
                let dest = self.result_slot(ret_mty, Some("ind_res"), span);
                let callee = MirCallee::Closure(Place::local(callee_local));
                let result = self.call_handing(callee, call_args, dest, ret_ty, span);
                self.b.storage_dead(callee_local, span);
                result
            }

            CallTarget::ExternalFfi { c_symbol, .. } => {
                self.lower_external_ffi_call(eval_rec, c_symbol, args, ret_ty, span)
            }

            CallTarget::ClassInit {
                class_def: def,
                type_args,
                supplied_fields,
            } => self.lower_class_init(*def, type_args, supplied_fields, args, ret_ty, span),

            // `lower_rebuild` makes the values of structs and enums.
            CallTarget::StructInit { .. }
            | CallTarget::StructCopy { .. }
            | CallTarget::EnumVariant { .. }
            | CallTarget::Error => {
                self.internal_error_operand("invalid target for a resolved call", ret_ty, span)
            }
        }
    }

    /// Evaluate explicit arguments in source order. Field order only
    /// determines where those values go in the finished object.
    fn lower_supplied_fields(
        &mut self,
        count: usize,
        supplied: &[usize],
        args: &[HirExpr],
        span: Span,
    ) -> Option<Vec<Option<Operand>>> {
        if supplied.len() != args.len() {
            self.emit_internal_error("missing memberwise argument mapping", span);
            return None;
        }
        let mut values = vec![None; count];
        for (&index, arg) in supplied.iter().zip(args) {
            let Some(slot @ None) = values.get_mut(index) else {
                self.emit_internal_error("invalid memberwise field index", arg.span);
                return None;
            };
            let op = self.lower_expr(arg);
            if !self.is_live() {
                return None;
            }
            let ty = self.lower_ty(&arg.ty);
            let local = self.b.save(op, ty, arg.span);
            *slot = Some(Operand::move_local(local));
        }
        Some(values)
    }

    /// The declared default of a field that a constructor call leaves out,
    /// evaluated with the names of the type that declares it.
    pub(super) fn lower_default(
        &mut self,
        owner: &Ty,
        field: &HirField,
        span: Span,
    ) -> Option<Operand> {
        let subst = self.ctx.build_owner_subst(owner);
        let caller_subst = std::mem::replace(&mut self.subst, subst);
        let caller_self = self.self_ty.replace(owner.clone());
        let value = self.declared_default(field);
        self.subst = caller_subst;
        self.self_ty = caller_self;
        if value.is_none() {
            self.emit_internal_error(format!("missing argument for field '{}'", field.name), span);
        }
        value
    }

    fn lower_class_init(
        &mut self,
        def: DefId,
        type_args: &[Ty],
        supplied: &[usize],
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let owner = self.resolve_ty(ret_ty);
        let Ty::Class {
            def: actual,
            args: owner_args,
        } = &owner
        else {
            return self.internal_error_operand(
                "wrong owner for memberwise initialization",
                ret_ty,
                span,
            );
        };
        let declared = self.ctx.classes.get(&def).copied();
        let Some(fields) = declared
            .filter(|_| *actual == def)
            .map(|class| &class.fields)
        else {
            return self.internal_error_operand(
                "missing fields for memberwise initialization",
                ret_ty,
                span,
            );
        };
        if !type_args.is_empty()
            && type_args
                .iter()
                .map(|ty| self.resolve_ty(ty))
                .ne(owner_args.iter().cloned())
        {
            return self.internal_error_operand(
                "inconsistent generic arguments for memberwise initialization",
                ret_ty,
                span,
            );
        }
        let Some(mut values) = self.lower_supplied_fields(fields.len(), supplied, args, span)
        else {
            return self.fallback_operand(ret_ty);
        };
        for (slot, field) in values.iter_mut().zip(fields) {
            if slot.is_none() {
                *slot = self.lower_default(&owner, field, span);
                if !self.is_live() {
                    return Operand::const_void();
                }
            }
        }
        let Some(operands) = values.into_iter().collect::<Option<Vec<_>>>() else {
            return self.fallback_operand(ret_ty);
        };
        let class_id = self.ctx.ensure_class(def, owner_args);
        let ty = MirType::Class(class_id);
        let fields = operands;
        let value = Rvalue::AllocClass { class_id, fields };
        Operand::move_local(self.b.compute_as("class_init", ty, value, span))
    }

    /// Evaluate arguments in order after any receiver. A diverging argument
    /// ends the block and prevents evaluation of every subsequent argument.
    /// Some builtin witnesses have no Finch parameter declarations.
    fn append_call_args<'b>(
        &mut self,
        args: &[HirExpr],
        mut expected: impl Iterator<Item = &'b Ty>,
        out: &mut Vec<Operand>,
    ) -> bool {
        for (i, arg) in args.iter().enumerate() {
            let later = &args[i + 1..];
            let read = self.read_after(arg, later);
            let Some(value) = read.or_else(|| self.eval_before(arg, later)) else {
                return false;
            };
            let value = match expected.next() {
                Some(ty) => self.coerce_to_expected(value, &arg.ty, ty, arg.span),
                None => value,
            };
            out.push(value);
        }
        let span = args.last().map_or(Span::DUMMY, |arg| arg.span);
        for value in out {
            if let Operand::Copy(place) = &*value
                && !place.is_local()
                && place.is_held()
                && let Some(ty) = self.ctx.module.place_ty(self.b.func(), place)
            {
                *value = Operand::move_local(self.b.save(value.clone(), ty, span));
            }
        }
        true
    }

    /// Keep the caller's buffers pinned through the final poll or destruction
    /// of an imported future. Both edges release pins before dropping locals.
    fn lower_external_ffi_call(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        c_symbol: &str,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let mut eval_args = Vec::with_capacity(args.len() + usize::from(eval_rec.is_some()));
        let mut buffers = Vec::new();
        if let Some((rec_op, rec_ty)) = eval_rec {
            let rec_mty = self.ctx.lower_ty(&rec_ty);
            let rec_tmp = self.b.save_as("ffi_self", rec_op, rec_mty.clone(), span);
            if matches!(rec_mty, MirType::String | MirType::Array(_)) {
                buffers.push((rec_tmp, span));
            }
            eval_args.push(Operand::copy_local(rec_tmp));
        }
        for a in args {
            let op = self.lower_expr(a);
            if !self.is_live() {
                return Operand::const_void();
            }
            let amty = self.lower_ty(&a.ty);
            let tmp = self.b.save_as("ffi_arg", op, amty.clone(), a.span);
            if matches!(amty, MirType::String | MirType::Array(_)) {
                buffers.push((tmp, a.span));
            }
            eval_args.push(Operand::copy_local(tmp));
        }

        // The argument temporaries own their snapshots. A later argument may
        // return through `?` or cancel, so pin only when the call is certain.
        for &(buf, arg_span) in &buffers {
            self.emit_runtime_call(
                symbols::RT_BUFFER_BORROW_PIN,
                vec![Operand::copy_local(buf)],
                None,
                arg_span,
            );
        }

        let ret_mty = self.lower_ty(ret_ty);
        let dest = self.result_slot(ret_mty, Some("ffi_res"), span);

        let suspends = self.b.func().is_cancellable
            && self
                .ctx
                .module
                .rust_functions
                .get(c_symbol)
                .is_some_and(|abi| abi.execution.is_async());
        let cancel = |this: &mut Self, span| {
            suspends.then(|| {
                let saved = this.b.current_block();
                let landing = this.b.new_block();
                this.b.switch_to_block(landing);
                this.unpin_ffi_args(&buffers);
                let cleanup = this.make_cancel_block(span);
                this.b.goto(cleanup, span);
                this.b.switch_to_block(saved);
                landing
            })
        };
        let result = self.call_into(MirCallee::foreign(c_symbol), eval_args, dest, cancel, span);
        self.unpin_ffi_args(&buffers);
        result
    }

    fn unpin_ffi_args(&mut self, buffers: &[(LocalId, Span)]) {
        for &(buf, arg_span) in buffers.iter().rev() {
            self.emit_runtime_call(
                symbols::RT_BUFFER_BORROW_UNPIN,
                vec![Operand::copy_local(buf)],
                None,
                arg_span,
            );
        }
    }
}
