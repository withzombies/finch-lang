//! How simple a drawn value is, and how to get a simpler one. Each choice is
//! made of numbers: an integer or a float is one, and a text or bytes have one
//! for each element. The distance of a number is zero for the simplest value.

use std::cmp::Ordering;

use finch_abi::draws::{Choice, FloatLimits, simplest_int};

/// One number in a list of choices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Number {
    pub(super) choice: usize,
    /// The element of a text or of bytes.
    element: usize,
}

/// Every number of `list`, from the front, and how far it is from the simplest
/// one.
pub(super) fn numbers(list: &[Choice]) -> (Vec<Number>, Vec<u64>) {
    let mut found = (Vec::new(), Vec::new());
    for (choice, value) in list.iter().enumerate() {
        let distances: Vec<u64> = match value {
            Choice::Int { low, high, value } => {
                vec![value.abs_diff(simplest_int(*low, *high))]
            }
            Choice::Float { limits, value } => vec![FloatKey::new(*limits, *value).rank],
            Choice::Text { value, .. } => value.chars().map(char_rank).collect(),
            Choice::Bytes { value, .. } => value.iter().copied().map(u64::from).collect(),
            Choice::Item { .. } | Choice::End { .. } => Vec::new(),
        };
        let numbers = (0..distances.len()).map(|element| Number { choice, element });
        found.0.extend(numbers);
        found.1.extend(distances);
    }
    found
}

impl Number {
    /// Whether nothing can make it simpler.
    pub(super) fn is_simplest(self, distance: u64, list: &[Choice]) -> bool {
        match list.get(self.choice) {
            Some(Choice::Float { limits, value }) => value.to_bits() == limits.simplest().to_bits(),
            _ => distance == 0,
        }
    }

    /// Whether both numbers have the same meaning, such as a character.
    pub(super) fn is_same_kind(self, other: Self, list: &[Choice]) -> bool {
        let kind = |number: Self| list.get(number.choice).map(std::mem::discriminant);
        kind(self) == kind(other)
    }

    /// The same list with this number at another distance, on the same side of
    /// the simplest value. `None` if the limits do not allow that.
    pub(super) fn at_distance(self, list: &mut [Choice], distance: u64) -> Option<()> {
        match list.get_mut(self.choice)? {
            Choice::Int { low, high, value } => {
                let simplest = simplest_int(*low, *high);
                let new = if *value >= simplest {
                    simplest.checked_add_unsigned(distance)
                } else {
                    simplest.checked_sub_unsigned(distance)
                };
                *value = new.filter(|new| (*low..=*high).contains(new))?;
            }
            Choice::Float { limits, value } => {
                let new = scaled(unranked(distance)?, -fraction_bits(*value));
                let new = new.copysign(*value);
                *value = Some(new).filter(|new| limits.contains(*new))?;
            }
            Choice::Text { value, .. } => {
                let new = char_at_rank(distance)?;
                let (start, old) = value.char_indices().nth(self.element)?;
                let mut buffer = [0; 4];
                value.replace_range(start..start + old.len_utf8(), new.encode_utf8(&mut buffer));
            }
            Choice::Bytes { value, .. } => {
                *value.get_mut(self.element)? = u8::try_from(distance).ok()?;
            }
            Choice::Item { .. } | Choice::End { .. } => return None,
        }
        Some(())
    }

    /// Replace this number by the simplest one.
    pub(super) fn simplify(self, list: &mut [Choice]) -> Option<()> {
        match list.get_mut(self.choice)? {
            Choice::Float { limits, value } => {
                *value = limits.simplest();
                Some(())
            }
            _ => self.at_distance(list, 0),
        }
    }

    /// Replace a negative number by its positive twin.
    pub(super) fn mirror(self, list: &mut [Choice]) -> Option<()> {
        match list.get_mut(self.choice)? {
            Choice::Int { high, value, .. } if *value < 0 => {
                *value = value.checked_neg().filter(|new| new <= high)?;
            }
            Choice::Float { limits, value } if value.is_sign_negative() => {
                *value = Some(-*value).filter(|new| limits.contains(*new))?;
            }
            _ => return None,
        }
        Some(())
    }

    /// Round a float with a longer fraction to `bits` binary places, to a whole
    /// number for zero. `None` if it is as short already.
    pub(super) fn round(self, list: &mut [Choice], bits: i32, up: bool) -> Option<()> {
        let Choice::Float { limits, value } = list.get_mut(self.choice)? else {
            return None;
        };
        if fraction_bits(*value) <= bits {
            return None;
        }
        let steps = scaled(value.abs(), bits);
        let steps = if up { steps.ceil() } else { steps.floor() };
        let new = scaled(steps, -bits).copysign(*value);
        *value = Some(new).filter(|new| limits.contains(*new))?;
        Some(())
    }

