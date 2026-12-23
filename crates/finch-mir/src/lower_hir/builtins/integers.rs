//! Integer and range methods. Except for `abs` and a zero divisor, they
//! clamp, return `nil` or pick a value where an operator would trap.

use finch_diagnostics::Span;
use finch_sema::{HirExpr, IntKind, Ty, WellKnown};

use super::super::fn_lower::FnLowerer;
use super::super::iteration::walked_range;
use super::super::types::{OPT_NONE_TAG, OPT_SOME_TAG, int_const, int_kind_to_mir};
use crate::ir::{BinaryOp, EnumId, LocalId, MirType, Operand, Place, Rvalue, UnaryOp};

#[derive(Clone, Copy, PartialEq)]
enum Exact {
    Add,
    Sub,
    Mul,
}

fn copies(op: BinaryOp, lhs: LocalId, rhs: LocalId) -> Rvalue {
    Rvalue::binary(op, Operand::copy_local(lhs), Operand::copy_local(rhs))
}

fn copy(value: LocalId) -> Rvalue {
    Rvalue::Use(Operand::copy_local(value))
}

impl FnLowerer<'_, '_> {
    /// Compare with a literal or combine a value with one.
    fn with_literal(
        &mut self,
        op: BinaryOp,
        lhs: LocalId,
        kind: IntKind,
        rhs: i128,
        span: Span,
    ) -> LocalId {
        let ty = if op.is_comparison() {
            MirType::Bool
        } else {
            int_kind_to_mir(kind)
        };
        let value = Rvalue::binary(op, Operand::copy_local(lhs), int_const(kind, rhs));
        self.b.compute(ty, value, span)
    }

    /// Both operands are temporaries of type `Bool`.
    fn combine(&mut self, op: BinaryOp, lhs: LocalId, rhs: LocalId, span: Span) -> LocalId {
        self.b
            .test(op, Operand::move_local(lhs), Operand::move_local(rhs), span)
    }

    /// `yes` if `test` holds and otherwise `no`.
    fn pick(&mut self, ty: MirType, test: LocalId, yes: Rvalue, no: Rvalue, span: Span) -> LocalId {
        let out = self.b.new_temp(ty, None, span);
        let blocks = self.b.fork(test, span);
        self.b.choose(out, blocks, (yes, no), span);
        out
    }

