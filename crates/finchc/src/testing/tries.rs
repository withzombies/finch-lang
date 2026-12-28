//! A test that draws values. Its tries run in groups, each in a process of its
//! own, and the first try that fails counts. Then its values are made smaller,
//! and the last process that failed gives the report.
//!
//! The groups and all lists of values depend only on the test, the seed and the
//! number of tries. So one job and many give the same report.

use std::ops::ControlFlow;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, Scope};
use std::time::{Duration, Instant};

use finch_abi::draws::{Choice, DEFAULT_SEED, MOST_CHOICES, Plan, Tries};

use super::process::{Case, Ended};
use super::smaller::Smaller;
use super::{Finished, Outcome, RunOptions, milliseconds};
use crate::live::Place;

/// Jobs that no case uses.
pub(super) struct Slots(AtomicUsize);

impl Slots {
    pub(super) fn new(free: usize) -> Self {
        Self(AtomicUsize::new(free))
    }

    fn take(&self) -> bool {
        let less = |free: usize| free.checked_sub(1);
        let taken = self
            .0
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, less);
        taken.is_ok()
    }

    pub(super) fn give_back(&self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

/// A test is split into this many groups, unless they get too small or large.
const GROUPS: u64 = 8;
const SMALLEST_GROUP: u64 = 5;
const LARGEST_GROUP: u64 = 250;

/// Give up when a test left out nine tries of ten.
const MOST_FOR_ONE: u64 = 10;

/// A try that takes more than this part of the limit of its test hangs.
const HANGS: u32 = 6;
/// While we look for smaller values, this part of the limit has to be enough to
/// tell. There are many tries, and the last one is checked again.
const SEEMS_TO_HANG: u32 = 60;
const LEAST_LIMIT: Duration = Duration::from_millis(100);

const NOT_ALONE: &str = "This try passes alone. The program keeps something from one try to \
                         the next, or the order of its tasks matters";
const TOO_SLOW: &str = "No try hangs, but all together are too slow. Ask for fewer with \
                        `@Test(tries: 100)`, or for more time with `limit:`";
const NEAR_ITS_LIMIT: &str = "It passed when it ran again. Its memory is close to the limit, and \
                              changes a little from run to run";
const HANGS_ALONE: &str = "It hangs: a try may take a sixth of the time for all of them";

/// The most lists that one process tries.
const LARGEST_BATCH: usize = 64;

/// The most drawn values that a report shows.
const MOST_SHOWN: usize = 50;

pub(super) struct Search<'a> {
    case: Case<'a>,
    limit: Duration,
    seed: u64,
    tries: u64,
    slots: &'a Slots,
}

/// How the tries ended.
enum Found {
    Nothing,
    /// The test left out too many of the `made` tries.
    TooFew {
        kept: u64,
        made: u64,
        why: Option<String>,
    },
    /// `seeded` gives this try its values. The test had wanted `kept` tries
    /// before it.
    End {
        seeded: u64,
        kept: u64,
        ended: Ended,
    },
}

/// The smallest failure that we found.
struct Smallest {
    ended: Ended,
    tries: usize,
    has_run_out: bool,
}

impl<'a> Search<'a> {
    /// `tries` is the number of the test itself, and the limit fits it. More of
    /// them get more time.
    pub(super) fn new(
        case: Case<'a>,
        limit_ms: u64,
        tries: u64,
        options: &RunOptions,
        slots: &'a Slots,
    ) -> Self {
        let wanted = options.tries.unwrap_or(tries);
        let limit = u128::from(limit_ms) * u128::from(wanted.max(tries)) / u128::from(tries.max(1));
        Self {
            case,
            limit: Duration::from_millis(u64::try_from(limit).unwrap_or(u64::MAX)),
            seed: options.seed.unwrap_or(DEFAULT_SEED),
            tries: wanted,
            slots,
        }
    }

