//! The total order of `Float64`, which every trait method uses: NaN equals
//! itself and comes after all numbers, and the two zeros are equal. The signs
//! follow IEEE 754 instead where the type is written as `Float64`
//! (`guide/src/stdlib/prelude.md#comparable-and-ordering`).

use finch_diagnostics::Span;
use finch_sema::{FloatTest, IntKind};

use super::fn_lower::FnLowerer;
use crate::builder::MirBuilder;
use crate::ir::{BinaryOp, LocalId, MirConst, MirType, Operand, Rvalue, UnaryOp};

/// The bits that stand for every NaN in a hash.
const ANY_NAN: u64 = 0x7ff8_0000_0000_0000;

fn both(
    b: &mut MirBuilder,
    op: BinaryOp,
    (left, right): (LocalId, LocalId),
    span: Span,
) -> LocalId {
    b.test(
        op,
        Operand::move_local(left),
        Operand::move_local(right),
        span,
    )
}

/// A comparison of two values that later comparisons read again.
fn read(b: &mut MirBuilder, op: BinaryOp, left: LocalId, right: LocalId, span: Span) -> LocalId {
    b.test(
        op,
        Operand::copy_local(left),
        Operand::copy_local(right),
        span,
    )
}

/// `left.equals(right)`
pub(super) fn equal(b: &mut MirBuilder, left: Operand, right: Operand, span: Span) -> LocalId {
    let [left, right] = [left, right].map(|side| b.save(side, MirType::Float64, span));
    let same = read(b, BinaryOp::Eq, left, right, span);
    // Only a NaN differs from itself.
    let nans = (
        read(b, BinaryOp::Ne, left, left, span),
        read(b, BinaryOp::Ne, right, right, span),
    );
    let nans = both(b, BinaryOp::BitAnd, nans, span);
    both(b, BinaryOp::BitOr, (same, nans), span)
}

/// `left.compare(to: right) == .less`
pub(super) fn before(b: &mut MirBuilder, left: Operand, right: Operand, span: Span) -> LocalId {
    let [left, right] = [left, right].map(|side| b.save(side, MirType::Float64, span));
    let less = read(b, BinaryOp::Lt, left, right, span);
    let number_then_nan = (
        read(b, BinaryOp::Eq, left, left, span),
        read(b, BinaryOp::Ne, right, right, span),
    );
    let number_then_nan = both(b, BinaryOp::BitAnd, number_then_nan, span);
    both(b, BinaryOp::BitOr, (less, number_then_nan), span)
}

/// One of `<`, `<=`, `>` and `>=` in this order.
pub(super) fn relation(
    b: &mut MirBuilder,
    op: BinaryOp,
    left: Operand,
    right: Operand,
    span: Span,
) -> LocalId {
    let (left, right) = match op {
        BinaryOp::Lt | BinaryOp::Ge => (left, right),
        _ => (right, left),
    };
    let before = before(b, left, right, span);
    if matches!(op, BinaryOp::Lt | BinaryOp::Gt) {
        return before;
    }
    let not = Rvalue::UnaryOp {
        op: UnaryOp::Not,
        operand: Operand::move_local(before),
    };
    b.compute(MirType::Bool, not, span)
}

/// The word to hash. Equal values have the same one.
pub(super) fn hash_word(b: &mut MirBuilder, value: Operand, span: Span) -> LocalId {
    // Adding zero turns `-0.0` into `0.0` and changes no other number.
    let zero = Operand::Const(MirConst::Float64(0.0_f64.to_bits()));
    let value = Rvalue::binary(BinaryOp::FAdd, value, zero);
    let value = b.compute(MirType::Float64, value, span);
    let is_nan = read(b, BinaryOp::Ne, value, value, span);
    let word = b.new_temp(MirType::u64(), None, span);
    let blocks = b.fork(is_nan, span);
    let bits = Rvalue::UnaryOp {
        op: UnaryOp::FloatToBits,
        operand: Operand::copy_local(value),
    };
    let nan = Rvalue::Use(Operand::const_u64(ANY_NAN));
    b.choose(word, blocks, (nan, bits), span);
    word
}

impl FnLowerer<'_, '_> {
    /// Classify an IEEE-754 number from its bits.
    pub(super) fn lower_float64_classify(
        &mut self,
        value: Operand,
        test: FloatTest,
        span: Span,
    ) -> Operand {
        const EXPONENT: u64 = 0x7FF0_0000_0000_0000;
        const MAGNITUDE: u64 = i64::MAX as u64;
        let bits = Rvalue::UnaryOp {
            op: UnaryOp::FloatToBits,
            operand: value,
        };
        let bits = self.b.compute(MirType::u64(), bits, span);
        let (mask, op, limit) = match test {
            FloatTest::IsSignNegative => (1 << 63, BinaryOp::Ne, 0),
            FloatTest::IsNaN => (MAGNITUDE, BinaryOp::Gt, EXPONENT),
            FloatTest::IsInfinite => (MAGNITUDE, BinaryOp::Eq, EXPONENT),
            FloatTest::IsFinite => (MAGNITUDE, BinaryOp::Lt, EXPONENT),
        };
        let kind = IntKind::UInt;
        let bits = self.with_literal(BinaryOp::BitAnd, bits, kind, i128::from(mask), span);
        let found = self.with_literal(op, bits, kind, i128::from(limit), span);
        Operand::move_local(found)
    }
}
