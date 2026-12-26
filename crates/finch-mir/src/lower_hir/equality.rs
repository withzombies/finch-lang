//! Equality of standard value types. Inspect an enum payload only after both
//! tags agree. Snapshot only the left side of unordered collections and look
//! up its keys in the right side.

use finch_abi::symbols;
use finch_diagnostics::Span;
use finch_sema::{Ty, WellKnown};

use super::LowerCtx;
use super::floats;
use super::fn_lower::FnLowerer;
use super::types::OPT_SOME_TAG;
use crate::builder::MirBuilder;
use crate::ir::{BinaryOp, BlockId, LocalId, MirCallee, MirType, Operand, Place, Rvalue};

impl FnLowerer<'_, '_> {
    /// The `equals` of the type. `==` calls it too, except between two values
    /// that are written as `Float64`. Either can reach user code through a nested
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
        let cancel = self.cleanup_edge(span);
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
            Ty::Float64 => {
                let equal = floats::equal(b, Operand::Copy(lhs), Operand::Copy(rhs), span);
                b.set(out, Operand::move_local(equal), span);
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
            // Integers are equal if their bytes are.
            Ty::Array(element) if matches!(**element, Ty::Int(_)) => {
                b.call_next(
                    MirCallee::runtime(symbols::RT_ARRAY_SAME_BYTES),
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
