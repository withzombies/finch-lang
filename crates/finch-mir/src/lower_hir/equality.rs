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
use crate::ir::{BinaryOp, BlockId, LocalId, MirCallee, MirType, Operand, Place, Rvalue};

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
        self.b.set(left, lhs, lhs_span);
        self.b.set(right, rhs, rhs_span);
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
        let cmp =
            self.b
                .runtime_value(symbols::RT_STRING_CMP, vec![lhs, rhs], MirType::i32(), span);
        (
            Operand::copy_local(cmp),
            self.ctx.default_const_operand(&MirType::i32()),
        )
    }

    fn comparison(&mut self, op: BinaryOp, lhs: Operand, rhs: Operand, span: Span) -> LocalId {
        self.b.test(op, lhs, rhs, span)
    }

    /// One comparison call suffices for all four tests. In particular,
    /// `a <= b` means the order returned was anything except greater.
    fn ordering_test(&mut self, result: LocalId, op: BinaryOp, span: Span) -> LocalId {
        let tag = self.b.tag(result, span);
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
                    let id = self.b.save(value.clone(), mty.clone(), span);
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
            self.b.branch(one_nan, unordered, ordered, span);
            self.b.switch_to_block(unordered);
            self.b.branch(left_nan, greater, less, span);
            self.b.switch_to_block(ordered);
        }
        let lt =
            Operand::copy_local(self.comparison(BinaryOp::Lt, left.clone(), right.clone(), span));
        self.b.branch(lt, less, check_greater, span);
        self.b.switch_to_block(check_greater);
        let gt =
            Operand::copy_local(self.comparison(BinaryOp::Gt, left.clone(), right.clone(), span));
        self.b.branch(gt, greater, equal, span);

        let enum_id = self.ctx.ensure_enum(WellKnown::Ordering.def_id(), &[]);
        let result = self.b.new_temp(MirType::Enum(enum_id), None, span);
        for (block, tag) in [
            (less, ORDER_LESS_TAG),
            (equal, ORDER_EQUAL_TAG),
            (greater, ORDER_GREATER_TAG),
        ] {
            self.b.switch_to_block(block);
            self.b.set_variant(result, enum_id, tag, vec![], span);
            self.b.goto(done, span);
        }
        self.b.switch_to_block(done);
        Some(result)
    }
}

fn require(b: &mut MirBuilder, value: LocalId, failure: BlockId, span: Span) {
    let yes = b.new_block();
    b.branch(Operand::move_local(value), yes, failure, span);
    b.switch_to_block(yes);
}

fn same(b: &mut MirBuilder, left: LocalId, right: LocalId, failure: BlockId, span: Span) {
    let test = b.test(
        BinaryOp::Eq,
        Operand::copy_local(left),
        Operand::move_local(right),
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
                b.set(out, Operand::const_bool(true), span);
            }
            _ if ty.has_scalar_equality() => {
                b.assign(
                    out,
                    Rvalue::binary(BinaryOp::Eq, Operand::Copy(lhs), Operand::Copy(rhs)),
                    span,
                );
            }
            Ty::String => {
                b.call_next(
                    MirCallee::runtime(symbols::RT_STRING_EQ),
                    vec![Operand::Copy(lhs), Operand::Copy(rhs)],
                    Some(Place::local(out)),
                    span,
                );
            }
            _ => {
                let method = (WellKnown::Equatable, WellKnown::EquatableEqualsMethod);
                if let Some(equals) = self.witness(method, ty, &[]) {
                    let args = vec![Operand::Copy(lhs), Operand::Copy(rhs)];
                    b.call_finch(equals, args, Some(out.into()), on_cancel, span);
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
            Ty::Struct { .. } | Ty::Tuple(_) => {
                let fields: Vec<_> = match ty {
                    Ty::Tuple(fields) => fields.iter().map(|field| field.ty.clone()).collect(),
                    _ => (self.record_fields(ty, span).into_iter())
                        .map(|(_, field)| field)
                        .collect(),
                };
                for (index, field) in fields.iter().enumerate() {
                    let (left, right) = (lhs.clone().field(index), rhs.clone().field(index));
                    let equal = self.emit_value_equals(b, left, right, field, cancel, span);
                    require(b, equal, no, span);
                }
                b.goto(yes, span);
            }
            Ty::Array(element) | Ty::Set(element) | Ty::Dict(_, element) => {
                let length = match ty {
                    Ty::Set(_) => symbols::RT_SET_LEN,
                    Ty::Dict(_, _) => symbols::RT_DICT_LEN,
                    _ => symbols::RT_ARRAY_LEN,
                };
                let [count, other] = [&lhs, &rhs].map(|side| {
                    let side = vec![Operand::Copy(side.clone())];
                    b.runtime_value(length, side, MirType::i64(), span)
                });
                same(b, count, other, no, span);

                let element_ty = self.lower_ty(element);
                let (items, values) = self.snapshot(b, lhs, ty, span);
                let scan = b.count(Operand::const_i64(0), count, span);
                let equal = match (ty, values) {
                    (Ty::Dict(key, _), Some(values)) => {
                        let key = b.array_item(items, scan.index, self.lower_ty(key), span);
                        let found = b.runtime_value(
                            symbols::RT_DICT_GET,
                            vec![Operand::Copy(rhs), Operand::copy_local(key)],
                            MirType::Enum(self.ensure_optional_enum(element)),
                            span,
                        );
                        let tag = b.tag(found, span);
                        require(b, tag, no, span);
                        let value = b.array_item(values, scan.index, element_ty, span);
                        let other = Place::local(found).variant_payload(OPT_SOME_TAG, 0);
                        self.emit_value_equals(b, value.into(), other, element, cancel, span)
                    }
                    (Ty::Set(_), _) => {
                        let item = b.array_item(items, scan.index, element_ty, span);
                        let args = vec![Operand::Copy(rhs), Operand::copy_local(item)];
                        b.runtime_value(symbols::RT_SET_CONTAINS, args, MirType::Bool, span)
                    }
                    _ => {
                        let [left, right] = [items, rhs].map(|side| {
                            let item = b.array_item(side, scan.index, element_ty.clone(), span);
                            Place::local(item)
                        });
                        self.emit_value_equals(b, left, right, element, cancel, span)
                    }
                };
                require(b, equal, no, span);
                b.advance(&scan, span);
                b.poll_or_cancel(scan.header, cancel, span);
                b.switch_to_block(scan.done);
                b.goto(yes, span);
            }
            _ => {
                self.emit_internal_error("unsupported structural equality", span);
                return;
            }
        }
        for (block, equal) in [(yes, true), (no, false)] {
            b.switch_to_block(block);
            b.set(out, Operand::const_bool(equal), span);
            b.goto(done, span);
        }
        b.switch_to_block(done);
    }
}
