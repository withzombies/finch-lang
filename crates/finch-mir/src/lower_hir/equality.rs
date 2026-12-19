//! Equality and ordering of standard value types. Inspect an enum payload
//! only after both tags agree. Snapshot only the left side of unordered
//! collections and look up its keys in the right side.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::{Ty, WellKnown};

use super::LowerCtx;
use super::fn_lower::FnLowerer;
use super::types::{OPT_SOME_TAG, ORDER_EQUAL_TAG, ORDER_GREATER_TAG, ORDER_LESS_TAG};
use crate::builder::MirBuilder;
use crate::ir::{
    AggregateKind, BinaryOp, BlockId, LocalId, MirCallee, MirType, Operand, Place, Rvalue,
};

impl FnLowerer<'_, '_> {
    /// Both `==` and `Equatable.equals` can reach user code through a nested
    /// value. Keep their snapshots and cancellation cleanup identical.
    pub(super) fn lower_value_equality(
        &mut self,
        ty: &Ty,
        (lhs, lhs_span): (Operand, Span),
        (rhs, rhs_span): (Operand, Span),
        span: Span,
    ) -> LocalId {
        let mty = self.ctx.lower_ty(ty);
        let left = self.b.new_temp(mty.clone(), None, lhs_span);
        let right = self.b.new_temp(mty.clone(), None, rhs_span);
        self.b.assign(left, Rvalue::Use(lhs), lhs_span);
        self.b.assign(right, Rvalue::Use(rhs), rhs_span);
        let cancel = (!self.cleanup_stack.is_empty()).then(|| self.make_cancel_block(span));
        let eq = self.ctx.emit_value_equals(
            &mut self.b,
            Place::local(left),
            Place::local(right),
            ty,
            cancel,
            span,
        );
        self.release_snapshot(left, &mty, span);
        self.release_snapshot(right, &mty, span);
        eq
    }

    /// Collection order is total, including NaNs. Relational operators on
    /// floating-point values retain their ordinary IEEE behavior.
    pub(super) fn ordered_before(
        &mut self,
        ty: &Ty,
        lhs: Operand,
        rhs: Operand,
        span: Span,
    ) -> LocalId {
        if *ty == Ty::Float64
            && let Some(order) = self.builtin_ordering(ty, &lhs, &rhs, span)
        {
            return self.ordering_test(order, BinaryOp::Lt, span);
        }
        self.relation(BinaryOp::Lt, ty, lhs, rhs, span)
    }

    pub(super) fn relation(
        &mut self,
        op: BinaryOp,
        ty: &Ty,
        lhs: Operand,
        rhs: Operand,
        span: Span,
    ) -> LocalId {
        let (left, right) = match ty {
            Ty::Int(_) | Ty::Float64 => (lhs, rhs),
            Ty::String => self.string_order(lhs, rhs, span),
            _ => {
                let Some(method) = self.ctx.resolve_trait_method_func(
                    WellKnown::Comparable.def_id(),
                    WellKnown::ComparableCompareMethod.def_id(),
                    ty,
                    &[],
                ) else {
                    self.emit_internal_error(
                        format!(
                            "missing Comparable implementation for {}",
                            self.ctx.package.display_ty(ty)
                        ),
                        span,
                    );
                    return self.b.new_temp(MirType::Bool, None, span);
                };
                let id = self.ctx.ensure_enum(WellKnown::Ordering.def_id(), &[]);
                let result = self.b.new_temp(MirType::Enum(id), None, span);
                self.emit_direct_call(method, vec![lhs, rhs], Some(Place::local(result)), span);
                return self.ordering_test(result, op, span);
            }
        };
        self.comparison(op, left, right, span)
    }

    fn string_order(&mut self, lhs: Operand, rhs: Operand, span: Span) -> (Operand, Operand) {
        let cmp = call(
            &mut self.b,
            symbols::RT_STRING_CMP,
            vec![lhs, rhs],
            MirType::i32(),
            span,
        );
        (
            Operand::copy_local(cmp),
            self.ctx.default_const_operand(&MirType::i32()),
        )
    }

    fn comparison(&mut self, op: BinaryOp, lhs: Operand, rhs: Operand, span: Span) -> LocalId {
        let test = self.b.new_temp(MirType::Bool, None, span);
        self.b.assign(test, Rvalue::BinaryOp { op, lhs, rhs }, span);
        test
    }

