//! `finch fuzz`: search for values with which a drawing test fails.
//!
//! The program counts how often a try comes to each place of the code. A list of
//! choices that reached something new is kept, changed and tried again. The runner
//! keeps and changes the lists, and each process makes a batch of tries with them.
//! It tells what was new to it, and the next batch of any process knows that too.

mod corpus;
mod vary;

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use finch_abi::counts::used_counters;
use finch_abi::draws::{Choice, Counting, Plan, Tries, dice::Dice, size};

use super::changes::Turns;
use super::explain::{Explainer, Reason, Suspect};
use super::process::{Case, Ended, Reached};
use super::{Outcome, TestCase, cores, milliseconds};
use crate::live::ScopedDir;
use corpus::Corpus;
pub use vary::Constants;

/// A drawing test of a program that counts.
pub struct Target<'a> {
    pub program: &'a Path,
    pub case: &'a TestCase,
    /// How many places the program has.
    pub places: u32,
    pub constants: &'a Constants,
    /// Where the lists of earlier runs are, if they should stay.
    pub cache: Option<PathBuf>,
}

/// How long to search, and with what.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuzzOptions {
    /// For all tests together.
    pub time: Duration,
    /// The most tries of each test.
    pub tries: Option<u64>,
    pub seed: u64,
    /// The most time and memory of one try.
    pub limit: Duration,
    pub memory: u64,
    pub jobs: Option<usize>,
    /// Without this every try is by chance, as in `finch test`. That is for the
    /// comparison of both.
    pub is_guided: bool,
}

/// What became of one test.
#[derive(Debug, Clone, PartialEq)]
pub struct Fuzzed {
    pub tries: u64,
    /// How many places some try came to.
    pub reached: usize,
    /// How many lists were worth keeping.
    pub lists: usize,
    pub end: Option<End>,
}

/// Why the search ended before its time.
#[derive(Debug, Clone, PartialEq)]
pub enum End {
    /// The test says that it cannot run.
    Skipped(String),
    /// It failed.
    Found(Found),
}

#[derive(Debug, Clone, PartialEq)]
pub struct Found {
    /// The values, if the test always fails with them.
    pub choices: Option<Vec<Choice>>,
    /// What the test printed.
    pub output: String,
    pub reasons: Vec<String>,
    /// How the values became smaller.
    pub how: String,
}

/// What [`fuzz`] tells while it works.
pub enum Event<'a> {
    Progress(Progress),
    /// The test at this position in the targets failed.
    Found {
        index: usize,
        tries: u64,
        found: &'a Found,
    },
}

/// How far the search is, over all tests.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Progress {
    pub tries: u64,
    pub reached: usize,
    pub lists: usize,
}

/// A process begins no other try after this time. So a list that one process found
/// is soon in the others.
const BATCH_TIME: Duration = Duration::from_secs(1);
/// The tries of one process, and the most choices and bytes in its lists.
const FIRST_BATCH: usize = 64;
const LARGEST_BATCH: usize = 4096;
const MOST_IN_BATCH: usize = 1 << 18;
/// The tries of a process in a run with a number of tries. The time of a run
/// decides nothing there.
const COUNTED_BATCH: usize = 256;

/// One try of so many draws everything by chance. Else a search that begins badly
/// would never leave its place.
const BY_CHANCE: u64 = 10;

/// How often the lists are stored and the progress is told.
const TICK: Duration = Duration::from_secs(10);

/// What is known about one test.
struct State {
    corpus: Corpus,
    /// Lists of earlier runs that nobody has tried yet.
    waiting: VecDeque<Vec<Choice>>,
    /// Tries that a process has or had. The next one gets this number and one.
    given: u64,
    made: u64,
    batch: usize,
    is_changed: bool,
}

/// How the tests share the workers.
struct Share {
    /// The time that all processes of the test took so far.
    spent: Duration,
    running: u32,
    /// Somebody looks at a failure, or the search is over.
    is_closed: bool,
    end: Option<End>,
}

struct Search<'a> {
    targets: &'a [Target<'a>],
    options: &'a FuzzOptions,
    folder: &'a Path,
    states: Vec<Mutex<State>>,
    shares: Mutex<Vec<Share>>,
    turns: Turns<'a>,
    finish: Instant,
}

