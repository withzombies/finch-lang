//! Why a try of a drawing test failed. It runs alone, then its values are made
//! smaller, and the last process that failed gives the report. `finch test` and
//! `finch fuzz` both come here.

use std::time::{Duration, Instant};

use finch_abi::draws::{Choice, MOST_CHOICES, Plan, Tries};

use super::process::{Case, Ended};
use super::smaller::Smaller;
use super::{Finished, Outcome, milliseconds};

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

/// How long the runs of an explanation may take.
pub(super) struct Explainer<'a> {
    case: Case<'a>,
    /// For all runs with smaller values together.
    total: Duration,
    /// For one try.
    limit: Duration,
    /// A try that takes longer hangs.
    hangs: Duration,
    /// The same while we look for smaller values.
    seems_to_hang: Duration,
    /// The most memory of a try, besides the limit of the test.
    memory: Option<u64>,
    /// What to say about a try that hangs, besides what the program says.
    hang_note: Option<&'static str>,
}

/// A try that failed after others in its process.
pub(super) struct Suspect {
    pub alone: Tries,
    /// The same after all that came before it.
    pub with_others: Tries,
    pub ended: Ended,
}

pub(super) struct Explained {
    pub finished: Finished,
    pub end: Reason,
}

/// What a failure depends on.
pub(super) enum Reason {
    /// The test fails with these values in a new process.
    Values(Vec<Choice>),
    /// On what came before, or on chance.
    Others,
    /// The try took too long, and then it did not.
    Time,
}

/// The smallest failure that we found.
struct Smallest {
    ended: Ended,
    tries: usize,
    has_run_out: bool,
}

impl Explained {
    fn slow(finished: Finished) -> Self {
        let end = Reason::Time;
        Self { finished, end }
    }

    fn not_alone(finished: Finished) -> Self {
        let end = Reason::Others;
        Self { finished, end }
    }
}

impl<'a> Explainer<'a> {
    /// `limit` holds for all tries of the test together.
    pub(super) fn for_all_tries(case: Case<'a>, limit: Duration) -> Self {
        let part = |of: u32| (limit / of).max(LEAST_LIMIT);
        Self {
            case,
            total: limit,
            limit,
            hangs: part(HANGS),
            seems_to_hang: part(SEEMS_TO_HANG),
            memory: None,
            hang_note: Some(HANGS_ALONE),
        }
    }

    /// `limit` and `memory` hold for each try, and `total` for the search.
    pub(super) fn for_one_try(
        case: Case<'a>,
        limit: Duration,
        memory: u64,
        total: Duration,
    ) -> Self {
        Self {
            case,
            total,
            limit,
            hangs: limit,
            seems_to_hang: (limit / (SEEMS_TO_HANG / HANGS)).max(LEAST_LIMIT),
            memory: Some(memory),
            hang_note: None,
        }
    }

    /// Run a try that failed alone, and then with smaller values. `how` says how it
    /// was found.
    pub(super) fn explain(&self, suspect: Suspect, mut how: String) -> Explained {
        let Suspect {
            alone,
            with_others,
            ended,
        } = suspect;
        let is_late = ended.tried.is_late;
        let start = Instant::now();
        let alone = self.trace(alone, if is_late { self.hangs } else { self.limit });
        if !matches!(alone.outcome, Outcome::Failed(_)) {
            if is_late {
                return Explained::slow(finish(ended, how, Some(TOO_SLOW), &[]));
            }
            if ended.tried.is_too_large {
                // It was the first try of its process the first time too.
                let drawn = &alone.tried.drawn;
                return Explained::not_alone(finish(ended, how, Some(NEAR_ITS_LIMIT), drawn));
            }
            how += ", and only after other tries";
            // The first process did not prepare for a report.
            let again = self.trace(with_others, self.limit);
            let is_same =
                matches!(again.outcome, Outcome::Failed(_)) && again.tried.last == ended.tried.last;
            let (ended, drawn) = if is_same {
                let drawn = again.tried.drawn.clone();
                (again, drawn)
            } else {
                (ended, alone.tried.drawn)
            };
            return Explained::not_alone(finish(ended, how, Some(NOT_ALONE), &drawn));
        }
        // Each smaller try gets much more time than this one, so only one that
        // hangs is late.
        let limit = if alone.tried.is_late {
            self.seems_to_hang
        } else {
            let known = start.elapsed() * 10;
            known.max(self.seems_to_hang).min(self.limit)
        };
        let mut smallest = self.make_smaller(alone, limit);
        if smallest.ended.tried.is_late {
            let again = Tries::Lists(vec![smallest.ended.tried.choices.clone()]);
            let again = self.trace(again, self.hangs);
            if !again.tried.is_late {
                return Explained::slow(finish(ended, how, Some(TOO_SLOW), &[]));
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
        let why = self.hang_note.filter(|_| smallest.ended.tried.is_late);
        let tried = &mut smallest.ended.tried;
        let (choices, drawn) = (
            std::mem::take(&mut tried.choices),
            std::mem::take(&mut tried.drawn),
        );
        Explained {
            finished: finish(smallest.ended, how, why, &drawn),
            end: Reason::Values(choices),
        }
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
        let end = Instant::now() + self.total;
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
            let plan = self.plan(Tries::Lists(lists.clone()), limit, false);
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

    /// Make these tries in a process of its own that records their values.
    fn trace(&self, tries: Tries, limit: Duration) -> Ended {
        self.case
            .run_tries(&self.plan(tries, limit, true), limit, None)
    }

    /// A plan that gives each try the whole limit.
    fn plan(&self, tries: Tries, limit: Duration, traces: bool) -> Plan {
        Plan {
            limit_ms: milliseconds(limit),
            left_ms: None,
            traces,
            memory: self.memory,
            counts: None,
            tries,
        }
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
pub(super) fn finish(ended: Ended, how: String, why: Option<&str>, drawn: &[String]) -> Finished {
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
