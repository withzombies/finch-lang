//! The values of an integer type, from its width and sign alone. The
//! checker, the constant evaluator and lowering read every limit here.

/// The range of one of the eight integer representations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct IntRange {
    bits: u8,
    signed: bool,
}

impl IntRange {
    pub const I8: Self = Self::of(8, true);
    pub const I16: Self = Self::of(16, true);
    pub const I32: Self = Self::of(32, true);
    pub const I64: Self = Self::of(64, true);
    pub const U8: Self = Self::of(8, false);
    pub const U16: Self = Self::of(16, false);
    pub const U32: Self = Self::of(32, false);
    pub const U64: Self = Self::of(64, false);

    /// Every representation, signed ones first and narrow ones first.
    pub const ALL: [Self; 8] = [
        Self::I8,
        Self::I16,
        Self::I32,
        Self::I64,
        Self::U8,
        Self::U16,
        Self::U32,
        Self::U64,
    ];

    /// The methods shift by `bits`, so only the widths of `new` get here.
    const fn of(bits: u8, signed: bool) -> Self {
        Self { bits, signed }
    }

    /// The range of a width of 8, 16, 32 or 64 bits. No other width exists.
    pub const fn new(bits: u8, signed: bool) -> Option<Self> {
        match bits {
            8 | 16 | 32 | 64 => Some(Self::of(bits, signed)),
            _ => None,
        }
    }

    pub const fn bits(self) -> u8 {
        self.bits
    }

    pub const fn is_signed(self) -> bool {
        self.signed
    }

    /// The smallest value.
    pub const fn min(self) -> i128 {
        if self.signed {
            -(1 << (self.bits - 1))
        } else {
            0
        }
    }

    /// The largest value.
    pub const fn max(self) -> i128 {
        (1 << (self.bits - self.signed as u8)) - 1
    }

    pub const fn fits(self, value: i128) -> bool {
        value >= self.min() && value <= self.max()
    }

    /// The value with the same low bits, as a wrapping operator leaves it.
    pub const fn wrap(self, value: i128) -> i128 {
        let modulus = 1 << self.bits;
        let low = value & (modulus - 1);
        if low > self.max() { low - modulus } else { low }
    }

    /// The only dividend and divisor in the range whose quotient is outside
    /// it: the lowest value of a signed type, divided by -1. `/` and `%`
    /// both check the quotient.
    pub const fn overflowing_division(self) -> Option<(i128, i128)> {
        if self.signed {
            Some((self.min(), -1))
        } else {
            None
        }
    }

    /// Whether `dividend / divisor` leaves the range. Division by zero is
    /// a separate failure.
    pub const fn division_overflows(self, dividend: i128, divisor: i128) -> bool {
        match self.overflowing_division() {
            Some((lowest, minus)) => dividend == lowest && divisor == minus,
            None => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::IntRange;

    /// The limits of the Rust type with the same width and sign, and its
    /// own wrapping conversion.
    type Reference = (IntRange, i128, i128, fn(i128) -> i128);

    const REFERENCE: [Reference; 8] = [
        (IntRange::I8, i8::MIN as i128, i8::MAX as i128, |v| {
            v as i8 as i128
        }),
        (IntRange::I16, i16::MIN as i128, i16::MAX as i128, |v| {
            v as i16 as i128
        }),
        (IntRange::I32, i32::MIN as i128, i32::MAX as i128, |v| {
            v as i32 as i128
        }),
        (IntRange::I64, i64::MIN as i128, i64::MAX as i128, |v| {
            v as i64 as i128
        }),
        (IntRange::U8, 0, u8::MAX as i128, |v| v as u8 as i128),
        (IntRange::U16, 0, u16::MAX as i128, |v| v as u16 as i128),
        (IntRange::U32, 0, u32::MAX as i128, |v| v as u32 as i128),
        (IntRange::U64, 0, u64::MAX as i128, |v| v as u64 as i128),
    ];

    #[test]
    fn each_width_and_sign_has_the_limits_of_its_rust_type() {
        assert_eq!(REFERENCE.map(|(range, ..)| range), IntRange::ALL);
        for (range, min, max, _) in REFERENCE {
            assert_eq!((range.min(), range.max()), (min, max), "{range:?}");
            assert_eq!(IntRange::new(range.bits(), range.is_signed()), Some(range));
            for (value, fits) in [(min, true), (max, true), (min - 1, false), (max + 1, false)] {
                assert_eq!(range.fits(value), fits, "{range:?} {value}");
            }
        }
        for bits in [0, 1, 7, 9, 63, 65, 128, 255] {
            assert_eq!(IntRange::new(bits, true), None);
            assert_eq!(IntRange::new(bits, false), None);
        }
    }

    #[test]
    fn wrapping_keeps_the_low_bits_as_a_rust_cast_does() {
        for (range, min, max, cast) in REFERENCE {
            let near = [min, max, 0, -1, 1];
            let far = [
                i128::MIN,
                i128::MAX,
                i128::from(u64::MAX) + 1,
                -(1 << 70) + 5,
            ];
            for value in (near.into_iter())
                .flat_map(|v| [v - 1, v, v + 1, v * 3, v - (1 << 64)])
                .chain(far)
            {
                assert_eq!(range.wrap(value), cast(value), "{range:?} {value}");
                assert!(range.fits(range.wrap(value)), "{range:?} {value}");
            }
        }
    }

    #[test]
    fn only_the_lowest_signed_value_divided_by_minus_one_overflows() {
        for (range, min, max, _) in REFERENCE {
            let within = |values: [i128; 6]| values.into_iter().filter(move |v| range.fits(*v));
            for dividend in within([min, min + 1, -1, 0, 1, max]) {
                for divisor in within([min, -1, 1, max, 2, -2]).filter(|v| *v != 0) {
                    let quotient = dividend / divisor;
                    assert_eq!(
                        range.division_overflows(dividend, divisor),
                        !range.fits(quotient),
                        "{range:?} {dividend} / {divisor}"
                    );
                }
            }
            assert_eq!(
                range.overflowing_division(),
                range.is_signed().then_some((min, -1))
            );
        }
    }
}
