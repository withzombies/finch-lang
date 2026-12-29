//! One case in a process of its own, with a temporary folder of its own.

use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

use finch_abi::changes::ChangeRun;
use finch_abi::draws::Plan;
use finch_abi::symbols::{
    TEST_CASE_INDEX_ENV, TEST_CASE_PROGRESS_ENV, TEST_CHANGE_ENV, TEST_DRAWS_ENV,
    TEST_ONE_WORKER_ENV,
};
use finch_abi::test_case::limit_text;

use super::milliseconds;
use super::outcome::{self, Outcome, Tried};
use crate::live::{self, Place};

/// One case of a linked test program.
#[derive(Clone, Copy)]
pub(super) struct Case<'a> {
    pub program: &'a Path,
    pub index: usize,
    /// The folder of the whole run.
    pub folder: &'a Path,
    /// It has a limit of memory.
    pub counts_memory: bool,
    /// Gets the places that each process of the case came to.
    pub reached: &'a Reached,
}

/// The numbers of places in a program for `finch test --coverage`.
pub(super) type Reached = Mutex<BTreeSet<u32>>;

/// What a run of a case does besides the case.
#[derive(Clone, Copy)]
enum Orders<'a> {
    Once,
    Tries(&'a Plan),
    /// With the values of a saved failure, if the case is one.
    Change(ChangeRun, Option<&'a Plan>),
}

/// What a process of a case left behind.
pub(super) struct Ended {
    pub outcome: Outcome,
    /// Both standard streams of a failure, in the order in which they were
    /// written.
    pub output: String,
    pub tried: Tried,
}

/// How many heaps the allocator of Linux keeps for the threads of a process. Each
/// has gaps of its own, so the same test took between 3 and 27 MiB as its task moved
/// from thread to thread. With one it took 2 to 5. Other systems ignore this.
const MALLOC_ARENAS: &str = "MALLOC_ARENA_MAX";

/// The program cancels its case at the limit. Then the case has this long for
/// its cleanup before its process is stopped.
const GRACE: Duration = Duration::from_secs(5);

/// The most output that a failure shows. The end tells more than the start.
const OUTPUT_LIMIT: u64 = 1 << 20;
/// Each case notes a few short texts, so more than this is damaged.
const LOG_LIMIT: usize = 16 << 20;

impl Case<'_> {
    /// Run the case once. Its files are gone afterwards. A case that cannot even
    /// start has failed.
    pub(super) fn run(self, limit_ms: u64) -> Ended {
        self.start(
            limit_ms,
            Duration::from_millis(limit_ms),
            Orders::Once,
            None,
        )
    }

    /// Make the tries of `plan`, which take no longer than `time`. A process that
    /// made others before cannot tell whether a try takes too much memory, so that
    /// try begins a new process.
    pub(super) fn run_tries(self, plan: &Plan, time: Duration, place: Option<Place>) -> Ended {
        let end = Instant::now() + time;
        let mut ended = self.start(plan.limit_ms, time, Orders::Tries(plan), place.clone());
        let mut plan = Cow::Borrowed(plan);
        let mut first = 0;
        while ended.tried.is_too_large && ended.tried.last > first {
            let left = end.saturating_duration_since(Instant::now());
            let rest = plan.to_mut();
            rest.tries.skip(ended.tried.last - first);
            rest.left_ms = rest.left_ms.map(|_| milliseconds(left));
            first = ended.tried.last;
            let earlier = ended.tried;
            ended = self.start(plan.limit_ms, left, Orders::Tries(&plan), place.clone());
            ended.tried.after(earlier);
        }
        ended
    }

    /// Run a program that holds changes of itself. A test that draws values makes
    /// all of its tries in this one process.
    pub(super) fn run_changed(
        self,
        change: ChangeRun,
        plan: Option<&Plan>,
        limit_ms: u64,
        time: Duration,
    ) -> Ended {
        self.start(limit_ms, time, Orders::Change(change, plan), None)
    }

    /// `limit_ms` is only for the message.
    fn start(
        self,
        limit_ms: u64,
        time: Duration,
        orders: Orders<'_>,
        place: Option<Place>,
    ) -> Ended {
        let files = CaseFiles::new(self.folder);
        let ended = files.run(self, limit_ms, time, orders, place);
        ended.unwrap_or_else(|error| Ended {
            outcome: Outcome::Failed(vec![format!("could not run the test: {error}")]),
            output: String::new(),
            tried: Tried::default(),
        })
    }
}