    pub(super) fn lower_integer_method(
        &mut self,
        wk: WellKnown,
        value: Operand,
        kind: IntKind,
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        use WellKnown::*;
        let ty = int_kind_to_mir(kind);
        let out = match (wk, args) {
            (IntAbsMethod | IntSatAbsMethod | IntSatNegMethod, []) => {
                let value = self.b.save(value, ty.clone(), span);
                if wk == IntSatNegMethod {
                    self.saturating_negation(value, kind, span)
                } else if kind.is_signed() {
                    let negative = self.with_literal(BinaryOp::Lt, value, kind, 0, span);
                    if wk == IntSatAbsMethod {
                        self.negate_if(negative, value, kind, copy(value), span)
                    } else {
                        let negated = Rvalue::UnaryOp {
                            op: UnaryOp::Neg,
                            operand: Operand::copy_local(value),
                        };
                        self.pick(ty, negative, negated, copy(value), span)
                    }
                } else {
                    value
                }
            }
            (IntClampedToMethod, [range]) => {
                let value = self.b.save(value, ty.clone(), span);
                let bounds = self.eval(range)?;
                let range_ty = self.lower_ty(&range.ty);
                let bounds = self.b.save(bounds, range_ty, span);
                let low = self.b.save(Operand::field(bounds, 0), ty.clone(), span);
                let high = self.b.save(Operand::field(bounds, 1), ty.clone(), span);
                let above = self
                    .b
                    .compute(MirType::Bool, copies(BinaryOp::Gt, value, high), span);
                let capped = self.pick(ty.clone(), above, copy(high), copy(value), span);
                let below = self
                    .b
                    .compute(MirType::Bool, copies(BinaryOp::Lt, value, low), span);
                self.pick(ty, below, copy(low), copy(capped), span)
            }
            (IntSatPowMethod, [exponent]) => {
                let base = self.b.save(value, ty, span);
                let exponent = self.eval(exponent)?;
                self.saturating_power(base, exponent, kind, span)
            }
            (_, [other]) => {
                let lhs = self.b.save(value, ty.clone(), span);
                let other = self.eval(other)?;
                let rhs = self.b.save(other, ty.clone(), span);
                match wk {
                    IntCheckedAddMethod | IntCheckedSubMethod | IntCheckedMulMethod => {
                        let op = match wk {
                            IntCheckedAddMethod => Exact::Add,
                            IntCheckedSubMethod => Exact::Sub,
                            _ => Exact::Mul,
                        };
                        let (value, failed) = self.wrap_and_check(lhs, rhs, kind, op, span);
                        self.unless(failed, copy(value), kind, ret_ty, span)?
                    }
                    IntCheckedDivMethod => {
                        let mut failed = self.with_literal(BinaryOp::Eq, rhs, kind, 0, span);
                        if kind.is_signed() {
                            let lowest = kind.min_i128();
                            let lowest = self.with_literal(BinaryOp::Eq, lhs, kind, lowest, span);
                            let minus = self.with_literal(BinaryOp::Eq, rhs, kind, -1, span);
                            let overflow = self.combine(BinaryOp::BitAnd, lowest, minus, span);
                            failed = self.combine(BinaryOp::BitOr, failed, overflow, span);
                        }
                        let quotient = copies(BinaryOp::Div, lhs, rhs);
                        self.unless(failed, quotient, kind, ret_ty, span)?
                    }
                    IntSatAddMethod => self.saturate(lhs, rhs, kind, Exact::Add, span),
                    IntSatSubMethod => self.saturate(lhs, rhs, kind, Exact::Sub, span),
                    IntSatMulMethod => self.saturate(lhs, rhs, kind, Exact::Mul, span),
                    // Division by -1 is a negation and cannot reach the
                    // overflow trap. Division by zero still traps.
                    IntSatDivMethod => {
                        let quotient = copies(BinaryOp::Div, lhs, rhs);
                        if kind.is_signed() {
                            let minus = self.with_literal(BinaryOp::Eq, rhs, kind, -1, span);
                            self.negate_if(minus, lhs, kind, quotient, span)
                        } else {
                            self.b.compute(ty, quotient, span)
                        }
                    }
                    _ => {
                        let op = if wk == IntMinMethod {
                            BinaryOp::Lt
                        } else {
                            BinaryOp::Gt
                        };
                        let first = self.b.compute(MirType::Bool, copies(op, lhs, rhs), span);
                        self.pick(ty, first, copy(lhs), copy(rhs), span)
                    }
                }
            }
            _ => {
                self.emit_internal_error(format!("wrong operands for {wk:?}"), span);
                return None;
            }
        };
        Some(Operand::move_local(out))
    }

    /// The wrapped result and whether the exact one is out of range.
    fn wrap_and_check(
        &mut self,
        lhs: LocalId,
        rhs: LocalId,
        kind: IntKind,
        op: Exact,
        span: Span,
    ) -> (LocalId, LocalId) {
        let (wrap, overflows) = match op {
            Exact::Add => (BinaryOp::WrapAdd, BinaryOp::AddOverflows),
            Exact::Sub => (BinaryOp::WrapSub, BinaryOp::SubOverflows),
            Exact::Mul => (BinaryOp::WrapMul, BinaryOp::MulOverflows),
        };
        let wrapped = self
            .b
            .compute(int_kind_to_mir(kind), copies(wrap, lhs, rhs), span);
        let failed = self
            .b
            .compute(MirType::Bool, copies(overflows, lhs, rhs), span);
        (wrapped, failed)
    }

    /// `nil` if `failed` holds. Otherwise compute `value`.
    fn unless(
        &mut self,
        failed: LocalId,
        value: Rvalue,
        kind: IntKind,
        ret_ty: &Ty,
        span: Span,
    ) -> Option<LocalId> {
        let MirType::Enum(optional) = self.lower_ty(ret_ty) else {
            self.emit_internal_error("expected an optional integer", span);
            return None;
        };
        let out = self.b.new_temp(MirType::Enum(optional), None, span);
        self.set_unless(out, optional, failed, value, kind, span);
        Some(out)
    }

    fn set_unless(
        &mut self,
        out: LocalId,
        optional: EnumId,
        failed: LocalId,
        value: Rvalue,
        kind: IntKind,
        span: Span,
    ) {
        let (nil, some) = self.b.fork(failed, span);
        let done = self.b.new_block();
        self.b.switch_to_block(nil);
        self.b
            .set_variant(out, optional, OPT_NONE_TAG, Vec::new(), span);
        self.b.goto(done, span);
        self.b.switch_to_block(some);
        let value = self.b.compute(int_kind_to_mir(kind), value, span);
        let value = vec![Operand::move_local(value)];
        self.b.set_variant(out, optional, OPT_SOME_TAG, value, span);
        self.b.goto(done, span);
        self.b.switch_to_block(done);
    }

