//! The integer operators of the language, computed at the declared width.
//! The constant evaluator and the MIR interpreter both use them, so a constant
//! has the value that a function computes. Every operand must be in the range.
//! An `i128` holds each result except the product of two large `UInt64`
//! values, whose overflow is checked here.

use crate::int_range::IntRange;
use crate::traps;

/// Why an operator stops the program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    Overflow,
    DivisionByZero,
    /// A conversion of NaN to an integer.
    NotANumber,
}

impl Fault {
    /// The reason that the runtime prints, as in [`traps::message`].
    pub const fn trap(self) -> u32 {
        match self {
            Self::Overflow => traps::OVERFLOW,
            Self::DivisionByZero => traps::DIVISION_BY_ZERO,
            Self::NotANumber => traps::CONVERSION,
        }
    }
}

type Checked = Result<i128, Fault>;

impl IntRange {
    /// `value` if this type can hold it.
    pub fn checked(self, value: i128) -> Checked {
        self.fits(value).then_some(value).ok_or(Fault::Overflow)
    }

    fn exact(self, value: Option<i128>) -> Checked {
        self.checked(value.ok_or(Fault::Overflow)?)
    }

    pub fn add(self, a: i128, b: i128) -> Checked {
        self.exact(a.checked_add(b))
    }

    pub fn subtract(self, a: i128, b: i128) -> Checked {
        self.exact(a.checked_sub(b))
    }

    pub fn multiply(self, a: i128, b: i128) -> Checked {
        self.exact(a.checked_mul(b))
    }

    pub fn negate(self, value: i128) -> Checked {
        self.exact(value.checked_neg())
    }

    pub fn divide(self, a: i128, b: i128) -> Checked {
        if b == 0 {
            return Err(Fault::DivisionByZero);
        }
        self.exact(a.checked_div(b))
    }

    /// `/` and `%` stop for the same operands, although `Int.min % -1` is 0.
    pub fn remainder(self, a: i128, b: i128) -> Checked {
        self.divide(a, b)?;
        self.exact(a.checked_rem(b))
    }

    pub const fn wrapping_add(self, a: i128, b: i128) -> i128 {
        self.wrap(a.wrapping_add(b))
    }

    pub const fn wrapping_subtract(self, a: i128, b: i128) -> i128 {
        self.wrap(a.wrapping_sub(b))
    }

    pub const fn wrapping_multiply(self, a: i128, b: i128) -> i128 {
        self.wrap(a.wrapping_mul(b))
    }

    /// The low bits of the count that select a shift within the width. A
    /// count of the width shifts by 0, and one of -1 by the width less 1.
    const fn shift(self, count: i128) -> u32 {
        count as u32 & (self.bits() as u32 - 1)
    }

    pub const fn shift_left(self, value: i128, count: i128) -> i128 {
        self.wrap(value << self.shift(count))
    }

    /// A signed value keeps its sign.
    pub const fn shift_right(self, value: i128, count: i128) -> i128 {
        self.wrap(value >> self.shift(count))
    }

    pub const fn complement(self, value: i128) -> i128 {
        self.wrap(!value)
    }

    /// `value` without its fraction. The whole part has to fit.
    pub fn from_float(self, value: f64) -> Checked {
        if value.is_nan() {
            return Err(Fault::NotANumber);
        }
        // The cast drops the fraction. A number that an `i128` cannot hold
        // becomes its nearest limit, which is outside every range.
        self.checked(value as i128)
    }
}

#[cfg(test)]
mod tests {
    use super::{Fault, IntRange};

    /// Compare every operator with the one of the Rust type.
    macro_rules! agrees {
        ($($kind:ty: $range:expr),*) => {$({
            let range = $range;
            let (min, max) = (<$kind>::MIN, <$kind>::MAX);
            let bits = <$kind>::BITS as $kind;
            let values = [
                min, min + 1, max / 2, max / 2 + 1, max - 1, max, 0, 1, 2, 3, 7,
                bits - 1, bits, bits + 1, (0 as $kind).wrapping_sub(1), (0 as $kind).wrapping_sub(7),
            ];
            let checked = |value: Option<$kind>| value.map(i128::from).ok_or(Fault::Overflow);
            let quotient = |divisor: $kind, value: Option<$kind>| {
                if divisor == 0 { Err(Fault::DivisionByZero) } else { checked(value) }
            };
            for a in values {
                let wide = i128::from(a);
                assert_eq!(range.negate(wide), checked(a.checked_neg()), "-{a}");
                assert_eq!(range.complement(wide), i128::from(!a), "~{a}");
                for b in values {
                    let (x, y) = (wide, i128::from(b));
                    let at = format!("{range:?} {a} {b}");
                    assert_eq!(range.add(x, y), checked(a.checked_add(b)), "{at}");
                    assert_eq!(range.subtract(x, y), checked(a.checked_sub(b)), "{at}");
                    assert_eq!(range.multiply(x, y), checked(a.checked_mul(b)), "{at}");
                    assert_eq!(range.divide(x, y), quotient(b, a.checked_div(b)), "{at}");
                    assert_eq!(range.remainder(x, y), quotient(b, a.checked_rem(b)), "{at}");
                    assert_eq!(range.wrapping_add(x, y), i128::from(a.wrapping_add(b)), "{at}");
                    assert_eq!(range.wrapping_subtract(x, y), i128::from(a.wrapping_sub(b)), "{at}");
                    assert_eq!(range.wrapping_multiply(x, y), i128::from(a.wrapping_mul(b)), "{at}");
                    let count = b as u32;
                    assert_eq!(range.shift_left(x, y), i128::from(a.wrapping_shl(count)), "{at}");
                    assert_eq!(range.shift_right(x, y), i128::from(a.wrapping_shr(count)), "{at}");
                }
            }
        })*};
    }

    #[test]
    fn every_operator_agrees_with_the_rust_type_of_its_width() {
        agrees!(
            i8: IntRange::I8, i16: IntRange::I16, i32: IntRange::I32, i64: IntRange::I64,
            u8: IntRange::U8, u16: IntRange::U16, u32: IntRange::U32, u64: IntRange::U64
        );
    }

    #[test]
    fn a_float_loses_its_fraction_before_the_range_is_checked() {
        // powi may round. The power of two itself is exactly representable.
        let limit = (1_u64 << 63) as f64;
        for (range, value, expected) in [
            (IntRange::I8, 127.9, Ok(127)),
            (IntRange::I8, 128.0, Err(Fault::Overflow)),
            (IntRange::I8, -128.9, Ok(-128)),
            (IntRange::I8, -129.0, Err(Fault::Overflow)),
            (IntRange::U8, -0.9, Ok(0)),
            (IntRange::U8, -1.0, Err(Fault::Overflow)),
            (IntRange::I64, limit.next_down(), Ok((1 << 63) - 1024)),
            (IntRange::I64, limit, Err(Fault::Overflow)),
            (IntRange::I64, -limit, Ok(i64::MIN.into())),
            (IntRange::U64, limit, Ok(1 << 63)),
            (IntRange::U64, 2.0 * limit, Err(Fault::Overflow)),
            (IntRange::U64, f64::MAX, Err(Fault::Overflow)),
            (IntRange::I64, f64::NEG_INFINITY, Err(Fault::Overflow)),
            (IntRange::I64, f64::NAN, Err(Fault::NotANumber)),
        ] {
            assert_eq!(range.from_float(value), expected, "{range:?} {value}");
        }
    }
}