    /// One comparison call suffices for all four tests. In particular,
    /// `a <= b` means the order returned was anything except greater.
    fn ordering_test(&mut self, result: LocalId, op: BinaryOp, span: Span) -> LocalId {
        let tag = self.b.new_temp(MirType::i64(), None, span);
        self.b
            .assign(tag, Rvalue::Discriminant(Place::local(result)), span);
        let test = if matches!(op, BinaryOp::Lt | BinaryOp::Gt) {
            BinaryOp::Eq
        } else {
            BinaryOp::Ne
        };
        let case = if matches!(op, BinaryOp::Lt | BinaryOp::Ge) {
            ORDER_LESS_TAG
        } else {
            ORDER_GREATER_TAG
        };
        self.comparison(
            test,
            Operand::move_local(tag),
            Operand::const_i64(case.into()),
            span,
        )
    }

    /// Compare each operand once. Strings use the signed result of the
    /// runtime's byte comparison. Numeric comparisons keep their own type.
    pub(super) fn builtin_ordering(
        &mut self,
        ty: &Ty,
        lhs: &Operand,
        rhs: &Operand,
        span: Span,
    ) -> Option<LocalId> {
        let (left, right) = match ty {
            Ty::String => self.string_order(lhs.clone(), rhs.clone(), span),
            Ty::Int(_) | Ty::Float64 => {
                let mty = self.ctx.lower_ty(ty);
                let mut snapshot = |value: &Operand| {
                    let id = self.b.new_temp(mty.clone(), None, span);
                    self.b.assign(id, Rvalue::Use(value.clone()), span);
                    Operand::copy_local(id)
                };
                (snapshot(lhs), snapshot(rhs))
            }
            _ => return None,
        };

        let less = self.b.new_block();
        let equal = self.b.new_block();
        let greater = self.b.new_block();
        let check_greater = self.b.new_block();
        let done = self.b.new_block();
        if *ty == Ty::Float64 {
            // A single NaN sorts last. Two NaNs fall through to the same
            // tie as signed zeros, without changing IEEE operator equality.
            let left_nan = Operand::copy_local(self.comparison(
                BinaryOp::Ne,
                left.clone(),
                left.clone(),
                span,
            ));
            let right_nan = Operand::copy_local(self.comparison(
                BinaryOp::Ne,
                right.clone(),
                right.clone(),
                span,
            ));
            let one_nan = Operand::copy_local(self.comparison(
                BinaryOp::Ne,
                left_nan.clone(),
                right_nan.clone(),
                span,
            ));
            let unordered = self.b.new_block();
            let ordered = self.b.new_block();
            self.b
                .switch_int(one_nan, vec![(1, unordered)], ordered, span);
            self.b.switch_to_block(unordered);
            self.b.switch_int(left_nan, vec![(1, greater)], less, span);
            self.b.switch_to_block(ordered);
        }
        let lt =
            Operand::copy_local(self.comparison(BinaryOp::Lt, left.clone(), right.clone(), span));
        self.b.switch_int(lt, vec![(1, less)], check_greater, span);
        self.b.switch_to_block(check_greater);
        let gt =
            Operand::copy_local(self.comparison(BinaryOp::Gt, left.clone(), right.clone(), span));
        self.b.switch_int(gt, vec![(1, greater)], equal, span);

        let enum_id = self.ctx.ensure_enum(WellKnown::Ordering.def_id(), &[]);
        let result = self.b.new_temp(MirType::Enum(enum_id), None, span);
        for (block, tag) in [
            (less, ORDER_LESS_TAG),
            (equal, ORDER_EQUAL_TAG),
            (greater, ORDER_GREATER_TAG),
        ] {
            self.b.switch_to_block(block);
            self.b.assign(
                result,
                Rvalue::Aggregate {
                    kind: AggregateKind::Enum { enum_id, tag },
                    operands: vec![],
                },
                span,
            );
            self.b.goto(done, span);
        }
        self.b.switch_to_block(done);
        Some(result)
    }
}

fn call(b: &mut MirBuilder, symbol: &str, args: Vec<Operand>, ty: MirType, span: Span) -> LocalId {
    let result = b.new_temp(ty, None, span);
    let next = b.new_block();
    b.call(
        MirCallee::runtime(symbol),
        args,
        Some(Place::local(result)),
        next,
        None,
        None,
        false,
        span,
    );
    b.switch_to_block(next);
    result
}

// rt_array_get copies an owned element out. Give it a local so that
// payload projections have a stable address and ARC sees the release on
// every short circuit, loop back edge and cancellation edge.
fn element(b: &mut MirBuilder, array: Place, index: LocalId, ty: MirType, span: Span) -> Place {
    let item = b.new_temp(ty, None, span);
    b.assign(item, Rvalue::Use(Operand::Copy(array.index(index))), span);
    Place::local(item)
}