    fn saturate(
        &mut self,
        lhs: LocalId,
        rhs: LocalId,
        kind: IntKind,
        op: Exact,
        span: Span,
    ) -> LocalId {
        let ty = int_kind_to_mir(kind);
        let (exact, overflow) = self.wrap_and_check(lhs, rhs, kind, op, span);
        let out = self.b.new_temp(ty.clone(), None, span);
        let (clamp, fits) = self.b.fork(overflow, span);
        let done = self.b.new_block();
        self.b.switch_to_block(clamp);
        let limit = if kind.is_signed() {
            // Spread the sign of the exact result over all bits. It is the
            // sign of a sum's or difference's left operand.
            let sign = if op == Exact::Mul {
                self.b
                    .compute(ty.clone(), copies(BinaryOp::BitXor, lhs, rhs), span)
            } else {
                lhs
            };
            let last_bit = i128::from(kind.bits() - 1);
            let sign = self.with_literal(BinaryOp::Shr, sign, kind, last_bit, span);
            let limit = self.with_literal(BinaryOp::BitXor, sign, kind, kind.max_i128(), span);
            Operand::move_local(limit)
        } else if op == Exact::Sub {
            int_const(kind, 0)
        } else {
            int_const(kind, kind.max_i128())
        };
        self.b.set(out, limit, span);
        self.b.goto(done, span);
        self.b.switch_to_block(fits);
        self.b.assign(out, copy(exact), span);
        self.b.goto(done, span);
        self.b.switch_to_block(done);
        out
    }

    fn saturating_negation(&mut self, value: LocalId, kind: IntKind, span: Span) -> LocalId {
        let zero = self.b.save(int_const(kind, 0), int_kind_to_mir(kind), span);
        self.saturate(zero, value, kind, Exact::Sub, span)
    }

    /// Minus `value` if `test` holds and otherwise `other`.
    fn negate_if(
        &mut self,
        test: LocalId,
        value: LocalId,
        kind: IntKind,
        other: Rvalue,
        span: Span,
    ) -> LocalId {
        let out = self.b.new_temp(int_kind_to_mir(kind), None, span);
        let (negate, keep) = self.b.fork(test, span);
        let done = self.b.new_block();
        self.b.switch_to_block(negate);
        let negated = self.saturating_negation(value, kind, span);
        self.b.assign(out, copy(negated), span);
        self.b.goto(done, span);
        self.b.switch_to_block(keep);
        self.b.assign(out, other, span);
        self.b.goto(done, span);
        self.b.switch_to_block(done);
        out
    }

    /// Binary exponentiation needs at most 64 iterations. Clamp each
    /// product at the receiver's width, keeping the original sign for odd
    /// powers of a negative base.
    fn saturating_power(
        &mut self,
        base: LocalId,
        exponent: Operand,
        kind: IntKind,
        span: Span,
    ) -> LocalId {
        let ty = int_kind_to_mir(kind);
        let n = self.b.save(exponent, MirType::u64(), span);
        let power = self.b.save(int_const(kind, 1), ty, span);
        let test = self.b.new_block();
        let square = self.b.new_block();
        let done = self.b.new_block();
        let finished = |f: &mut Self, next| {
            let n = Operand::copy_local(n);
            f.b.switch_int(n, vec![(0, done)], next, span);
        };
        finished(self, test);
        self.b.switch_to_block(test);
        let odd = self.with_literal(BinaryOp::BitAnd, n, IntKind::UInt, 1, span);
        let (multiply, shift) = self.b.fork(odd, span);
        self.b.switch_to_block(multiply);
        let product = self.saturate(power, base, kind, Exact::Mul, span);
        self.b.assign(power, copy(product), span);
        self.b.goto(shift, span);
        self.b.switch_to_block(shift);
        let half = self.with_literal(BinaryOp::Shr, n, IntKind::UInt, 1, span);
        self.b.assign(n, copy(half), span);
        finished(self, square);
        self.b.switch_to_block(square);
        let product = self.saturate(base, base, kind, Exact::Mul, span);
        self.b.assign(base, copy(product), span);
        self.b.goto(test, span);
        self.b.switch_to_block(done);
        power
    }

    /// The place of an integer among all `Int` values, keeping order and
    /// distance. Only 64-bit unsigned values need more than a wider type.
    pub(super) fn range_position(&mut self, value: Operand, kind: IntKind, span: Span) -> LocalId {
        let wide = Rvalue::int_cast(64, true, value);
        let wide = self.b.compute(MirType::i64(), wide, span);
        self.shift_unsigned(wide, kind, span)
    }

