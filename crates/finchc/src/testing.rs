//! Run the cases of a linked test program. Each case has a process of its own,
//! so it can never see what another one left behind, and it can crash alone.
//! A program is linked once for all of its cases.

pub(crate) mod live;
mod outcome;
mod process;
mod queue;
mod report;

use std::io;
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Mutex, PoisonError};
use std::thread;
use std::time::Duration;

use finch_sema::hir::HirTestCase;

pub use live::TestFolder;
pub use outcome::Outcome;
pub use report::Tally;

use process::Finished;
use queue::Queue;

/// What `finch test` and `finchc test` let the user choose about a run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunOptions {
    /// The most cases at the same time. The default is one for each core.
    pub jobs: Option<usize>,
    /// How often each case runs.
    pub repeat: Option<usize>,
    /// A skipped test fails the run.
    pub deny_skips: bool,
}

/// All runs of one case together.
pub struct CaseReport<'a> {
    pub name: &'a str,
    pub outcome: Outcome,
    /// What the first run that failed printed.
    pub output: String,
    pub runs: usize,
    pub failed_runs: usize,
}

/// Run `cases` and report them in their order, each as soon as all before it
/// have ended. The report is the same for any number of jobs.
pub fn run_cases(
    program: &Path,
    folder: &TestFolder,
    cases: &[HirTestCase],
    options: &RunOptions,
    report: impl FnMut(CaseReport<'_>) -> io::Result<()>,
) -> io::Result<()> {
    let cores = || thread::available_parallelism().map_or(1, usize::from);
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
        run_beside(
            folder.path(),
            Queue::new(runs),
            jobs,
            &mut results,
            |index| process::run_case(program, index, &cases[index].options, folder.path()),
        )?;
    }
    Ok(())
}

/// Call `run` for each case in `queue`, up to `jobs` at a time.
fn run_beside<R: FnMut(CaseReport<'_>) -> io::Result<()>>(
    folder: &Path,
    queue: Queue,
    jobs: usize,
    results: &mut Results<'_, R>,
    run: impl Fn(usize) -> Finished + Sync,
) -> io::Result<()> {
    let workers = jobs.min(queue.len());
    let queue = Mutex::new(queue);
    let queue = || queue.lock().unwrap_or_else(PoisonError::into_inner);
    let (send, receive) = mpsc::channel();
    thread::scope(|scope| {
        let work = || {
            let send = send.clone();
            let (queue, run) = (&queue, &run);
            move || {
                // In the head of the loop, the lock would be held through its body.
                let next = |ended| queue().next(ended);
                let mut turn = None;
                while let Some(next) = next(turn) {
                    turn = next.turn;
                    if send.send((next.case, run(next.case))).is_err() {
                        break;
                    }
                }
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
                .try_for_each(|(index, finished)| results.add(index, finished));
        }
        if done.is_err() {
            // Nobody reads the other results. A worker may be about to start
            // one more case, so ask again until all workers have ended.
            queue().clear();
            while receive.recv_timeout(Duration::from_millis(10))
                != Err(RecvTimeoutError::Disconnected)
            {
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
}

/// Results that wait for an earlier case. Only a failure keeps its output.
struct Results<'a, R> {
    cases: &'a [HirTestCase],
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
                runs: pending.runs,
                failed_runs: pending.failed,
            })?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
