//! Run the cases of a linked test program. Each case has a process of its own,
//! so it can never see what another one left behind, and it can crash alone.
//! A program is linked once for all of its cases.

pub mod changes;
mod explain;
pub mod fuzz;
mod outcome;
mod process;
mod queue;
mod report;
pub mod saved;
mod smaller;
mod tries;

use std::collections::BTreeSet;
use std::io;
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use finch_sema::hir::HirTestCase;
use finch_syntax::ast::TestOptions;
use serde::{Deserialize, Serialize};

pub use outcome::Outcome;
pub use report::Tally;

use crate::live::{self, ScopedDir};
use process::{Case, Ended, Reached};
use queue::Queue;
use saved::SavedFailure;
use tries::{Search, Slots};

/// What `finch test` and `finchc test` let the user choose about a run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunOptions {
    /// The most cases at the same time. The default is one for each core.
    pub jobs: Option<usize>,
    /// How often each case runs.
    pub repeat: Option<usize>,
    /// A skipped test fails the run.
    pub deny_skips: bool,
    /// Which values the tests with a `testing.Draw` get. The default is
    /// [`finch_abi::draws::DEFAULT_SEED`].
    pub seed: Option<u64>,
    /// How many tries each of them makes, instead of its own number.
    pub tries: Option<u64>,
}

/// What the runner has to know about a case.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TestCase {
    /// The program finds the case by its place among all that it has.
    pub place: usize,
    pub name: String,
    pub options: TestOptions,
    /// This is no test of its own but another run of a test, with these values.
    #[serde(skip)]
    pub saved: Option<SavedFailure>,
}

impl TestCase {
    /// All cases of one program, from [`finch_sema::TypedPackage::test_cases`].
    pub fn of_program(cases: Vec<HirTestCase>) -> Vec<Self> {
        let case = |(place, case): (usize, HirTestCase)| Self {
            place,
            name: case.name,
            options: case.options,
            saved: None,
        };
        cases.into_iter().enumerate().map(case).collect()
    }

    /// The case that runs this test with the values of a saved failure.
    pub fn again(&self, saved: SavedFailure) -> Self {
        Self {
            name: format!("{} ({})", self.name, saved.label()),
            saved: Some(saved),
            ..self.clone()
        }
    }
}

/// What became of one run of a case.
#[derive(PartialEq)]
struct Finished {
    outcome: Outcome,
    output: String,
    /// For a test that draws values, what follows after `FAILED`.
    how: String,
}

impl From<Ended> for Finished {
    fn from(ended: Ended) -> Self {
        Self {
            outcome: ended.outcome,
            output: ended.output,
            how: String::new(),
        }
    }
}

/// All runs of one case together.
pub struct CaseReport<'a> {
    pub name: &'a str,
    pub outcome: Outcome,
    /// What the first run that failed printed.
    pub output: String,
    /// How that run came to its failure, if the test draws values.
    pub how: String,
    pub runs: usize,
    pub failed_runs: usize,
    /// The numbers of the places that it came to, in a program that notes them.
    pub reached: BTreeSet<u32>,
}

fn milliseconds(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).unwrap_or(u64::MAX)
}

fn cores() -> usize {
    thread::available_parallelism().map_or(1, usize::from)
}

