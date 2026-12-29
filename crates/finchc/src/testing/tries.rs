//! A test that draws values. Its tries run in groups, each in a process of its
//! own, and the first try that fails counts. Then [`explain`](super::explain)
//! makes its values smaller.
//!
//! The groups and all lists of values depend only on the test, the seed and the
//! number of tries. So one job and many give the same report.

use std::ops::ControlFlow;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, Scope};
use std::time::{Duration, Instant};

use finch_abi::draws::{DEFAULT_SEED, Plan, Tries};

use super::explain::{Explainer, Suspect};
use super::process::{Case, Ended};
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
        ended: Box<Ended>,
    },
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
                Outcome::Failed(_) => self.explain(seeded, kept + 1, *ended),
                _ => (*ended).into(),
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
                        ended: Box::new(ended),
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

    /// The try `seeded` failed after others. `number` is for people.
    fn explain(&self, seeded: u64, number: u64, ended: Ended) -> Finished {
        let mut how = format!(" at try {number} of {}", self.tries);
        if self.seed != DEFAULT_SEED {
            how += &format!(" with --seed {}", self.seed);
        }
        let last = ended.tried.last as u64;
        let suspect = Suspect {
            alone: self.seeded(seeded, 1),
            with_others: self.seeded(seeded - last, last + 1),
            ended,
        };
        let explainer = Explainer::for_all_tries(self.case, self.limit);
        explainer.explain(suspect, how).finished
    }

    fn seeded(&self, first: u64, count: u64) -> Tries {
        Tries::Seeded {
            seed: self.seed,
            first,
            count,
        }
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
            memory: None,
            counts: None,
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
