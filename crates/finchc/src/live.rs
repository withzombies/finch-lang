//! The folders and test processes that this program made. All of them are gone
//! when it ends, also after a limit and after Ctrl-C.
//!
//! Each test case and each doctest leads a process group, so the processes that
//! it started can be stopped with it. For the same reason a Ctrl-C in the
//! terminal reaches only this program, which has to pass it on. One thread watches for such a signal,
//! for the next limit and for the size of the output until the program ends.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::atomic::{AtomicI32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, raise, sigaction};
use rustix::io::Errno;
use rustix::process::{Pid, WaitId, WaitIdOptions, kill_process_group, waitid};
use tempfile::TempDir;

use crate::DriverError;

struct Live {
    /// A signal ends the runner. Nothing starts or is reported any more.
    ending: bool,
    /// Processes that are being created and have no entry in `cases` yet.
    starting: usize,
    cases: BTreeMap<u32, Started>,
    folders: BTreeSet<PathBuf>,
    is_watched: bool,
}

struct Started {
    /// The folder of its run.
    folder: PathBuf,
    /// When the process has to be gone.
    end: Option<Instant>,
    was_late: bool,
    /// The files that must not get too large.
    files: Vec<PathBuf>,
    place: Option<Place>,
}

/// The place of a process among several that answer one question together. An
/// earlier answer makes the later ones useless.
#[derive(Clone)]
pub(crate) struct Place {
    pub number: usize,
    /// The first process that has an answer.
    pub first: Arc<AtomicUsize>,
}

impl Place {
    pub(crate) fn is_wanted(&self) -> bool {
        self.number <= self.first.load(Ordering::Relaxed)
    }
}

/// A case that writes without end must not fill the disk. This is no limit of
/// the process, which would also hold for the files of the test itself.
pub(crate) const FILE_LIMIT: u64 = 64 << 20;

pub(crate) fn is_too_large(file: &Path) -> bool {
    fs::metadata(file).is_ok_and(|file| file.len() > FILE_LIMIT)
}

static LIVE: Mutex<Live> = Mutex::new(Live {
    ending: false,
    starting: 0,
    cases: BTreeMap::new(),
    folders: BTreeSet::new(),
    is_watched: false,
});
static CHANGED: Condvar = Condvar::new();

fn live() -> MutexGuard<'static, Live> {
    LIVE.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Live {
    /// Stop the cases whose time is over. Returns when the next one ends.
    fn stop_late_cases(&mut self) -> Option<Instant> {
        let now = Instant::now();
        let mut next: Option<Instant> = None;
        for (&leader, case) in self.cases.iter_mut().filter(|(_, case)| !case.was_late) {
            let Some(end) = case.end else { continue };
            if end <= now {
                case.was_late = true;
                stop_group(leader);
            } else {
                next = Some(next.map_or(end, |next| next.min(end)));
            }
        }
        next
    }

    /// Whoever reads the files later says why the case ended. Nobody reads those
    /// of a case that is not wanted.
    fn stop_large_and_unwanted_cases(&self) {
        for (&leader, case) in &self.cases {
            let is_wanted = case.place.as_ref().is_none_or(Place::is_wanted);
            if !is_wanted || case.files.iter().any(|file| is_too_large(file)) {
                stop_group(leader);
            }
        }
    }
}

/// Stop a case with everything that it started. The group may be empty.
fn stop_group(leader: u32) {
    if let Some(leader) = i32::try_from(leader).ok().and_then(Pid::from_raw) {
        let _ = kill_process_group(leader, rustix::process::Signal::KILL);
    }
}

/// How the process of a case ended.
pub(crate) struct Ended {
    pub status: ExitStatus,
    /// The runner stopped it, because its time was over.
    pub was_late: bool,
}

/// Run a program as the leader of a new group and stop what it leaves behind.
/// `folder` is the one of the whole run. It ends early after `time`, or when one
/// of `files` is too large.
pub(crate) fn run(
    folder: &Path,
    files: Vec<PathBuf>,
    command: &mut Command,
    time: Option<Duration>,
    place: Option<Place>,
) -> io::Result<Ended> {
    unless_ending(live()).starting += 1;
    let child = command.process_group(0).spawn();
    {
        let mut live = live();
        live.starting -= 1;
        if let Ok(child) = &child {
            let started = Started {
                folder: folder.to_owned(),
                end: time.map(|time| Instant::now() + time),
                was_late: false,
                files,
                place,
            };
            live.cases.insert(child.id(), started);
            if live.ending {
                stop_group(child.id());
            }
        }
    }
    CHANGED.notify_all();
    finish(child?)
}

fn finish(mut child: Child) -> io::Result<Ended> {
    let leader = child.id();
    // Look at the end without collecting it. Until then no other process can
    // get this number, so the signal reaches only this group.
    let seen = wait_for_end(leader);
    let started = {
        let mut live = live();
        stop_group(leader);
        let started = live.cases.remove(&leader);
        CHANGED.notify_all();
        drop(unless_ending(live));
        started
    };
    let status = child.wait()?;
    seen?;
    // It may have ended by itself in the last moment.
    let was_stopped = status.signal() == Some(Signal::SIGKILL as i32);
    Ok(Ended {
        status,
        was_late: was_stopped && started.is_some_and(|started| started.was_late),
    })
}

fn wait_for_end(process: u32) -> io::Result<()> {
    let process = i32::try_from(process).ok().and_then(Pid::from_raw);
    let process = process.ok_or(io::ErrorKind::InvalidInput)?;
    let options = WaitIdOptions::EXITED | WaitIdOptions::NOWAIT;
    loop {
        match waitid(WaitId::Pid(process), options) {
            Err(Errno::INTR) => {}
            ended => return Ok(ended.map(drop)?),
        }
    }
}