    pub(super) fn run(&self) -> Finished {
        match self.first_end() {
            Found::Nothing => Finished {
                outcome: Outcome::Passed,
                output: String::new(),
                how: String::new(),
            },
            Found::TooFew { kept, made, why } => {
                let mut reasons = vec![format!(
                    "only {kept} of {made} tries were left, because the test skipped the others. \
                     Draw values that fit instead"
                )];
                reasons.extend(why.map(|why| format!("the last reason: {why}")));
                Finished {
                    output: reasons.iter().map(|reason| format!("{reason}\n")).collect(),
                    outcome: Outcome::Failed(reasons),
                    how: String::new(),
                }
            }
            Found::End {
                seeded,
                kept,
                ended,
            } => match ended.outcome {
                Outcome::Failed(_) => self.explain(seeded, kept + 1, ended),
                _ => ended.into(),
            },
        }
    }

    /// Make tries until enough of them had values that the test wanted.
    fn first_end(&self) -> Found {
        let end = Instant::now() + self.limit;
        let most = self.tries.saturating_mul(MOST_FOR_ONE);
        let (mut kept, mut made, mut why) = (0, 0, None);
        while made < most {
            // Expect that the test leaves out as many as before.
            let missing = self.tries - kept;
            let more = u128::from(missing) * u128::from(made) / u128::from(kept.max(1));
            let more = u64::try_from(more).unwrap_or(u64::MAX);
            let more = more.max(missing).min(most - made);
            for (first, ended) in self.round(made + 1, more, end) {
                if ended.outcome != Outcome::Passed {
                    let kept = kept + ended.tried.kept_before() as u64;
                    if kept >= self.tries {
                        return Found::Nothing;
                    }
                    let seeded = first + ended.tried.last as u64;
                    return Found::End {
                        seeded,
                        kept,
                        ended,
                    };
                }
                kept += ended.tried.kept() as u64;
                why = ended.tried.why.or(why);
            }
            made += more;
            if kept >= self.tries {
                return Found::Nothing;
            }
        }
        Found::TooFew { kept, made, why }
    }

    /// Run `count` tries from the number `first`, in groups side by side. The
    /// result has the groups in their order, up to the first one that did not
    /// pass, each with the number of its first try.
    fn round(&self, first: u64, count: u64, end: Instant) -> Vec<(u64, Ended)> {
        let size = self.tries.div_ceil(GROUPS);
        let size = size.clamp(SMALLEST_GROUP, LARGEST_GROUP);
        let groups = Groups {
            search: self,
            first,
            count,
            size,
            end,
            next: AtomicUsize::new(0),
            first_end: Arc::new(AtomicUsize::new(usize::MAX)),
            ended: Mutex::new(Vec::new()),
        };
        thread::scope(|scope| groups.work(scope));
        let mut ended = groups.ended.into_inner();
        let ended = ended.as_mut().unwrap_or_else(PoisonError::get_mut);
        let last = groups.first_end.load(Ordering::Relaxed);
        ended.retain(|(number, _)| *number <= last);
        ended.sort_by_key(|(number, _)| *number);
        let first = |number: usize| first + number as u64 * size;
        let ended = ended.drain(..);
        ended
            .map(|(number, ended)| (first(number), ended))
            .collect()
    }

