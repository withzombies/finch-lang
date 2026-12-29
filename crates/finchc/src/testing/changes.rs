//! Ask the tests which changes of a program they notice.
//!
//! First every test runs once with no change in use, and notes what each change
//! would have done. Then every change is used alone, by the tests that can
//! notice it, until one of them fails. A test that met no difference would only
//! repeat its first run.

use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::Path;
use std::sync::{Mutex, PoisonError, RwLock};
use std::time::{Duration, Instant};

use finch_abi::changes::{ChangeNote, ChangeRun, ROUNDS_AT_ONCE, Used};

use super::process::{Case, Reached};
use super::queue::Queue;
use super::{Outcome, TestCase, cores, run_beside};
use crate::live::ScopedDir;

/// A linked test program that holds changes of itself.
pub struct ChangedProgram<'a> {
    pub path: &'a Path,
    pub tests: &'a [TestCase],
    /// The place in the results for each change of the program, in the order of
    /// their numbers. Two programs of a package can hold the same change.
    pub changes: &'a [usize],
}

/// What became of a change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Fate {
    /// How many tests come to its place.
    pub reached: usize,
    /// How many of them could notice it.
    pub could_notice: usize,
    pub is_noticed: bool,
    /// Tests that failed with it though the first run told that they could not
    /// notice it. Only [`Check::EveryPair`] looks.
    pub wrongly_left_out: Vec<String>,
}

/// Which runs [`notice`] makes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Check {
    /// As few as the answer needs.
    Changes,
    /// Every test with every change that it reaches, to check the first run.
    EveryPair,
}

/// A test that did not pass without a change. Then nothing can be said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unready {
    pub test: String,
    pub reasons: Vec<String>,
    pub output: String,
}

/// Rounds that every program may make, besides ten times those of the first run.
const FREE_ROUNDS: u64 = 1_000_000;
const FREE_MEMORY: u64 = 256 << 20;
const FREE_TIME: Duration = Duration::from_secs(10);
/// How much more than the first run a test may take.
const FACTOR: u32 = 10;

/// What a test did without a change.
struct First {
    outcome: Outcome,
    output: String,
    met: HashMap<usize, bool>,
    used: Used,
    time: Duration,
}

/// A test of one of the programs.
struct Test<'a> {
    program: &'a ChangedProgram<'a>,
    case: &'a TestCase,
    folder: &'a Path,
}

impl Test<'_> {
    fn run(&self, change: ChangeRun, time: Duration) -> super::process::Ended {
        let case = Case {
            reached: &Reached::default(),
            program: self.program.path,
            index: self.case.place,
            counts_memory: self.case.options.memory.is_some(),
            folder: self.folder,
        };
        let limit_ms = self.case.options.limit_ms;
        let Some(saved) = &self.case.saved else {
            return case.run_changed(change, None, limit_ms, time);
        };
        let plan = saved.plan(self.limit(), false);
        let mut ended = match plan {
            Ok(plan) => case.run_changed(change, Some(&plan), limit_ms, time),
            Err(why) => super::process::Ended {
                outcome: Outcome::Skipped(why.to_owned()),
                output: String::new(),
                tried: Default::default(),
            },
        };
        saved.judge(&mut ended);
        ended
    }

    fn limit(&self) -> Duration {
        Duration::from_millis(self.case.options.limit_ms)
    }

    fn first(&self) -> First {
        let start = Instant::now();
        let count = u32::try_from(self.program.changes.len()).unwrap_or(u32::MAX);
        let ended = self.run(ChangeRun::Watch { count }, self.limit());
        let mut met = HashMap::new();
        for (number, note) in ended.tried.met.changes {
            let place = usize::try_from(number)
                .ok()
                .and_then(|at| at.checked_sub(1));
            if let Some(change) = place.and_then(|place| self.program.changes.get(place)) {
                *met.entry(*change).or_insert(false) |= note != ChangeNote::Reached;
            }
        }
        First {
            outcome: ended.outcome,
            output: ended.output,
            met,
            used: ended.tried.met.used,
            time: start.elapsed(),
        }
    }

    /// Whether the test fails while `change` is in use.
    fn fails_with(&self, change: usize, first: &First) -> bool {
        let mut numbers = (1..).zip(self.program.changes);
        let Some((number, _)) = numbers.find(|(_, place)| **place == change) else {
            return false;
        };
        let rounds = first.used.rounds + u64::from(ROUNDS_AT_ONCE);
        let most = Used {
            rounds: (rounds * u64::from(FACTOR)).saturating_add(FREE_ROUNDS),
            memory: (first.used.memory * u64::from(FACTOR)).saturating_add(FREE_MEMORY),
        };
        let time = self.limit().min(first.time * FACTOR + FREE_TIME);
        let ended = self.run(ChangeRun::Use { number, most }, time);
        matches!(ended.outcome, Outcome::Failed(_))
    }
}

/// Keeps tests apart that do not bear each other. A worker that runs one change or
/// one batch of tries after another comes to them at any time.
pub(super) struct Turns<'a> {
    alone: RwLock<()>,
    shared: BTreeMap<&'a str, Mutex<()>>,
}