/// The names are short, because the path of a socket has little room.
struct CaseFiles {
    temporary: PathBuf,
    /// The runner and the program each have their files beside the folder of
    /// the test, so that the test finds it empty.
    log: PathBuf,
    output: PathBuf,
    /// What a test that draws values should draw.
    plan: PathBuf,
}

impl CaseFiles {
    fn new(folder: &Path) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        Self {
            temporary: folder.join(number.to_string()),
            log: folder.join(format!("{number}.log")),
            output: folder.join(format!("{number}.out")),
            plan: folder.join(format!("{number}.in")),
        }
    }

    fn run(
        &self,
        case: Case<'_>,
        limit_ms: u64,
        time: Duration,
        orders: Orders<'_>,
        place: Option<Place>,
    ) -> io::Result<Ended> {
        fs::create_dir(&self.temporary)?;
        File::create_new(&self.log)?;
        // One file for both streams keeps their order. It also cannot block
        // the runner, as a pipe does that a left-over process holds open.
        let output = File::options()
            .append(true)
            .create_new(true)
            .open(&self.output)?;
        let mut command = Command::new(case.program);
        match orders {
            Orders::Once => {}
            Orders::Tries(plan) => {
                fs::write(&self.plan, plan.to_bytes())?;
                command.env(TEST_DRAWS_ENV, &self.plan);
                if plan.counts.is_some() {
                    command.env(TEST_ONE_WORKER_ENV, "1");
                }
            }
            Orders::Change(change, plan) => {
                if let Some(plan) = plan {
                    fs::write(&self.plan, plan.to_bytes())?;
                    command.env(TEST_DRAWS_ENV, &self.plan);
                }
                command.env(TEST_CHANGE_ENV, change.to_text());
            }
        }
        if case.counts_memory && std::env::var_os(MALLOC_ARENAS).is_none() {
            command.env(MALLOC_ARENAS, "1");
        }
        command
            .env(TEST_CASE_INDEX_ENV, (case.index + 1).to_string())
            .env(TEST_CASE_PROGRESS_ENV, &self.log)
            .env("TMPDIR", &self.temporary)
            .stdin(Stdio::null())
            .stdout(output.try_clone()?)
            .stderr(output);
        let files = vec![self.output.clone(), self.log.clone()];
        let ended = live::run(case.folder, files, &mut command, Some(time + GRACE), place)?;
        let late = ended.was_late.then(|| {
            format!(
                "the test did not end within {} seconds after its limit of {}, so its process was stopped",
                GRACE.as_secs(),
                limit_text(limit_ms)
            )
        });
        // Look at the size and not at who ended the process. A case that is done
        // before the runner looks has to get the same answer.
        let too_large = [(&self.output, "printed"), (&self.log, "recorded")]
            .into_iter()
            .find(|(file, _)| live::is_too_large(file))
            .map(|(_, what)| {
                let most = live::FILE_LIMIT >> 20;
                format!("the test {what} more than {most} MiB, so its process was stopped")
            });
        let mut log = fs::read(&self.log)?;
        let places = outcome::reached(&log);
        let mut reached = case.reached.lock().unwrap_or_else(PoisonError::into_inner);
        reached.extend(places);
        drop(reached);
        log.drain(..log.len().saturating_sub(LOG_LIMIT));
        let why = too_large.or(late);
        let (outcome, mut tried) = Outcome::read(case.index, &log, ended.status, why);
        tried.is_late |= ended.was_late;
        let output = match outcome {
            Outcome::Failed(_) => {
                String::from_utf8_lossy(&last_bytes(&self.output, OUTPUT_LIMIT)?).into_owned()
            }
            Outcome::Passed | Outcome::Skipped(_) => String::new(),
        };
        Ok(Ended {
            outcome,
            output,
            tried,
        })
    }
}

impl Drop for CaseFiles {
    fn drop(&mut self) {
        // What cannot go now goes with the folder of the whole run.
        let _ = fs::remove_file(&self.log);
        let _ = fs::remove_file(&self.output);
        let _ = fs::remove_file(&self.plan);
        let _ = fs::remove_dir_all(&self.temporary);
    }
}

fn last_bytes(path: &Path, limit: u64) -> io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(length.saturating_sub(limit)))?;
    let mut bytes = Vec::new();
    file.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}
