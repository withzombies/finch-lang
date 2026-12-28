//! The values that a test draws from a `testing.Draw`. One process makes
//! several tries of its test, as a [`Plan`] of the runner says. Each try
//! draws by chance or repeats a list of choices.

pub mod calls;

use std::collections::VecDeque;
use std::sync::{Mutex, MutexGuard, PoisonError};

use finch_abi::draws::{
    Choice, DEFAULT_SEED, FloatLimits, MOST_BYTES, MOST_CHOICES, Plan, Tries, dice::Dice,
    list_to_bytes, simplest_int, size,
};
use finch_abi::symbols::TEST_DRAWS_ENV;
use finch_abi::test_case::RecordKind;

use crate::sync::bridge::{Clock as _, RuntimeClock};
use crate::test_case::{self, Limit};
use crate::test_counts::Counts;
use crate::test_log::record_bytes;
use crate::test_memory;

/// Where the values of a try come from.
enum Source {
    Dice(Dice),
    /// What is left of the list that this try repeats.
    List(VecDeque<Choice>),
    /// The same, and where the other values come from.
    Grown(VecDeque<Choice>, Dice),
    /// The same for a list that has to fit.
    Exact(VecDeque<Choice>),
}

impl Source {
    /// The next value of a list, unless an item or an end comes first. After a
    /// change of the list, this lets the items begin where they belong.
    fn value(list: &mut VecDeque<Choice>) -> Option<Choice> {
        match list.front()? {
            Choice::Item { .. } | Choice::End { .. } => None,
            _ => list.pop_front(),
        }
    }

    /// Whether the list has another item. Values that nobody wanted are gone.
    fn item(list: &mut VecDeque<Choice>) -> bool {
        while let Some(next) = list.pop_front() {
            match next {
                Choice::Item { .. } => return true,
                Choice::End { .. } => return false,
                _ => {}
            }
        }
        false
    }
}

struct Try {
    source: Source,
    traces: bool,
    /// Everything that it drew, if somebody could ask for it.
    kept: Option<Vec<Choice>>,
    choices: usize,
    bytes: usize,
    /// It draws something else than its exact list has.
    is_unfit: bool,
    /// It has drawn too much, and gets only the simplest values from now on.
    is_full: bool,
    /// How many drawn values the report has now.
    shown: u64,
}

impl Try {
    fn new(source: Source, traces: bool) -> Self {
        Self {
            source,
            traces,
            kept: None,
            choices: 0,
            bytes: 0,
            is_unfit: false,
            is_full: false,
            shown: 0,
        }
    }

    /// Take a value from the dice or from the list, and note it. `fits` reads
    /// a choice of the list, if it still fits what the test asks for.
    fn draw<T>(
        &mut self,
        by_chance: impl FnOnce(&mut Dice) -> T,
        fits: impl FnOnce(Choice) -> Option<T>,
        simplest: T,
        choice: impl Fn(&T) -> Choice,
    ) -> T {
        let value = match &mut self.source {
            _ if self.is_full || self.is_unfit => return simplest,
            Source::Dice(dice) => by_chance(dice),
            Source::List(list) => Source::value(list).and_then(fits).unwrap_or(simplest),
            Source::Grown(list, dice) => Source::value(list)
                .and_then(fits)
                .unwrap_or_else(|| by_chance(dice)),
            Source::Exact(list) => match list.pop_front() {
                None => simplest,
                // The limits are a part of what the test asks for.
                Some(next) => {
                    match fits(next.clone()).filter(|value| is_same(&choice(value), &next)) {
                        Some(value) => value,
                        None => {
                            self.note_unfit();
                            return simplest;
                        }
                    }
                }
            },
        };
        self.note(choice(&value));
        value
    }

    /// The next choice of an exact list is none of the test.
    fn note_unfit(&mut self) {
        self.is_unfit = true;
        record_bytes(RecordKind::Unfit, &(self.choices as u64).to_le_bytes());
    }

    fn note(&mut self, choice: Choice) {
        self.choices += 1;
        self.bytes += choice.bytes();
        self.is_full = self.choices > MOST_CHOICES || self.bytes > MOST_BYTES;
        if self.traces && !self.is_full {
            let mut bytes = Vec::new();
            choice.write(&mut bytes);
            record_bytes(RecordKind::Choice, &bytes);
        }
        if let Some(kept) = &mut self.kept {
            kept.push(choice);
        }
    }

