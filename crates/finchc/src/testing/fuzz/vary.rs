//! Change a list that reached something, so that the next try may reach more. The
//! program draws by chance where a changed list no longer fits, so no change can
//! make a list that is of no use.

use std::ops::Range;

use finch_abi::draws::{Choice, FloatLimits, dice::Dice};
use serde::{Deserialize, Serialize};

use crate::testing::smaller::items;

/// The texts and numbers in the code that is searched. Many places are only
/// reached with exactly one of them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Constants {
    pub texts: Vec<String>,
    pub numbers: Vec<i64>,
}

/// The most changes of one list. Half of them have one, a quarter two and so on.
const MOST_CHANGES: usize = 8;

/// The most elements that one change repeats.
const LONGEST_COPY: usize = 32;

/// `list` with some changes. `other` is a second list, for its parts.
pub(super) fn vary(
    mut list: Vec<Choice>,
    other: &[Choice],
    constants: &Constants,
    dice: &mut Dice,
) -> Vec<Choice> {
    for _ in 0..MOST_CHANGES {
        match dice.up_to(7) {
            0..=3 => change_value(&mut list, other, constants, dice),
            4 => repeat_item(&mut list, dice),
            5 => leave_out_item(&mut list, dice),
            6 => take_the_rest(&mut list, other, dice),
            _ => insert_item(&mut list, other, dice),
        }
        if dice.one_in(2) {
            break;
        }
    }
    list
}

/// A position below `count`, which is not zero.
fn below(dice: &mut Dice, count: usize) -> usize {
    usize::try_from(dice.up_to(count.saturating_sub(1) as u64)).unwrap_or(0)
}

fn any<'a, T>(dice: &mut Dice, items: &'a [T]) -> Option<&'a T> {
    items.get(below(dice, items.len()))
}

fn change_value(list: &mut [Choice], other: &[Choice], constants: &Constants, dice: &mut Dice) {
    let values: Vec<_> = (0..list.len())
        .filter(|index| !matches!(list[*index], Choice::Item { .. } | Choice::End { .. }))
        .collect();
    let Some(&index) = any(dice, &values) else {
        return;
    };
    match &mut list[index] {
        Choice::Int { low, high, value } => {
            let near = i64::from(dice.byte() % 16) + 1;
            let changed = match dice.up_to(3) {
                0 => value.checked_add(near),
                1 => value.checked_sub(near),
                2 => any(dice, &constants.numbers).copied(),
                _ => None,
            };
            let changed = changed.filter(|value| (*low..=*high).contains(value));
            *value = changed.unwrap_or_else(|| dice.int(*low, *high));
        }
        Choice::Float { limits, value } => {
            let changed = match dice.up_to(3) {
                0 => -*value,
                1 => *value * 2.0,
                2 => any(dice, &constants.numbers).map_or(*value, |number| *number as f64),
                _ => dice.float(*limits),
            };
            *value = if limits.contains(changed) && *limits != FloatLimits::Any {
                changed
            } else {
                dice.float(*limits)
            };
        }
        Choice::Text { most, value } => {
            let mut letters: Vec<_> = value.chars().collect();
            let part = match dice.up_to(3) {
                0 | 1 => any(dice, &constants.texts).map(|text| text.chars().collect()),
                2 => {
                    let number = any(dice, &constants.numbers).copied();
                    let letter = number.and_then(|number| u32::try_from(number).ok());
                    letter.and_then(char::from_u32).map(|letter| vec![letter])
                }
                _ => {
                    let texts = other.iter().filter_map(|choice| match choice {
                        Choice::Text { value, .. } => Some(value),
                        _ => None,
                    });
                    let texts: Vec<_> = texts.collect();
                    any(dice, &texts).map(|text| text.chars().collect())
                }
            };
            edit(&mut letters, part, dice, Dice::scalar);
            letters.truncate(usize::try_from(*most).unwrap_or(usize::MAX));
            *value = letters.into_iter().collect();
        }
        Choice::Bytes { most, value } => {
            let part = match dice.up_to(3) {
                0 => any(dice, &constants.texts).map(|text| text.clone().into_bytes()),
                1 | 2 => any(dice, &constants.numbers).map(|number| in_bytes(*number, dice)),
                _ => {
                    let bytes = other.iter().filter_map(|choice| match choice {
                        Choice::Bytes { value, .. } => Some(value),
                        _ => None,
                    });
                    let bytes: Vec<_> = bytes.collect();
                    any(dice, &bytes).map(|bytes| bytes.to_vec())
                }
            };
            edit(value, part, dice, Dice::byte);
            value.truncate(usize::try_from(*most).unwrap_or(usize::MAX));
        }
        Choice::Item { .. } | Choice::End { .. } => {}
    }
}

/// A number as a binary format would have it, in as few bytes as hold it.
fn in_bytes(number: i64, dice: &mut Dice) -> Vec<u8> {
    let bytes = number.to_be_bytes();
    let length = [1, 2, 4]
        .into_iter()
        .find(|length| number >> (8 * length) == 0)
        .unwrap_or(8);
    let mut bytes = bytes[8 - length..].to_vec();
    if dice.one_in(2) {
        bytes.reverse();
    }
    bytes
}