    /// How many binary places [`Number::round`] can leave out.
    pub(super) fn fraction_bits(self, list: &[Choice]) -> i32 {
        match list.get(self.choice) {
            Some(Choice::Float { value, .. }) => fraction_bits(*value),
            _ => 0,
        }
    }

    /// How much an integer can take from another one, away from its simplest
    /// value.
    pub(super) fn room(self, list: &[Choice]) -> Option<u64> {
        let Choice::Int { low, high, value } = list.get(self.choice)? else {
            return None;
        };
        Some(if *value >= simplest_int(*low, *high) {
            high.abs_diff(*value)
        } else {
            low.abs_diff(*value)
        })
    }

    /// Whether both are integers with the same limits, like the items of a list.
    pub(super) fn is_like(self, other: Self, list: &[Choice]) -> bool {
        let limits = |number: Self| match list.get(number.choice) {
            Some(Choice::Int { low, high, .. }) => Some((*low, *high)),
            _ => None,
        };
        limits(self).is_some() && limits(self) == limits(other)
    }
}

/// Whether two choices have the same value, or both begin or end an item.
pub(super) fn is_equal(left: &Choice, right: &Choice) -> bool {
    use Choice::{Bytes, End, Float, Int, Item, Text};
    match (left, right) {
        (Int { value: a, .. }, Int { value: b, .. }) => a == b,
        (Float { value: a, .. }, Float { value: b, .. }) => a.to_bits() == b.to_bits(),
        (Text { value: a, .. }, Text { value: b, .. }) => a == b,
        (Bytes { value: a, .. }, Bytes { value: b, .. }) => a == b,
        (Item { .. }, Item { .. }) | (End { .. }, End { .. }) => true,
        _ => false,
    }
}

/// A shorter list is simpler. Of two with the same length, the first choice
/// that differs decides.
pub(super) fn is_simpler(new: &[Choice], old: &[Choice]) -> bool {
    let choices = || {
        let pairs = new.iter().zip(old).map(|(new, old)| compare(new, old));
        pairs.fold(Ordering::Equal, Ordering::then)
    };
    new.len().cmp(&old.len()).then_with(choices) == Ordering::Less
}

fn compare(left: &Choice, right: &Choice) -> Ordering {
    use Choice::{Bytes, End, Float, Int, Item, Text};
    let int = |low, high, value: i64| (value.abs_diff(simplest_int(low, high)), value < 0);
    let ranks = |text: &str| text.chars().map(char_rank).collect::<Vec<_>>();
    match (left, right) {
        (
            Int { low, high, value },
            Int {
                low: low2,
                high: high2,
                value: value2,
            },
        ) => int(*low, *high, *value).cmp(&int(*low2, *high2, *value2)),
        (
            Float { limits, value },
            Float {
                limits: limits2,
                value: value2,
            },
        ) => FloatKey::new(*limits, *value).cmp(&FloatKey::new(*limits2, *value2)),
        (Text { value: a, .. }, Text { value: b, .. }) => {
            let count = |text: &str| text.chars().count();
            let by_rank = || ranks(a).cmp(&ranks(b));
            count(a).cmp(&count(b)).then_with(by_rank)
        }
        (Bytes { value: a, .. }, Bytes { value: b, .. }) => {
            a.len().cmp(&b.len()).then_with(|| a.cmp(b))
        }
        _ => {
            let kind = |choice: &Choice| match choice {
                End { .. } => 0,
                Int { .. } => 1,
                Float { .. } => 2,
                Text { .. } => 3,
                Bytes { .. } => 4,
                Item { .. } => 5,
            };
            kind(left).cmp(&kind(right))
        }
    }
}

/// Whole numbers are simpler than fractions, and short fractions simpler than
/// long ones. Then the size counts, and then the sign.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
struct FloatKey {
    is_other: bool,
    is_nan: bool,
    fraction_bits: i32,
    rank: u64,
    is_negative: bool,
}

impl FloatKey {
    fn new(limits: FloatLimits, value: f64) -> Self {
        let bits = fraction_bits(value);
        Self {
            is_other: value.to_bits() != limits.simplest().to_bits(),
            is_nan: value.is_nan(),
            fraction_bits: bits,
            rank: ranked(scaled(value.abs(), bits)),
            is_negative: value.is_sign_negative(),
        }
    }
}