    fn int(&mut self, low: i64, high: i64, by_chance: impl FnOnce(&mut Dice) -> i64) -> i64 {
        self.draw(
            by_chance,
            |choice| match choice {
                Choice::Int { value, .. } if (low..=high).contains(&value) => Some(value),
                _ => None,
            },
            simplest_int(low, high),
            |&value| Choice::Int { low, high, value },
        )
    }

    fn float(&mut self, limits: FloatLimits) -> f64 {
        self.draw(
            |dice| dice.float(limits),
            |choice| match choice {
                Choice::Float { value, .. } if limits.contains(value) => Some(value),
                _ => None,
            },
            limits.simplest(),
            |&value| Choice::Float { limits, value },
        )
    }

    fn text(&mut self, most: u64) -> String {
        self.draw(
            |dice| dice.text(most),
            |choice| match choice {
                Choice::Text { value, .. } if value.chars().count() as u64 <= most => Some(value),
                _ => None,
            },
            String::new(),
            |value| Choice::Text {
                most,
                value: value.clone(),
            },
        )
    }

    fn bytes(&mut self, most: u64) -> Vec<u8> {
        self.draw(
            |dice| dice.bytes(most),
            |choice| match choice {
                Choice::Bytes { value, .. } if value.len() as u64 <= most => Some(value),
                _ => None,
            },
            Vec::new(),
            |value| Choice::Bytes {
                most,
                value: value.clone(),
            },
        )
    }

    /// Whether `list` gets one more item, when `left` more are allowed.
    fn more(&mut self, list: u64, left: u64) -> bool {
        let more = match &mut self.source {
            _ if self.is_full || self.is_unfit => return false,
            Source::Dice(dice) => dice.more(left),
            Source::List(choices) => Source::item(choices) && left > 0,
            // After the list, chance decides.
            Source::Grown(choices, dice) if choices.is_empty() => dice.more(left),
            Source::Grown(choices, _) => Source::item(choices) && left > 0,
            Source::Exact(choices) => match choices.pop_front() {
                None | Some(Choice::End { .. }) => false,
                Some(Choice::Item { .. }) if left > 0 => true,
                Some(_) => {
                    self.note_unfit();
                    return false;
                }
            },
        };
        self.note(if more {
            Choice::Item { list }
        } else {
            Choice::End { list }
        });
        more
    }
}

/// Whether two choices are one. A NaN is the same as itself here.
fn is_same(left: &Choice, right: &Choice) -> bool {
    match (left, right) {
        (
            Choice::Float { limits, value },
            Choice::Float {
                limits: other_limits,
                value: other,
            },
        ) => limits == other_limits && value.to_bits() == other.to_bits(),
        _ => left == right,
    }
}

/// The tries of the running case.
struct Drawing {
    plan: Plan,
    /// The position of the next try in the plan.
    next: u64,
    /// When all tries together have to end, if they have one limit.
    end: Option<u64>,
    is_reported: bool,
    current: Try,
    counts: Option<Counts>,
}

const NS_PER_MS: u64 = 1_000_000;

impl Drawing {
    fn new(mut plan: Plan, now: u64, is_reported: bool) -> Self {
        let end = |left: u64| now.saturating_add(left.saturating_mul(NS_PER_MS));
        Self {
            end: plan.left_ms.map(end),
            is_reported,
            next: 0,
            counts: plan
                .counts
                .take()
                .map(|counting| Counts::new(counting, now)),
            current: Try::new(Source::List(VecDeque::new()), false),
            plan,
        }
    }

    fn has_next(&self, now: u64) -> bool {
        self.next < self.plan.tries.count()
            && self.counts.as_ref().is_none_or(|counts| counts.go_on(now))
    }

    /// Look at a try that has ended.
    fn end_try(&mut self, has_failed: bool) {
        let current = &mut self.current;
        if let Source::Exact(left) = &current.source
            && !(has_failed || current.is_unfit || left.is_empty())
        {
            current.note_unfit();
        }
        // The runner makes a failure again and looks for the list there.
        if let Some(counts) = &mut self.counts
            && let Some(kept) = current.kept.take()
            && !has_failed
            && !current.is_full
        {
            counts.end_try(size(&kept), || list_to_bytes(&kept));
        }
    }