fn require(b: &mut MirBuilder, value: LocalId, failure: BlockId, span: Span) {
    let yes = b.new_block();
    b.switch_int(Operand::move_local(value), vec![(1, yes)], failure, span);
    b.switch_to_block(yes);
}

fn same(b: &mut MirBuilder, left: LocalId, right: LocalId, failure: BlockId, span: Span) {
    let test = b.new_temp(MirType::Bool, None, span);
    b.assign(
        test,
        Rvalue::BinaryOp {
            op: BinaryOp::Eq,
            lhs: Operand::copy_local(left),
            rhs: Operand::move_local(right),
        },
        span,
    );
    require(b, test, failure, span);
}

impl LowerCtx<'_> {
    /// Emits equality check between two places of semantic type `ty`, returning a `Bool` temp local.
    pub fn emit_value_equals(
        &mut self,
        b: &mut MirBuilder,
        lhs: Place,
        rhs: Place,
        ty: &Ty,
        on_cancel: Option<BlockId>,
        span: Span,
    ) -> LocalId {
        let out = b.new_temp(MirType::Bool, Some("eq".into()), span);
        match ty {
            Ty::Void | Ty::Never => {
                b.assign(out, Rvalue::Use(Operand::const_bool(true)), span);
            }
            _ if ty.has_scalar_equality() => {
                b.assign(
                    out,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Eq,
                        lhs: Operand::Copy(lhs),
                        rhs: Operand::Copy(rhs),
                    },
                    span,
                );
            }
            Ty::String => {
                let bb_after = b.new_block();
                b.call(
                    MirCallee::runtime(symbols::RT_STRING_EQ),
                    vec![Operand::Copy(lhs), Operand::Copy(rhs)],
                    Some(Place::local(out)),
                    bb_after,
                    None,
                    None,
                    false,
                    span,
                );
                b.switch_to_block(bb_after);
            }
            _ => {
                if let Some(eq_fid) = self.resolve_trait_method_func(
                    WellKnown::Equatable.def_id(),
                    WellKnown::EquatableEqualsMethod.def_id(),
                    ty,
                    &[],
                ) {
                    let bb_after = b.new_block();
                    let bb_cancel =
                        on_cancel.or_else(|| b.func().is_cancellable.then(|| b.new_block()));
                    b.call(
                        MirCallee::Direct(eq_fid),
                        vec![Operand::Copy(lhs), Operand::Copy(rhs)],
                        Some(Place::local(out)),
                        bb_after,
                        None,
                        bb_cancel,
                        false,
                        span,
                    );
                    if let Some(bb_cancel) = bb_cancel
                        && on_cancel.is_none()
                    {
                        b.switch_to_block(bb_cancel);
                        b.propagate_cancel(span);
                    }
                    b.switch_to_block(bb_after);
                } else if matches!(
                    ty,
                    Ty::Optional(_)
                        | Ty::Result { .. }
                        | Ty::Array(_)
                        | Ty::Tuple(_)
                        | Ty::Set(_)
                        | Ty::Dict(_, _)
                ) {
                    self.compare_values(b, lhs, rhs, ty, on_cancel, out, span);
                } else {
                    self.emit_internal_error(
                        format!(
                            "missing Equatable implementation for {}",
                            self.package.display_ty(ty)
                        ),
                        span,
                    );
                }
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn compare_values(
        &mut self,
        b: &mut MirBuilder,
        lhs: Place,
        rhs: Place,
        ty: &Ty,
        cancel: Option<BlockId>,
        out: LocalId,
        span: Span,
    ) {
        let no = b.new_block();
        let yes = b.new_block();
        let done = b.new_block();
        match ty {
            Ty::Optional(_) | Ty::Result { .. } | Ty::Enum { .. } => {
                let left = b.new_temp(MirType::i64(), None, span);
                let right = b.new_temp(MirType::i64(), None, span);
                b.assign(left, Rvalue::Discriminant(lhs.clone()), span);
                b.assign(right, Rvalue::Discriminant(rhs.clone()), span);
                same(b, left, right, no, span);
                for arm in self.case_arms(b, ty, left, span) {
                    b.switch_to_block(arm.block);
                    for (index, field) in arm.payload.iter().enumerate() {
                        if matches!(field, Ty::Void | Ty::Never) {
                            continue;
                        }
                        let equal = self.emit_value_equals(
                            b,
                            lhs.clone().variant_payload(arm.case.tag, index),
                            rhs.clone().variant_payload(arm.case.tag, index),
                            field,
                            cancel,
                            span,
                        );
                        require(b, equal, no, span);
                    }
                    b.goto(yes, span);
                }
            }
            Ty::Struct { .. } => {
                for (index, (_, field)) in self.record_fields(ty, span).into_iter().enumerate() {
                    let equal = self.emit_value_equals(
                        b,
                        lhs.clone().field(index),
                        rhs.clone().field(index),
                        &field,
                        cancel,
                        span,
                    );
                    require(b, equal, no, span);
                }
                b.goto(yes, span);
            }
            Ty::Tuple(fields) => {
                for (index, field) in fields.iter().enumerate() {
                    let equal = self.emit_value_equals(
                        b,
                        lhs.clone().field(index),
                        rhs.clone().field(index),
                        &field.ty,
                        cancel,
                        span,
                    );
                    require(b, equal, no, span);
                }
                b.goto(yes, span);
            }
            Ty::Array(item) | Ty::Set(item) | Ty::Dict(item, _) => {
                let len_fn = match ty {
                    Ty::Set(_) => symbols::RT_SET_LEN,
                    Ty::Dict(_, _) => symbols::RT_DICT_LEN,
                    _ => symbols::RT_ARRAY_LEN,
                };
                let len = call(
                    b,
                    len_fn,
                    vec![Operand::Copy(lhs.clone())],
                    MirType::i64(),
                    span,
                );
                let other = call(
                    b,
                    len_fn,
                    vec![Operand::Copy(rhs.clone())],
                    MirType::i64(),
                    span,
                );
                same(b, len, other, no, span);

                let mut snapshot = |name: &str, t: &Ty| {
                    let array = MirType::array(self.lower_ty(t));
                    Place::local(call(b, name, vec![Operand::Copy(lhs.clone())], array, span))
                };
                let (items, values) = match ty {
                    Ty::Set(_) => (snapshot("rt_set_to_array", item), None),
                    Ty::Dict(_, v) => (
                        snapshot("rt_dict_keys_array", item),
                        Some((snapshot("rt_dict_values_array", v), v)),
                    ),
                    _ => (lhs, None),
                };
                let index = b.new_local(MirType::i64(), true, None, span);
                b.assign(index, Rvalue::Use(Operand::const_i64(0)), span);
                let head = b.new_block();
                let body = b.new_block();
                b.goto(head, span);
                b.switch_to_block(head);
                let more = b.new_temp(MirType::Bool, None, span);
                b.assign(
                    more,
                    Rvalue::BinaryOp {
                        op: BinaryOp::Lt,
                        lhs: Operand::copy_local(index),
                        rhs: Operand::copy_local(len),
                    },
                    span,
                );
                b.switch_int(Operand::move_local(more), vec![(1, body)], yes, span);
                b.switch_to_block(body);
                let key = element(b, items, index, self.lower_ty(item), span);
                let equal = if let Some((values, value_ty)) = values {
                    let opt = MirType::Enum(self.ensure_optional_enum(value_ty));
                    let found = call(
                        b,
                        symbols::RT_DICT_GET,
                        vec![Operand::Copy(rhs), Operand::Copy(key)],
                        opt,
                        span,
                    );
                    let tag = b.new_temp(MirType::i64(), None, span);
                    b.assign(tag, Rvalue::Discriminant(Place::local(found)), span);
                    require(b, tag, no, span);
                    let value = element(b, values, index, self.lower_ty(value_ty), span);
                    self.emit_value_equals(
                        b,
                        value,
                        Place::local(found).variant_payload(OPT_SOME_TAG, 0),
                        value_ty,
                        cancel,
                        span,
                    )
                } else if matches!(ty, Ty::Set(_)) {
                    call(
                        b,
                        symbols::RT_SET_CONTAINS,
                        vec![Operand::Copy(rhs), Operand::Copy(key)],
                        MirType::Bool,
                        span,
                    )
                } else {
                    let other = element(b, rhs, index, self.lower_ty(item), span);
                    self.emit_value_equals(b, key, other, item, cancel, span)
                };
                require(b, equal, no, span);
                b.assign(
                    index,
                    Rvalue::BinaryOp {
                        op: BinaryOp::WrapAdd,
                        lhs: Operand::copy_local(index),
                        rhs: Operand::const_i64(1),
                    },
                    span,
                );
                b.goto(head, span);
            }
            _ => {
                self.emit_internal_error("unsupported structural equality", span);
                return;
            }
        }
        b.switch_to_block(yes);
        b.assign(out, Rvalue::Use(Operand::const_bool(true)), span);
        b.goto(done, span);
        b.switch_to_block(no);
        b.assign(out, Rvalue::Use(Operand::const_bool(false)), span);
        b.goto(done, span);
        b.switch_to_block(done);
    }
}