    /// The integer at a position that `range_position` returned.
    pub(super) fn range_value(&mut self, position: Operand, kind: IntKind, span: Span) -> LocalId {
        let position = self.b.save(position, MirType::i64(), span);
        let bits = self.shift_unsigned(position, kind, span);
        let value = Rvalue::int_cast(kind.bits(), kind.is_signed(), Operand::move_local(bits));
        self.b.compute(int_kind_to_mir(kind), value, span)
    }

    fn shift_unsigned(&mut self, bits: LocalId, kind: IntKind, span: Span) -> LocalId {
        if kind.is_signed() || kind.bits() < 64 {
            return bits;
        }
        let lowest = i128::from(i64::MIN);
        self.with_literal(BinaryOp::BitXor, bits, IntKind::Int, lowest, span)
    }

    /// Range queries use the stored endpoints. A closed count adds one to
    /// the checked distance, never to the possibly maximal upper endpoint.
    pub(super) fn lower_range_query(
        &mut self,
        closed: bool,
        (range, ty): (Operand, Ty),
        args: &[HirExpr],
        ret_ty: &Ty,
        span: Span,
    ) -> Option<Operand> {
        let ty = self.resolve_ty(&ty);
        let range_ty = self.lower_ty(&ty);
        let range = self.b.save(range, range_ty, span);
        let below = if closed { BinaryOp::Le } else { BinaryOp::Lt };
        if let [item] = args {
            let element = ty.range_element()?;
            let item = self.eval(item)?;
            let item_ty = self.lower_ty(element);
            let item = Place::local(self.b.save(item, item_ty, span));
            let item = || Operand::Copy(item.clone());
            let left = self.relation(
                BinaryOp::Le,
                element,
                Operand::field(range, 0),
                item(),
                span,
            );
            let right = self.relation(below, element, item(), Operand::field(range, 1), span);
            let inside = self.combine(BinaryOp::BitAnd, left, right, span);
            return Some(Operand::move_local(inside));
        }
        let Some((_, element)) = walked_range(&ty) else {
            self.emit_internal_error("only a range of integers has a count", span);
            return None;
        };
        let kind = IntKind::Int;
        let [low, high] =
            [0, 1].map(|end| self.range_position(Operand::field(range, end), element, span));
        let MirType::Enum(optional) = self.lower_ty(ret_ty) else {
            self.emit_internal_error("range count must be optional", span);
            return None;
        };
        let out = self.b.new_temp(MirType::Enum(optional), None, span);
        let nonempty = self
            .b
            .compute(MirType::Bool, copies(below, low, high), span);
        let (subtract, empty) = self.b.fork(nonempty, span);
        let done = self.b.new_block();
        self.b.switch_to_block(empty);
        let none = vec![Operand::const_i64(0)];
        self.b.set_variant(out, optional, OPT_SOME_TAG, none, span);
        self.b.goto(done, span);
        self.b.switch_to_block(subtract);
        let (mut count, mut failed) = self.wrap_and_check(high, low, kind, Exact::Sub, span);
        if closed {
            let one = self.b.save(Operand::const_i64(1), MirType::i64(), span);
            let (more, overflow) = self.wrap_and_check(count, one, kind, Exact::Add, span);
            failed = self.combine(BinaryOp::BitOr, failed, overflow, span);
            count = more;
        }
        self.set_unless(out, optional, failed, copy(count), kind, span);
        self.b.goto(done, span);
        self.b.switch_to_block(done);
        Some(Operand::move_local(out))
    }

    /// Classify an IEEE-754 number from its bits.
    pub(in crate::lower_hir) fn lower_float64_classify(
        &mut self,
        value: Operand,
        test: &str,
        span: Span,
    ) -> Operand {
        const EXPONENT: u64 = 0x7FF0_0000_0000_0000;
        let bits = Rvalue::UnaryOp {
            op: UnaryOp::FloatToBits,
            operand: value,
        };
        let bits = self.b.compute(MirType::u64(), bits, span);
        let (mask, op, limit) = match test {
            "isSignNegative" => (1 << 63, BinaryOp::Ne, 0),
            "isNaN" => (i64::MAX as u64, BinaryOp::Gt, EXPONENT),
            "isInfinite" => (i64::MAX as u64, BinaryOp::Eq, EXPONENT),
            _ => (i64::MAX as u64, BinaryOp::Lt, EXPONENT),
        };
        let kind = IntKind::UInt;
        let bits = self.with_literal(BinaryOp::BitAnd, bits, kind, i128::from(mask), span);
        let found = self.with_literal(op, bits, kind, i128::from(limit), span);
        Operand::move_local(found)
    }
}