    fn begin_try(&mut self, now: u64) -> Limit {
        let position = self.next;
        self.next += 1;
        // Nobody asks for the same list again.
        let take = |lists: &mut Vec<Vec<Choice>>| {
            let position = usize::try_from(position).ok();
            let list = position.and_then(|position| lists.get_mut(position));
            list.map(std::mem::take).unwrap_or_default().into()
        };
        let source = match &mut self.plan.tries {
            Tries::Seeded { seed, first, .. } => {
                Source::Dice(Dice::new(*seed, first.wrapping_add(position)))
            }
            Tries::Lists(lists) => Source::List(take(lists)),
            Tries::Grown { seed, first, lists } => {
                Source::Grown(take(lists), Dice::new(*seed, first.wrapping_add(position)))
            }
            Tries::Exact(list) => Source::Exact(std::mem::take(list).into()),
        };
        self.current = Try::new(source, self.plan.traces);
        if let Some(counts) = &self.counts {
            self.current.kept = Some(Vec::new());
            counts.begin_try();
        }
        record_bytes(RecordKind::Try, &position.to_le_bytes());
        let ms = self.plan.limit_ms;
        Limit {
            // Zero would mean no limit.
            ns: match self.end {
                Some(end) => end.saturating_sub(now).max(1),
                None => ms.saturating_mul(NS_PER_MS),
            },
            ms,
            is_each: self.end.is_none(),
        }
    }
}

static DRAWING: Mutex<Option<Drawing>> = Mutex::new(None);

fn drawing() -> MutexGuard<'static, Option<Drawing>> {
    DRAWING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Prepare the next try of a case that draws. The first one reads the plan of
/// the runner. Without a runner there are `tries` tries. Also returns whether
/// somebody reads what a failure of this try prints.
pub(crate) fn begin_try(tries: u64, limit_ms: u64) -> (Limit, bool) {
    let now = RuntimeClock.now_ns();
    let mut drawing = drawing();
    let drawing = drawing.get_or_insert_with(|| {
        let plan = std::env::var_os(TEST_DRAWS_ENV).map(|path| {
            let bytes = std::fs::read(path).ok();
            bytes
                .and_then(|bytes| Plan::read(&bytes))
                .unwrap_or_else(|| {
                    crate::trap::stop(
                        "finch runtime trap: the file with the values of a test is damaged",
                    )
                })
        });
        let is_alone = plan.is_none();
        let plan = plan.unwrap_or(Plan {
            limit_ms,
            left_ms: Some(limit_ms),
            traces: false,
            memory: None,
            counts: None,
            tries: Tries::Seeded {
                seed: DEFAULT_SEED,
                first: 1,
                count: tries,
            },
        });
        let is_reported = is_alone || plan.traces;
        Drawing::new(plan, now, is_reported)
    });
    if let Some(bytes) = drawing.plan.memory {
        test_memory::limit_try(bytes, drawing.next > 0);
    }
    (drawing.begin_try(now), drawing.is_reported)
}

/// Whether the case goes on after a try that did not fail. Otherwise the next
/// case can begin.
pub(crate) fn goes_on(has_failed: bool) -> bool {
    let mut drawing = drawing();
    if let Some(drawing) = drawing.as_mut() {
        drawing.end_try(has_failed);
    }
    let now = RuntimeClock.now_ns();
    let goes_on = !has_failed
        && drawing
            .as_ref()
            .is_some_and(|drawing| drawing.has_next(now));
    if !goes_on {
        *drawing = None;
    }
    goes_on
}

/// Whether the try that begins next has others before it in this process.
pub(crate) fn has_begun() -> bool {
    drawing().is_some()
}

/// Whether the runner gave this process its tries, and can give them to another.
pub(crate) fn has_plan() -> bool {
    std::env::var_os(TEST_DRAWS_ENV).is_some()
}

/// Whether the running try depends on drawn values.
pub(crate) fn has_drawn() -> bool {
    let drawing = drawing();
    drawing
        .as_ref()
        .is_some_and(|drawing| drawing.current.choices > 0)
}

