//! What a test with a `testing.Draw` tells its runner, and what the runner asks
//! of it. The values that one try draws are a list of choices. This list is the
//! test case: a try that gets the same list draws the same values.

/// One drawn value with its limits.
#[derive(Debug, Clone, PartialEq)]
pub enum Choice {
    Int {
        low: i64,
        high: i64,
        value: i64,
    },
    Float {
        limits: FloatLimits,
        value: f64,
    },
    /// At most `most` Unicode scalars.
    Text {
        most: u64,
        value: String,
    },
    Bytes {
        most: u64,
        value: Vec<u8>,
    },
    /// A list has one more item. The number tells the lists of a try apart, and
    /// one that began earlier has a smaller number.
    Item {
        list: u64,
    },
    /// The list has no more items. Every list notes this, also a full one.
    /// Otherwise the choices after it would change their meaning when an item
    /// is left out.
    End {
        list: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FloatLimits {
    Range {
        low: f64,
        high: f64,
    },
    /// Every value, also NaN and both infinities.
    Any,
}

/// Zero, or the end of the range that is nearest to it.
pub fn simplest_int(low: i64, high: i64) -> i64 {
    0.max(low).min(high)
}

impl FloatLimits {
    pub fn simplest(self) -> f64 {
        match self {
            Self::Range { low, high } => 0_f64.max(low).min(high),
            Self::Any => 0.0,
        }
    }

    pub fn contains(self, value: f64) -> bool {
        match self {
            Self::Range { low, high } => (low..=high).contains(&value),
            Self::Any => true,
        }
    }
}

/// The most choices of one try, and the most bytes in its texts and byte
/// arrays together.
pub const MOST_CHOICES: usize = 1 << 16;
pub const MOST_BYTES: usize = 1 << 20;

/// The seed unless a run names another one.
pub const DEFAULT_SEED: u64 = 1;

/// What one process of a drawing test runs. It ends at the first failure.
#[derive(Debug, Clone, PartialEq)]
pub struct Plan {
    pub limit_ms: u64,
    /// What is left of the limit, which then holds for all tries together.
    /// `None` gives the whole limit to each try.
    pub left_ms: Option<u64>,
    /// Record every choice before the test gets its value, and prepare for a
    /// report. Other tries only have to tell whether they fail.
    pub traces: bool,
    pub tries: Tries,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Tries {
    /// Draw by chance. A try depends on the seed and on its number alone.
    Seeded { seed: u64, first: u64, count: u64 },
    /// Repeat these lists. A value that no longer fits becomes the simplest.
    Lists(Vec<Vec<Choice>>),
}

impl Tries {
    pub fn count(&self) -> u64 {
        match self {
            Self::Seeded { count, .. } => *count,
            Self::Lists(lists) => lists.len() as u64,
        }
    }

    /// Leave out the first `done` tries.
    pub fn skip(&mut self, done: usize) {
        match self {
            Self::Seeded { first, count, .. } => {
                *first = first.saturating_add(done as u64);
                *count = count.saturating_sub(done as u64);
            }
            Self::Lists(lists) => {
                lists.drain(..done.min(lists.len()));
            }
        }
    }
}

mod wire {
    pub const INT: u8 = 1;
    pub const FLOAT: u8 = 2;
    pub const ANY_FLOAT: u8 = 3;
    pub const TEXT: u8 = 4;
    pub const BYTES: u8 = 5;
    pub const ITEM: u8 = 6;
    pub const END: u8 = 7;
    pub const SEEDED: u8 = 1;
    pub const LISTS: u8 = 2;
}

/// Reads little-endian numbers from the front.
struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn byte(&mut self) -> Option<u8> {
        let (&first, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(first)
    }

    fn number(&mut self) -> Option<u64> {
        let (first, rest) = self.0.split_first_chunk::<8>()?;
        self.0 = rest;
        Some(u64::from_le_bytes(*first))
    }

    fn int(&mut self) -> Option<i64> {
        self.number().map(u64::cast_signed)
    }

    fn float(&mut self) -> Option<f64> {
        self.number().map(f64::from_bits)
    }

    fn bytes(&mut self) -> Option<&'a [u8]> {
        let length = usize::try_from(self.number()?).ok()?;
        let (first, rest) = self.0.split_at_checked(length)?;
        self.0 = rest;
        Some(first)
    }

    fn choice(&mut self) -> Option<Choice> {
        Some(match self.byte()? {
            wire::INT => Choice::Int {
                low: self.int()?,
                high: self.int()?,
                value: self.int()?,
            },
            wire::FLOAT => Choice::Float {
                limits: FloatLimits::Range {
                    low: self.float()?,
                    high: self.float()?,
                },
                value: self.float()?,
            },
            wire::ANY_FLOAT => Choice::Float {
                limits: FloatLimits::Any,
                value: self.float()?,
            },
            wire::TEXT => Choice::Text {
                most: self.number()?,
                value: core::str::from_utf8(self.bytes()?).ok()?.to_owned(),
            },
            wire::BYTES => Choice::Bytes {
                most: self.number()?,
                value: self.bytes()?.to_vec(),
            },
            wire::ITEM => Choice::Item {
                list: self.number()?,
            },
            wire::END => Choice::End {
                list: self.number()?,
            },
            _ => return None,
        })
    }
}

fn put_numbers(out: &mut Vec<u8>, kind: u8, numbers: &[u64]) {
    out.push(kind);
    for number in numbers {
        out.extend(number.to_le_bytes());
    }
}

impl Choice {
    /// Append the choice in a form that [`Choice::read`] understands.
    pub fn write(&self, out: &mut Vec<u8>) {
        match self {
            Self::Int { low, high, value } => {
                let numbers = [low, high, value].map(|number| number.cast_unsigned());
                put_numbers(out, wire::INT, &numbers);
            }
            Self::Float { limits, value } => match limits {
                FloatLimits::Range { low, high } => {
                    let numbers = [low, high, value].map(|number| number.to_bits());
                    put_numbers(out, wire::FLOAT, &numbers);
                }
                FloatLimits::Any => put_numbers(out, wire::ANY_FLOAT, &[value.to_bits()]),
            },
            Self::Text { most, value } => {
                put_numbers(out, wire::TEXT, &[*most, value.len() as u64]);
                out.extend(value.as_bytes());
            }
            Self::Bytes { most, value } => {
                put_numbers(out, wire::BYTES, &[*most, value.len() as u64]);
                out.extend(value);
            }
            Self::Item { list } => put_numbers(out, wire::ITEM, &[*list]),
            Self::End { list } => put_numbers(out, wire::END, &[*list]),
        }
    }

    /// `None` if `bytes` is not exactly one choice.
    pub fn read(bytes: &[u8]) -> Option<Self> {
        let mut reader = Reader(bytes);
        reader.choice().filter(|_| reader.0.is_empty())
    }
}

impl Plan {
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = vec![u8::from(self.left_ms.is_some()), u8::from(self.traces)];
        out.extend(self.limit_ms.to_le_bytes());
        out.extend(self.left_ms.unwrap_or(0).to_le_bytes());
        match &self.tries {
            Tries::Seeded { seed, first, count } => {
                put_numbers(&mut out, wire::SEEDED, &[*seed, *first, *count]);
            }
            Tries::Lists(lists) => {
                put_numbers(&mut out, wire::LISTS, &[lists.len() as u64]);
                for list in lists {
                    out.extend((list.len() as u64).to_le_bytes());
                    for choice in list {
                        choice.write(&mut out);
                    }
                }
            }
        }
        out
    }

    /// `None` if `bytes` is damaged.
    pub fn read(bytes: &[u8]) -> Option<Self> {
        let mut reader = Reader(bytes);
        let [has_left, traces] = [reader.byte()? != 0, reader.byte()? != 0];
        let limit_ms = reader.number()?;
        let left_ms = Some(reader.number()?).filter(|_| has_left);
        let tries = match reader.byte()? {
            wire::SEEDED => Tries::Seeded {
                seed: reader.number()?,
                first: reader.number()?,
                count: reader.number()?,
            },
            wire::LISTS => {
                let mut lists = Vec::new();
                for _ in 0..reader.number()? {
                    let mut list = Vec::new();
                    for _ in 0..reader.number()? {
                        list.push(reader.choice()?);
                    }
                    lists.push(list);
                }
                Tries::Lists(lists)
            }
            _ => return None,
        };
        reader.0.is_empty().then_some(Self {
            limit_ms,
            left_ms,
            traces,
            tries,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plan_reads_back_and_damage_is_noticed() {
        let list = vec![
            Choice::Item { list: 3 },
            Choice::Int {
                low: i64::MIN,
                high: 4,
                value: -7,
            },
            Choice::Float {
                limits: FloatLimits::Range {
                    low: -0.5,
                    high: 2.0,
                },
                value: 1.25,
            },
            Choice::Float {
                limits: FloatLimits::Any,
                value: f64::INFINITY,
            },
            Choice::Text {
                most: 9,
                value: "wren\0é".into(),
            },
            Choice::Bytes {
                most: 4096,
                value: vec![0, 255],
            },
            Choice::End { list: 3 },
        ];
        let plans = [
            Tries::Lists(vec![list, Vec::new()]),
            Tries::Seeded {
                seed: u64::MAX,
                first: 251,
                count: 250,
            },
        ];
        for tries in plans {
            let plan = Plan {
                limit_ms: 60_000,
                left_ms: Some(20),
                traces: false,
                tries,
            };
            let mut bytes = plan.to_bytes();
            assert_eq!(Plan::read(&bytes), Some(plan));
            for end in 0..bytes.len() {
                assert_eq!(Plan::read(&bytes[..end]), None);
            }
            bytes.push(0);
            assert_eq!(Plan::read(&bytes), None);
        }
    }

    #[test]
    fn the_simplest_value_is_nearest_to_zero() {
        assert_eq!(simplest_int(-3, 4), 0);
        assert_eq!(simplest_int(2, 4), 2);
        assert_eq!(simplest_int(-9, -4), -4);
        let range = |low, high| FloatLimits::Range { low, high };
        assert_eq!(range(0.5, 1.0).simplest(), 0.5);
        assert_eq!(range(-1.0, -0.5).simplest(), -0.5);
        assert!(!range(0.0, 1.0).contains(f64::NAN) && FloatLimits::Any.contains(f64::NAN));
    }
}