/// Run `cases`, which can be some of those in `program`, and report them in their order, each as soon as all before it
/// have ended. The report is the same for any number of jobs.
pub fn run_cases(
    program: &Path,
    folder: &ScopedDir,
    cases: &[TestCase],
    options: &RunOptions,
    report: impl FnMut(CaseReport<'_>) -> io::Result<()>,
) -> io::Result<()> {
    let jobs = options.jobs.unwrap_or_else(cores);
    let repeat = options.repeat.unwrap_or(1);
    let mut results = Results {
        cases,
        repeat,
        pending: cases.iter().map(|_| Pending::default()).collect(),
        next: 0,
        report,
    };
    // Whoever measures real time comes last and has the machine for itself.
    for (alone, jobs) in [(false, jobs), (true, 1)] {
        let selected = cases.iter().enumerate();
        let selected = selected.filter(|(_, case)| case.options.alone == alone);
        // The runs of a case stand side by side, which finds more races.
        let runs = selected.flat_map(|(index, case)| {
            // One job keeps the order of the cases, since nothing can overlap.
            let name = case.options.sharing.as_deref().filter(|_| jobs > 1);
            std::iter::repeat_n((index, name), repeat)
        });
        let run = |index: usize, slots: &Slots| {
            let reached = Reached::default();
            let case = Case {
                reached: &reached,
                program,
                index: cases[index].place,
                counts_memory: cases[index].options.memory.is_some(),
                folder: folder.path(),
            };
            let limits = &cases[index].options;
            // The groups of one test would meet at what it shares.
            let none = Slots::new(0);
            let slots = limits.sharing.as_ref().map_or(slots, |_| &none);
            let finished = match (&cases[index].saved, limits.tries) {
                (Some(saved), _) => saved.run(case, limits.limit_ms),
                (None, Some(tries)) => {
                    Search::new(case, limits.limit_ms, tries, options, slots).run()
                }
                (None, None) => case.run(limits.limit_ms).into(),
            };
            let reached = reached.into_inner().unwrap_or_else(PoisonError::into_inner);
            (finished, reached)
        };
        let queue = Queue::new(runs);
        run_beside(
            folder.path(),
            queue,
            jobs,
            run,
            |index, (finished, reached)| {
                results.pending[index].reached.extend(reached);
                results.add(index, finished)
            },
        )?;
    }
    Ok(())
}

/// Call `run` for each case in `queue`, up to `jobs` at a time, and `add` with each
/// result as it comes. `run` gets the jobs that are free, since one case can use
/// several.
fn run_beside<T: Send>(
    folder: &Path,
    queue: Queue,
    jobs: usize,
    run: impl Fn(usize, &Slots) -> T + Sync,
    mut add: impl FnMut(usize, T) -> io::Result<()>,
) -> io::Result<()> {
    let workers = jobs.min(queue.len());
    let slots = Slots::new(jobs - workers);
    let queue = Mutex::new(queue);
    let queue = || queue.lock().unwrap_or_else(PoisonError::into_inner);
    let (send, receive) = mpsc::channel();
    thread::scope(|scope| {
        let work = || {
            let send = send.clone();
            let (queue, run, slots) = (&queue, &run, &slots);
            move || {
                // In the head of the loop, the lock would be held through its body.
                let next = |ended| queue().next(ended);
                let mut turn = None;
                while let Some(next) = next(turn) {
                    turn = next.turn;
                    if send.send((next.case, run(next.case, slots))).is_err() {
                        break;
                    }
                }
                slots.give_back();
            }
        };
        let mut done = Ok(());
        for _ in 0..workers {
            if let Err(error) = thread::Builder::new().spawn_scoped(scope, work()) {
                done = Err(error);
                break;
            }
        }
        drop(send);
        if done.is_ok() {
            done = receive
                .iter()
                .try_for_each(|(index, result)| add(index, result));
        }
        if done.is_err() {
            // Nobody reads the other results. A worker may be about to start
            // one more case, so ask again until all workers have ended.
            queue().clear();
            while !matches!(
                receive.recv_timeout(Duration::from_millis(10)),
                Err(RecvTimeoutError::Disconnected)
            ) {
                live::stop_cases(folder);
            }
        }
        done
    })
}

/// The runs of a case that have ended.
#[derive(Default)]
struct Pending {
    runs: usize,
    failed: usize,
    outcome: Option<Outcome>,
    output: String,
    how: String,
    reached: BTreeSet<u32>,
}

/// Results that wait for an earlier case. Only a failure keeps its output.
struct Results<'a, R> {
    cases: &'a [TestCase],
    repeat: usize,
    pending: Vec<Pending>,
    next: usize,
    report: R,
}

impl<R: FnMut(CaseReport<'_>) -> io::Result<()>> Results<'_, R> {
    fn add(&mut self, index: usize, finished: Finished) -> io::Result<()> {
        let pending = &mut self.pending[index];
        pending.runs += 1;
        if matches!(finished.outcome, Outcome::Failed(_)) {
            pending.failed += 1;
            if pending.failed == 1 {
                pending.output = finished.output;
                pending.how = finished.how;
            }
        }
        pending.outcome = Some(match pending.outcome.take() {
            Some(first) => first.and(finished.outcome),
            None => finished.outcome,
        });
        while let Some(pending) = self.pending.get_mut(self.next)
            && pending.runs == self.repeat
            && let Some(outcome) = pending.outcome.take()
        {
            let name = &self.cases[self.next].name;
            self.next += 1;
            (self.report)(CaseReport {
                name,
                outcome,
                output: std::mem::take(&mut pending.output),
                how: std::mem::take(&mut pending.how),
                runs: pending.runs,
                failed_runs: pending.failed,
                reached: std::mem::take(&mut pending.reached),
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
