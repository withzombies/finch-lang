//! Make a failing list of choices smaller. This module proposes lists and hears
//! which of them still fail. It decides the order of the proposals by itself,
//! so the result does not depend on how many ran at the same time.
//!
//! It leaves out items of a list and parts of a text, makes numbers smaller,
//! does both for two equal parts together, and takes from one number to give to
//! the next. It begins again until nothing of this helps.

mod values;

use std::collections::HashSet;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::ops::Range;

use finch_abi::draws::Choice;

use values::{Number, is_equal, is_simpler, numbers};

/// A failure that is still not small after so many tries is good enough.
pub(super) const MOST_TRIES: usize = 5000;

/// How far apart two equal parts can be. Without this, a long list would have
/// too many pairs.
const MOST_APART: usize = 256;

#[derive(Clone)]
pub(super) struct Smaller {
    best: Parts,
    stage: Stage,
    /// The part of the best list that changes now, and an equal one with it.
    first: usize,
    second: usize,
    step: Step,
    /// Something helped since the first stage.
    has_helped: bool,
    /// Hashes of the best lists and of those that did not help.
    tried: HashSet<u64>,
    pub(super) tries: usize,
}

/// A list of choices, and what can change in it.
#[derive(Clone)]
struct Parts {
    list: Vec<Choice>,
    sequences: Vec<Sequence>,
    numbers: Vec<Number>,
    /// How far each number is from the simplest one.
    distances: Vec<u64>,
}

/// Something that can lose elements.
#[derive(Clone)]
enum Sequence {
    /// The choices of each item of a list.
    Items(Vec<Range<usize>>),
    /// A text or bytes, and the number of their elements.
    Elements { choice: usize, count: usize },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Cut,
    Lower,
    CutBoth,
    LowerBoth,
    /// Take from one number and give to the next one of the same kind.
    Give,
    Done,
}

/// How far the current part is.
#[derive(Clone, Copy)]
enum Step {
    Begin,
    /// Leave out `size` elements before `end`.
    Cut {
        size: usize,
        end: usize,
    },
    Mirror,
    /// Round a float to `bits` binary places.
    Round {
        bits: i32,
        up: bool,
    },
    /// The test passes with this number at the distance `passes`.
    Halve {
        passes: u64,
    },
}

impl Smaller {
    pub(super) fn new(list: Vec<Choice>) -> Self {
        let mut smaller = Self {
            tried: HashSet::from([fingerprint(&list)]),
            best: Parts::new(list),
            stage: Stage::Cut,
            first: 0,
            second: 0,
            step: Step::Begin,
            has_helped: false,
            tries: 0,
        };
        smaller.seek(0, 0);
        smaller
    }

    /// The next list to try, or `None` when no list is left. It stays the same
    /// until [`Self::reject`] or [`Self::accept`].
    pub(super) fn propose(&mut self) -> Option<Vec<Choice>> {
        while self.stage != Stage::Done && self.tries < MOST_TRIES {
            match self.changed() {
                Some(list) if !self.tried.contains(&fingerprint(&list)) => return Some(list),
                _ => self.step_on(),
            }
        }
        None
    }

    /// The proposed list does not fail, or not in the same way.
    pub(super) fn reject(&mut self) {
        if let Some(list) = self.changed() {
            self.tried.insert(fingerprint(&list));
        }
        self.tries += 1;
        self.step_on();
    }

    /// The proposed list fails, and `drawn` is what the test drew from it. This
    /// is a rejection if that is not simpler. Returns whether it is.
    pub(super) fn accept(&mut self, drawn: Vec<Choice>) -> bool {
        if !is_simpler(&drawn, &self.best.list) {
            self.reject();
            return false;
        }
        self.tries += 1;
        self.has_helped = true;
        self.tried.insert(fingerprint(&drawn));
        self.best = Parts::new(drawn);
        match self.step {
            // Go on before the elements that are gone.
            Step::Cut { size, end } => self.cut_before(size, end.saturating_sub(size)),
            Step::Halve { .. } => {}
            // The next part may have moved here.
            Step::Begin => self.seek(self.first, self.second),
            Step::Mirror | Step::Round { .. } => self.step = Step::Halve { passes: 0 },
        }
        true
    }

