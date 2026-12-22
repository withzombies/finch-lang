//! Expression lowering (`HirExpr` -> MIR `Operand`) preserving strict left-to-right
//! evaluation, struct `copy` snapshots, short-circuit `&&`/`||`, lazy `??`, optional
//! chaining `?.` flattening, `?` error propagation, `!` force-unwrap, and FFI pinning.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::hir::{BinaryOp as AstBinOp, HirCondition, HirStringPart, UnaryOp as AstUnOp};
use finch_sema::{CallTarget, ConstValue, DefId, HirExpr, HirExprKind, Ty, WellKnown};

use crate::ir::{
    AggregateKind, BinaryOp, BlockId, LocalId, MirCallee, MirConst, MirType, Operand, Place,
    Rvalue, TrapReason, UnaryOp,
};

use super::fn_lower::FnLowerer;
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
            return Operand::Const(MirConst::NullPtr);
        };
        let tmp = self
            .b
            .new_temp(MirType::Enum(eid), Some("nil".into()), span);
        self.b.assign(
            tmp,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: eid,
                    tag: OPT_NONE_TAG,
                },
                operands: Vec::new(),
            },
            span,
        );
        Operand::move_local(tmp)
    }

    /// Lowers a typed [`HirExpr`] left-to-right and returns its flat MIR [`Operand`].
    pub fn lower_expr(&mut self, expr: &HirExpr) -> Operand {
        let span = expr.span;
        match &expr.kind {
            HirExprKind::IntLit { value, kind } => Operand::Const(MirConst::Int {
                value: *value,
                bits: kind.bits(),
                signed: kind.is_signed(),
            }),

            HirExprKind::FloatLit(v) => Operand::Const(MirConst::float64(*v)),

            HirExprKind::BoolLit(b) => Operand::const_bool(*b),

            HirExprKind::NilLit => self.lower_nil(&expr.ty, span),

            HirExprKind::StringLit(s) => Operand::const_str(s.clone()),

            HirExprKind::InterpolatedString(parts) => self.lower_interpolated_string(parts, span),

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

            HirExprKind::Tuple(elems) => {
                let mut ops = Vec::with_capacity(elems.len());
                for e in elems {
                    let op = self.lower_expr(e);
                    if !self.is_live() {
                        return Operand::const_void();
                    }
                    ops.push(op);
                }
                let mty = self.lower_ty(&expr.ty);
                if mty.is_void() {
                    return Operand::const_void();
                }
                let tmp = self.b.new_temp(mty, Some("tuple".into()), span);
                self.b.assign(
                    tmp,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Tuple,
                        operands: ops,
                    },
                    span,
                );
                Operand::move_local(tmp)
            }

            HirExprKind::ArrayLit(elems) => {
                let resolved = self.resolve_ty(&expr.ty);
                let mty = self.ctx.lower_ty(&resolved);
                if elems.is_empty() {
                    let tmp = self.b.new_temp(mty.clone(), Some("empty_arr".into()), span);
                    self.b.assign(
                        tmp,
                        Rvalue::Use(Operand::Const(MirConst::EmptyBuffer(mty))),
                        span,
                    );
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
                for e in elems {
                    let op = self.lower_expr(e);
                    if !self.is_live() {
                        return Operand::const_void();
                    }
                    let op = if let Some(ref exp_ty) = elem_sema_ty {
                        self.coerce_to_expected(op, &e.ty, exp_ty, e.span)
                    } else {
                        op
                    };
                    ops.push(op);
                }
                let tmp = self.b.new_temp(mty, Some("arr_lit".into()), span);
                self.b.assign(
                    tmp,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Array(elem_mty),
                        operands: ops,
                    },
                    span,
                );
                Operand::move_local(tmp)
            }

            HirExprKind::DictLit(entries) => {
                let resolved = self.resolve_ty(&expr.ty);
                let (k_sema_ty, v_sema_ty) = match &resolved {
                    Ty::Dict(k, v) => (Some((**k).clone()), Some((**v).clone())),
                    _ => (None, None),
                };
                let mty = self.ctx.lower_ty(&resolved);
                let tmp = self.b.new_temp(mty.clone(), Some("dict_lit".into()), span);
                self.b.assign(
                    tmp,
                    Rvalue::Use(Operand::Const(MirConst::EmptyBuffer(mty.clone()))),
                    span,
                );
                for (k, v) in entries {
                    let kop = self.lower_expr(k);
                    let vop = self.lower_expr(v);
                    if !self.is_live() {
                        return Operand::const_void();
                    }
                    let kop = if let Some(ref kt) = k_sema_ty {
                        self.coerce_to_expected(kop, &k.ty, kt, k.span)
                    } else {
                        kop
                    };
                    let vop = if let Some(ref vt) = v_sema_ty {
                        self.coerce_to_expected(vop, &v.ty, vt, v.span)
                    } else {
                        vop
                    };
                    let next = self.b.new_temp(mty.clone(), None, span);
                    self.emit_runtime_call(
                        symbols::RT_DICT_INSERT,
                        vec![
                            Operand::copy_local(tmp),
                            kop,
                            vop,
                            Operand::Const(MirConst::NullPtr),
                        ],
                        Some(Place::local(next)),
                        span,
                    );
                    self.b
                        .assign(tmp, Rvalue::Use(Operand::move_local(next)), span);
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
                let tmp = self.b.new_temp(mty, None, span);
                self.b.assign(
                    tmp,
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
                field_name,
                is_class_field,
                is_weak,
            } => {
                if let Some(field) = self.init_field_slot(receiver, *field_index) {
                    return Operand::copy_local(field);
                }
                let Some(rec) = self.eval_receiver(receiver) else {
                    return Operand::const_void();
                };
                self.lower_field_access(
                    rec,
                    *field_index,
                    field_name,
                    *is_class_field,
                    *is_weak,
                    &expr.ty,
                    span,
                )
            }
            HirExprKind::ComputedPropAccess { receiver, prop_def } => {
                let Some((op, ty)) = self.eval_receiver(receiver) else {
                    return Operand::const_void();
                };
                let fid = self.ctx.request_computed_prop(*prop_def, ty);
                let mty = self.lower_ty(&expr.ty);
                let dest =
                    (!mty.is_void()).then(|| self.b.new_temp(mty, Some("prop_val".into()), span));
                self.emit_direct_call(fid, vec![op], dest.map(Place::local), span);
                dest.map_or_else(Operand::const_void, Operand::move_local)
            }
            HirExprKind::TupleIndex { receiver, index } => {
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
            } => {
                if let Some(rebuilt) = self.rebuild_struct(expr) {
                    return rebuilt;
                }
                self.lower_call_expr(
                    callee.as_deref(),
                    receiver.as_deref(),
                    target,
                    args,
                    &expr.ty,
                    span,
                )
            }

            HirExprKind::Index {
                receiver,
                index,
                is_dict,
            } => self.lower_index_expr(receiver, index, *is_dict, &expr.ty, span),

            HirExprKind::Propagate(inner) => self.lower_propagate_expr(inner, &expr.ty, span),

            HirExprKind::ForceUnwrap(inner) => self.lower_force_unwrap(inner, &expr.ty, span),

            HirExprKind::EnumUnit { enum_def: _, tag } => {
                let mty = self.lower_ty(&expr.ty);
                if let MirType::Enum(eid) = mty {
                    let tmp = self.b.new_temp(MirType::Enum(eid), None, span);
                    self.b.assign(
                        tmp,
                        Rvalue::Aggregate {
                            kind: AggregateKind::Enum {
                                enum_id: eid,
                                tag: *tag,
                            },
                            operands: Vec::new(),
                        },
                        span,
                    );
                    Operand::move_local(tmp)
                } else {
                    Operand::const_void()
                }
            }

            HirExprKind::BoxExistential { inner, .. } => {
                let val_op = self.lower_expr(inner);
                if !self.is_live() {
                    return Operand::const_void();
                }
                self.coerce_to_expected(val_op, &inner.ty, &expr.ty, span)
            }

            HirExprKind::Closure {
                id,
                params,
                ret_ty,
                locals,
                captures,
                body,
                forced_par_joins,
                ..
            } => self.lower_closure_expr(
                *id,
                params,
                ret_ty,
                locals,
                captures,
                body,
                forced_par_joins,
                &expr.ty,
                span,
            ),

            HirExprKind::Block(blk) => self
                .lower_block_value(blk)
                .unwrap_or_else(Operand::const_void),

            HirExprKind::If {
                conditions,
                then_branch,
                else_branch,
            } => self.lower_if_expr(
                conditions,
                then_branch,
                else_branch.as_deref(),
                &expr.ty,
                span,
            ),

            HirExprKind::Match { subject, arms } => self.lower_match(subject, arms, &expr.ty, span),

            HirExprKind::Expect {
                expr: cond_expr,
                source_text,
                debug_lhs,
            } => self.lower_expect(cond_expr, source_text, debug_lhs.as_deref(), span),

            HirExprKind::Error => {
                self.internal_error_operand("unresolved expression reached MIR", &expr.ty, span)
            }
        }
    }

    fn lower_interpolated_string(&mut self, parts: &[HirStringPart], span: Span) -> Operand {
        let acc = self
            .b
            .new_local(MirType::String, true, Some("interp".into()), span);
        self.b.assign(
            acc,
            Rvalue::Use(Operand::Const(MirConst::EmptyBuffer(MirType::String))),
            span,
        );
        for part in parts {
            match part {
                HirStringPart::Literal(s) => {
                    if !s.is_empty() {
                        self.ctx.append_str_const(&mut self.b, acc, s.clone(), span);
                    }
                }
                HirStringPart::Formatted(field) => {
                    let Some(value) = self.lower_format_field(field) else {
                        return Operand::const_void();
                    };
                    if let Some((text, label_span)) = &field.label {
                        self.ctx
                            .append_str_const(&mut self.b, acc, text.clone(), *label_span);
                    }
                    self.ctx
                        .append_str_local(&mut self.b, acc, value, field.span);
                }
                HirStringPart::Expr(e) => {
                    let op = self.lower_expr(e);
                    if !self.is_live() {
                        return Operand::const_void();
                    }
                    let ety = self.resolve_ty(&e.ty);
                    let str_local = self.emit_to_string(op, &ety, e.span);
                    self.ctx.append_str_local(&mut self.b, acc, str_local, span);
                }
            }
        }
        Operand::move_local(acc)
    }

    fn lower_module_let(&mut self, def_id: DefId, expr_ty: &Ty, span: Span) -> Operand {
        let mty = self.lower_ty(expr_ty);
        if let Some(ml) = self.ctx.module_lets.get(&def_id).copied() {
            let op = match &ml.const_val {
                Some(ConstValue::ModuleAtomic { init }) => {
                    let tmp = self.b.new_temp(mty, Some(ml.name.clone()), span);
                    self.emit_runtime_call(
                        symbols::RT_MODULE_ATOMIC,
                        vec![
                            Operand::const_i64(i64::from(def_id.raw())),
                            Operand::const_i64(*init),
                        ],
                        Some(Place::local(tmp)),
                        span,
                    );
                    return Operand::move_local(tmp);
                }
                Some(ConstValue::ModuleService { .. }) => {
                    let tmp = self.b.new_temp(mty, Some(ml.name.clone()), span);
                    self.emit_runtime_call(
                        symbols::RT_MODULE_SERVICE,
                        vec![
                            Operand::const_i64(i64::from(def_id.raw())),
                            Operand::const_i64(64),
                        ],
                        Some(Place::local(tmp)),
                        span,
                    );
                    return Operand::move_local(tmp);
                }
                Some(value) => self.lower_expr(&HirExpr::from_const(value, ml.ty.clone(), span)),
                None => self.lower_expr(&ml.init),
            };
            // Promote ARC-managed module `let` values (e.g. `String`, `[T]`, structs)
            // to atomic RC mode immediately so concurrent green threads reading or
            // sharing them never race on non-atomic local refcounts.
            if self.is_live() && mty.needs_arc(&self.ctx.module) {
                let tmp = self.b.new_temp(mty, Some(ml.name.clone()), span);
                self.b.assign(tmp, Rvalue::Use(op), span);
                self.b.make_shared(tmp, span);
                return Operand::move_local(tmp);
            }
            return op;
        }
        self.internal_error_operand("missing module constant", expr_ty, span)
    }

    /// Freeze the current value before evaluating any later side effects.
    pub(super) fn save_expr(&mut self, expr: &HirExpr) -> Option<LocalId> {
        let value = self.lower_expr(expr);
        if !self.is_live() {
            return None;
        }
        let ty = self.lower_ty(&expr.ty);
        let saved = self.b.new_temp(ty, None, expr.span);
        self.b.assign(saved, Rvalue::Use(value), expr.span);
        Some(saved)
    }

    fn lower_expect(
        &mut self,
        condition: &HirExpr,
        source: &str,
        debug_lhs: Option<&str>,
        span: Span,
    ) -> Operand {
        // Only a top-level eager comparison gets snapshots. In particular,
        // evaluating the operands of && or || here would break short-circuiting.
        let mut saved = None;
        let result = if let HirExprKind::Binary { op, lhs, rhs } = &condition.kind
            && matches!(
                op,
                AstBinOp::Eq
                    | AstBinOp::Ne
                    | AstBinOp::Lt
                    | AstBinOp::Le
                    | AstBinOp::Gt
                    | AstBinOp::Ge
            ) {
            let op = *op;
            let Some(left) = self.save_expr(lhs) else {
                return Operand::const_void();
            };
            let Some(right) = self.save_expr(rhs) else {
                return Operand::const_void();
            };
            if let Some(label) = debug_lhs {
                saved = Some((
                    label,
                    op,
                    left,
                    self.resolve_ty(&lhs.ty),
                    right,
                    self.resolve_ty(&rhs.ty),
                ));
            }
            self.lower_eager_binary(
                op,
                (Operand::copy_local(left), lhs.span),
                (Operand::copy_local(right), rhs.span),
                &lhs.ty,
                &condition.ty,
                condition.span,
            )
        } else {
            self.lower_expr(condition)
        };
        if !self.is_live() {
            return Operand::const_void();
        }
        let pass = self.b.new_block();
        let fail = self.b.new_block();
        self.b.switch_int(result, vec![(1, pass)], fail, span);
        self.b.switch_to_block(fail);
        let msg = self.b.new_local(MirType::String, true, None, span);
        self.b.assign(
            msg,
            Rvalue::Use(Operand::const_str(format!("#expect({source}) failed"))),
            span,
        );
        if let Some((label, op, left, left_ty, right, right_ty)) = saved {
            let actual = self.diagnostic_value(Operand::copy_local(left), &left_ty, span);
            let expected = self.diagnostic_value(Operand::copy_local(right), &right_ty, span);
            self.ctx
                .append_str_const(&mut self.b, msg, format!("\n  {label} was "), span);
            self.ctx.append_str_local(&mut self.b, msg, actual, span);
            let relation = match op {
                AstBinOp::Ne => "!= ",
                AstBinOp::Lt => "< ",
                AstBinOp::Le => "<= ",
                AstBinOp::Gt => "> ",
                AstBinOp::Ge => ">= ",
                _ => "",
            };
            self.ctx
                .append_str_const(&mut self.b, msg, format!("\n  expected {relation}"), span);
            self.ctx.append_str_local(&mut self.b, msg, expected, span);
        }
        self.emit_assert_fail_value(symbols::RT_ASSERT_FAIL, msg, span);
        self.b.trap(TrapReason::AssertionFailed, span);
        self.b.switch_to_block(pass);
        Operand::const_void()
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
                self.b.switch_int(lval, vec![(1, bb_rhs)], bb_short, span);
                self.b.switch_to_block(bb_short);
                self.b
                    .assign(out, Rvalue::Use(Operand::const_bool(false)), span);
                self.b.goto(bb_join, span);
            } else {
                self.b.switch_int(lval, vec![(1, bb_short)], bb_rhs, span);
                self.b.switch_to_block(bb_short);
                self.b
                    .assign(out, Rvalue::Use(Operand::const_bool(true)), span);
                self.b.goto(bb_join, span);
            }
            self.b.switch_to_block(bb_rhs);
            let rval = self.lower_expr(rhs);
            if self.is_live() {
                self.b.assign(out, Rvalue::Use(rval), span);
                self.b.goto(bb_join, span);
            }
            self.b.switch_to_block(bb_join);
            return Operand::move_local(out);
        }

        // 2. Lazy nil-coalescing `??` (evaluates RHS ONLY when LHS is `.none`!).
        if op == AstBinOp::Coalesce {
            let lval = self.lower_expr(lhs);
            if !self.is_live() {
                return Operand::const_void();
            }
            let opt_mty = self.lower_ty(&lhs.ty);
            let opt_tmp = self.b.new_temp(opt_mty, Some("coal_opt".into()), lhs.span);
            self.b.assign(opt_tmp, Rvalue::Use(lval), lhs.span);

            let res_mty = self.lower_ty(res_ty);
            let out = self
                .b
                .new_temp(res_mty.clone(), Some("coal_res".into()), span);
            let (bb_some, bb_none) = self.branch_on_tag(opt_tmp, OPT_SOME_TAG, span);
            let bb_join = self.b.new_block();
            self.b.switch_to_block(bb_some);
            let payload = self.take_payload(opt_tmp, OPT_SOME_TAG, res_mty, span);
            self.b.assign(out, Rvalue::Use(payload), span);
            self.b.goto(bb_join, span);

            self.b.switch_to_block(bb_none);
            self.b.storage_dead(opt_tmp, span);
            let rval = self.lower_expr(rhs);
            if self.is_live() {
                self.b.assign(out, Rvalue::Use(rval), span);
                self.b.goto(bb_join, span);
            }

            self.b.switch_to_block(bb_join);
            return Operand::move_local(out);
        }

        // 3. Evaluate LHS then RHS left-to-right.
        let lval = self.lower_expr(lhs);
        if !self.is_live() {
            return Operand::const_void();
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

    pub(super) fn lower_eager_binary(
        &mut self,
        op: AstBinOp,
        (lval, lhs_span): (Operand, Span),
        (rval, rhs_span): (Operand, Span),
        lhs_ty: &Ty,
        res_ty: &Ty,
        span: Span,
    ) -> Operand {
        let lhs_ty = self.resolve_ty(lhs_ty);

        // 4. Ranges `a..<b` and `a...b`.
        if matches!(op, AstBinOp::RangeHalfOpen | AstBinOp::RangeClosed) {
            let inclusive = op == AstBinOp::RangeClosed;
            let elem_mty = self.ctx.lower_ty(&lhs_ty);
            let sid = self.ctx.ensure_range_struct(inclusive, elem_mty);
            let out = self
                .b
                .new_temp(MirType::Struct(sid), Some("range".into()), span);
            self.b.assign(
                out,
                Rvalue::Aggregate {
                    kind: AggregateKind::Struct(sid),
                    operands: vec![lval, rval],
                },
                span,
            );
            return Operand::move_local(out);
        }

        if lhs_ty == Ty::String && op == AstBinOp::Add {
            let out = self.b.new_temp(MirType::String, None, span);
            self.emit_runtime_call(
                symbols::RT_STRING_CONCAT,
                vec![lval, rval],
                Some(Place::local(out)),
                span,
            );
            return Operand::move_local(out);
        }

        if matches!(op, AstBinOp::Eq | AstBinOp::Ne)
            && !matches!(lhs_ty, Ty::Bool | Ty::Int(_) | Ty::Float64)
        {
            let eq = if lhs_ty == Ty::String {
                let out = self.b.new_temp(MirType::Bool, None, span);
                self.emit_runtime_call(
                    symbols::RT_STRING_EQ,
                    vec![lval, rval],
                    Some(Place::local(out)),
                    span,
                );
                out
            } else {
                self.lower_value_equality(&lhs_ty, (lval, lhs_span), (rval, rhs_span), span)
            };
            if op == AstBinOp::Eq {
                return Operand::move_local(eq);
            }
            let ne = self.b.new_temp(MirType::Bool, None, span);
            self.b.assign(
                ne,
                Rvalue::UnaryOp {
                    op: UnaryOp::Not,
                    operand: Operand::move_local(eq),
                },
                span,
            );
            return Operand::move_local(ne);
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
            return Operand::move_local(self.relation(mir_op, &lhs_ty, lval, rval, span));
        }
        let mty = self.lower_ty(res_ty);
        let out = self.b.new_temp(mty, None, span);
        self.b.assign(
            out,
            Rvalue::BinaryOp {
                op: mir_op,
                lhs: lval,
                rhs: rval,
            },
            span,
        );
        Operand::move_local(out)
    }

    /// For strings, emptiness is a byte-length check regardless of the
    /// unit that the caller's view counts.
    fn lower_size_property(
        &mut self,
        value: Operand,
        symbol: &str,
        empty: bool,
        span: Span,
    ) -> Operand {
        let len = self.b.new_temp(MirType::i64(), Some("count".into()), span);
        self.emit_runtime_call(symbol, vec![value], Some(Place::local(len)), span);
        if !empty {
            return Operand::move_local(len);
        }
        let out = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(
            out,
            Rvalue::BinaryOp {
                op: BinaryOp::Eq,
                lhs: Operand::move_local(len),
                rhs: Operand::const_i64(0),
            },
            span,
        );
        Operand::move_local(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_field_access(
        &mut self,
        (rec_op, rec_ty): (Operand, Ty),
        field_index: usize,
        field_name: &str,
        is_class_field: bool,
        is_weak: bool,
        expr_ty: &Ty,
        span: Span,
    ) -> Operand {
        match (&rec_ty, field_name) {
            (Ty::Opaque { def, .. }, "isEmpty")
                if *def == WellKnown::Range.def_id() || *def == WellKnown::ClosedRange.def_id() =>
            {
                let mty = self.lower_ty(&rec_ty);
                let range = self.b.new_temp(mty, Some("range".into()), span);
                self.b.assign(range, Rvalue::Use(rec_op), span);
                let out = self.b.new_temp(MirType::Bool, None, span);
                self.b.assign(
                    out,
                    Rvalue::BinaryOp {
                        op: if *def == WellKnown::Range.def_id() {
                            BinaryOp::Ge
                        } else {
                            BinaryOp::Gt
                        },
                        lhs: Operand::Copy(Place::local(range).field(0)),
                        rhs: Operand::Copy(Place::local(range).field(1)),
                    },
                    span,
                );
                return Operand::move_local(out);
            }

            (Ty::String | Ty::Array(_) | Ty::Dict(..) | Ty::Set(_), "count" | "isEmpty") => {
                let empty = field_name == "isEmpty";
                let symbol = match rec_ty {
                    Ty::Array(_) => symbols::RT_ARRAY_LEN,
                    Ty::Set(_) => symbols::RT_SET_LEN,
                    Ty::Dict(..) => symbols::RT_DICT_LEN,
                    _ if empty => symbols::RT_STRING_BYTE_LEN,
                    _ => symbols::RT_STRING_CLUSTER_COUNT,
                };
                return self.lower_size_property(rec_op, symbol, empty, span);
            }
            (Ty::String, "utf8" | "utf16" | "utf32" | "scalars") => {
                let sid = self.ctx.ensure_string_view_struct();
                let out = self
                    .b
                    .new_temp(MirType::Struct(sid), Some("str_view".into()), span);
                self.b.assign(
                    out,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Struct(sid),
                        operands: vec![rec_op],
                    },
                    span,
                );
                return Operand::move_local(out);
            }
            (Ty::Float64, "isNaN" | "isInfinite" | "isFinite" | "isSignNegative") => {
                return self.lower_float64_classify(rec_op, field_name, span);
            }
            (Ty::Optional(_), "isSome" | "isNone") | (Ty::Result { .. }, "isOk" | "isErr") => {
                let ty = self.ctx.lower_ty(&rec_ty);
                let snapshot = self.b.new_temp(ty.clone(), None, span);
                self.b.assign(snapshot, Rvalue::Use(rec_op), span);
                let discr = self.b.new_temp(MirType::i64(), None, span);
                self.b
                    .assign(discr, Rvalue::Discriminant(Place::local(snapshot)), span);
                self.release_snapshot(snapshot, &ty, span);
                let tag = match field_name {
                    "isSome" => OPT_SOME_TAG,
                    "isNone" => OPT_NONE_TAG,
                    "isOk" => RES_OK_TAG,
                    _ => RES_ERR_TAG,
                };
                let out = self.b.new_temp(MirType::Bool, None, span);
                self.b.assign(
                    out,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Eq,
                        lhs: Operand::move_local(discr),
                        rhs: Operand::const_i64(i64::from(tag)),
                    },
                    span,
                );
                return Operand::move_local(out);
            }
            (Ty::Array(elem_ty), "first" | "last") => {
                let arr_mty = self.ctx.lower_ty(&rec_ty);
                let arr_tmp = self.b.new_temp(arr_mty.clone(), None, span);
                self.b.assign(arr_tmp, Rvalue::Use(rec_op), span);
                let len = self.b.new_temp(MirType::i64(), None, span);
                self.emit_runtime_call(
                    symbols::RT_ARRAY_LEN,
                    vec![Operand::copy_local(arr_tmp)],
                    Some(Place::local(len)),
                    span,
                );
                let is_empty = self.b.new_temp(MirType::Bool, None, span);
                self.b.assign(
                    is_empty,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Eq,
                        lhs: Operand::copy_local(len),
                        rhs: Operand::const_i64(0),
                    },
                    span,
                );
                let opt_eid = self.ctx.ensure_optional_enum(elem_ty);
                let out = self
                    .b
                    .new_temp(MirType::Enum(opt_eid), Some("arr_edge".into()), span);
                let bb_none = self.b.new_block();
                let bb_some = self.b.new_block();
                let bb_join = self.b.new_block();
                self.b.switch_int(
                    Operand::move_local(is_empty),
                    vec![(1, bb_none)],
                    bb_some,
                    span,
                );

                self.b.switch_to_block(bb_none);
                self.b.assign(
                    out,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: opt_eid,
                            tag: OPT_NONE_TAG,
                        },
                        operands: Vec::new(),
                    },
                    span,
                );
                self.b.goto(bb_join, span);

                self.b.switch_to_block(bb_some);
                let idx = self.b.new_temp(MirType::i64(), None, span);
                if field_name == "first" {
                    self.b.assign(idx, Rvalue::Use(Operand::const_i64(0)), span);
                } else {
                    self.b.assign(
                        idx,
                        Rvalue::BinaryOp {
                            op: BinaryOp::Sub,
                            lhs: Operand::copy_local(len),
                            rhs: Operand::const_i64(1),
                        },
                        span,
                    );
                }
                let elem_mty = self.ctx.lower_ty(elem_ty);
                let elem_val = self.b.new_temp(elem_mty, None, span);
                self.b.assign(
                    elem_val,
                    Rvalue::Use(Operand::Copy(Place::local(arr_tmp).index(idx))),
                    span,
                );
                self.b.assign(
                    out,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: opt_eid,
                            tag: OPT_SOME_TAG,
                        },
                        operands: vec![Operand::move_local(elem_val)],
                    },
                    span,
                );
                self.b.goto(bb_join, span);

                self.b.switch_to_block(bb_join);
                // The selected value has its own reference. A temporary
                // array must not keep its other elements alive.
                self.release_snapshot(arr_tmp, &arr_mty, span);
                return Operand::move_local(out);
            }
            (Ty::Opaque { def, .. }, "count" | "isEmpty") if WellKnown::is_string_view(*def) => {
                let view_mty = self.ctx.lower_ty(&rec_ty);
                let view = self.b.new_temp(view_mty.clone(), None, span);
                self.b.assign(view, Rvalue::Use(rec_op), span);
                let text = Operand::Copy(Place::local(view).field(0));
                let empty = field_name == "isEmpty";
                let result = if !empty && *def == WellKnown::Utf16View.def_id() {
                    self.unicode_call(
                        finch_abi::builtins::BuiltinId::rt_text_utf16_count,
                        text,
                        MirType::i64(),
                        span,
                    )
                } else {
                    let symbol = if empty || *def == WellKnown::Utf8View.def_id() {
                        symbols::RT_STRING_BYTE_LEN
                    } else {
                        "rt_string_scalar_count"
                    };
                    self.lower_size_property(text, symbol, empty, span)
                };
                self.release_snapshot(view, &view_mty, span);
                return result;
            }
            _ => {}
        }

        self.lower_stored_field(
            rec_op,
            &rec_ty,
            field_index,
            is_class_field,
            is_weak,
            expr_ty,
            span,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_stored_field(
        &mut self,
        rec_op: Operand,
        rec_ty: &Ty,
        field_index: usize,
        is_class_field: bool,
        is_weak: bool,
        expr_ty: &Ty,
        span: Span,
    ) -> Operand {
        let rec_mty = self.ctx.lower_ty(rec_ty);
        let rec_tmp = self.b.new_temp(rec_mty.clone(), None, span);
        self.b.assign(rec_tmp, Rvalue::Use(rec_op), span);
        let place = if is_class_field {
            Place::local(rec_tmp).class_field(field_index)
        } else {
            Place::local(rec_tmp).field(field_index)
        };
        let out_mty = self.lower_ty(expr_ty);
        let out = if is_weak {
            let out = self.b.new_temp(out_mty, None, span);
            self.b.assign(out, Rvalue::WeakLoad(place), span);
            out
        } else {
            self.read_projected_place(place, out_mty, None, span)
        };
        self.release_snapshot(rec_tmp, &rec_mty, span);
        Operand::move_local(out)
    }

    /// Every projection and method call evaluates its receiver exactly
    /// once. Propagation in a receiver can leave the current block.
    fn eval_receiver(&mut self, receiver: &HirExpr) -> Option<(Operand, Ty)> {
        let value = self.lower_expr(receiver);
        self.is_live()
            .then(|| (value, self.resolve_ty(&receiver.ty)))
    }

    fn lower_index_expr(
        &mut self,
        receiver: &HirExpr,
        index: &HirExpr,
        is_dict: bool,
        expr_ty: &Ty,
        span: Span,
    ) -> Operand {
        // The subscript expression may rebind the receiver. Always read the
        // container first, and release that snapshot when the read finishes.
        let Some(base) = self.save_expr(receiver) else {
            return Operand::const_void();
        };
        let idx_op = self.lower_expr(index);
        if !self.is_live() {
            return Operand::const_void();
        }
        let rec_ty = self.resolve_ty(&receiver.ty);
        let out_mty = self.lower_ty(expr_ty);

        // Keep the string alive for the entire checked access, without
        // manufacturing a pointer whose lifetime can outlast the owner.
        if let Ty::Opaque { def, .. } = &rec_ty
            && *def == WellKnown::Utf8View.def_id()
        {
            let byte = self.b.new_temp(out_mty, None, span);
            self.emit_runtime_call(
                symbols::RT_STRING_BYTE_AT,
                vec![Operand::Copy(Place::local(base).field(0)), idx_op],
                Some(Place::local(byte)),
                span,
            );
            let view_mty = self.ctx.lower_ty(&rec_ty);
            self.release_snapshot(base, &view_mty, span);
            return Operand::move_local(byte);
        }

        if is_dict {
            // `dict[k] -> V?`: call `rt_dict_get` and wrap/return Optional.
            let out = self.b.new_temp(out_mty, Some("dict_get".into()), span);
            self.emit_runtime_call(
                symbols::RT_DICT_GET,
                vec![Operand::move_local(base), idx_op],
                Some(Place::local(out)),
                span,
            );
            return Operand::move_local(out);
        }

        // Array indexing via `Place::index` (bounds-checked by Cranelift lowering!).
        let idx_mty = self.lower_ty(&index.ty);
        let idx_tmp = self.b.new_temp(idx_mty, Some("arr_idx".into()), span);
        self.b.assign(idx_tmp, Rvalue::Use(idx_op), span);
        let out = self.b.new_temp(out_mty, Some("arr_elem".into()), span);
        self.b.assign(
            out,
            Rvalue::Use(Operand::Copy(Place::local(base).index(idx_tmp))),
            span,
        );
        // rt_array_get returned an owned element. A lingering claim on the
        // receiver here would force the next append to copy the entire array.
        let rec_mty = self.ctx.lower_ty(&rec_ty);
        self.release_snapshot(base, &rec_mty, span);
        Operand::move_local(out)
    }

    /// Lowers postfix `?` on `Result<T, E>`: branches on discriminant, returns `T` on `.ok`,
    /// propagates `.err(e)` through cleanup/return on `.err`!
    pub(super) fn lower_propagate_expr(
        &mut self,
        inner: &HirExpr,
        ok_ty: &Ty,
        span: Span,
    ) -> Operand {
        let res_op = self.lower_expr(inner);
        if !self.is_live() {
            return Operand::const_void();
        }
        let res_resolved = self.resolve_ty(&inner.ty);
        let res_mty = self.ctx.lower_ty(&res_resolved);
        let res_tmp = self.b.new_temp(res_mty, Some("try_res".into()), span);
        self.b.assign(res_tmp, Rvalue::Use(res_op), span);
        self.propagate_result(res_tmp, &res_resolved, ok_ty, span)
    }

    /// Return the success and error successors of a checked Result.
    pub(super) fn branch_on_result(&mut self, res_tmp: LocalId, span: Span) -> (BlockId, BlockId) {
        self.branch_on_tag(res_tmp, RES_OK_TAG, span)
    }

    pub(super) fn branch_on_tag(
        &mut self,
        slot: LocalId,
        tag: u32,
        span: Span,
    ) -> (BlockId, BlockId) {
        let discr = self.b.new_temp(MirType::i64(), None, span);
        self.b
            .assign(discr, Rvalue::Discriminant(Place::local(slot)), span);
        let present = self.b.new_block();
        let other = self.b.new_block();
        self.b.switch_int(
            Operand::move_local(discr),
            vec![(i128::from(tag), present)],
            other,
            span,
        );
        (present, other)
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
        let value = if ty.is_void() {
            Operand::const_void()
        } else {
            let place = Place::local(slot).variant_payload(tag, 0);
            Operand::move_local(self.read_projected_place(place, ty, None, span))
        };
        self.b.storage_dead(slot, span);
        value
    }

    /// A synthesized decoder's calls propagate errors exactly like postfix ?.
    pub(super) fn propagate_result(
        &mut self,
        res_tmp: LocalId,
        res_resolved: &Ty,
        ok_ty: &Ty,
        span: Span,
    ) -> Operand {
        let (bb_ok, bb_err) = self.branch_on_result(res_tmp, span);

        // `.err(e)` path: extract error payload and propagate out of function/scoped!
        self.b.switch_to_block(bb_err);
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
        let opt_op = self.lower_expr(inner);
        if !self.is_live() {
            return Operand::const_void();
        }
        let opt_mty = self.lower_ty(&inner.ty);
        let opt_tmp = self.b.new_temp(opt_mty, Some("unwrap_opt".into()), span);
        self.b.assign(opt_tmp, Rvalue::Use(opt_op), span);

        let (bb_some, bb_none) = self.branch_on_tag(opt_tmp, OPT_SOME_TAG, span);
        self.b.switch_to_block(bb_none);
        self.b.trap(TrapReason::ForceUnwrapNil, span);

        self.b.switch_to_block(bb_some);
        let out_mty = self.lower_ty(out_ty);
        self.take_payload(opt_tmp, OPT_SOME_TAG, out_mty, span)
    }

    fn lower_if_expr(
        &mut self,
        conditions: &[HirCondition],
        then_branch: &finch_sema::HirBlock,
        else_branch: Option<&HirExpr>,
        res_ty: &Ty,
        span: Span,
    ) -> Operand {
        let bb_then = self.b.new_block();
        let bb_else = self.b.new_block();
        let bb_join = self.b.new_block();

        let depth = self.binding_depth();
        self.lower_conditions(conditions, bb_then, bb_else, span);

        let res_mty = self.lower_ty(res_ty);
        let res_local = if res_mty.is_void() {
            None
        } else {
            Some(self.b.new_temp(res_mty, Some("if_res".into()), span))
        };

        let mut any_reaches_join = false;

        self.b.switch_to_block(bb_then);
        let then_val = self.lower_block_value(then_branch);
        if self.is_live() {
            if let (Some(rl), Some(v)) = (res_local, then_val) {
                self.b.assign(rl, Rvalue::Use(v), then_branch.span);
            }
            self.end_bindings_on_edge(depth, then_branch.span);
            self.b.goto(bb_join, then_branch.span);
            any_reaches_join = true;
        }

        self.b.switch_to_block(bb_else);
        self.leave_bindings(depth, span);
        if let Some(eb) = else_branch {
            let else_val = self.lower_expr(eb);
            if self.is_live() {
                if let Some(rl) = res_local {
                    self.b.assign(rl, Rvalue::Use(else_val), eb.span);
                }
                self.b.goto(bb_join, eb.span);
                any_reaches_join = true;
            }
        } else {
            self.b.goto(bb_join, span);
            any_reaches_join = true;
        }

        self.b.switch_to_block(bb_join);
        if !any_reaches_join {
            self.b
                .terminate(crate::ir::TerminatorKind::Unreachable, span);
            return Operand::const_void();
        }
        res_local.map_or_else(Operand::const_void, Operand::move_local)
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
                || id.declaration().lowering == finch_abi::builtins::Lowering::Runtime)
        {
            let mut operands = Vec::with_capacity(args.len());
            for arg in args {
                operands.push(self.lower_expr(arg));
                if !self.is_live() {
                    return Operand::const_void();
                }
            }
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
            let ok = self.b.new_block();
            let cancel = (effect == Effects::Suspend && self.b.func().is_cancellable)
                .then(|| self.make_cancel_block(span));
            self.b.call(
                crate::ir::MirCallee::Builtin(id),
                operands,
                Some(Place::local(out)),
                ok,
                None,
                cancel,
                false,
                span,
            );
            self.b.switch_to_block(ok);
            if effect == Effects::Wait && self.b.func().is_cancellable {
                // Even a failed wait owns a byte buffer here.
                self.check_io_cancellation(span);
            }
            return Operand::move_local(out);
        }

        // Enum variant construction.
        if let CallTarget::EnumVariant { enum_def: _, tag } = target {
            let mut ops = Vec::with_capacity(args.len());
            for a in args {
                let op = self.lower_expr(a);
                if !self.is_live() {
                    return Operand::const_void();
                }
                ops.push(op);
            }
            let mty = self.lower_ty(ret_ty);
            if let MirType::Enum(eid) = mty {
                let tmp = self
                    .b
                    .new_temp(MirType::Enum(eid), Some("enum_val".into()), span);
                self.b.assign(
                    tmp,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: eid,
                            tag: *tag,
                        },
                        operands: ops,
                    },
                    span,
                );
                return Operand::move_local(tmp);
            }
            return Operand::const_void();
        }

        // Evaluate the receiver once before dispatch.
        let eval_rec = receiver.and_then(|r| self.eval_receiver(r));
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
                let dest = if ret_mty.is_void() {
                    None
                } else {
                    Some(self.b.new_temp(ret_mty, Some("call_res".into()), span))
                };
                self.emit_direct_call(fid, call_args, dest.map(Place::local), span);
                dest.map_or_else(Operand::const_void, Operand::move_local)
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
                    let dest = if ret_mty.is_void() {
                        None
                    } else {
                        Some(self.b.new_temp(ret_mty, Some("trait_res".into()), span))
                    };
                    self.emit_direct_call(fid, call_args, dest.map(Place::local), span);
                    dest.map_or_else(Operand::const_void, Operand::move_local)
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
                let dest = if ret_mty.is_void() {
                    None
                } else {
                    Some(self.b.new_temp(ret_mty, Some("witness_res".into()), span))
                };
                let bb_ok = self.b.new_block();
                let bb_cancel = if self.b.func().is_cancellable {
                    Some(self.make_cancel_block(span))
                } else {
                    None
                };
                self.b.call(
                    MirCallee::DynamicWitness {
                        slot,
                        requirement: method_def.raw(),
                    },
                    call_args,
                    dest.map(Place::local),
                    bb_ok,
                    None,
                    bb_cancel,
                    false,
                    span,
                );
                self.b.switch_to_block(bb_ok);
                dest.map_or_else(Operand::const_void, Operand::move_local)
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
                let callee_local = self
                    .b
                    .new_temp(callee_mty, Some("callee".into()), callee_span);
                self.b
                    .assign(callee_local, Rvalue::Use(callee_op), callee_span);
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
                let dest = if ret_mty.is_void() {
                    None
                } else {
                    Some(self.b.new_temp(ret_mty, Some("ind_res".into()), span))
                };
                let bb_ok = self.b.new_block();
                let bb_cancel = self.closure_cancel_block(span);
                self.b.call(
                    MirCallee::Closure(Place::local(callee_local)),
                    call_args,
                    dest.map(Place::local),
                    bb_ok,
                    None,
                    Some(bb_cancel),
                    false,
                    span,
                );
                self.b.switch_to_block(bb_ok);
                self.b.storage_dead(callee_local, span);
                dest.map_or_else(Operand::const_void, Operand::move_local)
            }

            CallTarget::ExternalFfi { c_symbol, .. } => {
                self.lower_external_ffi_call(eval_rec, c_symbol, args, ret_ty, span)
            }

            CallTarget::StructInit {
                struct_def: def,
                type_args,
                supplied_fields,
            }
            | CallTarget::ClassInit {
                class_def: def,
                type_args,
                supplied_fields,
            } => self.lower_memberwise_init(*def, type_args, supplied_fields, args, ret_ty, span),

            CallTarget::StructCopy {
                struct_def,
                supplied_fields,
            } => {
                let Some((rec, ty)) = eval_rec else {
                    return self.internal_error_operand(
                        "struct copy missing receiver",
                        ret_ty,
                        span,
                    );
                };
                self.lower_struct_copy(rec, &ty, *struct_def, supplied_fields, args, span)
            }
            CallTarget::EnumVariant { .. } | CallTarget::Error => {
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
            let local = self.b.new_temp(ty, None, arg.span);
            self.b.assign(local, Rvalue::Use(op), arg.span);
            *slot = Some(Operand::move_local(local));
        }
        Some(values)
    }

    /// Read omitted fields, including private ones, from a snapshot made
    /// before any replacement expression can change the original value.
    fn lower_struct_copy(
        &mut self,
        receiver: Operand,
        owner: &Ty,
        def: DefId,
        supplied: &[usize],
        args: &[HirExpr],
        span: Span,
    ) -> Operand {
        let Ty::Struct {
            def: actual,
            args: type_args,
        } = owner
        else {
            return self.internal_error_operand("struct copy needs a struct receiver", owner, span);
        };
        if *actual != def {
            return self.internal_error_operand("wrong owner for struct copy", owner, span);
        }
        let sid = self.ctx.ensure_struct(def, type_args);
        let Some(fields) = self.ctx.module.struct_def(sid) else {
            return self.internal_error_operand("missing fields for struct copy", owner, span);
        };
        let count = fields.fields.len();
        let snapshot = self
            .b
            .new_temp(MirType::Struct(sid), Some("copy_snap".into()), span);
        self.b.assign(snapshot, Rvalue::Use(receiver), span);
        let Some(values) = self.lower_supplied_fields(count, supplied, args, span) else {
            return self.fallback_operand(owner);
        };
        let operands = values
            .into_iter()
            .enumerate()
            .map(|(index, value)| {
                value.unwrap_or_else(|| Operand::Copy(Place::local(snapshot).field(index)))
            })
            .collect();
        let out = self
            .b
            .new_temp(MirType::Struct(sid), Some("copy_out".into()), span);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Struct(sid),
                operands,
            },
            span,
        );
        self.release_snapshot(snapshot, &MirType::Struct(sid), span);
        Operand::move_local(out)
    }

    fn lower_memberwise_init(
        &mut self,
        def: DefId,
        type_args: &[Ty],
        supplied: &[usize],
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let owner = self.resolve_ty(ret_ty);
        let (is_class, owner_args, fields) = match &owner {
            Ty::Struct { def: actual, args } if *actual == def => (
                false,
                args,
                self.ctx.structs.get(&def).copied().map(|s| &s.fields),
            ),
            Ty::Class { def: actual, args } if *actual == def => (
                true,
                args,
                self.ctx.classes.get(&def).copied().map(|c| &c.fields),
            ),
            _ => {
                return self.internal_error_operand(
                    "wrong owner for memberwise initialization",
                    ret_ty,
                    span,
                );
            }
        };
        let Some(fields) = fields else {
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
        if values.iter().any(Option::is_none) {
            let subst = self.ctx.build_owner_subst(&owner);
            let caller_subst = std::mem::replace(&mut self.subst, subst);
            let caller_self = self.self_ty.replace(owner.clone());
            for (slot, field) in values.iter_mut().zip(fields) {
                if slot.is_none() {
                    *slot = self.declared_default(field);
                    if !self.is_live() {
                        break;
                    }
                    if slot.is_none() {
                        self.emit_internal_error(
                            format!("missing argument for field '{}'", field.name),
                            span,
                        );
                    }
                }
            }
            self.subst = caller_subst;
            self.self_ty = caller_self;
        }
        let Some(operands) = values.into_iter().collect::<Option<Vec<_>>>() else {
            return self.fallback_operand(ret_ty);
        };
        if !self.is_live() {
            return Operand::const_void();
        }
        let (ty, name, value) = if is_class {
            let class_id = self.ctx.ensure_class(def, owner_args);
            (
                MirType::Class(class_id),
                "class_init",
                Rvalue::AllocClass {
                    class_id,
                    fields: operands,
                },
            )
        } else {
            let sid = self.ctx.ensure_struct(def, owner_args);
            (
                MirType::Struct(sid),
                "struct_init",
                Rvalue::Aggregate {
                    kind: AggregateKind::Struct(sid),
                    operands,
                },
            )
        };
        let local = self.b.new_temp(ty, Some(name.into()), span);
        self.b.assign(local, value, span);
        Operand::move_local(local)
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
        for arg in args {
            let value = self.lower_expr(arg);
            if !self.is_live() {
                return false;
            }
            let value = match expected.next() {
                Some(ty) => self.coerce_to_expected(value, &arg.ty, ty, arg.span),
                None => value,
            };
            out.push(value);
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
            let rec_tmp = self
                .b
                .new_temp(rec_mty.clone(), Some("ffi_self".into()), span);
            self.b.assign(rec_tmp, Rvalue::Use(rec_op), span);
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
            let tmp = self
                .b
                .new_temp(amty.clone(), Some("ffi_arg".into()), a.span);
            self.b.assign(tmp, Rvalue::Use(op), a.span);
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
        let dest = if ret_mty.is_void() {
            None
        } else {
            Some(self.b.new_temp(ret_mty, Some("ffi_res".into()), span))
        };

        let bb_after = self.b.new_block();
        let cancel = if self.b.func().is_cancellable
            && self
                .ctx
                .module
                .rust_functions
                .get(c_symbol)
                .is_some_and(|abi| abi.execution.is_async())
        {
            let saved = self.b.current_block();
            let landing = self.b.new_block();
            self.b.switch_to_block(landing);
            self.unpin_ffi_args(&buffers);
            let cleanup = self.make_cancel_block(span);
            self.b.goto(cleanup, span);
            self.b.switch_to_block(saved);
            Some(landing)
        } else {
            None
        };
        let callee = MirCallee::foreign(c_symbol);
        self.b.call(
            callee,
            eval_args,
            dest.map(Place::local),
            bb_after,
            None,
            cancel,
            false,
            span,
        );
        self.b.switch_to_block(bb_after);
        self.unpin_ffi_args(&buffers);
        dest.map_or_else(Operand::const_void, Operand::move_local)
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

    /// Emits `rt_assert_fail` / `rt_precondition_fail` call with UTF-8 diagnostic message.
    pub fn emit_assert_fail_call(&mut self, symbol: &str, msg: String, span: Span) {
        let msg_tmp = self.b.new_temp(MirType::String, None, span);
        self.b
            .assign(msg_tmp, Rvalue::Use(Operand::const_str(msg)), span);
        self.emit_assert_fail_value(symbol, msg_tmp, span);
    }

    fn emit_assert_fail_value(&mut self, symbol: &str, msg_tmp: LocalId, span: Span) {
        let msg_ptr = self.b.new_temp(MirType::RawPtr, None, span);
        self.emit_runtime_call(
            symbols::RT_STRING_BYTES_PTR,
            vec![Operand::copy_local(msg_tmp)],
            Some(Place::local(msg_ptr)),
            span,
        );
        let msg_len = self.b.new_temp(MirType::i64(), None, span);
        self.emit_runtime_call(
            symbols::RT_STRING_BYTE_LEN,
            vec![Operand::copy_local(msg_tmp)],
            Some(Place::local(msg_len)),
            span,
        );
        let file_ptr = Operand::Const(MirConst::NullPtr);
        let file_len = Operand::const_i64(0);
        let line = Operand::Const(MirConst::Int {
            value: i128::from(span.start.raw()),
            bits: 32,
            signed: false,
        });
        let bb_after = self.b.new_block();
        self.b.call(
            MirCallee::runtime(symbol),
            vec![
                Operand::move_local(msg_ptr),
                Operand::move_local(msg_len),
                file_ptr,
                file_len,
                line,
            ],
            None,
            bb_after,
            None,
            None,
            false,
            span,
        );
        self.b.switch_to_block(bb_after);
    }
}