/// Tries for one process.
struct Batch {
    first: u64,
    lists: Vec<Vec<Choice>>,
    counting: Counting,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Search until the time is over or every test has an end. `folder` is for the
/// files of the processes.
pub fn fuzz(
    targets: &[Target<'_>],
    folder: &ScopedDir,
    options: &FuzzOptions,
    mut tell: impl FnMut(Event<'_>) -> io::Result<()>,
) -> io::Result<Vec<Fuzzed>> {
    let states = targets.iter().map(|target| {
        let load = |path: &PathBuf| corpus::load(path).into();
        Mutex::new(State {
            corpus: Corpus::new(used_counters(target.places)),
            waiting: target.cache.as_ref().map(load).unwrap_or_default(),
            given: 0,
            made: 0,
            batch: options.tries.map_or(FIRST_BATCH, |_| COUNTED_BATCH),
            is_changed: false,
        })
    });
    let shares = targets.iter().map(|_| Share {
        spent: Duration::ZERO,
        running: 0,
        is_closed: false,
        end: None,
    });
    let search = Search {
        targets,
        options,
        folder: folder.path(),
        states: states.collect(),
        shares: Mutex::new(shares.collect()),
        turns: Turns::new(targets.iter().map(|target| target.case)),
        finish: Instant::now() + options.time,
    };
    let (send, receive) = mpsc::channel();
    thread::scope(|scope| {
        for _ in 0..options.jobs.unwrap_or_else(cores) {
            let (search, send) = (&search, send.clone());
            let work = move || search.work(&send);
            thread::Builder::new().spawn_scoped(scope, work)?;
        }
        drop(send);
        let mut watch = || {
            loop {
                match receive.recv_timeout(TICK) {
                    Ok((index, tries, found)) => tell(Event::Found {
                        index,
                        tries,
                        found: &found,
                    })?,
                    Err(RecvTimeoutError::Timeout) => {
                        search.store()?;
                        tell(Event::Progress(search.progress()))?;
                    }
                    Err(RecvTimeoutError::Disconnected) => return io::Result::Ok(()),
                }
            }
        };
        let watched = watch();
        if watched.is_err() {
            // Nobody reads the other results.
            search.close_all();
        }
        watched
    })?;
    search.store()?;
    let shares = search.shares.into_inner();
    let shares = shares.unwrap_or_else(PoisonError::into_inner);
    let fuzzed = search.states.into_iter().zip(shares).map(|(state, share)| {
        let state = state.into_inner().unwrap_or_else(PoisonError::into_inner);
        Fuzzed {
            tries: state.made,
            reached: state.corpus.reached(),
            lists: state.corpus.len(),
            end: share.end,
        }
    });
    Ok(fuzzed.collect())
}

impl Search<'_> {
    /// Make batches until the search is over, and tell about failures.
    fn work(&self, found: &Sender<(usize, u64, Found)>) {
        while let Some(index) = self.next_target() {
            // The time in which it waits for its turn is not its own.
            let took = self.turns.take(self.targets[index].case, || {
                let start = Instant::now();
                self.run_batch(index, found);
                start.elapsed()
            });
            let mut shares = lock(&self.shares);
            shares[index].running -= 1;
            shares[index].spent += took;
        }
    }

    /// The test that had the least time so far. `None` ends a worker.
    fn next_target(&self) -> Option<usize> {
        loop {
            if Instant::now() >= self.finish {
                return None;
            }
            let mut shares = lock(&self.shares);
            let open = shares.iter_mut().zip(self.targets).enumerate();
            let open = open.filter(|(_, (share, _))| !share.is_closed);
            let mut has_open = false;
            let ready = open.filter(|(_, (share, target))| {
                has_open = true;
                let options = &target.case.options;
                // Two processes of such a test would only wait for each other.
                share.running == 0 || !(options.alone || options.sharing.is_some())
            });
            let next = ready.min_by_key(|(_, (share, _))| share.spent + BATCH_TIME * share.running);
            if let Some((index, (share, _))) = next {
                share.running += 1;
                return Some(index);
            }
            if !has_open {
                return None;
            }
            drop(shares);
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn close_all(&self) {
        for share in lock(&self.shares).iter_mut() {
            share.is_closed = true;
        }
    }

    fn close(&self, index: usize, end: Option<End>) {
        let share = &mut lock(&self.shares)[index];
        share.is_closed = true;
        share.end = share.end.take().or(end);
    }

    /// Give one process a batch of tries, and add what it found.
    fn run_batch(&self, index: usize, found: &Sender<(usize, u64, Found)>) {
        let Some(batch) = self.batch(index) else {
            self.close(index, None);
            return;
        };
        let options = self.options;
        let count = batch.lists.len();
        let plan = Plan {
            limit_ms: milliseconds(options.limit),
            left_ms: None,
            traces: false,
            memory: Some(options.memory),
            counts: Some(batch.counting),
            tries: Tries::Grown {
                seed: options.seed,
                first: batch.first,
                lists: batch.lists,
            },
        };
        let most = u32::try_from(count).unwrap_or(u32::MAX);
        let time = match plan.counts.as_ref().and_then(|counts| counts.time_ms) {
            Some(time) => Duration::from_millis(time) + options.limit,
            None => options.limit.saturating_mul(most),
        };
        let target = &self.targets[index];
        let case = Case {
            program: target.program,
            index: target.case.place,
            folder: self.folder,
            counts_memory: true,
            // A program that counts does not tell this.
            reached: &Reached::default(),
        };
        let mut ended = case.run_tries(&plan, time, None);
        let made = ended.tried.last + 1;
        {
            let mut state = lock(&self.states[index]);
            state.made += made as u64;
            state.is_changed |= !ended.tried.new.is_empty();
            for new in ended.tried.new.drain(..) {
                state.corpus.add(new);
            }
            if options.tries.is_none() {
                if made == count {
                    state.batch = (state.batch * 2).min(LARGEST_BATCH);
                } else if made < count / 2 {
                    state.batch = (state.batch / 2).max(1);
                }
            }
        }
        match ended.outcome {
            Outcome::Passed => {}
            Outcome::Skipped(why) => self.close(index, Some(End::Skipped(why))),
            Outcome::Failed(_) => {
                let tries = lock(&self.states[index]).made;
                if let Some(failure) = self.look_at(index, case, plan.tries, ended) {
                    // Without a receiver the command ends anyway.
                    let _ = found.send((index, tries, failure));
                }
            }
        }
    }

    /// Find out why a try failed, unless another worker already does.
    fn look_at(&self, index: usize, case: Case<'_>, tries: Tries, ended: Ended) -> Option<Found> {
        {
            let share = &mut lock(&self.shares)[index];
            if share.is_closed {
                return None;
            }
            share.is_closed = true;
        }
        let last = ended.tried.last;
        let mut alone = tries.clone();
        alone.skip(last);
        let mut with_others = tries;
        for (tries, count) in [(&mut alone, 1), (&mut with_others, last + 1)] {
            if let Tries::Grown { lists, .. } = tries {
                lists.truncate(count);
            }
        }
        let options = self.options;
        let total = Duration::from_millis(self.targets[index].case.options.limit_ms);
        let explainer = Explainer::for_one_try(case, options.limit, options.memory, total);
        let suspect = Suspect {
            alone,
            with_others,
            ended,
        };
        let explained = explainer.explain(suspect, String::new());
        let choices = match explained.end {
            Reason::Values(choices) => Some(choices),
            Reason::Others => None,
            // The machine was busy.
            Reason::Time => {
                lock(&self.shares)[index].is_closed = false;
                return None;
            }
        };
        let finished = explained.finished;
        let Outcome::Failed(reasons) = finished.outcome else {
            return None;
        };
        let found = Found {
            choices,
            output: finished.output,
            reasons,
            how: finished.how,
        };
        lock(&self.shares)[index].end = Some(End::Found(found.clone()));
        Some(found)
    }

    /// The next tries of a test, or `None` if it has had all of them.
    fn batch(&self, index: usize) -> Option<Batch> {
        let options = self.options;
        let mut state = lock(&self.states[index]);
        let state = &mut *state;
        let left = options.tries.map(|tries| tries - state.given);
        let most = usize::try_from(left.unwrap_or(u64::MAX)).unwrap_or(usize::MAX);
        let count = most.min(state.batch);
        if count == 0 {
            return None;
        }
        let first = state.given + 1;
        // Other numbers than those that a try with this number draws.
        let mut dice = Dice::new(!options.seed, first);
        let mut lists = Vec::with_capacity(count);
        let mut held = 0;
        while lists.len() < count && held < MOST_IN_BATCH {
            let list = match state.waiting.pop_front() {
                _ if !options.is_guided => Vec::new(),
                Some(list) => list,
                None if dice.one_in(BY_CHANCE) => Vec::new(),
                None => {
                    let list = state.corpus.next_to_change(&mut dice);
                    let other = state.corpus.other(&mut dice);
                    vary::vary(list, other, self.targets[index].constants, &mut dice)
                }
            };
            held += size(&list) as usize;
            lists.push(list);
        }
        state.given += lists.len() as u64;
        let time_left = self.finish.saturating_duration_since(Instant::now());
        Some(Batch {
            first,
            lists,
            counting: Counting {
                known: state.corpus.known().to_vec(),
                time_ms: match options.tries {
                    Some(_) => None,
                    None => Some(milliseconds(BATCH_TIME.min(time_left))),
                },
            },
        })
    }

    fn progress(&self) -> Progress {
        let mut progress = Progress::default();
        for state in &self.states {
            let state = lock(state);
            progress.tries += state.made;
            progress.reached += state.corpus.reached();
            progress.lists += state.corpus.len();
        }
        progress
    }

    /// Store the lists of the tests that have new ones.
    fn store(&self) -> io::Result<()> {
        for (target, state) in self.targets.iter().zip(&self.states) {
            let Some(path) = &target.cache else { continue };
            let mut state = lock(state);
            // Lists that nobody has tried yet would be lost.
            if state.is_changed && state.waiting.is_empty() {
                state.is_changed = false;
                let bytes = state.corpus.to_bytes();
                drop(state);
                corpus::store(path, &bytes)?;
            }
        }
        Ok(())
    }
}