    fn is_cutting(&self) -> bool {
        matches!(self.stage, Stage::Cut | Stage::CutBoth)
    }

    fn is_double(&self) -> bool {
        matches!(self.stage, Stage::CutBoth | Stage::LowerBoth)
    }

    /// The best list with the change of the current step, if that is one.
    fn changed(&self) -> Option<Vec<Choice>> {
        let mut list = self.best.list.clone();
        match self.stage {
            Stage::Cut | Stage::CutBoth => self.cut(&mut list)?,
            Stage::Give => self.give(&mut list)?,
            Stage::Lower | Stage::LowerBoth => self.lower(&mut list)?,
            Stage::Done => return None,
        }
        Some(list)
    }

    fn cut(&self, list: &mut Vec<Choice>) -> Option<()> {
        let first = self.best.sequences.get(self.first)?;
        let range = match self.step {
            Step::Begin => 0..first.count(),
            Step::Cut { size, end } => end.saturating_sub(size)..end,
            _ => return None,
        };
        if self.is_double() {
            // The later one first, so that the other one keeps its place.
            self.best
                .sequences
                .get(self.second)?
                .remove(range.clone(), list)?;
        }
        first.remove(range, list)
    }

    fn lower(&self, list: &mut [Choice]) -> Option<()> {
        let distance = *self.best.distances.get(self.first)?;
        let both = [self.first, self.second];
        for index in both.into_iter().take(if self.is_double() { 2 } else { 1 }) {
            let number = self.best.numbers.get(index)?;
            match self.step {
                Step::Begin => number.simplify(list)?,
                Step::Mirror => number.mirror(list)?,
                Step::Round { bits, up } => number.round(list, bits, up)?,
                Step::Halve { passes } => number.at_distance(list, middle(passes, distance)?)?,
                Step::Cut { .. } => return None,
            }
        }
        Some(())
    }

    fn give(&self, list: &mut [Choice]) -> Option<()> {
        let distance = |index| self.best.distances.get(index).copied();
        let [first, second] = [distance(self.first)?, distance(self.second)?];
        let left = match self.step {
            Step::Begin => self.least_left(),
            Step::Halve { passes } => middle(passes, first)?,
            _ => return None,
        };
        let more = second.checked_add(first.checked_sub(left)?)?;
        self.best.numbers.get(self.first)?.at_distance(list, left)?;
        self.best.numbers.get(self.second)?.at_distance(list, more)
    }

    /// The least distance of a number that gives, since the other one can take
    /// only so much.
    fn least_left(&self) -> u64 {
        let best = &self.best;
        let taker = best.numbers.get(self.second);
        let room = taker.and_then(|taker| taker.room(&best.list));
        let distance = best.distances.get(self.first).copied();
        distance.unwrap_or(0).saturating_sub(room.unwrap_or(0))
    }

    /// Go to the next step, part or stage. The current change did not help.
    fn step_on(&mut self) {
        self.step = match self.step {
            Step::Cut { size, end } => {
                return self.cut_before(size, end.saturating_sub(size));
            }
            Step::Begin if self.is_cutting() => {
                let count = self.sequence_count();
                return self.cut_before(count.div_ceil(2), count);
            }
            Step::Begin if self.stage == Stage::Give => Step::Halve {
                passes: self.least_left(),
            },
            Step::Begin => Step::Mirror,
            Step::Mirror => Step::Round { bits: 0, up: false },
            Step::Round { bits, up } if bits < self.fraction_bits() => Step::Round {
                bits: bits + i32::from(up),
                up: !up,
            },
            Step::Round { .. } => Step::Halve { passes: 0 },
            Step::Halve { passes } => {
                let distance = self.best.distances.get(self.first);
                match distance.and_then(|distance| middle(passes, *distance)) {
                    Some(passes) => Step::Halve { passes },
                    None => return self.next_part(),
                }
            }
        };
    }