/// Change the elements of a text or of bytes. `part` is something to put in.
fn edit<T: Clone>(
    elements: &mut Vec<T>,
    part: Option<Vec<T>>,
    dice: &mut Dice,
    one: impl Fn(&mut Dice) -> T,
) {
    let start = below(dice, elements.len() + 1);
    let far = below(dice, LONGEST_COPY) + 1;
    let end = elements.len().min(start + far);
    match dice.up_to(5) {
        0 => {
            elements.splice(start..start, [one(dice)]);
        }
        1 if start < elements.len() => elements[start] = one(dice),
        2 => {
            elements.drain(start..end);
        }
        3 => {
            let copy = elements[start..end].to_vec();
            elements.splice(start..start, copy);
        }
        4 => {
            // In place of as many elements.
            let part = part.unwrap_or_else(|| vec![one(dice)]);
            let end = elements.len().min(start + part.len());
            elements.splice(start..end, part);
        }
        _ => {
            let part = part.unwrap_or_else(|| vec![one(dice)]);
            elements.splice(start..start, part);
        }
    }
}

/// The choices of one item of `list`.
fn any_item(list: &[Choice], dice: &mut Dice) -> Option<Range<usize>> {
    let lists = items(list);
    any(dice, &lists)
        .and_then(|items| any(dice, items))
        .cloned()
}

fn repeat_item(list: &mut Vec<Choice>, dice: &mut Dice) {
    if let Some(item) = any_item(list, dice) {
        let copy = list[item.clone()].to_vec();
        list.splice(item.end..item.end, copy);
    }
}

fn leave_out_item(list: &mut Vec<Choice>, dice: &mut Dice) {
    if let Some(item) = any_item(list, dice) {
        list.drain(item);
    }
}

/// Begin one more item somewhere. It is one of `other`, or by chance.
fn insert_item(list: &mut Vec<Choice>, other: &[Choice], dice: &mut Dice) {
    let places = (0..list.len()).filter_map(|index| match list[index] {
        Choice::Item { list } | Choice::End { list } => Some((index, list)),
        _ => None,
    });
    let places: Vec<_> = places.collect();
    let Some(&(index, number)) = any(dice, &places) else {
        return;
    };
    let mut item = vec![Choice::Item { list: number }];
    if dice.one_in(2)
        && let Some(range) = any_item(other, dice)
    {
        item.extend_from_slice(&other[range.start + 1..range.end]);
    }
    list.splice(index..index, item);
}

/// Go on like `other` from some choice on, or by chance.
fn take_the_rest(list: &mut Vec<Choice>, other: &[Choice], dice: &mut Dice) {
    if list.is_empty() {
        return;
    }
    let at = below(dice, list.len());
    let same = other.iter().enumerate();
    let same = same.filter(|(_, choice)| asks_the_same(&list[at], choice));
    let same: Vec<_> = same.map(|(index, _)| index).collect();
    let rest = any(dice, &same).map(|from| other[*from..].to_vec());
    list.truncate(at);
    list.extend(rest.unwrap_or_default());
}

/// Whether the test could have drawn both at one place.
fn asks_the_same(left: &Choice, right: &Choice) -> bool {
    use Choice::{Bytes, End, Float, Int, Item, Text};
    match (left, right) {
        (
            Int { low, high, .. },
            Int {
                low: a, high: b, ..
            },
        ) => (low, high) == (a, b),
        (Float { limits, .. }, Float { limits: other, .. }) => limits == other,
        (Text { most, .. }, Text { most: other, .. })
        | (Bytes { most, .. }, Bytes { most: other, .. }) => most == other,
        (Item { .. } | End { .. }, Item { .. } | End { .. }) => true,
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_keep_their_limits_and_constants_come_in() {
        let list = vec![
            Choice::Item { list: 1 },
            Choice::Int {
                low: -3,
                high: 900,
                value: 5,
            },
            Choice::Text {
                most: 6,
                value: "wren".into(),
            },
            Choice::Item { list: 1 },
            Choice::Bytes {
                most: 5,
                value: vec![1, 2],
            },
            Choice::End { list: 1 },
            Choice::Float {
                limits: FloatLimits::Range {
                    low: 0.0,
                    high: 1.0,
                },
                value: 0.5,
            },
        ];
        let constants = Constants {
            texts: vec!["\"é".into()],
            numbers: vec![777, 0x1f8b],
        };
        let mut dice = Dice::new(1, 1);
        let mut seen = [false; 6];
        let mut longest = 0;
        for _ in 0..20_000 {
            // A matching donor always supplies a suffix. With no donor,
            // cutting at the first choice leaves the whole try to chance.
            let other = if dice.one_in(2) { &list[..] } else { &[] };
            let changed = vary(list.clone(), other, &constants, &mut dice);
            longest = longest.max(changed.len());
            for choice in &changed {
                match choice {
                    Choice::Int { low, high, value } => {
                        assert!((low..=high).contains(&value));
                        seen[0] |= *value == 777;
                    }
                    Choice::Float { limits, value } => assert!(limits.contains(*value)),
                    Choice::Text { most, value } => {
                        assert!(value.chars().count() as u64 <= *most);
                        seen[1] |= value.contains("\"é");
                    }
                    Choice::Bytes { most, value } => {
                        assert!(value.len() as u64 <= *most);
                        seen[2] |= value.windows(2).any(|pair| pair == [0x1f, 0x8b]);
                        seen[3] |= value.windows(2).any(|pair| pair == [0x8b, 0x1f]);
                    }
                    Choice::Item { .. } | Choice::End { .. } => {}
                }
            }
            seen[4] |= changed.is_empty();
            seen[5] |= changed.len() > list.len();
        }
        assert_eq!(seen, [true; 6]);
        assert!(longest < 200, "{longest}");
    }

    #[test]
    fn numbers_take_as_few_bytes_as_hold_them() {
        let mut dice = Dice::new(1, 1);
        for (number, length) in [
            (0, 1),
            (255, 1),
            (256, 2),
            (65_536, 4),
            (1 << 32, 8),
            (-1, 8),
        ] {
            assert_eq!(in_bytes(number, &mut dice).len(), length);
        }
    }
}