    /// The try `seeded` failed after others. Run it alone, and then with smaller
    /// values. `number` is for people.
    fn explain(&self, seeded: u64, number: u64, ended: Ended) -> Finished {
        let mut how = format!(" at try {number} of {}", self.tries);
        if self.seed != DEFAULT_SEED {
            how += &format!(" with --seed {}", self.seed);
        }
        let part = |of: u32| (self.limit / of).max(LEAST_LIMIT);
        let is_late = ended.tried.is_late;
        let last = ended.tried.last as u64;
        let start = Instant::now();
        let alone = self.trace(
            self.seeded(seeded, 1),
            if is_late { part(HANGS) } else { self.limit },
        );
        if !matches!(alone.outcome, Outcome::Failed(_)) {
            if is_late {
                return finish(ended, how, Some(TOO_SLOW), &[]);
            }
            if ended.tried.is_too_large {
                // It was the first try of its process the first time too.
                return finish(ended, how, Some(NEAR_ITS_LIMIT), &alone.tried.drawn);
            }
            how += ", and only after other tries";
            // The first process did not prepare for a report.
            let again = self.trace(self.seeded(seeded - last, last + 1), self.limit);
            let is_same =
                matches!(again.outcome, Outcome::Failed(_)) && again.tried.last == ended.tried.last;
            let (ended, drawn) = if is_same {
                let drawn = again.tried.drawn.clone();
                (again, drawn)
            } else {
                (ended, alone.tried.drawn)
            };
            return finish(ended, how, Some(NOT_ALONE), &drawn);
        }
        // Each smaller try gets much more time than this one, so only one that
        // hangs is late.
        let limit = if alone.tried.is_late {
            part(SEEMS_TO_HANG)
        } else {
            let known = start.elapsed() * 10;
            known.max(part(SEEMS_TO_HANG)).min(self.limit)
        };
        let mut smallest = self.make_smaller(alone, limit);
        if smallest.ended.tried.is_late {
            let again = Tries::Lists(vec![smallest.ended.tried.choices.clone()]);
            let again = self.trace(again, part(HANGS));
            if !again.tried.is_late {
                return finish(ended, how, Some(TOO_SLOW), &[]);
            }
            smallest.ended = again;
        }
        match smallest.tries {
            0 => {}
            1 => how += ", made smaller in 1 try",
            tries => how += &format!(", made smaller in {tries} tries"),
        }
        if smallest.has_run_out {
            how += " until the time was over";
        }
        let why = smallest.ended.tried.is_late.then_some(HANGS_ALONE);
        let drawn = smallest.ended.tried.drawn.clone();
        finish(smallest.ended, how, why, &drawn)
    }

    /// Look for smaller values with which the test still fails. A test that hangs
    /// has to hang again, and one that does not must not begin to. This takes no
    /// longer than the limit of the test.
    fn make_smaller(&self, first: Ended, limit: Duration) -> Smallest {
        if first.tried.choices.len() >= MOST_CHOICES {
            // It draws without end, whatever the values are.
            return Smallest {
                ended: first,
                tries: 0,
                has_run_out: false,
            };
        }
        let end = Instant::now() + self.limit;
        let mut smaller = Smaller::new(first.tried.choices.clone());
        let mut best = first;
        let hangs = best.tried.is_late;
        let fails = |ended: &Ended| {
            matches!(ended.outcome, Outcome::Failed(_)) && ended.tried.is_late == hangs
        };
        // Most proposals fail near the start, and later hardly any.
        let mut size = 1;
        let has_run_out = loop {
            let mut lists = ahead(&smaller, size);
            if lists.is_empty() {
                break false;
            }
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                break true;
            }
            let count = lists.len();
            let time = left.min(limit.saturating_mul(u32::try_from(count).unwrap_or(u32::MAX)));
            let plan = plan(Tries::Lists(lists.clone()), limit, false);
            let ended = self.case.run_tries(&plan, time, None);
            if ended.outcome == Outcome::Passed {
                (0..count).for_each(|_| smaller.reject());
                size = (size * 2).min(LARGEST_BATCH);
                continue;
            }
            let last = ended.tried.last.min(count - 1);
            (0..last).for_each(|_| smaller.reject());
            // The process of the report does nothing else.
            let failed = fails(&ended)
                .then(|| self.trace(Tries::Lists(vec![lists.swap_remove(last)]), limit));
            match failed.filter(fails) {
                Some(ended) if smaller.accept(ended.tried.choices.clone()) => best = ended,
                Some(_) => {}
                None => smaller.reject(),
            }
            size = (size / 2).max(1);
        };
        Smallest {
            ended: best,
            tries: smaller.tries,
            has_run_out,
        }
    }

    fn seeded(&self, first: u64, count: u64) -> Tries {
        Tries::Seeded {
            seed: self.seed,
            first,
            count,
        }
    }

    /// Make these tries in a process of its own that records their values.
    fn trace(&self, tries: Tries, limit: Duration) -> Ended {
        self.case.run_tries(&plan(tries, limit, true), limit, None)
    }
}

