//! Expression lowering (`HirExpr` -> MIR `Operand`) preserving strict left-to-right
//! evaluation, struct `copy` snapshots, short-circuit `&&`/`||`, lazy `??`, optional
//! chaining `?.` flattening, `?` error propagation, `!` force-unwrap, and FFI pinning.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::hir::{HirCondition, HirStringPart};
use finch_sema::{CallTarget, ConstValue, DefId, HirExpr, HirExprKind, Ty, WellKnown};

type MemberwiseFieldMeta = (MirType, bool, Option<ConstValue>, Option<HirExpr>, Span);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AstUnOp {
    Neg,
    Not,
    BitNot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AstBinOp {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    WrapAdd,
    WrapSub,
    WrapMul,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    BitAnd,
    BitOr,
    BitXor,
    Shl,
    Shr,
    Coalesce,
    RangeHalfOpen,
    RangeClosed,
}

fn decode_unary_op(op: &impl core::fmt::Debug) -> AstUnOp {
    match format!("{op:?}").as_str() {
        "Neg" => AstUnOp::Neg,
        "Not" => AstUnOp::Not,
        _ => AstUnOp::BitNot,
    }
}

fn decode_binary_op(op: &impl core::fmt::Debug) -> AstBinOp {
    match format!("{op:?}").as_str() {
        "Add" => AstBinOp::Add,
        "Sub" => AstBinOp::Sub,
        "Mul" => AstBinOp::Mul,
        "Div" => AstBinOp::Div,
        "Rem" => AstBinOp::Rem,
        "WrapAdd" => AstBinOp::WrapAdd,
        "WrapSub" => AstBinOp::WrapSub,
        "WrapMul" => AstBinOp::WrapMul,
        "Eq" => AstBinOp::Eq,
        "Ne" => AstBinOp::Ne,
        "Lt" => AstBinOp::Lt,
        "Le" => AstBinOp::Le,
        "Gt" => AstBinOp::Gt,
        "Ge" => AstBinOp::Ge,
        "And" => AstBinOp::And,
        "Or" => AstBinOp::Or,
        "BitAnd" => AstBinOp::BitAnd,
        "BitOr" => AstBinOp::BitOr,
        "BitXor" => AstBinOp::BitXor,
        "Shl" => AstBinOp::Shl,
        "Shr" => AstBinOp::Shr,
        "Coalesce" => AstBinOp::Coalesce,
        "RangeHalfOpen" => AstBinOp::RangeHalfOpen,
        _ => AstBinOp::RangeClosed,
    }
}

use crate::ir::{
    AggregateKind, BinaryOp, LocalId, MirCallee, MirConst, MirType, Operand, Place, Rvalue,
    TrapReason, UnaryOp,
};

use super::fn_lower::{FnLowerer, LocalBinding};
use super::types::{OPT_NONE_TAG, OPT_SOME_TAG, RES_ERR_TAG, RES_OK_TAG};

impl<'a, 'pkg> FnLowerer<'a, 'pkg> {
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

            HirExprKind::NilLit => {
                let mty = self.lower_ty(&expr.ty);
                if let MirType::Enum(eid) = mty {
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
                } else {
                    Operand::Const(MirConst::NullPtr)
                }
            }

            HirExprKind::StringLit(s) => Operand::const_str(s.clone()),

            HirExprKind::InterpolatedString(parts) => self.lower_interpolated_string(parts, span),

            HirExprKind::Local(lid) => self.read_local(*lid, span),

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
                let mir_op = match decode_unary_op(op) {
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
                self.lower_binary_expr(decode_binary_op(op), lhs, rhs, &expr.ty, span)
            }

            HirExprKind::FieldAccess {
                receiver,
                field_index,
                field_name,
                is_class_field,
                is_weak,
            } => self.lower_field_access(
                receiver,
                *field_index,
                field_name,
                *is_class_field,
                *is_weak,
                &expr.ty,
                span,
            ),

            HirExprKind::ComputedPropAccess { receiver, prop_def } => {
                let rec_op = self.lower_expr(receiver);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let rec_ty = self.resolve_ty(&receiver.ty);
                let fid = self.ctx.request_computed_prop(*prop_def, rec_ty);
                let mty = self.lower_ty(&expr.ty);
                let dest = if mty.is_void() {
                    None
                } else {
                    Some(self.b.new_temp(mty, Some("prop_val".into()), span))
                };
                self.emit_direct_call(fid, vec![rec_op], dest.map(Place::local), span);
                dest.map_or_else(Operand::const_void, Operand::move_local)
            }

            HirExprKind::TupleIndex { receiver, index } => {
                let rec_op = self.lower_expr(receiver);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let rec_mty = self.lower_ty(&receiver.ty);
                let rec_tmp = self.b.new_temp(rec_mty, None, span);
                self.b.assign(rec_tmp, Rvalue::Use(rec_op), span);
                let mty = self.lower_ty(&expr.ty);
                let out = self.b.new_temp(mty, None, span);
                self.b.assign(
                    out,
                    Rvalue::Use(Operand::Copy(Place::local(rec_tmp).field(*index as usize))),
                    span,
                );
                Operand::move_local(out)
            }

            HirExprKind::OptionalChainField {
                receiver,
                field_index,
                field_name,
                is_class_field,
                is_weak,
                flattens_optional,
            } => self.lower_optional_chain_field(
                receiver,
                *field_index,
                field_name,
                *is_class_field,
                *is_weak,
                *flattens_optional,
                &expr.ty,
                span,
            ),

            HirExprKind::OptionalChainTupleIndex {
                receiver,
                index,
                flattens_optional,
            } => self.lower_optional_chain_tuple_index(
                receiver,
                *index,
                *flattens_optional,
                &expr.ty,
                span,
            ),

            HirExprKind::OptionalChainCall {
                receiver,
                target,
                args,
                flattens_optional,
            } => self.lower_optional_chain_call(
                receiver,
                target,
                args,
                *flattens_optional,
                &expr.ty,
                span,
            ),

            HirExprKind::Call {
                callee,
                receiver,
                target,
                args,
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
                let concrete_ty = self.resolve_ty(&inner.ty);
                let ex_resolved = self.resolve_ty(&expr.ty);
                let trait_def = match &ex_resolved {
                    Ty::Existential { traits, .. } => traits
                        .first()
                        .copied()
                        .unwrap_or_else(|| WellKnown::Display.def_id()),
                    _ => WellKnown::Display.def_id(),
                };
                let witness = self.ctx.ensure_witness_table(trait_def, &concrete_ty);
                let ex_mty = self.ctx.lower_ty(&ex_resolved);
                let tmp = self.b.new_temp(ex_mty, Some("boxed_any".into()), span);
                self.b.assign(
                    tmp,
                    Rvalue::BoxExistential {
                        operand: val_op,
                        witness,
                    },
                    span,
                );
                Operand::move_local(tmp)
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
            } => {
                // `#expect(expr)` evaluates `expr` once and traps via `rt_assert_fail` if false!
                let cond_op = self.lower_expr(cond_expr);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let bb_pass = self.b.new_block();
                let bb_fail = self.b.new_block();
                self.b
                    .switch_int(cond_op, vec![(1, bb_pass)], bb_fail, span);

                self.b.switch_to_block(bb_fail);
                self.emit_assert_fail_call(
                    symbols::RT_ASSERT_FAIL,
                    format!("#expect({source_text})"),
                    span,
                );
                self.b.trap(TrapReason::AssertionFailed, span);

                self.b.switch_to_block(bb_pass);
                Operand::const_void()
            }

            HirExprKind::Error => {
                let mty = self.lower_ty(&expr.ty);
                self.ctx.default_const_operand(&mty)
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
                HirStringPart::Expr(e) => {
                    let op = self.lower_expr(e);
                    if !self.is_live() {
                        return Operand::const_void();
                    }
                    let ety = self.resolve_ty(&e.ty);
                    let str_local = self.ctx.emit_to_string(&mut self.b, op, &ety, e.span);
                    self.ctx.append_str_local(&mut self.b, acc, str_local, span);
                }
            }
        }
        Operand::move_local(acc)
    }

    fn lower_module_let(&mut self, def_id: DefId, expr_ty: &Ty, span: Span) -> Operand {
        let mty = self.lower_ty(expr_ty);
        if let Some(ml) = self.ctx.module_lets.get(&def_id).copied() {
            let op = if let Some(cv) = &ml.const_val {
                match cv {
                    ConstValue::ModuleAtomic { init } => {
                        let tmp = self.b.new_temp(mty, Some(ml.name.clone()), span);
                        self.emit_runtime_call(
                            symbols::RT_ATOMIC_NEW,
                            vec![Operand::const_i64(*init)],
                            Some(Place::local(tmp)),
                            span,
                        );
                        return Operand::move_local(tmp);
                    }
                    ConstValue::ModuleService { .. } => {
                        let tmp = self.b.new_temp(mty, Some(ml.name.clone()), span);
                        self.emit_runtime_call(
                            symbols::RT_SERVICE_NEW,
                            vec![Operand::const_i64(64)],
                            Some(Place::local(tmp)),
                            span,
                        );
                        return Operand::move_local(tmp);
                    }
                    _ => self.ctx.lower_const_value(cv, &mty),
                }
            } else {
                let init_expr = ml.init.clone();
                self.lower_expr(&init_expr)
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
        self.ctx.default_const_operand(&mty)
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

            let discr = self.b.new_temp(MirType::i64(), None, span);
            self.b
                .assign(discr, Rvalue::Discriminant(Place::local(opt_tmp)), span);

            let res_mty = self.lower_ty(res_ty);
            let out = self.b.new_temp(res_mty, Some("coal_res".into()), span);
            let bb_some = self.b.new_block();
            let bb_none = self.b.new_block();
            let bb_join = self.b.new_block();

            self.b.switch_int(
                Operand::move_local(discr),
                vec![(i128::from(OPT_SOME_TAG), bb_some)],
                bb_none,
                span,
            );

            self.b.switch_to_block(bb_some);
            let some_mty = self.lower_ty(res_ty);
            let some_clean = self.read_projected_place(
                Place::local(opt_tmp).variant_payload(OPT_SOME_TAG, 0),
                some_mty,
                None,
                span,
            );
            self.b
                .assign(out, Rvalue::Use(Operand::move_local(some_clean)), span);
            self.b.goto(bb_join, span);

            self.b.switch_to_block(bb_none);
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

        let lhs_ty = self.resolve_ty(&lhs.ty);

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

        // 5. String concatenation and comparisons (`+`, `==`, `!=`, `<`, `<=`, `>`, `>=`).
        if lhs_ty == Ty::String {
            match op {
                AstBinOp::Add => {
                    let out = self.b.new_temp(MirType::String, None, span);
                    self.emit_runtime_call(
                        symbols::RT_STRING_CONCAT,
                        vec![lval, rval],
                        Some(Place::local(out)),
                        span,
                    );
                    return Operand::move_local(out);
                }
                AstBinOp::Eq | AstBinOp::Ne => {
                    let eq = self.b.new_temp(MirType::Bool, None, span);
                    self.emit_runtime_call(
                        symbols::RT_STRING_EQ,
                        vec![lval, rval],
                        Some(Place::local(eq)),
                        span,
                    );
                    if op == AstBinOp::Ne {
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
                    return Operand::move_local(eq);
                }
                AstBinOp::Lt | AstBinOp::Le | AstBinOp::Gt | AstBinOp::Ge => {
                    let mir_cmp = match op {
                        AstBinOp::Lt => BinaryOp::Lt,
                        AstBinOp::Le => BinaryOp::Le,
                        AstBinOp::Gt => BinaryOp::Gt,
                        AstBinOp::Ge => BinaryOp::Ge,
                        _ => {
                            return self.internal_error_operand(
                                format!("unexpected string comparison operator {op:?}"),
                                res_ty,
                                span,
                            );
                        }
                    };
                    let cmp_i32 = self.b.new_temp(MirType::i32(), None, span);
                    self.emit_runtime_call(
                        symbols::RT_STRING_CMP,
                        vec![lval, rval],
                        Some(Place::local(cmp_i32)),
                        span,
                    );
                    let out = self.b.new_temp(MirType::Bool, None, span);
                    self.b.assign(
                        out,
                        Rvalue::BinaryOp {
                            op: mir_cmp,
                            lhs: Operand::move_local(cmp_i32),
                            rhs: Operand::Const(MirConst::Int {
                                value: 0,
                                bits: 32,
                                signed: true,
                            }),
                        },
                        span,
                    );
                    return Operand::move_local(out);
                }
                _ => {}
            }
        }

        // 6. Structural `==` / `!=` on non-scalar types (`Struct`, `Enum`, `Optional`, `Tuple`, `Array`, ...).
        if matches!(op, AstBinOp::Eq | AstBinOp::Ne)
            && !matches!(lhs_ty, Ty::Bool | Ty::Int(_) | Ty::Float64 | Ty::Void)
        {
            let lmty = self.ctx.lower_ty(&lhs_ty);
            let ltmp = self.b.new_temp(lmty.clone(), None, lhs.span);
            let rtmp = self.b.new_temp(lmty.clone(), None, rhs.span);
            self.b.assign(ltmp, Rvalue::Use(lval), lhs.span);
            self.b.assign(rtmp, Rvalue::Use(rval), rhs.span);
            let eq = self.ctx.emit_value_equals(
                &mut self.b,
                Place::local(ltmp),
                Place::local(rtmp),
                &lhs_ty,
                span,
            );
            if lmty.needs_arc(&self.ctx.module) {
                let cyclic = lmty.reaches_cycle(&self.ctx.module);
                self.b.rc_dec(Place::local(ltmp), cyclic, span);
                self.b.storage_dead(ltmp, span);
                self.b.rc_dec(Place::local(rtmp), cyclic, span);
                self.b.storage_dead(rtmp, span);
            }
            if op == AstBinOp::Ne {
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
            return Operand::move_local(eq);
        }

        // 7. Primitive arithmetic, wrapping arithmetic, bitwise, and comparison operations.
        let is_float = lhs_ty == Ty::Float64;
        let mir_op = match op {
            AstBinOp::Add => {
                if is_float {
                    BinaryOp::FAdd
                } else {
                    BinaryOp::Add
                }
            }
            AstBinOp::Sub => {
                if is_float {
                    BinaryOp::FSub
                } else {
                    BinaryOp::Sub
                }
            }
            AstBinOp::Mul => {
                if is_float {
                    BinaryOp::FMul
                } else {
                    BinaryOp::Mul
                }
            }
            AstBinOp::Div => {
                if is_float {
                    BinaryOp::FDiv
                } else {
                    BinaryOp::Div
                }
            }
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

    #[allow(clippy::too_many_arguments)]
    fn lower_field_access(
        &mut self,
        receiver: &HirExpr,
        field_index: usize,
        field_name: &str,
        is_class_field: bool,
        is_weak: bool,
        expr_ty: &Ty,
        span: Span,
    ) -> Operand {
        // Explicit `init` `self.field` read redirection.
        if let HirExprKind::Local(lid) = receiver.kind
            && let Some(LocalBinding::InitSelf {
                field_locals,
                materialized: None,
                ..
            }) = self.locals.get(&lid).cloned()
            && let Some(&fl) = field_locals.get(field_index)
        {
            return Operand::copy_local(fl);
        }

        let rec_op = self.lower_expr(receiver);
        if !self.is_live() {
            return Operand::const_void();
        }
        let rec_ty = self.resolve_ty(&receiver.ty);

        // Built-in properties on String, Array, Dict, Set, Utf8View, ScalarView!
        match (&rec_ty, field_name) {
            (Ty::String, "count") => {
                let out = self
                    .b
                    .new_temp(MirType::i64(), Some("str_count".into()), span);
                self.emit_runtime_call(
                    symbols::RT_STRING_CLUSTER_COUNT,
                    vec![rec_op],
                    Some(Place::local(out)),
                    span,
                );
                return Operand::move_local(out);
            }
            (Ty::String, "isEmpty") => {
                let len = self.b.new_temp(MirType::i64(), None, span);
                self.emit_runtime_call(
                    symbols::RT_STRING_BYTE_LEN,
                    vec![rec_op],
                    Some(Place::local(len)),
                    span,
                );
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
                return Operand::move_local(out);
            }
            (Ty::String, "utf8" | "scalars") => {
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
            (Ty::Array(_), "count") => {
                let out = self
                    .b
                    .new_temp(MirType::i64(), Some("arr_count".into()), span);
                self.emit_runtime_call(
                    symbols::RT_ARRAY_LEN,
                    vec![rec_op],
                    Some(Place::local(out)),
                    span,
                );
                return Operand::move_local(out);
            }
            (Ty::Array(_), "isEmpty") => {
                let len = self.b.new_temp(MirType::i64(), None, span);
                self.emit_runtime_call(
                    symbols::RT_ARRAY_LEN,
                    vec![rec_op],
                    Some(Place::local(len)),
                    span,
                );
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
                return Operand::move_local(out);
            }
            (Ty::Dict(_, _), "count") => {
                let out = self
                    .b
                    .new_temp(MirType::i64(), Some("dict_count".into()), span);
                self.emit_runtime_call(
                    symbols::RT_DICT_LEN,
                    vec![rec_op],
                    Some(Place::local(out)),
                    span,
                );
                return Operand::move_local(out);
            }
            (Ty::Dict(_, _), "isEmpty") => {
                let len = self.b.new_temp(MirType::i64(), None, span);
                self.emit_runtime_call(
                    symbols::RT_DICT_LEN,
                    vec![rec_op],
                    Some(Place::local(len)),
                    span,
                );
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
                return Operand::move_local(out);
            }
            (Ty::Set(_), "count") => {
                let out = self
                    .b
                    .new_temp(MirType::i64(), Some("set_count".into()), span);
                self.emit_runtime_call(
                    symbols::RT_SET_LEN,
                    vec![rec_op],
                    Some(Place::local(out)),
                    span,
                );
                return Operand::move_local(out);
            }
            (Ty::Set(_), "isEmpty") => {
                let len = self.b.new_temp(MirType::i64(), None, span);
                self.emit_runtime_call(
                    symbols::RT_SET_LEN,
                    vec![rec_op],
                    Some(Place::local(len)),
                    span,
                );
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
                return Operand::move_local(out);
            }
            (Ty::Float64, "isNaN" | "isInfinite" | "isFinite" | "isSignNegative") => {
                return self.lower_float64_classify(rec_op, field_name, span);
            }
            (Ty::Optional(_), "isSome" | "isNone") => {
                let opt_mty = self.ctx.lower_ty(&rec_ty);
                let opt_tmp = self.b.new_temp(opt_mty, None, span);
                self.b.assign(opt_tmp, Rvalue::Use(rec_op), span);
                let discr = self.b.new_temp(MirType::i64(), None, span);
                self.b
                    .assign(discr, Rvalue::Discriminant(Place::local(opt_tmp)), span);
                let target_tag = if field_name == "isSome" {
                    OPT_SOME_TAG
                } else {
                    OPT_NONE_TAG
                };
                let out = self.b.new_temp(MirType::Bool, None, span);
                self.b.assign(
                    out,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Eq,
                        lhs: Operand::move_local(discr),
                        rhs: Operand::const_i64(i64::from(target_tag)),
                    },
                    span,
                );
                return Operand::move_local(out);
            }
            (Ty::Result { .. }, "isOk" | "isErr") => {
                let res_mty = self.ctx.lower_ty(&rec_ty);
                let res_tmp = self.b.new_temp(res_mty, None, span);
                self.b.assign(res_tmp, Rvalue::Use(rec_op), span);
                let discr = self.b.new_temp(MirType::i64(), None, span);
                self.b
                    .assign(discr, Rvalue::Discriminant(Place::local(res_tmp)), span);
                let target_tag = if field_name == "isOk" {
                    RES_OK_TAG
                } else {
                    RES_ERR_TAG
                };
                let out = self.b.new_temp(MirType::Bool, None, span);
                self.b.assign(
                    out,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Eq,
                        lhs: Operand::move_local(discr),
                        rhs: Operand::const_i64(i64::from(target_tag)),
                    },
                    span,
                );
                return Operand::move_local(out);
            }
            (Ty::Array(elem_ty), "first" | "last") => {
                let arr_mty = self.ctx.lower_ty(&rec_ty);
                let arr_tmp = self.b.new_temp(arr_mty, None, span);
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
                return Operand::move_local(out);
            }
            (Ty::Opaque { def, .. }, "count")
                if *def == WellKnown::Utf8View.def_id()
                    || *def == WellKnown::ScalarView.def_id() =>
            {
                let view_mty = self.ctx.lower_ty(&rec_ty);
                let view_tmp = self.b.new_temp(view_mty, None, span);
                self.b.assign(view_tmp, Rvalue::Use(rec_op), span);
                let out = self
                    .b
                    .new_temp(MirType::i64(), Some("view_count".into()), span);
                let sym = if *def == WellKnown::Utf8View.def_id() {
                    symbols::RT_STRING_BYTE_LEN
                } else {
                    "rt_string_scalar_count"
                };
                self.emit_runtime_call(
                    sym,
                    vec![Operand::Copy(Place::local(view_tmp).field(0))],
                    Some(Place::local(out)),
                    span,
                );
                return Operand::move_local(out);
            }
            (Ty::Opaque { def, .. }, "isEmpty")
                if *def == WellKnown::Utf8View.def_id()
                    || *def == WellKnown::ScalarView.def_id() =>
            {
                let view_mty = self.ctx.lower_ty(&rec_ty);
                let view_tmp = self.b.new_temp(view_mty, None, span);
                self.b.assign(view_tmp, Rvalue::Use(rec_op), span);
                let len = self.b.new_temp(MirType::i64(), None, span);
                self.emit_runtime_call(
                    symbols::RT_STRING_BYTE_LEN,
                    vec![Operand::Copy(Place::local(view_tmp).field(0))],
                    Some(Place::local(len)),
                    span,
                );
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
                return Operand::move_local(out);
            }
            _ => {}
        }

        // Standard struct or class field projection (and `weak var` atomic upgrade).
        let rec_mty = self.ctx.lower_ty(&rec_ty);
        let rec_tmp = self.b.new_temp(rec_mty, None, span);
        self.b.assign(rec_tmp, Rvalue::Use(rec_op), span);
        let place = if is_class_field {
            Place::local(rec_tmp).class_field(field_index)
        } else {
            Place::local(rec_tmp).field(field_index)
        };
        let out_mty = self.lower_ty(expr_ty);
        if is_weak {
            let out = self.b.new_temp(out_mty, None, span);
            self.b.assign(out, Rvalue::WeakLoad(place), span);
            Operand::move_local(out)
        } else {
            let out = self.read_projected_place(place, out_mty, None, span);
            Operand::move_local(out)
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn lower_optional_chain_field(
        &mut self,
        receiver: &HirExpr,
        field_index: usize,
        _field_name: &str,
        is_class_field: bool,
        is_weak: bool,
        flattens_optional: bool,
        expr_ty: &Ty,
        span: Span,
    ) -> Operand {
        let opt_op = self.lower_expr(receiver);
        if !self.is_live() {
            return Operand::const_void();
        }
        let opt_mty = self.lower_ty(&receiver.ty);
        let opt_tmp = self.b.new_temp(opt_mty, Some("opt_recv".into()), span);
        self.b.assign(opt_tmp, Rvalue::Use(opt_op), span);

        let discr = self.b.new_temp(MirType::i64(), None, span);
        self.b
            .assign(discr, Rvalue::Discriminant(Place::local(opt_tmp)), span);

        let res_mty = self.lower_ty(expr_ty);
        let res_eid = match res_mty {
            MirType::Enum(eid) => eid,
            _ => return Operand::const_void(),
        };
        let out = self.b.new_temp(res_mty, Some("opt_field".into()), span);

        let bb_some = self.b.new_block();
        let bb_none = self.b.new_block();
        let bb_join = self.b.new_block();

        self.b.switch_int(
            Operand::move_local(discr),
            vec![(i128::from(OPT_SOME_TAG), bb_some)],
            bb_none,
            span,
        );

        self.b.switch_to_block(bb_none);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: res_eid,
                    tag: OPT_NONE_TAG,
                },
                operands: Vec::new(),
            },
            span,
        );
        self.b.goto(bb_join, span);

        self.b.switch_to_block(bb_some);
        let unwrapped_ty = match self.resolve_ty(&receiver.ty) {
            Ty::Optional(inner) => *inner,
            other => other,
        };
        let unwrapped_mty = self.ctx.lower_ty(&unwrapped_ty);
        let unwrapped = self.read_projected_place(
            Place::local(opt_tmp).variant_payload(OPT_SOME_TAG, 0),
            unwrapped_mty,
            None,
            span,
        );
        let field_place = if is_class_field {
            Place::local(unwrapped).class_field(field_index)
        } else {
            Place::local(unwrapped).field(field_index)
        };
        let field_ty = self
            .ctx
            .module
            .place_ty(self.b.func(), &field_place)
            .unwrap_or(MirType::Void);
        let field_tmp = if is_weak {
            let t = self.b.new_temp(field_ty, None, span);
            self.b.assign(t, Rvalue::WeakLoad(field_place), span);
            t
        } else {
            self.read_projected_place(field_place, field_ty, None, span)
        };

        if flattens_optional {
            self.b
                .assign(out, Rvalue::Use(Operand::move_local(field_tmp)), span);
        } else {
            self.b.assign(
                out,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum {
                        enum_id: res_eid,
                        tag: OPT_SOME_TAG,
                    },
                    operands: vec![Operand::move_local(field_tmp)],
                },
                span,
            );
        }
        self.b.goto(bb_join, span);

        self.b.switch_to_block(bb_join);
        Operand::move_local(out)
    }

    fn lower_optional_chain_tuple_index(
        &mut self,
        receiver: &HirExpr,
        index: u32,
        flattens_optional: bool,
        expr_ty: &Ty,
        span: Span,
    ) -> Operand {
        self.lower_optional_chain_field(
            receiver,
            index as usize,
            "",
            false,
            false,
            flattens_optional,
            expr_ty,
            span,
        )
    }

    fn lower_optional_chain_call(
        &mut self,
        receiver: &HirExpr,
        target: &CallTarget,
        args: &[HirExpr],
        flattens_optional: bool,
        expr_ty: &Ty,
        span: Span,
    ) -> Operand {
        let opt_op = self.lower_expr(receiver);
        if !self.is_live() {
            return Operand::const_void();
        }
        let opt_mty = self.lower_ty(&receiver.ty);
        let opt_tmp = self.b.new_temp(opt_mty, Some("opt_call_recv".into()), span);
        self.b.assign(opt_tmp, Rvalue::Use(opt_op), span);

        let discr = self.b.new_temp(MirType::i64(), None, span);
        self.b
            .assign(discr, Rvalue::Discriminant(Place::local(opt_tmp)), span);

        let res_resolved = self.resolve_ty(expr_ty);
        let res_mty = self.ctx.lower_ty(&res_resolved);
        let res_eid = match res_mty {
            MirType::Enum(eid) => eid,
            _ => return Operand::const_void(),
        };
        let out = self.b.new_temp(res_mty, Some("opt_call_res".into()), span);

        let bb_some = self.b.new_block();
        let bb_none = self.b.new_block();
        let bb_join = self.b.new_block();

        self.b.switch_int(
            Operand::move_local(discr),
            vec![(i128::from(OPT_SOME_TAG), bb_some)],
            bb_none,
            span,
        );

        // On `.none`: skip argument evaluation and member call completely!
        self.b.switch_to_block(bb_none);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Enum {
                    enum_id: res_eid,
                    tag: OPT_NONE_TAG,
                },
                operands: Vec::new(),
            },
            span,
        );
        self.b.goto(bb_join, span);

        // On `.some(val)`: unwrap receiver, evaluate args, invoke call, wrap/flatten result.
        self.b.switch_to_block(bb_some);
        let inner_rec_ty = match self.resolve_ty(&receiver.ty) {
            Ty::Optional(inner) => *inner,
            other => other,
        };
        let inner_rec_mty = self.ctx.lower_ty(&inner_rec_ty);
        let unwrapped = self.read_projected_place(
            Place::local(opt_tmp).variant_payload(OPT_SOME_TAG, 0),
            inner_rec_mty,
            None,
            span,
        );

        let call_ret_ty = if flattens_optional {
            res_resolved.clone()
        } else {
            match &res_resolved {
                Ty::Optional(inner) => (**inner).clone(),
                other => other.clone(),
            }
        };

        let call_res = self.lower_call_with_eval_receiver(
            Some((Operand::move_local(unwrapped), inner_rec_ty)),
            None,
            target,
            args,
            &call_ret_ty,
            span,
        );
        if self.is_live() {
            if flattens_optional {
                self.b.assign(out, Rvalue::Use(call_res), span);
            } else {
                self.b.assign(
                    out,
                    Rvalue::Aggregate {
                        kind: AggregateKind::Enum {
                            enum_id: res_eid,
                            tag: OPT_SOME_TAG,
                        },
                        operands: vec![call_res],
                    },
                    span,
                );
            }
            self.b.goto(bb_join, span);
        }

        self.b.switch_to_block(bb_join);
        Operand::move_local(out)
    }

    fn lower_index_expr(
        &mut self,
        receiver: &HirExpr,
        index: &HirExpr,
        is_dict: bool,
        expr_ty: &Ty,
        span: Span,
    ) -> Operand {
        let rec_op = self.lower_expr(receiver);
        if !self.is_live() {
            return Operand::const_void();
        }
        let idx_op = self.lower_expr(index);
        if !self.is_live() {
            return Operand::const_void();
        }
        let rec_ty = self.resolve_ty(&receiver.ty);
        let out_mty = self.lower_ty(expr_ty);

        // `str.utf8[i]` -> byte access via `rt_string_bytes_ptr` / bounds check.
        if let Ty::Opaque { def, .. } = &rec_ty
            && *def == WellKnown::Utf8View.def_id()
        {
            let view_mty = self.ctx.lower_ty(&rec_ty);
            let view_tmp = self.b.new_temp(view_mty, None, span);
            self.b.assign(view_tmp, Rvalue::Use(rec_op), span);
            let len = self.b.new_temp(MirType::i64(), None, span);
            self.emit_runtime_call(
                symbols::RT_STRING_BYTE_LEN,
                vec![Operand::Copy(Place::local(view_tmp).field(0))],
                Some(Place::local(len)),
                span,
            );
            let idx_tmp = self.b.new_temp(MirType::i64(), None, span);
            self.b.assign(idx_tmp, Rvalue::Use(idx_op), span);
            let in_bounds = self.b.new_temp(MirType::Bool, None, span);
            self.b.assign(
                in_bounds,
                Rvalue::BinaryOp {
                    op: BinaryOp::Lt,
                    lhs: Operand::copy_local(idx_tmp),
                    rhs: Operand::move_local(len),
                },
                span,
            );
            let bb_ok = self.b.new_block();
            let bb_oob = self.b.new_block();
            self.b.switch_int(
                Operand::move_local(in_bounds),
                vec![(1, bb_ok)],
                bb_oob,
                span,
            );
            self.b.switch_to_block(bb_oob);
            self.b.trap(TrapReason::IndexOutOfBounds, span);
            self.b.switch_to_block(bb_ok);
            let ptr = self.b.new_temp(MirType::RawPtr, None, span);
            self.emit_runtime_call(
                symbols::RT_STRING_BYTES_PTR,
                vec![Operand::Copy(Place::local(view_tmp).field(0))],
                Some(Place::local(ptr)),
                span,
            );
            let byte_out = self.b.new_temp(out_mty.clone(), None, span);
            self.b.assign(
                byte_out,
                Rvalue::Use(self.ctx.default_const_operand(&out_mty)),
                span,
            );
            return Operand::move_local(byte_out);
        }

        if is_dict {
            // `dict[k] -> V?`: call `rt_dict_get` and wrap/return Optional.
            let out = self.b.new_temp(out_mty, Some("dict_get".into()), span);
            self.emit_runtime_call(
                symbols::RT_DICT_GET,
                vec![rec_op, idx_op],
                Some(Place::local(out)),
                span,
            );
            return Operand::move_local(out);
        }

        // Array indexing via `Place::index` (bounds-checked by Cranelift lowering!).
        let rec_mty = self.ctx.lower_ty(&rec_ty);
        let rec_tmp = self.b.new_temp(rec_mty, Some("arr_idx_base".into()), span);
        self.b.assign(rec_tmp, Rvalue::Use(rec_op), span);
        let idx_mty = self.lower_ty(&index.ty);
        let idx_tmp = self.b.new_temp(idx_mty, Some("arr_idx".into()), span);
        self.b.assign(idx_tmp, Rvalue::Use(idx_op), span);
        let out = self.b.new_temp(out_mty, Some("arr_elem".into()), span);
        self.b.assign(
            out,
            Rvalue::Use(Operand::Copy(Place::local(rec_tmp).index(idx_tmp))),
            span,
        );
        Operand::move_local(out)
    }

    /// Lowers postfix `?` on `Result<T, E>`: branches on discriminant, returns `T` on `.ok`,
    /// propagates `.err(e)` through cleanup/return on `.err`!
    fn lower_propagate_expr(&mut self, inner: &HirExpr, ok_ty: &Ty, span: Span) -> Operand {
        let res_op = self.lower_expr(inner);
        if !self.is_live() {
            return Operand::const_void();
        }
        let res_resolved = self.resolve_ty(&inner.ty);
        let res_mty = self.ctx.lower_ty(&res_resolved);
        let res_tmp = self.b.new_temp(res_mty, Some("try_res".into()), span);
        self.b.assign(res_tmp, Rvalue::Use(res_op), span);

        let discr = self
            .b
            .new_temp(MirType::i64(), Some("try_tag".into()), span);
        self.b
            .assign(discr, Rvalue::Discriminant(Place::local(res_tmp)), span);

        let bb_ok = self.b.new_block();
        let bb_err = self.b.new_block();

        self.b.switch_int(
            Operand::move_local(discr),
            vec![(i128::from(RES_OK_TAG), bb_ok)],
            bb_err,
            span,
        );

        // `.err(e)` path: extract error payload and propagate out of function/scoped!
        self.b.switch_to_block(bb_err);
        let err_ty = match &res_resolved {
            Ty::Result { err, .. } => (**err).clone(),
            _ => Ty::Void,
        };
        let err_mty = self.ctx.lower_ty(&err_ty);
        let err_val = self.b.new_temp(err_mty, Some("try_err".into()), span);
        self.b.assign(
            err_val,
            Rvalue::Use(Operand::Copy(
                Place::local(res_tmp).variant_payload(RES_ERR_TAG, 0),
            )),
            span,
        );
        self.emit_propagate_result_err(Operand::move_local(err_val), span);

        // `.ok(v)` path: unwrap success payload and continue!
        self.b.switch_to_block(bb_ok);
        let ok_mty = self.lower_ty(ok_ty);
        if ok_mty.is_void() {
            return Operand::const_void();
        }
        let ok_val = self.read_projected_place(
            Place::local(res_tmp).variant_payload(RES_OK_TAG, 0),
            ok_mty,
            Some("try_ok".into()),
            span,
        );
        Operand::move_local(ok_val)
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

        let discr = self.b.new_temp(MirType::i64(), None, span);
        self.b
            .assign(discr, Rvalue::Discriminant(Place::local(opt_tmp)), span);

        let bb_some = self.b.new_block();
        let bb_none = self.b.new_block();
        self.b.switch_int(
            Operand::move_local(discr),
            vec![(i128::from(OPT_SOME_TAG), bb_some)],
            bb_none,
            span,
        );

        self.b.switch_to_block(bb_none);
        self.b
            .trap(TrapReason::Custom("force unwrap of nil".to_string()), span);

        self.b.switch_to_block(bb_some);
        let out_mty = self.lower_ty(out_ty);
        if out_mty.is_void() {
            return Operand::const_void();
        }
        let out = self.read_projected_place(
            Place::local(opt_tmp).variant_payload(OPT_SOME_TAG, 0),
            out_mty,
            Some("unwrapped".into()),
            span,
        );
        Operand::move_local(out)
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
            self.b.goto(bb_join, then_branch.span);
            any_reaches_join = true;
        }

        self.b.switch_to_block(bb_else);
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
        // 1. Check for indirect call through a `FuncRef` to `WellKnown::Scoped` / `WellKnown::ScopedAcquire`!
        if matches!(target, CallTarget::Indirect)
            && let Some(c) = callee
            && let HirExprKind::FuncRef { def_id, .. } = c.kind
            && let Some(wk) = WellKnown::from_def_id(def_id)
            && matches!(wk, WellKnown::Scoped | WellKnown::ScopedAcquire)
        {
            return self.lower_well_known_call(wk, None, args, &[], ret_ty, span);
        }

        // 2. Check direct well-known prelude/stdlib function or method before evaluating args
        //    (so `scoped`, `withScope`, `Mutex.withLock`, `tasks.withTimeout`, etc. can inline closures!).
        if let CallTarget::Direct { def_id, type_args } = target {
            if let Some(wk) = WellKnown::from_def_id(*def_id)
                && self.is_handled_well_known(wk)
            {
                let targs: Vec<Ty> = type_args.iter().map(|t| self.resolve_ty(t)).collect();
                return self.lower_well_known_call(wk, receiver, args, &targs, ret_ty, span);
            }
            // Also check stdlib/prelude built-in functions/methods without a user HIR body!
            if !self.ctx.functions.contains_key(def_id) {
                let name = self.ctx.package.def_name(*def_id);
                let targs: Vec<Ty> = type_args.iter().map(|t| self.resolve_ty(t)).collect();
                return self
                    .lower_builtin_by_name(&name, *def_id, receiver, args, &targs, ret_ty, span);
            }
        }

        // 3. Struct `copy(...)`: evaluate receiver snapshot FIRST, then args left-to-right!
        if let CallTarget::StructCopy {
            struct_def,
            supplied_fields,
        } = target
        {
            let Some(rec_expr) = receiver else {
                return self.internal_error_operand("StructCopy missing receiver", ret_ty, span);
            };
            return self.lower_struct_copy(
                rec_expr,
                *struct_def,
                supplied_fields,
                args,
                ret_ty,
                span,
            );
        }

        // 4. Struct / Class synthesized memberwise constructor.
        if let CallTarget::StructInit {
            struct_def,
            type_args,
        } = target
        {
            return self.lower_struct_init(*struct_def, type_args, args, ret_ty, span);
        }
        if let CallTarget::ClassInit {
            class_def,
            type_args,
        } = target
        {
            return self.lower_class_init(*class_def, type_args, args, ret_ty, span);
        }

        // 5. Enum variant constructor.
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

        // 6. Evaluate receiver (if any) left-to-right, then dispatch!
        let eval_rec = if let Some(r) = receiver {
            let op = self.lower_expr(r);
            if !self.is_live() {
                return Operand::const_void();
            }
            let rty = self.resolve_ty(&r.ty);
            Some((op, rty))
        } else {
            None
        };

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
            CallTarget::Direct { def_id, type_args } => {
                // Check well-known method calls coming through optional chaining `opt?.method(...)`.
                if let Some(wk) = WellKnown::from_def_id(*def_id)
                    && self.is_handled_well_known(wk)
                {
                    let targs: Vec<Ty> = type_args.iter().map(|t| self.resolve_ty(t)).collect();
                    return self
                        .lower_well_known_call_with_rec(wk, eval_rec, args, &targs, ret_ty, span);
                }
                let targs: Vec<Ty> = type_args.iter().map(|t| self.resolve_ty(t)).collect();
                let mut call_args = Vec::with_capacity(args.len() + 1);
                let owner_ty = if let Some((rop, rty)) = eval_rec {
                    call_args.push(rop);
                    Some(rty)
                } else if let Some(hf) = self.ctx.functions.get(def_id).copied() {
                    hf.owner_ty.as_ref().map(|ot| {
                        let mut call_subst = self.subst.clone();
                        let resolved_ret = self.resolve_ty(ret_ty);
                        super::types::unify_pattern(&hf.ret_ty, &resolved_ret, &mut call_subst);
                        for (p, a) in hf.params.iter().zip(args.iter()) {
                            let ra = self.resolve_ty(&a.ty);
                            super::types::unify_pattern(&p.ty, &ra, &mut call_subst);
                        }
                        if let Some(imp) = self.ctx.func_owner_impl.get(def_id).copied() {
                            for (gp, ta) in imp.generics.iter().zip(targs.iter()) {
                                call_subst.entry(gp.id).or_insert_with(|| ta.clone());
                            }
                        }
                        self.ctx.resolve_ty(ot, &call_subst, self.self_ty.as_ref())
                    })
                } else {
                    None
                };
                let expected_param_tys: Vec<Ty> = self
                    .ctx
                    .functions
                    .get(def_id)
                    .map(|hf| hf.params.iter().map(|p| p.ty.clone()).collect())
                    .unwrap_or_default();
                for (ai, a) in args.iter().enumerate() {
                    let op = self.lower_expr(a);
                    if !self.is_live() {
                        return Operand::const_void();
                    }
                    let op = if let Some(exp_ty) = expected_param_tys.get(ai) {
                        self.coerce_to_expected(op, &a.ty, exp_ty, a.span)
                    } else {
                        op
                    };
                    call_args.push(op);
                }
                // Fill omitted default arguments if callee has more params than supplied args.
                self.fill_default_fn_args(*def_id, &mut call_args, span);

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
                type_args,
                ..
            }
            | CallTarget::GenericTrait {
                trait_def,
                method_def,
                type_args,
            } => {
                let mut targs: Vec<Ty> = type_args.iter().map(|t| self.resolve_ty(t)).collect();
                let mut call_args = Vec::with_capacity(args.len() + 1);
                let concrete_self = if let Some((rop, rty)) = eval_rec {
                    call_args.push(rop);
                    rty
                } else {
                    // Static trait call (e.g. `T.decode(from:)` or `T.defaultValue()`)!
                    // Extract `Self` from the return type (`Result<Self, DecodeError>` or `Self`) or type_args.
                    let resolved_ret = self.resolve_ty(ret_ty);
                    match &resolved_ret {
                        Ty::Result { ok, .. } if *trait_def == WellKnown::Decode.def_id() => {
                            (**ok).clone()
                        }
                        other => targs.first().cloned().unwrap_or_else(|| other.clone()),
                    }
                };
                // Infer missing generic method type arguments for codec trait calls.
                if targs.is_empty() {
                    let resolved_ret = self.resolve_ty(ret_ty);
                    if (*trait_def == WellKnown::Encode.def_id()
                        || *trait_def == WellKnown::Decode.def_id())
                        && let Some(arg0) = args.first()
                    {
                        targs.push(self.resolve_ty(&arg0.ty));
                    } else if *method_def == WellKnown::EncoderFieldMethod.def_id()
                        && let Some(arg1) = args.get(1)
                    {
                        targs.push(self.resolve_ty(&arg1.ty));
                    } else if *method_def == WellKnown::RecordDecoderFieldMethod.def_id() {
                        if let Ty::Result { ok, .. } = &resolved_ret
                            && let Ty::Enum { def, args: ea, .. } = ok.as_ref()
                            && *def == WellKnown::Field.def_id()
                            && let Some(inner) = ea.first()
                        {
                            targs.push(inner.clone());
                        }
                    } else if *method_def == WellKnown::RecordDecoderRequiredMethod.def_id() {
                        if let Ty::Result { ok, .. } = &resolved_ret {
                            targs.push((**ok).clone());
                        }
                    } else if *method_def == WellKnown::DecoderOptionalMethod.def_id()
                        && let Ty::Result { ok, .. } = &resolved_ret
                        && let Ty::Optional(inner) = ok.as_ref()
                    {
                        targs.push((**inner).clone());
                    }
                }
                let expected_param_tys: Vec<Ty> = self
                    .ctx
                    .functions
                    .get(method_def)
                    .map(|hf| hf.params.iter().map(|p| p.ty.clone()).collect())
                    .unwrap_or_default();
                for (ai, a) in args.iter().enumerate() {
                    let op = self.lower_expr(a);
                    if !self.is_live() {
                        return Operand::const_void();
                    }
                    let op = if let Some(exp_ty) = expected_param_tys.get(ai) {
                        self.coerce_to_expected(op, &a.ty, exp_ty, a.span)
                    } else {
                        op
                    };
                    call_args.push(op);
                }

                // Check built-in trait methods on primitives/String/codecs (`Display.description`, `Equatable.equals`, `Encoder.*`, `Decoder.*`).
                if let Some(res) = self.try_lower_builtin_trait_call(
                    *trait_def,
                    *method_def,
                    &concrete_self,
                    &targs,
                    &call_args,
                    ret_ty,
                    span,
                ) {
                    return res;
                }

                if let Some(fid) = self.ctx.resolve_trait_method_func(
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
                    let ret_mty = self.lower_ty(ret_ty);
                    self.ctx.default_const_operand(&ret_mty)
                }
            }

            CallTarget::ExistentialWitness {
                trait_def,
                method_def,
                witness_slot,
            } => {
                let mut call_args = Vec::with_capacity(args.len() + 1);
                if let Some((rop, _)) = eval_rec {
                    call_args.push(rop);
                }
                let expected_param_tys: Vec<Ty> = self
                    .ctx
                    .functions
                    .get(method_def)
                    .map(|hf| hf.params.iter().map(|p| p.ty.clone()).collect())
                    .unwrap_or_default();
                for (ai, a) in args.iter().enumerate() {
                    let op = self.lower_expr(a);
                    if !self.is_live() {
                        return Operand::const_void();
                    }
                    let op = if let Some(exp_ty) = expected_param_tys.get(ai) {
                        self.coerce_to_expected(op, &a.ty, exp_ty, a.span)
                    } else {
                        op
                    };
                    call_args.push(op);
                }
                // Find any matching witness table for this trait (or synthesize a placeholder table if needed).
                let table = self
                    .ctx
                    .module
                    .witness_tables
                    .iter()
                    .find(|wt| wt.trait_id.raw() == trait_def.raw())
                    .map(|wt| wt.id)
                    .unwrap_or_else(|| self.ctx.ensure_witness_table(*trait_def, &Ty::Void));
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
                    MirCallee::Witness {
                        table,
                        slot: *witness_slot,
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

            CallTarget::Indirect => {
                let Some(callee_expr) = callee else {
                    // Built-in numeric conversions (`Int(x)`, `UInt8(exactly: x)`, `Float64(x)`)
                    // arrive from `finch-sema` as `CallTarget::Indirect` with `callee: None`.
                    return self.lower_builtin_by_name(
                        "",
                        DefId::new(0),
                        None,
                        args,
                        &[],
                        ret_ty,
                        span,
                    );
                };
                let callee_op = self.lower_expr(callee_expr);
                if !self.is_live() {
                    return Operand::const_void();
                }
                let callee_mty = self.lower_ty(&callee_expr.ty);
                let callee_local =
                    self.b
                        .new_temp(callee_mty, Some("callee".into()), callee_expr.span);
                self.b
                    .assign(callee_local, Rvalue::Use(callee_op), callee_expr.span);

                let mut call_args = Vec::with_capacity(args.len());
                let expected_param_tys: Vec<Ty> = match self.resolve_ty(&callee_expr.ty) {
                    Ty::Fn { params, .. } => params,
                    _ => Vec::new(),
                };
                for (ai, a) in args.iter().enumerate() {
                    let op = self.lower_expr(a);
                    if !self.is_live() {
                        return Operand::const_void();
                    }
                    let op = if let Some(exp_ty) = expected_param_tys.get(ai) {
                        self.coerce_to_expected(op, &a.ty, exp_ty, a.span)
                    } else {
                        op
                    };
                    call_args.push(op);
                }

                let ret_mty = self.lower_ty(ret_ty);
                let dest = if ret_mty.is_void() {
                    None
                } else {
                    Some(self.b.new_temp(ret_mty, Some("ind_res".into()), span))
                };
                let bb_ok = self.b.new_block();
                let bb_cancel = if self.b.func().is_cancellable {
                    self.make_cancel_block(span)
                } else {
                    // All lowered closures use ThreeExit ABI; inside non-cancellable
                    // contexts (`Drop.drop`) cancellation is masked so the cancel edge traps.
                    let saved = self.b.current_block();
                    let bb_unreach = self.b.new_block();
                    self.b.switch_to_block(bb_unreach);
                    self.b.trap(TrapReason::Unreachable, span);
                    self.b.switch_to_block(saved);
                    bb_unreach
                };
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
                dest.map_or_else(Operand::const_void, Operand::move_local)
            }

            CallTarget::ExternalFfi {
                c_symbol,
                is_blocking,
                ..
            } => self.lower_external_ffi_call(eval_rec, c_symbol, *is_blocking, args, ret_ty, span),

            CallTarget::StructInit {
                struct_def,
                type_args,
            } => self.lower_struct_init(*struct_def, type_args, args, ret_ty, span),

            CallTarget::ClassInit {
                class_def,
                type_args,
            } => self.lower_class_init(*class_def, type_args, args, ret_ty, span),

            CallTarget::StructCopy { .. } | CallTarget::EnumVariant { .. } | CallTarget::Error => {
                let mty = self.lower_ty(ret_ty);
                self.ctx.default_const_operand(&mty)
            }
        }
    }

    /// Lowers synthesized struct `copy(...)`:
    /// 1. Evaluates receiver into a snapshot local FIRST (so `p = p.copy(x: p.y, y: p.x)` reads the pre-mutation snapshot!).
    /// 2. Evaluates all supplied field arguments left-to-right into temporaries.
    /// 3. Constructs `AggregateKind::Struct` moving supplied temporaries and copying omitted fields (including private fields!) from snapshot.
    fn lower_struct_copy(
        &mut self,
        receiver: &HirExpr,
        struct_def: DefId,
        supplied_fields: &[usize],
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let rec_op = self.lower_expr(receiver);
        if !self.is_live() {
            return Operand::const_void();
        }
        let resolved_ret = self.resolve_ty(ret_ty);
        let st_args = match &resolved_ret {
            Ty::Struct { args, .. } => args.clone(),
            _ => Vec::new(),
        };
        let sid = self.ctx.ensure_struct(struct_def, &st_args);
        let snapshot = self.b.new_temp(
            MirType::Struct(sid),
            Some("copy_snap".into()),
            receiver.span,
        );
        self.b.assign(snapshot, Rvalue::Use(rec_op), receiver.span);

        // Evaluate supplied args left-to-right into temporaries.
        let mut supplied_map: std::collections::HashMap<usize, LocalId> =
            std::collections::HashMap::new();
        for (&fidx, arg_expr) in supplied_fields.iter().zip(args.iter()) {
            let op = self.lower_expr(arg_expr);
            if !self.is_live() {
                return Operand::const_void();
            }
            let amty = self.lower_ty(&arg_expr.ty);
            let atmp = self.b.new_temp(amty, None, arg_expr.span);
            self.b.assign(atmp, Rvalue::Use(op), arg_expr.span);
            supplied_map.insert(fidx, atmp);
        }

        let field_count = self
            .ctx
            .module
            .struct_def(sid)
            .map_or(0, |sd| sd.fields.len());
        let mut operands = Vec::with_capacity(field_count);
        for fidx in 0..field_count {
            if let Some(&atmp) = supplied_map.get(&fidx) {
                operands.push(Operand::move_local(atmp));
            } else {
                operands.push(Operand::Copy(Place::local(snapshot).field(fidx)));
            }
        }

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
        Operand::move_local(out)
    }

    fn lower_struct_init(
        &mut self,
        struct_def: DefId,
        type_args: &[Ty],
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let resolved_targs: Vec<Ty> = if type_args.is_empty() {
            match self.resolve_ty(ret_ty) {
                Ty::Struct { args, .. } => args,
                _ => Vec::new(),
            }
        } else {
            type_args.iter().map(|t| self.resolve_ty(t)).collect()
        };
        let sid = self.ctx.ensure_struct(struct_def, &resolved_targs);
        let fields_meta: Vec<MemberwiseFieldMeta> =
            if let Some(hs) = self.ctx.structs.get(&struct_def).copied() {
                let mut subst = self.subst.clone();
                for (gp, ta) in hs.generics.iter().zip(resolved_targs.iter()) {
                    subst.insert(gp.id, ta.clone());
                }
                let self_ty = Ty::Struct {
                    def: struct_def,
                    args: resolved_targs.clone(),
                };
                hs.fields
                    .iter()
                    .map(|f| {
                        let ft = self.ctx.resolve_ty(&f.ty, &subst, Some(&self_ty));
                        let mty = self.ctx.lower_ty(&ft);
                        (
                            mty,
                            f.has_default,
                            f.default_const.clone(),
                            f.default_expr.clone(),
                            f.span,
                        )
                    })
                    .collect()
            } else {
                Vec::new()
            };

        let ops = self.eval_memberwise_fields(&fields_meta, args, span);
        if !self.is_live() {
            return Operand::const_void();
        }
        let out = self
            .b
            .new_temp(MirType::Struct(sid), Some("struct_init".into()), span);
        self.b.assign(
            out,
            Rvalue::Aggregate {
                kind: AggregateKind::Struct(sid),
                operands: ops,
            },
            span,
        );
        Operand::move_local(out)
    }

    fn lower_class_init(
        &mut self,
        class_def: DefId,
        type_args: &[Ty],
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let resolved_targs: Vec<Ty> = if type_args.is_empty() {
            match self.resolve_ty(ret_ty) {
                Ty::Class { args, .. } => args,
                _ => Vec::new(),
            }
        } else {
            type_args.iter().map(|t| self.resolve_ty(t)).collect()
        };
        let cid = self.ctx.ensure_class(class_def, &resolved_targs);
        let fields_meta: Vec<MemberwiseFieldMeta> =
            if let Some(hc) = self.ctx.classes.get(&class_def).copied() {
                let mut subst = self.subst.clone();
                for (gp, ta) in hc.generics.iter().zip(resolved_targs.iter()) {
                    subst.insert(gp.id, ta.clone());
                }
                let self_ty = Ty::Class {
                    def: class_def,
                    args: resolved_targs.clone(),
                };
                hc.fields
                    .iter()
                    .map(|f| {
                        let ft = self.ctx.resolve_ty(&f.ty, &subst, Some(&self_ty));
                        let mty = self.ctx.lower_ty(&ft);
                        (
                            mty,
                            f.has_default,
                            f.default_const.clone(),
                            f.default_expr.clone(),
                            f.span,
                        )
                    })
                    .collect()
            } else {
                Vec::new()
            };

        let ops = self.eval_memberwise_fields(&fields_meta, args, span);
        if !self.is_live() {
            return Operand::const_void();
        }
        let out = self
            .b
            .new_temp(MirType::Class(cid), Some("class_init".into()), span);
        self.b.assign(
            out,
            Rvalue::AllocClass {
                class_id: cid,
                fields: ops,
            },
            span,
        );
        Operand::move_local(out)
    }

    fn eval_memberwise_fields(
        &mut self,
        fields_meta: &[MemberwiseFieldMeta],
        args: &[HirExpr],
        span: Span,
    ) -> Vec<Operand> {
        // Evaluate supplied arguments left-to-right first.
        let mut eval_args = Vec::with_capacity(args.len());
        let mut eval_tys = Vec::with_capacity(args.len());
        for a in args {
            let op = self.lower_expr(a);
            if !self.is_live() {
                return Vec::new();
            }
            let amty = self.lower_ty(&a.ty);
            let tmp = self.b.new_temp(amty.clone(), None, a.span);
            self.b.assign(tmp, Rvalue::Use(op), a.span);
            eval_args.push(tmp);
            eval_tys.push(amty);
        }

        let mut ops = Vec::with_capacity(fields_meta.len());
        if eval_args.len() == fields_meta.len() {
            for tmp in eval_args {
                ops.push(Operand::move_local(tmp));
            }
            return ops;
        }

        // Match supplied arguments against fields, filling omitted fields with their defaults.
        let mut ai = 0usize;
        let mut remaining_required = fields_meta.iter().filter(|f| !f.1).count();
        for (mty, has_default, dconst, dexpr, fspan) in fields_meta {
            let remaining_args = eval_args.len() - ai;
            let use_arg = if ai < eval_args.len() {
                if !*has_default {
                    true
                } else {
                    remaining_args > remaining_required && eval_tys[ai] == *mty
                }
            } else {
                false
            };

            if !*has_default {
                remaining_required = remaining_required.saturating_sub(1);
            }

            if use_arg {
                ops.push(Operand::move_local(eval_args[ai]));
                ai += 1;
            } else if let Some(de) = dexpr {
                let op = self.lower_expr(de);
                ops.push(op);
            } else if let Some(cv) = dconst {
                ops.push(self.ctx.lower_const_value(cv, mty));
            } else {
                let _ = (fspan, span);
                ops.push(self.ctx.default_const_operand(mty));
            }
        }
        ops
    }

    fn fill_default_fn_args(&mut self, def_id: DefId, call_args: &mut Vec<Operand>, span: Span) {
        let Some(hf) = self.ctx.functions.get(&def_id).copied() else {
            return;
        };
        let has_self =
            hf.owner_ty.is_some() && !hf.is_static && hf.kind != finch_sema::FuncKind::Init;
        let expected_total = hf.params.len() + usize::from(has_self);
        while call_args.len() < expected_total {
            let param_idx = call_args.len().saturating_sub(usize::from(has_self));
            if let Some(p) = hf.params.get(param_idx) {
                let pty = self.resolve_ty(&p.ty);
                let pmty = self.ctx.lower_ty(&pty);
                let op = if let Some(cv) = &p.default_const {
                    self.ctx.lower_const_value(cv, &pmty)
                } else {
                    self.ctx.default_const_operand(&pmty)
                };
                call_args.push(op);
            } else {
                let _ = span;
                break;
            }
        }
    }

    /// Lowers an external Rust FFI call with buffer borrow pinning and optional blocking pool bridge.
    fn lower_external_ffi_call(
        &mut self,
        eval_rec: Option<(Operand, Ty)>,
        c_symbol: &str,
        is_blocking: bool,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Operand {
        let mut eval_args = Vec::with_capacity(args.len() + usize::from(eval_rec.is_some()));
        let mut pinned_bufs = Vec::new();
        if let Some((rec_op, rec_ty)) = eval_rec {
            let rec_mty = self.ctx.lower_ty(&rec_ty);
            let rec_tmp = self
                .b
                .new_temp(rec_mty.clone(), Some("ffi_self".into()), span);
            self.b.assign(rec_tmp, Rvalue::Use(rec_op), span);
            if matches!(rec_mty, MirType::String | MirType::Array(_)) {
                self.emit_runtime_call(
                    symbols::RT_BUFFER_BORROW_PIN,
                    vec![Operand::copy_local(rec_tmp)],
                    None,
                    span,
                );
                pinned_bufs.push(rec_tmp);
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
                self.emit_runtime_call(
                    symbols::RT_BUFFER_BORROW_PIN,
                    vec![Operand::copy_local(tmp)],
                    None,
                    a.span,
                );
                pinned_bufs.push(tmp);
            }
            eval_args.push(Operand::copy_local(tmp));
        }

        let ret_mty = self.lower_ty(ret_ty);
        let dest = if ret_mty.is_void() {
            None
        } else {
            Some(self.b.new_temp(ret_mty, Some("ffi_res".into()), span))
        };

        let bb_after = self.b.new_block();
        let callee = if is_blocking {
            // Blocking FFI calls route through `rt_ffi_call_blocking` or `Foreign` symbol.
            MirCallee::foreign(c_symbol)
        } else {
            MirCallee::foreign(c_symbol)
        };
        self.b.call(
            callee,
            eval_args,
            dest.map(Place::local),
            bb_after,
            None,
            None,
            false,
            span,
        );
        self.b.switch_to_block(bb_after);

        for buf in pinned_bufs.into_iter().rev() {
            self.emit_runtime_call(
                symbols::RT_BUFFER_BORROW_UNPIN,
                vec![Operand::copy_local(buf)],
                None,
                span,
            );
        }

        dest.map_or_else(Operand::const_void, Operand::move_local)
    }

    /// Emits `rt_assert_fail` / `rt_precondition_fail` call with UTF-8 diagnostic message.
    pub fn emit_assert_fail_call(&mut self, symbol: &str, msg: String, span: Span) {
        let msg_tmp = self.b.new_temp(MirType::String, None, span);
        self.b
            .assign(msg_tmp, Rvalue::Use(Operand::const_str(msg)), span);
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