impl<'a> Turns<'a> {
    pub(super) fn new(tests: impl Iterator<Item = &'a TestCase>) -> Self {
        let names = tests.filter_map(|case| case.options.sharing.as_deref());
        Self {
            alone: RwLock::new(()),
            shared: names.map(|name| (name, Mutex::new(()))).collect(),
        }
    }

    pub(super) fn take<T>(&self, case: &TestCase, run: impl FnOnce() -> T) -> T {
        if case.options.alone {
            let _turn = self.alone.write().unwrap_or_else(PoisonError::into_inner);
            return run();
        }
        let _turn = self.alone.read().unwrap_or_else(PoisonError::into_inner);
        let name = case.options.sharing.as_deref();
        let shared = name.and_then(|name| self.shared.get(name));
        let _name = shared.map(|turn| turn.lock().unwrap_or_else(PoisonError::into_inner));
        run()
    }
}

/// How far [`notice`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Progress {
    /// So many of all tests have run without a change.
    Tests(usize, usize),
    /// So many of all changes have been tried. A change counts once for each
    /// program that holds it.
    Changes(usize, usize),
}

/// Run the tests of all `programs` and tell what they notice of `count` changes.
/// `Err` holds the tests that already fail without a change.
///
/// The programs run one after the other, as in `finch test`. So tests of two
/// files never meet, for example at a table of a database.
pub fn notice(
    programs: &[ChangedProgram<'_>],
    count: usize,
    folder: &ScopedDir,
    jobs: Option<usize>,
    check: Check,
    mut tell: impl FnMut(Progress),
) -> io::Result<Result<Vec<Fate>, Vec<Unready>>> {
    let jobs = jobs.unwrap_or_else(cores);
    let folder = folder.path();
    let all_tests = programs.iter().map(|program| program.tests.len()).sum();
    let mut ran = 0;
    let mut ready = Vec::new();
    let mut unready = Vec::new();
    for program in programs {
        let tests = program.tests.iter();
        let tests: Vec<_> = tests
            .map(|case| Test {
                program,
                case,
                folder,
            })
            .collect();
        let firsts = first_runs(&tests, folder, jobs, || {
            ran += 1;
            tell(Progress::Tests(ran, all_tests));
        })?;
        let mut passed = Vec::new();
        for (test, first) in tests.into_iter().zip(firsts) {
            match first.outcome {
                Outcome::Passed => passed.push((test, first)),
                // It says nothing about the program.
                Outcome::Skipped(_) => {}
                Outcome::Failed(reasons) => unready.push(Unready {
                    test: test.case.name.clone(),
                    reasons,
                    output: first.output,
                }),
            }
        }
        // A short test that notices a change saves all longer ones.
        passed.sort_by_key(|(test, first)| {
            let options = &test.case.options;
            (options.alone, options.sharing.is_some(), first.time)
        });
        ready.push((program, passed));
    }
    if !unready.is_empty() {
        return Ok(Err(unready));
    }

    let all_changes = programs.iter().map(|program| program.changes.len()).sum();
    let mut tried = 0;
    let mut fates = vec![Fate::default(); count];
    for (program, tests) in &ready {
        let turns = Turns::new(tests.iter().map(|(test, _)| test.case));
        let before = fates.clone();
        let judge = |change: usize, _: &_| {
            let mut fate = before[change].clone();
            judge(change, &mut fate, tests, &turns, check);
            fate
        };
        let changes = program.changes.iter().map(|change| (*change, None));
        run_beside(folder, Queue::new(changes), jobs, judge, |change, fate| {
            fates[change] = fate;
            tried += 1;
            tell(Progress::Changes(tried, all_changes));
            Ok(())
        })?;
    }
    Ok(Ok(fates))
}

/// Run each test once with no change in use.
fn first_runs(
    tests: &[Test<'_>],
    folder: &Path,
    jobs: usize,
    mut ended: impl FnMut(),
) -> io::Result<Vec<First>> {
    let mut firsts: Vec<_> = tests.iter().map(|_| None).collect();
    for (alone, jobs) in [(false, jobs), (true, 1)] {
        let runs = tests.iter().enumerate();
        let runs = runs.filter(|(_, test)| test.case.options.alone == alone);
        let runs = runs.map(|(index, test)| (index, test.case.options.sharing.as_deref()));
        let run = |index: usize, _: &_| tests[index].first();
        run_beside(folder, Queue::new(runs), jobs, run, |index, first| {
            firsts[index] = Some(first);
            ended();
            Ok(())
        })?;
    }
    Ok(firsts.into_iter().flatten().collect())
}

/// Let the tests of one program try `change`, and add what they tell to `fate`.
fn judge(
    change: usize,
    fate: &mut Fate,
    tests: &[(Test<'_>, First)],
    turns: &Turns<'_>,
    check: Check,
) {
    for (test, first) in tests {
        let Some(could_notice) = first.met.get(&change) else {
            continue;
        };
        fate.reached += 1;
        fate.could_notice += usize::from(*could_notice);
        let is_open = *could_notice && !fate.is_noticed;
        if !is_open && check == Check::Changes {
            continue;
        }
        if turns.take(test.case, || test.fails_with(change, first)) {
            fate.is_noticed |= *could_notice;
            if !could_notice {
                fate.wrongly_left_out.push(test.case.name.clone());
            }
        }
    }
}