/// Let the running try draw a value. One that has drawn too much fails.
fn draw<T>(value: impl FnOnce(&mut Try) -> T) -> T {
    let mut drawing = drawing();
    let Some(Drawing { current, .. }) = drawing.as_mut() else {
        crate::trap::stop(
            "finch runtime trap: only the test that takes a `testing.Draw` can use it",
        );
    };
    let [was_full, was_unfit] = [current.is_full, current.is_unfit];
    let value = value(current);
    let is_new = current.is_full && !was_full;
    let ends = current.is_unfit && !was_unfit;
    drop(drawing);
    if ends {
        test_case::end_unfit();
    }
    if is_new {
        test_case::end_with_failure(&format!(
            "one try drew more than {MOST_CHOICES} values or {} MiB of text and bytes. Draw a seed for \
             `random` instead, and make a large value from it",
            MOST_BYTES >> 20
        ));
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repeating(list: Vec<Choice>) -> Try {
        Try::new(Source::List(list.into()), false)
    }

    fn int(value: i64) -> Choice {
        Choice::Int {
            low: 0,
            high: 9,
            value,
        }
    }

    #[test]
    fn a_list_gives_the_same_values_and_what_does_not_fit_becomes_the_simplest() {
        let mut current = repeating(vec![int(7), int(8), int(9), int(1)]);
        let no_dice = |_: &mut Dice| i64::MIN;
        assert_eq!(current.int(0, 9, no_dice), 7);
        assert_eq!(current.int(2, 5, no_dice), 2);
        assert_eq!(current.text(4), "");
        assert_eq!(current.int(0, 9, no_dice), 1);
        assert_eq!(current.int(-5, -3, no_dice), -3);
        assert_eq!(current.choices, 5);
    }

    #[test]
    fn items_begin_where_they_belong_after_a_change() {
        let [item, end] = [Choice::Item { list: 0 }, Choice::End { list: 0 }];
        // The first item wants one number less than it got before, and the
        // second one more.
        let list = vec![item.clone(), int(1), int(2), item, int(3), end, int(4)];
        let mut current = repeating(list);
        let no_dice = |_: &mut Dice| i64::MIN;
        assert!(current.more(0, 5));
        assert_eq!(current.int(0, 9, no_dice), 1);
        assert!(current.more(0, 4));
        assert_eq!(current.int(0, 9, no_dice), 3);
        assert_eq!(current.int(0, 9, no_dice), 0);
        assert!(!current.more(0, 3));
        assert_eq!(current.int(0, 9, no_dice), 4);
        assert!(!current.more(0, 5));
    }

    #[test]
    fn a_try_that_draws_too_much_gets_the_simplest_values() {
        let mut current = Try::new(Source::Dice(Dice::new(1, 1)), false);
        while !current.is_full {
            assert!(current.choices <= MOST_CHOICES);
            current.more(0, u64::MAX);
        }
        assert!(!current.more(0, 9));
        assert_eq!(current.text(9), "");
        let mut current = repeating(vec![Choice::Text {
            most: 1 << 21,
            value: "a".repeat(MOST_BYTES + 1),
        }]);
        current.text(1 << 21);
        assert!(current.is_full);
    }

    #[test]
    fn a_plan_with_one_limit_counts_all_tries_together() {
        let plan = |left_ms| Plan {
            limit_ms: 10,
            left_ms,
            traces: false,
            memory: None,
            counts: None,
            tries: Tries::Seeded {
                seed: 1,
                first: 1,
                count: 2,
            },
        };
        let mut together = Drawing::new(plan(Some(10)), 100, true);
        assert_eq!(together.begin_try(100).ns, 10 * NS_PER_MS);
        assert_eq!(together.begin_try(4 * NS_PER_MS + 100).ns, 6 * NS_PER_MS);
        assert!(!together.has_next(100));
        assert_eq!(together.begin_try(u64::MAX).ns, 1);
        let mut each = Drawing::new(plan(None), 100, true);
        each.begin_try(100);
        let limit = each.begin_try(u64::MAX);
        assert!(limit.is_each && limit.ns == 10 * NS_PER_MS);
    }
}