    fn fraction_bits(&self) -> i32 {
        let number = self.best.numbers.get(self.first);
        number.map_or(0, |number| number.fraction_bits(&self.best.list))
    }

    fn sequence_count(&self) -> usize {
        let sequence = self.best.sequences.get(self.first);
        sequence.map_or(0, Sequence::count)
    }

    /// Leave out `size` elements before `end` next. At the front, begin again at
    /// the end with half as many.
    fn cut_before(&mut self, size: usize, end: usize) {
        let count = self.sequence_count();
        self.step = match (size, end) {
            _ if count == 0 => return self.seek(self.first, self.second),
            (0 | 1, 0) => return self.next_part(),
            (_, 0) => Step::Cut {
                size: (size / 2).min(count),
                end: count,
            },
            _ => Step::Cut { size, end },
        };
    }

    fn next_part(&mut self) {
        if self.is_double() {
            self.seek(self.first, self.second + 1);
        } else {
            self.seek(self.first + 1, 0);
        }
    }

    /// Begin with the next part, or pair of parts, that this stage can change.
    /// It is the given one or comes after it. If there is none, a new stage
    /// begins.
    fn seek(&mut self, mut first: usize, mut second: usize) {
        self.step = Step::Begin;
        let count = if self.is_cutting() {
            self.best.sequences.len()
        } else {
            self.best.numbers.len()
        };
        while first < count {
            if self.best.can_change(self.stage, first) {
                let partner = match self.stage {
                    Stage::Cut | Stage::Lower => Some(0),
                    stage => {
                        let end = count.min(first + 1 + MOST_APART);
                        let mut later = second.max(first + 1)..end;
                        later.find(|second| self.best.fit(stage, first, *second))
                    }
                };
                if let Some(second) = partner {
                    (self.first, self.second) = (first, second);
                    return;
                }
            }
            first += 1;
            second = 0;
        }
        self.stage = match self.stage {
            Stage::Cut => Stage::Lower,
            Stage::Lower => Stage::CutBoth,
            Stage::CutBoth => Stage::LowerBoth,
            Stage::LowerBoth => Stage::Give,
            Stage::Give if std::mem::take(&mut self.has_helped) => Stage::Cut,
            Stage::Give | Stage::Done => {
                self.stage = Stage::Done;
                return;
            }
        };
        self.seek(0, 0);
    }
}

impl Parts {
    fn new(list: Vec<Choice>) -> Self {
        let (numbers, distances) = numbers(&list);
        Self {
            sequences: sequences(&list),
            distances,
            numbers,
            list,
        }
    }

    fn can_change(&self, stage: Stage, index: usize) -> bool {
        match stage {
            Stage::Cut | Stage::CutBoth => {
                let sequence = self.sequences.get(index);
                sequence.is_some_and(|sequence| sequence.count() > 0)
            }
            Stage::Give => self.distances.get(index).is_some_and(|far| *far > 0),
            Stage::Lower | Stage::LowerBoth => {
                let number = self.numbers.get(index).zip(self.distances.get(index));
                number.is_some_and(|(number, far)| !number.is_simplest(*far, &self.list))
            }
            Stage::Done => false,
        }
    }

    /// Whether a stage can change these two parts together.
    fn fit(&self, stage: Stage, first: usize, second: usize) -> bool {
        if stage == Stage::CutBoth {
            let sequence = |index| {
                self.sequences
                    .get(index)
                    .and_then(|sequence: &Sequence| sequence.choices(&self.list))
            };
            let (Some(first), Some(second)) = (sequence(first), sequence(second)) else {
                return false;
            };
            return first.len() == second.len()
                && first.iter().zip(second).all(|(a, b)| is_equal(a, b));
        }
        let (Some(a), Some(b)) = (self.numbers.get(first), self.numbers.get(second)) else {
            return false;
        };
        if stage == Stage::Give {
            return a.is_like(*b, &self.list);
        }
        self.distances.get(first) == self.distances.get(second) && a.is_same_kind(*b, &self.list)
    }
}