/// A plan that gives each try the whole limit.
fn plan(tries: Tries, limit: Duration, traces: bool) -> Plan {
    Plan {
        limit_ms: milliseconds(limit),
        left_ms: None,
        traces,
        tries,
    }
}

/// The next proposals if none of them helps.
fn ahead(smaller: &Smaller, count: usize) -> Vec<Vec<Choice>> {
    let mut smaller = smaller.clone();
    let mut lists = Vec::new();
    while lists.len() < count
        && let Some(list) = smaller.propose()
    {
        lists.push(list);
        smaller.reject();
    }
    lists
}

/// Add an explanation and the drawn values to a failure.
fn finish(ended: Ended, how: String, why: Option<&str>, drawn: &[String]) -> Finished {
    let mut added: Vec<String> = why.map(str::to_owned).into_iter().collect();
    if !drawn.is_empty() {
        let mut text = "drawn:".to_owned();
        for value in drawn.iter().take(MOST_SHOWN) {
            text += &format!("\n  {value}");
        }
        if let Some(more) = drawn.len().checked_sub(MOST_SHOWN).filter(|more| *more > 0) {
            text += &format!("\n  and {more} more");
        }
        added.push(text);
    }
    let mut output = ended.output;
    if !output.is_empty() && !output.ends_with('\n') {
        output.push('\n');
    }
    for line in added.iter().flat_map(|text| text.lines()) {
        output += &format!("  {line}\n");
    }
    let outcome = match ended.outcome {
        Outcome::Failed(mut reasons) => {
            reasons.extend(added);
            Outcome::Failed(reasons)
        }
        other => other,
    };
    Finished {
        outcome,
        output,
        how,
    }
}

/// The groups of one round.
struct Groups<'a> {
    search: &'a Search<'a>,
    first: u64,
    count: u64,
    size: u64,
    end: Instant,
    next: AtomicUsize,
    /// The first group that did not pass. Later ones are of no use.
    first_end: Arc<AtomicUsize>,
    ended: Mutex<Vec<(usize, Ended)>>,
}

impl Groups<'_> {
    /// Run groups until none is left, with help while jobs are free.
    fn work<'scope>(&'scope self, scope: &'scope Scope<'scope, '_>) {
        while self.run_next().is_continue() {
            let slots = self.search.slots;
            if self.has(self.next.load(Ordering::Relaxed)) && slots.take() {
                let help = move || {
                    self.work(scope);
                    slots.give_back();
                };
                if thread::Builder::new().spawn_scoped(scope, help).is_err() {
                    slots.give_back();
                }
            }
        }
    }

    fn has(&self, number: usize) -> bool {
        (number as u64).saturating_mul(self.size) < self.count
            && number < self.first_end.load(Ordering::Relaxed)
    }

    fn run_next(&self) -> ControlFlow<()> {
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        if !self.has(number) {
            return ControlFlow::Break(());
        }
        let before = number as u64 * self.size;
        let left = self.end.saturating_duration_since(Instant::now());
        let search = self.search;
        let plan = Plan {
            limit_ms: milliseconds(search.limit),
            left_ms: Some(milliseconds(left)),
            traces: false,
            tries: search.seeded(self.first + before, self.size.min(self.count - before)),
        };
        let place = Place {
            number,
            first: Arc::clone(&self.first_end),
        };
        let ended = search.case.run_tries(&plan, left, Some(place));
        if ended.outcome != Outcome::Passed {
            self.first_end.fetch_min(number, Ordering::Relaxed);
        }
        let mut all = self.ended.lock().unwrap_or_else(PoisonError::into_inner);
        all.push((number, ended));
        ControlFlow::Continue(())
    }
}