/// Stop the cases of one run that run now.
pub(crate) fn stop_cases(folder: &Path) {
    for (&leader, case) in &live().cases {
        if case.folder == folder {
            stop_group(leader);
        }
    }
}

/// Go no further if a signal is about to end this program.
fn unless_ending(live: MutexGuard<'static, Live>) -> MutexGuard<'static, Live> {
    if live.ending {
        drop(live);
        loop {
            thread::park();
        }
    }
    live
}

/// A new folder that goes with its contents when this is dropped, and also when
/// a signal ends the program.
pub struct ScopedDir {
    folder: TempDir,
}

impl ScopedDir {
    /// Create one for temporary files. Its path is short, because the path of a
    /// socket has little room.
    pub fn create() -> Result<Self, DriverError> {
        Self::create_in(&std::env::temp_dir(), "finch-")
    }

    /// Create one in `parent`, which may be missing. Its name starts with `prefix`.
    pub fn create_in(parent: &Path, prefix: &str) -> Result<Self, DriverError> {
        let create = || {
            watch()?;
            // The signal must find each folder, and none may come after it.
            let mut live = unless_ending(live());
            fs::create_dir_all(parent)?;
            let folder = tempfile::Builder::new().prefix(prefix).tempdir_in(parent)?;
            live.folders.insert(folder.path().to_owned());
            Ok(Self { folder })
        };
        create().map_err(DriverError::io("create a temporary folder in", parent))
    }

    pub fn path(&self) -> &Path {
        self.folder.path()
    }
}

impl Drop for ScopedDir {
    fn drop(&mut self) {
        remove(self.path());
        live().folders.remove(self.path());
    }
}

/// A process that was just stopped can still be writing a file.
fn remove(folder: &Path) {
    for _ in 0..40 {
        match fs::remove_dir_all(folder) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                thread::sleep(Duration::from_millis(25));
            }
            _ => return,
        }
    }
}

/// Start the thread that ends what is live, once for this program.
fn watch() -> io::Result<()> {
    let mut live = live();
    if live.is_watched {
        return Ok(());
    }
    for signal in [
        Signal::SIGINT,
        Signal::SIGTERM,
        Signal::SIGHUP,
        Signal::SIGQUIT,
    ] {
        handle(signal)?;
    }
    thread::Builder::new().spawn(watch_over)?;
    live.is_watched = true;
    Ok(())
}

/// The signal that asked this program to end. Zero means none.
static RECEIVED: AtomicI32 = AtomicI32::new(0);

/// A handler may interrupt any code, so this one only leaves a note.
extern "C" fn note(signal: i32) {
    keep_first(&RECEIVED, signal);
}

pub(crate) fn keep_first(received: &AtomicI32, signal: i32) {
    let _ = received.compare_exchange(0, signal, Ordering::Relaxed, Ordering::Relaxed);
}

/// What a signal does to this program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    Note,
    Ignore,
    Default,
}

/// Note `signal` from now on, unless this program was started to ignore it, as
/// `nohup` does. A program that this one starts gets the default action back.
pub(crate) fn handle(signal: Signal) -> nix::Result<()> {
    if answer(signal, Answer::Note)? {
        answer(signal, Answer::Ignore)?;
    }
    Ok(())
}

/// Set what `signal` does, and say whether it was ignored before.
pub(crate) fn answer(signal: Signal, answer: Answer) -> nix::Result<bool> {
    let handler = match answer {
        Answer::Note => SigHandler::Handler(note),
        Answer::Ignore => SigHandler::SigIgn,
        Answer::Default => SigHandler::SigDfl,
    };
    let action = SigAction::new(handler, SaFlags::SA_RESTART, SigSet::empty());
    // SAFETY: `note` only stores one atomic number, which is safe at any time.
    // The other two answers run no code of this program.
    // KANI: proof_an_ignored_signal_stays_ignored
    let before = unsafe { sigaction(signal, &action) }?;
    Ok(matches!(before.handler(), SigHandler::SigIgn))
}

fn watch_over() {
    // Nobody notices this delay after a Ctrl-C, and it costs nothing. In this
    // time a case can write a few hundred MiB at most.
    const LOOK: Duration = Duration::from_millis(50);
    let mut live = live();
    loop {
        if let Ok(signal) = Signal::try_from(RECEIVED.load(Ordering::Relaxed)) {
            end_by(live, signal);
        }
        let next = live.stop_late_cases();
        live.stop_large_and_unwanted_cases();
        let wait = next.map_or(LOOK, |next| {
            next.saturating_duration_since(Instant::now()).min(LOOK)
        });
        let waited = CHANGED.wait_timeout(live, wait);
        live = waited.unwrap_or_else(PoisonError::into_inner).0;
    }
}

/// End everything that is live, then let `signal` do what it does to any
/// program. So a shell sees why this one ended.
fn end_by(mut live: MutexGuard<'static, Live>, signal: Signal) -> ! {
    live.ending = true;
    for &leader in live.cases.keys() {
        stop_group(leader);
    }
    // A stopped process may still be writing into its folder.
    let busy = |live: &mut Live| live.starting > 0 || !live.cases.is_empty();
    let waited = CHANGED.wait_timeout_while(live, Duration::from_secs(2), busy);
    let live = waited.unwrap_or_else(PoisonError::into_inner).0;
    for folder in &live.folders {
        remove(folder);
    }
    if answer(signal, Answer::Default).is_ok() {
        let _ = raise(signal);
    }
    std::process::exit(128 + signal as i32)
}
