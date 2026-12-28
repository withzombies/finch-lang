//! Values by chance for one try of a test. Values that often break a program,
//! such as the ends of a range, come more often than the others. A test program
//! draws them, and `finch fuzz` changes old lists with them.

use super::{FloatLimits, simplest_int};

/// SplitMix64. A try has a generator of its own, so its values depend on the
/// seed and on its number alone.
pub struct Dice(u64);

const STEP: u64 = 0x9e37_79b9_7f4a_7c15;

impl Dice {
    pub fn new(seed: u64, number: u64) -> Self {
        let mixed = Self(seed).word() ^ Self(!number).word().rotate_left(17);
        Self(mixed)
    }

    pub fn word(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(STEP);
        let mut word = self.0;
        word = (word ^ (word >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        word = (word ^ (word >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        word ^ (word >> 31)
    }

    /// From zero up to and including `most`.
    pub fn up_to(&mut self, most: u64) -> u64 {
        let places = u128::from(most) + 1;
        ((u128::from(self.word()) * places) >> 64) as u64
    }

    pub fn one_in(&mut self, count: u64) -> bool {
        self.up_to(count.saturating_sub(1)) == 0
    }

    fn any_of<T: Copy>(&mut self, items: &[T], otherwise: T) -> T {
        let last = items.len().saturating_sub(1) as u64;
        items
            .get(self.up_to(last) as usize)
            .copied()
            .unwrap_or(otherwise)
    }

    /// Every value of the range is as likely as any other.
    pub fn even(&mut self, low: i64, high: i64) -> i64 {
        low.wrapping_add_unsigned(self.up_to(high.abs_diff(low)))
    }

    pub fn int(&mut self, low: i64, high: i64) -> i64 {
        let simplest = simplest_int(low, high);
        if self.one_in(10) {
            return self.any_of(&[low, high, simplest], simplest);
        }
        if self.one_in(4) {
            // A small number, even if the range is huge.
            let far = self.word() >> self.up_to(63);
            let near = if self.one_in(2) {
                simplest.checked_add_unsigned(far)
            } else {
                simplest.checked_sub_unsigned(far)
            };
            if let Some(near) = near.filter(|near| (low..=high).contains(near)) {
                return near;
            }
        }
        self.even(low, high)
    }

    fn unit(&mut self) -> f64 {
        (self.word() >> 11) as f64 / (1_u64 << 53) as f64
    }

    pub fn float(&mut self, limits: FloatLimits) -> f64 {
        let FloatLimits::Range { low, high } = limits else {
            return self.any_float();
        };
        let simplest = limits.simplest();
        if self.one_in(10) {
            return self.any_of(&[low, high, simplest], simplest);
        }
        let part = self.unit();
        // The width of the range may be infinite.
        let value = (low * (1.0 - part) + high * part).clamp(low, high);
        if self.one_in(4) {
            let whole = value.trunc();
            if limits.contains(whole) {
                return whole;
            }
        }
        value
    }

    fn any_float(&mut self) -> f64 {
        const ODD: [f64; 12] = [
            0.0,
            -0.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MAX,
            f64::MIN,
            f64::MIN_POSITIVE,
            f64::EPSILON,
            5e-324,
            9_007_199_254_740_993.0,
            0.1,
        ];
        match self.up_to(3) {
            0 => self.any_of(&ODD, 0.0),
            1 => self.int(-1000, 1000) as f64,
            2 => self.int(-1_000_000, 1_000_000) as f64 / self.even(1, 1000) as f64,
            _ => f64::from_bits(self.word()),
        }
    }

    pub fn text(&mut self, most: u64) -> String {
        (0..self.length(most)).map(|_| self.scalar()).collect()
    }

    pub fn bytes(&mut self, most: u64) -> Vec<u8> {
        (0..self.length(most)).map(|_| self.byte()).collect()
    }

    fn length(&mut self, most: u64) -> u64 {
        let most = i64::try_from(most).unwrap_or(i64::MAX);
        self.int(0, most).unsigned_abs()
    }

    pub fn byte(&mut self) -> u8 {
        match self.up_to(7) {
            0 => self.any_of(&[0, 1, 0x7f, 0x80, 0xff], 0),
            1 | 2 => self.even(0x20, 0x7e) as u8,
            _ => self.word() as u8,
        }
    }

    pub fn scalar(&mut self) -> char {
        /// Ends of lines, invisible characters, some that join their
        /// neighbours and some that change their length with their case.
        const ODD: [char; 21] = [
            '\0',
            '\t',
            '\n',
            '\r',
            '\u{1b}',
            '\u{7f}',
            '\u{85}',
            '\u{a0}',
            '\u{ad}',
            'é',
            'ß',
            'İ',
            '\u{301}',
            '\u{200d}',
            '\u{202e}',
            '\u{2028}',
            '\u{fe0f}',
            '\u{feff}',
            '\u{fffd}',
            '🐦',
            '\u{1f1eb}',
        ];
        let code = match self.up_to(19) {
            0..=10 => {
                let letters = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
                u32::from(self.any_of(letters, b'a'))
            }
            11..=14 => self.even(0x20, 0x7e) as u32,
            15 | 16 => return self.any_of(&ODD, 'é'),
            17 => self.even(0x80, 0x7ff) as u32,
            _ => self.even(0x80, 0x10_ffff) as u32,
        };
        // A surrogate is no scalar.
        char::from_u32(code).unwrap_or('\u{fffd}')
    }

    /// Whether a list gets one more item, when `left` more are allowed. So
    /// every length is as likely as any other.
    pub fn more(&mut self, left: u64) -> bool {
        self.up_to(left) > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_keep_their_limits_and_ends_come_often() {
        let mut dice = Dice::new(1, 1);
        let mut seen = [0; 3];
        for _ in 0..3000 {
            for (low, high) in [
                (i64::MIN, i64::MAX),
                (-3, 900),
                (7, 7),
                (i64::MAX - 1, i64::MAX),
            ] {
                let value = dice.int(low, high);
                assert!((low..=high).contains(&value));
            }
            match dice.int(-3, 900) {
                -3 => seen[0] += 1,
                900 => seen[1] += 1,
                0 => seen[2] += 1,
                _ => {}
            }
            let (low, high) = (-0.25, f64::MAX);
            let range = FloatLimits::Range { low, high };
            assert!(range.contains(dice.float(range)));
            assert!(dice.text(9).chars().count() <= 9);
            assert!(dice.bytes(5).len() <= 5);
        }
        assert!(seen.iter().all(|count| *count > 50), "{seen:?}");
    }

    #[test]
    fn every_length_of_a_list_is_as_likely() {
        let mut dice = Dice::new(1, 2);
        let mut lengths = [0; 5];
        for _ in 0..5000 {
            let length = (0..4).take_while(|n| dice.more(4 - n)).count();
            lengths[length] += 1;
        }
        assert!(
            lengths.iter().all(|n| (850..1150).contains(n)),
            "{lengths:?}"
        );
    }

    #[test]
    fn a_try_depends_on_the_seed_and_its_number() {
        let first = |seed, number| Dice::new(seed, number).word();
        assert_eq!(first(1, 45), first(1, 45));
        let all: std::collections::HashSet<u64> = (0..50)
            .flat_map(|seed| (0..50).map(move |number| first(seed, number)))
            .collect();
        assert_eq!(all.len(), 2500);
    }
}
