//! Expression lowering (`HirExpr` -> MIR `Operand`) preserving strict left-to-right
//! evaluation, short-circuit `&&`/`||`, lazy `??`, optional chaining `?.` flattening,
//! `?` error propagation and `!` force-unwrap. Calls are in `calls.rs` and reads of a
//! part of a value in `reads.rs`.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::hir::{BinaryOp as AstBinOp, UnaryOp as AstUnOp};
use finch_sema::updates::{Operands, UpdateKind, update};
use finch_sema::{BuiltinProperty, ConstValue, DefId, HirExpr, HirExprKind, Ty, WellKnown};
use finch_syntax::places::Point;

use crate::ir::{
    AggregateKind, BinaryOp, BlockId, LocalId, MirCallee, MirConst, MirType, Operand, Place,
    Rvalue, TrapReason, UnaryOp,
};

use super::branches::Use;
use super::fn_lower::FnLowerer;
use super::inspect::Inspected;
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG, RES_ERR_TAG, RES_OK_TAG};

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
    /// Source closures always take an outcome pointer, including when
    /// cancellation is masked inside `Drop.drop`.
    pub(super) fn closure_cancel_block(&mut self, span: Span) -> BlockId {
        if self.b.func().is_cancellable {
            return self.make_cancel_block(span);
        }
        let saved = self.b.current_block();
        let unreachable = self.b.new_block();
        self.b.switch_to_block(unreachable);
        self.b.trap(TrapReason::Unreachable, span);
        self.b.switch_to_block(saved);
        unreachable
    }

    pub(super) fn lower_nil(&mut self, ty: &Ty, span: Span) -> Operand {
        let MirType::Enum(eid) = self.lower_ty(ty) else {
            return Operand::NULL;
        };
        let none = Rvalue::variant(eid, OPT_NONE_TAG, Vec::new());
        Operand::move_local(self.b.compute_as("nil", MirType::Enum(eid), none, span))
    }

    /// Lowers a typed [`HirExpr`] left-to-right and returns its flat MIR [`Operand`].
    pub fn lower_expr(&mut self, expr: &HirExpr) -> Operand {
        let value = self.lower_expr_kind(expr);
        self.keep_part(expr, value)
    }

    fn lower_expr_kind(&mut self, expr: &HirExpr) -> Operand {
        let span = expr.span;
        if let Some(rebuilt) = self.lower_rebuild(expr) {
            return rebuilt;
        }
        match &expr.kind {
            HirExprKind::IntLit { value, kind } => Operand::Const(MirConst::Int {
                value: *value,
                bits: kind.bits(),
                signed: kind.is_signed(),
            }),

            HirExprKind::FloatLit(v) => Operand::Const(MirConst::float64(*v)),

            HirExprKind::BoolLit(b) => Operand::const_bool(*b),

            // Only a condition asks. No is always right.
            HirExprKind::IsQuiet(_) => Operand::const_bool(false),
            HirExprKind::Change { number, step } => self.lower_change(*number, *step, span),
            HirExprKind::NilLit => self.lower_nil(&expr.ty, span),

            HirExprKind::StringLit(s) => Operand::const_str(s.clone()),
            HirExprKind::Constant(value) => self.lower_constant(value, &expr.ty, span),

            HirExprKind::InterpolatedString(parts) => match update(expr) {
                Some(join) => {
                    let first = self.lower_expr(join.receiver);
                    if !self.is_live() {
                        return Operand::const_void();
                    }
                    self.lower_update(join.kind, first, &expr.ty, &join.operands, span)
                }
                None => self.lower_interpolated_string(parts, span),
            },

            HirExprKind::Local(lid) => self.read_local(*lid, span),
            HirExprKind::Move { local, aliases, .. } => {
                let value = self.take_local(*local, span);
                if self.retire_aliases(aliases.iter().rev().copied(), span) {
                    self.b.flush_suspects(span);
                }
                value
            }

            HirExprKind::ModuleLet(def_id) => self.lower_module_let(*def_id, &expr.ty, span),

            HirExprKind::FuncRef {
                def_id,
                receiver,
                type_args,
            } => self.lower_func_ref(*def_id, receiver.as_deref(), type_args, &expr.ty, span),

            // The empty tuple. `lower_rebuild` makes every other one.
            HirExprKind::Tuple(_) => Operand::const_void(),

            HirExprKind::ArrayLit(elems) => {
                let resolved = self.resolve_ty(&expr.ty);
                let mty = self.ctx.lower_ty(&resolved);
                if elems.is_empty() {
                    let tmp = self
                        .b
                        .save_as("empty_arr", Operand::empty(mty.clone()), mty, span);
                    return Operand::move_local(tmp);
                }
                let elem_sema_ty = match &resolved {
                    Ty::Array(inner) => Some((**inner).clone()),
                    _ => None,
                };
                let elem_mty = match &mty {
                    MirType::Array(inner) => (**inner).clone(),
                    _ => MirType::i64(),
                };
                let mut ops = Vec::with_capacity(elems.len());
                for (i, e) in elems.iter().enumerate() {
                    let Some(op) = self.eval_before(e, &elems[i + 1..]) else {
                        return Operand::const_void();
                    };
                    let op = if let Some(ref exp_ty) = elem_sema_ty {
                        self.coerce_to_expected(op, &e.ty, exp_ty, e.span)
                    } else {
                        op
                    };
                    ops.push(op);
                }
                let array = Rvalue::Aggregate {
                    kind: AggregateKind::Array(elem_mty),
                    operands: ops,
                };
                Operand::move_local(self.b.compute_as("arr_lit", mty, array, span))
            }

            HirExprKind::DictLit(entries) => {
                let resolved = self.resolve_ty(&expr.ty);
                let (k_sema_ty, v_sema_ty) = match &resolved {
                    Ty::Dict(k, v) => (Some((**k).clone()), Some((**v).clone())),
                    _ => (None, None),
                };
                let mty = self.ctx.lower_ty(&resolved);
                // Every key and value comes before the first insertion, which can run
                // the `hash` and `equals` of the key. `from(entries:)` does the same.
                let parts: Vec<_> = entries.iter().flat_map(|(k, v)| [k, v]).collect();
                let last_change = parts
                    .iter()
                    .rposition(|part| finch_sema::updates::assigns_locals(part));
                let mut operands = Vec::with_capacity(parts.len());
                for (i, part) in parts.into_iter().enumerate() {
                    let is_assigned = || last_change.is_some_and(|last| i < last);
                    let Some(operand) = self.eval_ahead(part, is_assigned) else {
                        return Operand::const_void();
                    };
                    let wanted = if i % 2 == 0 { &k_sema_ty } else { &v_sema_ty };
                    operands.push(match wanted {
                        Some(wanted) => {
                            self.coerce_to_expected(operand, &part.ty, wanted, part.span)
                        }
                        None => operand,
                    });
                }
                let tmp = self.b.new_local(mty.clone(), true, None, span);
                let initial = if entries.is_empty() {
                    Operand::empty(mty.clone())
                } else {
                    let made = self.b.runtime_value(
                        symbols::RT_DICT_NEW,
                        vec![Operand::const_i64(entries.len() as i64)],
                        mty.clone(),
                        span,
                    );
                    Operand::move_local(made)
                };
                self.b.set(tmp, initial, span);
                let mut operands = operands.into_iter();
                while let (Some(key), Some(value)) = (operands.next(), operands.next()) {
                    let next = self.b.runtime_value(
                        symbols::RT_DICT_INSERT,
                        vec![Operand::copy_local(tmp), key, value],
                        mty.clone(),
                        span,
                    );
                    self.b.set(tmp, Operand::move_local(next), span);
                }
                Operand::move_local(tmp)
            }

            HirExprKind::Unary { op, operand } => {
                let val = self.lower_expr(operand);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let mir_op = match *op {
                    AstUnOp::Neg => UnaryOp::Neg,
                    AstUnOp::Not => UnaryOp::Not,
                    AstUnOp::BitNot => UnaryOp::BitNot,
                };
                let mty = self.lower_ty(&expr.ty);
                let tmp = self.b.compute(
                    mty,
                    Rvalue::UnaryOp {
                        op: mir_op,
                        operand: val,
                    },
                    span,
                );
                Operand::move_local(tmp)
            }

            HirExprKind::Binary { op, lhs, rhs } => {
                self.lower_binary_expr(*op, lhs, rhs, &expr.ty, span)
            }

            HirExprKind::FieldAccess {
                receiver,
                field_index,
                builtin,
                is_class_field,
                is_weak,
                ..
            } => {
                if let Some(field) = self.init_field_slot(receiver, *field_index) {
                    if !*is_weak {
                        return Operand::copy_local(field);
                    }
                    let ty = self.lower_ty(&expr.ty);
                    let load = Rvalue::WeakLoad(Place::local(field));
                    return Operand::move_local(self.b.compute(ty, load, span));
                }
                if !*is_weak && let Some(place) = self.stored_place(expr) {
                    let ty = self.lower_ty(&expr.ty);
                    return Operand::move_local(self.read_projected_place(place, ty, None, span));
                }
                let ty = self.resolve_ty(&receiver.ty);
                if let Some(BuiltinProperty::Count | BuiltinProperty::IsEmpty) = builtin
                    && let Ty::Opaque { def, .. } = &ty
                    && WellKnown::is_string_view(*def)
                {
                    let text = match self.viewed_text(receiver) {
                        Some(text) => Inspected::stored(text),
                        None => {
                            let Some(view) = self.eval(receiver) else {
                                return Operand::const_void();
                            };
                            self.inspect_value(view, &ty, span).field(0)
                        }
                    };
                    let empty = *builtin == Some(BuiltinProperty::IsEmpty);
                    let units = Operand::Copy(text.place.clone());
                    let size = self.lower_view_size(*def, units, empty, span);
                    self.end_inspection(&text, span);
                    return size;
                }
                // Nothing runs between finding a value and reading one of
                // these from it, so its owner can keep the only claim.
                let looks_inside = builtin.is_some_and(BuiltinProperty::reads_in_place);
                let stored = if looks_inside && !*is_weak {
                    self.stored_place(receiver)
                } else {
                    None
                };
                let rec = match stored {
                    Some(place) => {
                        let value = self.keep_part(receiver, Operand::Copy(place));
                        Some((value, ty))
                    }
                    None => self.eval_receiver(receiver),
                };
                let Some((rec_op, rec_ty)) = rec else {
                    return Operand::const_void();
                };
                match *builtin {
                    Some(property) => self.lower_builtin_property(property, rec_op, &rec_ty, span),
                    None => self.lower_stored_field(
                        rec_op,
                        &rec_ty,
                        *field_index,
                        *is_class_field,
                        *is_weak,
                        &expr.ty,
                        span,
                    ),
                }
            }
            HirExprKind::ComputedPropAccess {
                receiver, prop_def, ..
            } => {
                let Some((op, ty)) = self.eval_receiver(receiver) else {
                    return Operand::const_void();
                };
                let fid = self.ctx.request_computed_prop(*prop_def, ty);
                let mty = self.lower_ty(&expr.ty);
                let dest = self.result_slot(mty, Some("prop_val"), span);
                self.call_direct(fid, vec![op], dest, span)
            }
            HirExprKind::TupleIndex { receiver, index } => {
                if let Some(place) = self.stored_place(expr) {
                    let ty = self.lower_ty(&expr.ty);
                    return Operand::move_local(self.read_projected_place(place, ty, None, span));
                }
                let Some((op, ty)) = self.eval_receiver(receiver) else {
                    return Operand::const_void();
                };
                self.lower_stored_field(op, &ty, *index as usize, false, false, &expr.ty, span)
            }
            HirExprKind::Call {
                callee,
                receiver,
                target,
                args,
                ..
            } => self.lower_call_expr(
                callee.as_deref(),
                receiver.as_deref(),
                target,
                args,
                &expr.ty,
                span,
            ),

            HirExprKind::Index {
                receiver,
                index,
                is_dict,
            } => self.lower_index_expr(receiver, index, *is_dict, &expr.ty, span),

            HirExprKind::Propagate(inner) => {
                self.lower_propagate_expr(inner, &expr.ty, Point::Error, span)
            }

            HirExprKind::ForceUnwrap(inner) => self.lower_force_unwrap(inner, &expr.ty, span),

            HirExprKind::EnumUnit {
                enum_def: _, tag, ..
            } => {
                let mty = self.lower_ty(&expr.ty);
                if let MirType::Enum(eid) = mty {
                    let tmp = self.b.compute(
                        MirType::Enum(eid),
                        Rvalue::variant(eid, *tag, Vec::new()),
                        span,
                    );
                    Operand::move_local(tmp)
                } else {
                    Operand::const_void()
                }
            }

            HirExprKind::ConvertFunction(inner) => {
                let value = self.lower_expr(inner);
                if !self.is_live() {
                    return Operand::const_void();
                }
                self.convert_function(value, &inner.ty, &expr.ty, span)
            }

            HirExprKind::BoxExistential { inner, .. } => {
                let val_op = self.lower_expr(inner);
                if !self.is_live() {
                    return Operand::const_void();
                }
                self.coerce_to_expected(val_op, &inner.ty, &expr.ty, span)
            }

            HirExprKind::Closure { .. } => self.lower_closure_expr(expr),

            HirExprKind::Block(blk) => self
                .lower_block_value(blk)
                .unwrap_or_else(Operand::const_void),

            HirExprKind::If { .. } | HirExprKind::Match { .. } => {
                self.lower_branches(expr, Use::Value)
            }

            HirExprKind::Check {
                kind,
                expr: operand,
                source,
            } => self.lower_check(*kind, operand, source, &expr.ty, span),

            HirExprKind::Error => {
                self.internal_error_operand("unresolved expression reached MIR", &expr.ty, span)
            }
        }
    }

    /// Make the constant if this is its first use, and read it.
    fn lower_constant(&mut self, value: &ConstValue, ty: &Ty, span: Span) -> Operand {
        let ty = self.resolve_ty(ty);
        let maker = self.ctx.request_constant(value, &ty, span);
        let [make, read] = [self.b.new_block(), self.b.new_block()];
        let is_made = Operand::Const(MirConst::IsMade(maker));
        let is_made = self.b.save(is_made, MirType::Bool, span);
        self.b
            .branch(Operand::copy_local(is_made), read, make, span);
        self.b.switch_to_block(make);
        self.b.call(
            MirCallee::Direct(maker),
            vec![],
            None,
            read,
            None,
            None,
            false,
            span,
        );
        self.b.switch_to_block(read);
        Operand::Const(MirConst::Made(maker, self.lower_ty(&ty)))
    }

    fn lower_module_let(&mut self, def_id: DefId, expr_ty: &Ty, span: Span) -> Operand {
        let mty = self.lower_ty(expr_ty);
        if let Some(ml) = self.ctx.module_lets.get(&def_id).copied() {
            // The runtime makes one of these per process on its first use.
            let module_value = |this: &mut Self, symbol, argument| {
                let value = this.b.new_temp(mty.clone(), Some(ml.name.clone()), span);
                let key = Operand::const_i64(i64::from(def_id.raw()));
                let args = vec![key, Operand::const_i64(argument)];
                this.emit_runtime_call(symbol, args, Some(Place::local(value)), span);
                Operand::move_local(value)
            };
            return match &ml.const_val {
                Some(ConstValue::ModuleAtomic { init }) => {
                    module_value(self, symbols::RT_MODULE_ATOMIC, *init)
                }
                Some(ConstValue::ModuleService { .. }) => {
                    module_value(self, symbols::RT_MODULE_SERVICE, 64)
                }
                Some(value) => self.lower_expr(&HirExpr::from_const(value, expr_ty.clone(), span)),
                None => self.lower_expr(&ml.init),
            };
        }
        self.internal_error_operand("missing module constant", expr_ty, span)
    }

    fn lower_binary_expr(
        &mut self,
        op: AstBinOp,
        lhs: &HirExpr,
        rhs: &HirExpr,
        res_ty: &Ty,
        span: Span,
    ) -> Operand {
        // 1. Short-circuit `&&` and `||`.
        if op == AstBinOp::And || op == AstBinOp::Or {
            let lval = self.lower_expr(lhs);
            if !self.is_live() {
                return Operand::const_void();
            }
            let out = self.b.new_temp(MirType::Bool, Some("logic".into()), span);
            let bb_rhs = self.b.new_block();
            let bb_short = self.b.new_block();
            let bb_join = self.b.new_block();
            if op == AstBinOp::And {
                self.b.branch(lval, bb_rhs, bb_short, span);
                self.b.switch_to_block(bb_short);
                self.b.set(out, Operand::const_bool(false), span);
                self.b.goto(bb_join, span);
            } else {
                self.b.branch(lval, bb_short, bb_rhs, span);
                self.b.switch_to_block(bb_short);
                self.b.set(out, Operand::const_bool(true), span);
                self.b.goto(bb_join, span);
            }
            self.b.switch_to_block(bb_rhs);
            self.mark(Point::Right, span);
            let rval = self.lower_expr(rhs);
            if self.is_live() {
                self.b.set(out, rval, span);
                self.b.goto(bb_join, span);
            }
            self.b.switch_to_block(bb_join);
            return Operand::move_local(out);
        }

        // 2. Lazy nil-coalescing `??` (evaluates RHS ONLY when LHS is `.none`!).
        if op == AstBinOp::Coalesce {
            let Some(optional) = self.inspect(lhs, "coal_opt") else {
                return Operand::const_void();
            };

            let res_mty = self.lower_ty(res_ty);
            let out = self
                .b
                .new_temp(res_mty.clone(), Some("coal_res".into()), span);
            let (bb_some, bb_none) =
                self.b
                    .branch_on_tag(optional.place.clone(), OPT_SOME_TAG, span);
            let bb_join = self.b.new_block();
            self.b.switch_to_block(bb_some);
            let payload = self.take_inspected(&optional, OPT_SOME_TAG, res_mty, span);
            self.b.set(out, payload, span);
            self.b.goto(bb_join, span);

            self.b.switch_to_block(bb_none);
            self.mark(Point::Right, span);
            self.forget(&optional, span);
            let rval = self.lower_expr(rhs);
            if self.is_live() {
                self.b.set(out, rval, span);
                self.b.goto(bb_join, span);
            }

            self.b.switch_to_block(bb_join);
            return Operand::move_local(out);
        }

        // 3. Evaluate LHS then RHS left-to-right.
        let Some(lval) = self.eval_before(lhs, std::slice::from_ref(rhs)) else {
            return Operand::const_void();
        };
        if op == AstBinOp::Add && self.resolve_ty(&lhs.ty) == Ty::String {
            let more = Operands::Values(std::slice::from_ref(rhs));
            return self.lower_update(UpdateKind::StringJoin, lval, &lhs.ty, &more, span);
        }
        let rval = self.lower_expr(rhs);
        if !self.is_live() {
            return Operand::const_void();
        }

        self.lower_eager_binary(
            op,
            (lval, lhs.span),
            (rval, rhs.span),
            &lhs.ty,
            res_ty,
            span,
        )
    }

    /// Call the method of a standard trait that an operator stands for. The
    /// checker writes `a + b` as this call. Only `a += b`, `sum()` and `zero()`
    /// have no call in HIR, so they look the method up here.
    pub(super) fn operator_call(
        &mut self,
        required: WellKnown,
        method: WellKnown,
        ty: &Ty,
        args: Vec<Operand>,
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let found = self
            .ctx
            .resolve_trait_method_func(required.def_id(), method.def_id(), ty, &[]);
        let Some(function) = found else {
            self.emit_internal_error(
                format!(
                    "missing operator implementation for {}",
                    self.ctx.package.display_ty(ty)
                ),
                span,
            );
            return Operand::const_void();
        };
        let result_ty = self.lower_ty(ty);
        let result = self.b.new_temp(result_ty, None, span);
        self.call_handing(
            MirCallee::Direct(function),
            args,
            Some(result),
            ret_ty,
            span,
        )
    }

    pub(super) fn lower_eager_binary(
        &mut self,
        op: AstBinOp,
        (lval, lhs_span): (Operand, Span),
        (rval, rhs_span): (Operand, Span),
        lhs_ty: &Ty,
        res_ty: &Ty,
        span: Span,
    ) -> Operand {
        // Where the type is a parameter, a comparison is a call of `equals` or
        // `compare(to:)`, for floats too. Where it is written as `Float64`,
        // it follows IEEE 754.
        let is_written_float = *lhs_ty == Ty::Float64;
        let lhs_ty = self.resolve_ty(lhs_ty);

        // 4. Ranges `a..<b` and `a...b`.
        if matches!(op, AstBinOp::RangeHalfOpen | AstBinOp::RangeClosed) {
            let inclusive = op == AstBinOp::RangeClosed;
            let sid = self.ctx.ensure_range_struct(inclusive, &lhs_ty);
            let value = Rvalue::Aggregate {
                kind: AggregateKind::Struct(sid),
                operands: vec![lval, rval],
            };
            let out = self
                .b
                .compute_as("range", MirType::Struct(sid), value, span);
            return Operand::move_local(out);
        }

        if matches!(op, AstBinOp::Eq | AstBinOp::Ne)
            && !matches!(lhs_ty, Ty::Bool | Ty::Int(_))
            && !is_written_float
        {
            let eq = if lhs_ty == Ty::String {
                self.b
                    .runtime_value(symbols::RT_STRING_EQ, vec![lval, rval], MirType::Bool, span)
            } else {
                self.lower_value_equality(&lhs_ty, (lval, lhs_span), (rval, rhs_span), span)
            };
            if op == AstBinOp::Eq {
                return Operand::move_local(eq);
            }
            let ne = self.b.compute(
                MirType::Bool,
                Rvalue::UnaryOp {
                    op: UnaryOp::Not,
                    operand: Operand::move_local(eq),
                },
                span,
            );
            return Operand::move_local(ne);
        }

        // The elements or texts that generic code joins with `+`.
        let join = match &lhs_ty {
            Ty::String => Some(UpdateKind::StringJoin),
            Ty::Array(_) => Some(UpdateKind::ArrayAppendAll),
            _ => None,
        };
        if let Some(join) = join.filter(|_| op == AstBinOp::Add) {
            let ty = self.lower_ty(&lhs_ty);
            let [left, right] = [(lval, lhs_span), (rval, rhs_span)]
                .map(|(side, span)| self.save_operand(side, ty.clone(), span));
            return Operand::move_local(self.apply_update(join, left, &[right], span));
        }

        // A struct's `+` is its `Addable.adding`, as its `<` is its `compare`.
        if let Some((required, method)) = finch_sema::operators::binary(op)
            && !finch_sema::operators::builtin(required, &lhs_ty)
        {
            return self.operator_call(required, method, &lhs_ty, vec![lval, rval], res_ty, span);
        }

        // 7. Primitive arithmetic, wrapping arithmetic, bitwise, and comparison operations.
        let is_float = lhs_ty == Ty::Float64;
        let mir_op = match op {
            AstBinOp::Add if is_float => BinaryOp::FAdd,
            AstBinOp::Sub if is_float => BinaryOp::FSub,
            AstBinOp::Mul if is_float => BinaryOp::FMul,
            AstBinOp::Div if is_float => BinaryOp::FDiv,
            AstBinOp::Add => BinaryOp::Add,
            AstBinOp::Sub => BinaryOp::Sub,
            AstBinOp::Mul => BinaryOp::Mul,
            AstBinOp::Div => BinaryOp::Div,
            AstBinOp::Rem => BinaryOp::Rem,
            AstBinOp::WrapAdd => BinaryOp::WrapAdd,
            AstBinOp::WrapSub => BinaryOp::WrapSub,
            AstBinOp::WrapMul => BinaryOp::WrapMul,
            AstBinOp::Eq => BinaryOp::Eq,
            AstBinOp::Ne => BinaryOp::Ne,
            AstBinOp::Lt => BinaryOp::Lt,
            AstBinOp::Le => BinaryOp::Le,
            AstBinOp::Gt => BinaryOp::Gt,
            AstBinOp::Ge => BinaryOp::Ge,
            AstBinOp::BitAnd => BinaryOp::BitAnd,
            AstBinOp::BitOr => BinaryOp::BitOr,
            AstBinOp::BitXor => BinaryOp::BitXor,
            AstBinOp::Shl => BinaryOp::Shl,
            AstBinOp::Shr => BinaryOp::Shr,
            AstBinOp::And
            | AstBinOp::Or
            | AstBinOp::Coalesce
            | AstBinOp::RangeHalfOpen
            | AstBinOp::RangeClosed => {
                return self.internal_error_operand(
                    format!("short-circuit or range binary op {op:?} was not lowered earlier"),
                    res_ty,
                    span,
                );
            }
        };

        if matches!(
            mir_op,
            BinaryOp::Lt | BinaryOp::Le | BinaryOp::Gt | BinaryOp::Ge
        ) {
            let test = if is_written_float {
                self.relation(mir_op, &lhs_ty, lval, rval, span)
            } else {
                self.total_relation(mir_op, &lhs_ty, lval, rval, span)
            };
            return Operand::move_local(test);
        }
        let mty = self.lower_ty(res_ty);
        let out = self
            .b
            .compute(mty, Rvalue::binary(mir_op, lval, rval), span);
        Operand::move_local(out)
    }

    /// Lowers postfix `?` on `Result<T, E>`: branches on discriminant, returns `T` on `.ok`,
    /// propagates `.err(e)` through cleanup/return on `.err`!
    pub(super) fn lower_propagate_expr(
        &mut self,
        inner: &HirExpr,
        ok_ty: &Ty,
        point: Point,
        span: Span,
    ) -> Operand {
        let res_op = self.lower_expr(inner);
        if !self.is_live() {
            return Operand::const_void();
        }
        let res_resolved = self.resolve_ty(&inner.ty);
        let res_mty = self.ctx.lower_ty(&res_resolved);
        let res_tmp = self.b.save_as("try_res", res_op, res_mty, span);
        self.propagate_result(res_tmp, &res_resolved, ok_ty, point, span)
    }

    /// Return the success and error successors of a checked Result.
    pub(super) fn branch_on_result(&mut self, res_tmp: LocalId, span: Span) -> (BlockId, BlockId) {
        self.b.branch_on_tag(res_tmp, RES_OK_TAG, span)
    }

    /// Take the sole payload of a checked Optional or Result snapshot.
    /// Secure an independent claim before ending the snapshot, including
    /// when the payload will be passed to a propagation or cleanup edge.
    pub(super) fn take_payload(
        &mut self,
        slot: LocalId,
        tag: u32,
        ty: MirType,
        span: Span,
    ) -> Operand {
        let value = self.read_payload(&Place::local(slot), tag, ty, span);
        self.b.storage_dead(slot, span);
        value
    }

    /// A synthesized decoder's calls propagate errors exactly like postfix ?.
    pub(super) fn propagate_result(
        &mut self,
        res_tmp: LocalId,
        res_resolved: &Ty,
        ok_ty: &Ty,
        point: Point,
        span: Span,
    ) -> Operand {
        let (bb_ok, bb_err) = self.branch_on_result(res_tmp, span);

        // `.err(e)` path: extract error payload and propagate out of function/scoped!
        self.b.switch_to_block(bb_err);
        self.mark(point, span);
        let Ty::Result {
            ok: source_ok,
            err: source_err,
        } = res_resolved
        else {
            return self.internal_error_operand("propagation requires a Result", ok_ty, span);
        };
        let err_mty = self.ctx.lower_ty(source_err);
        let mut error = self.take_payload(res_tmp, RES_ERR_TAG, err_mty, span);
        if let Ty::Result { err, .. } = self.resolve_ty(&self.ret_ty)
            && err != *source_err
        {
            error = self.coerce_to_expected(error, source_err, &err, span);
        }
        self.emit_propagate_result_err(error, span);

        // Read each payload with its original layout before erasing it.
        self.b.switch_to_block(bb_ok);
        let ok_mty = self.ctx.lower_ty(source_ok);
        let value = self.take_payload(res_tmp, RES_OK_TAG, ok_mty, span);
        if source_ok.as_ref() != ok_ty {
            return self.coerce_to_expected(value, source_ok, ok_ty, span);
        }
        value
    }

    /// Lowers postfix `!` force-unwrap on `Optional<T>`, trapping on `.none`.
    fn lower_force_unwrap(&mut self, inner: &HirExpr, out_ty: &Ty, span: Span) -> Operand {
        let Some(optional) = self.inspect(inner, "unwrap_opt") else {
            return Operand::const_void();
        };

        let (bb_some, bb_none) = self
            .b
            .branch_on_tag(optional.place.clone(), OPT_SOME_TAG, span);
        self.b.switch_to_block(bb_none);
        self.b.trap(TrapReason::ForceUnwrapNil, span);

        self.b.switch_to_block(bb_some);
        let out_mty = self.lower_ty(out_ty);
        self.take_inspected(&optional, OPT_SOME_TAG, out_mty, span)
    }

    /// Emits `rt_assert_fail` / `rt_precondition_fail` call with UTF-8 diagnostic message.
    pub fn emit_assert_fail_call(&mut self, symbol: &str, msg: String, span: Span) {
        let msg_tmp = self.b.save(Operand::const_str(msg), MirType::String, span);
        self.emit_assert_fail_value(symbol, msg_tmp, span);
    }

    pub(super) fn emit_assert_fail_value(&mut self, symbol: &str, msg_tmp: LocalId, span: Span) {
        let msg_ptr = self.b.runtime_value(
            symbols::RT_STRING_BYTES_PTR,
            vec![Operand::copy_local(msg_tmp)],
            MirType::RawPtr,
            span,
        );
        let msg_len = self.b.runtime_value(
            symbols::RT_STRING_BYTE_LEN,
            vec![Operand::copy_local(msg_tmp)],
            MirType::i64(),
            span,
        );
        // Code generation adds the file and the line of `span`.
        let message = vec![Operand::move_local(msg_ptr), Operand::move_local(msg_len)];
        self.b
            .call_next(MirCallee::runtime(symbol), message, None, span);
    }
}