/// `value * 2^bits`. The factor alone may be too large for a float.
fn scaled(value: f64, bits: i32) -> f64 {
    let half = bits / 2;
    value * 2_f64.powi(half) * 2_f64.powi(bits - half)
}

/// The binary places after the point. NaN and the infinities have none.
fn fraction_bits(value: f64) -> i32 {
    const STORED: u32 = f64::MANTISSA_DIGITS - 1;
    if value == 0.0 || !value.is_finite() {
        return 0;
    }
    let exponent = (value.to_bits() >> STORED) & 0x7ff;
    let stored = value.to_bits() & ((1 << STORED) - 1);
    // The smallest numbers have no hidden first digit.
    let (digits, exponent) = match exponent {
        0 => (stored, 1),
        exponent => (stored | (1 << STORED), exponent),
    };
    let point = 1075 - exponent as i32 - digits.trailing_zeros().cast_signed();
    point.max(0)
}

/// The largest whole number up to which every one is a float.
const WHOLE: u64 = 1 << f64::MANTISSA_DIGITS;

/// Count the whole numbers that are floats. The next one after the largest is
/// infinity.
fn ranked(whole: f64) -> u64 {
    if whole < WHOLE as f64 {
        whole as u64
    } else {
        WHOLE + (whole.to_bits() - (WHOLE as f64).to_bits())
    }
}

fn unranked(rank: u64) -> Option<f64> {
    if rank < WHOLE {
        return Some(rank as f64);
    }
    let bits = (WHOLE as f64).to_bits().checked_add(rank - WHOLE)?;
    Some(f64::from_bits(bits)).filter(|value| *value > 0.0)
}

/// Letters, digits and signs, and then what nobody can see.
const ASCII: [u8; 128] = {
    let groups = [
        (b'a', b'z'),
        (b'0', b'9'),
        (b'A', b'Z'),
        (b' ', b'/'),
        (b':', b'@'),
        (b'[', b'`'),
        (b'{', 0x7f),
        (0, 0x1f),
    ];
    let mut order = [0; 128];
    let (mut group, mut next) = (0, 0);
    while group < groups.len() {
        let (mut byte, last) = groups[group];
        while byte <= last {
            order[next] = byte;
            next += 1;
            byte += 1;
        }
        group += 1;
    }
    order
};

fn char_rank(value: char) -> u64 {
    let place = ASCII.iter().position(|byte| char::from(*byte) == value);
    place.map_or(u64::from(u32::from(value)), |place| place as u64)
}

fn char_at_rank(rank: u64) -> Option<char> {
    match usize::try_from(rank).ok().and_then(|rank| ASCII.get(rank)) {
        Some(byte) => Some(char::from(*byte)),
        None => u32::try_from(rank).ok().and_then(char::from_u32),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: Number = Number {
        choice: 0,
        element: 0,
    };

    fn float(value: f64) -> Choice {
        Choice::Float {
            limits: FloatLimits::Any,
            value,
        }
    }

    #[test]
    fn floats_keep_their_order_and_come_back_from_their_distance() {
        let values = [
            0.0,
            1.0,
            -1.0,
            1000.0,
            9_007_199_254_740_992.0,
            1e300,
            f64::INFINITY,
            0.5,
            -2.5,
            0.75,
            0.1,
            5e-324,
            f64::NAN,
        ];
        for pair in values.windows(2) {
            let [small, large] = [pair[0], pair[1]].map(|value| [float(value)]);
            assert!(is_simpler(&small, &large), "{pair:?}");
            assert!(!is_simpler(&large, &small), "{pair:?}");
        }
        for value in &values[..values.len() - 1] {
            let mut list = [float(*value)];
            let distance = numbers(&list).1[0];
            FIRST.at_distance(&mut list, distance).unwrap();
            assert_eq!(list, [float(*value)]);
        }
    }

    #[test]
    fn rounding_leaves_out_binary_places() {
        for (bits, up, rounded) in [
            (0, false, 2.0),
            (0, true, 3.0),
            (1, false, 2.5),
            (2, true, 2.75),
        ] {
            let mut list = [float(2.7)];
            FIRST.round(&mut list, bits, up).unwrap();
            assert_eq!(list, [float(rounded)]);
        }
        assert_eq!(FIRST.round(&mut [float(2.5)], 1, true), None);
    }

    #[test]
    fn characters_have_an_order_of_their_own() {
        for rank in (0..0xd800).chain(0xe000..=0x10_ffff) {
            assert_eq!(char_at_rank(rank).map(char_rank), Some(rank));
        }
        assert_eq!(char_at_rank(0), Some('a'));
        assert_eq!(char_at_rank(0xd800), None);
    }
}