impl Sequence {
    fn count(&self) -> usize {
        match self {
            Self::Items(items) => items.len(),
            Self::Elements { count, .. } => *count,
        }
    }

    fn choices<'a>(&self, list: &'a [Choice]) -> Option<&'a [Choice]> {
        match self {
            Self::Items(items) => list.get(items.first()?.start..items.last()?.end),
            Self::Elements { choice, .. } => list.get(*choice..=*choice),
        }
    }

    /// Remove these elements. `None` if there are none.
    fn remove(&self, range: Range<usize>, list: &mut Vec<Choice>) -> Option<()> {
        if range.is_empty() {
            return None;
        }
        match self {
            Self::Items(items) => {
                let items = items.get(range)?;
                let choices = items.first()?.start..items.last()?.end;
                list.get(choices.clone())?;
                list.drain(choices);
            }
            Self::Elements { choice, .. } => match list.get_mut(*choice)? {
                Choice::Text { value, .. } => {
                    let kept = value.chars().enumerate();
                    let kept = kept.filter(|(index, _)| !range.contains(index));
                    *value = kept.map(|(_, scalar)| scalar).collect();
                }
                Choice::Bytes { value, .. } => {
                    value.get(range.clone())?;
                    value.drain(range);
                }
                _ => return None,
            },
        }
        Some(())
    }
}

/// The choices of each item, for each list that has some.
pub(super) fn items(list: &[Choice]) -> Vec<Vec<Range<usize>>> {
    let items = |sequence| match sequence {
        Sequence::Items(items) => Some(items),
        Sequence::Elements { .. } => None,
    };
    sequences(list).into_iter().filter_map(items).collect()
}

/// Everything in `list` that can lose elements, from the front.
fn sequences(list: &[Choice]) -> Vec<Sequence> {
    let mut found = Vec::new();
    // The lists around the current choice: their numbers, and which of `found`
    // they are.
    let mut open: Vec<(u64, usize)> = Vec::new();
    for (index, choice) in list.iter().enumerate() {
        let (number, is_item) = match choice {
            Choice::Item { list } => (*list, true),
            Choice::End { list } => (*list, false),
            Choice::Text { value, .. } => {
                let count = value.chars().count();
                found.push(Sequence::Elements {
                    choice: index,
                    count,
                });
                continue;
            }
            Choice::Bytes { value, .. } => {
                let count = value.len();
                found.push(Sequence::Elements {
                    choice: index,
                    count,
                });
                continue;
            }
            Choice::Int { .. } | Choice::Float { .. } => continue,
        };
        // This ends the last item of the same list. A list that began later is
        // over too, even without an end, because somebody left its loop.
        while let Some((inner, place)) = open.pop_if(|(inner, _)| *inner >= number) {
            if let Some(Sequence::Items(items)) = found.get_mut(place)
                && let Some(last) = items.last_mut()
            {
                last.end = index;
            }
            if inner == number && is_item {
                open.push((inner, place));
                break;
            }
        }
        if is_item {
            let place = match open.last() {
                Some((inner, place)) if *inner == number => *place,
                _ => {
                    found.push(Sequence::Items(Vec::new()));
                    open.push((number, found.len() - 1));
                    found.len() - 1
                }
            };
            if let Some(Sequence::Items(items)) = found.get_mut(place) {
                items.push(index..list.len());
            }
        }
    }
    found
}

/// Halfway between a distance that passes and one that fails.
fn middle(passes: u64, fails: u64) -> Option<u64> {
    let between = fails.checked_sub(passes).filter(|between| *between > 1)?;
    Some(passes + between / 2)
}

fn fingerprint(list: &[Choice]) -> u64 {
    let mut bytes = Vec::new();
    list.iter().for_each(|choice| choice.write(&mut bytes));
    let mut hasher = DefaultHasher::new();
    bytes.hash(&mut hasher);
    hasher.finish()
}

#[cfg(test)]
mod tests;
