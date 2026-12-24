//! Starts that overlap. A test stops one child before its program, at a moment when
//! another command has its pipes open. So nothing here depends on a busy machine.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use super::owner::{Job, Mode};
use super::tests::{RAISED, run_program, script, single, spec, stage, this_program};
use super::*;
use std::cell::RefCell;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
use std::thread::JoinHandle;
use std::time::Duration;

/// Tells a test that it runs in a process of its own.
const ALONE: &str = "FINCH_TEST_HELD_STARTS";

/// A moment in the parent, just before it starts a child.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Moment {
    /// The pipes of the command are open.
    Pipes,
    /// So is the pipe that reports how the start ended. Only a fork on macOS has it.
    #[cfg(target_os = "macos")]
    Report,
}

/// Where a child says that it runs, and where it waits for permission to go on.
pub(super) struct Stop {
    ready: File,
    go: File,
    /// The end of the test. The child closes its copy, so that it also goes on if the
    /// test fails.
    permit: RawFd,
}

type Action = Box<dyn FnOnce()>;

thread_local! {
    static STOP: RefCell<Option<Stop>> = const { RefCell::new(None) };
    static ACTION: RefCell<Option<(Moment, Action)>> = const { RefCell::new(None) };
}

/// The stop for the next child of this thread, if a test wants one.
pub(super) fn stop() -> Option<Stop> {
    STOP.take()
}

/// Runs what a test wants to do in the parent at this moment.
pub(super) fn reached(moment: Moment) {
    let action = ACTION.with_borrow_mut(|next| next.take_if(|(at, _)| *at == moment));
    if let Some((_, action)) = action {
        action();
    }
}

impl Stop {
    /// Runs in the child, so there are only system calls here.
    pub(super) fn wait(&self) {
        let _ = nix::unistd::close(self.permit);
        let pid = rustix::process::getpid().as_raw_nonzero().get();
        let _ = (&self.ready).write(&pid.to_ne_bytes());
        let _ = (&self.go).read(&mut [0; 1]);
    }
}

/// A start whose child waits before its program.
struct Held {
    pid: i32,
    go: File,
    starter: JoinHandle<WireResult>,
}

impl Held {
    fn new() -> Self {
        let (mut ready, child_ready) = launch::pipe().unwrap();
        let (child_go, go) = launch::pipe().unwrap();
        let permit = go.as_raw_fd();
        let starter = std::thread::spawn(move || {
            STOP.set(Some(Stop {
                ready: child_ready,
                go: child_go,
                permit,
            }));
            os_impl::run_spec(spec(script("printf held")))
        });
        let mut pid = [0; 4];
        ready.read_exact(&mut pid).unwrap();
        let pid = i32::from_ne_bytes(pid);
        Self { pid, go, starter }
    }

    fn release(mut self) {
        self.go.write_all(b"g").unwrap();
        let wire = self.starter.join().unwrap().unwrap();
        assert_eq!(single(&wire).0, b"held");
    }

    fn kill(self) {
        use nix::sys::signal::{Signal, kill};
        kill(nix::unistd::Pid::from_raw(self.pid), Signal::SIGKILL).unwrap();
        let wire = self.starter.join().unwrap().unwrap();
        assert_eq!(wire[9..14], [1, 0, 0, 0, 9], "ended by signal 9");
    }
}

/// Runs a command. Another start begins at this moment of its start and is held.
fn run_beside(moment: Moment, run: ParsedProcessSpec) -> (Held, Receiver<WireResult>) {
    let (held, other) = channel();
    let (ended, result) = channel();
    std::thread::spawn(move || {
        let action = move || held.send(Held::new()).unwrap();
        ACTION.set(Some((moment, Box::new(action))));
        ended.send(os_impl::run_spec(run)).unwrap();
    });
    let held = other.recv_timeout(Duration::from_secs(20)).unwrap();
    (held, result)
}

/// Runs a test in a process of its own, because a held child has copies of the pipes
/// of all tests. That process raises its limit, so that macOS starts children through
/// a fork. True inside of it.
fn alone(test: &str) -> bool {
    if std::env::var_os(ALONE).is_some() {
        return true;
    }
    let run = "ulimit -Sn 250 && exec \"$0\" --exact \"$1\" --nocapture";
    let name = format!("batteries_sys::process_rt::held_tests::{test}");
    let env = [(RAISED, "1"), (ALONE, "1")];
    let ended = run_program("/bin/sh", &["-c", run, &this_program(), &name], &env, b"");
    assert!(ended.success, "{}\n{}", ended.out, ended.err);
    assert!(ended.out.contains("1 passed"), "{}", ended.out);
    false
}

const MOMENTS: &[Moment] = &[
    Moment::Pipes,
    #[cfg(target_os = "macos")]
    Moment::Report,
];

/// Much longer than a pipe may stay open after the end of its command.
const LONG: Duration = Duration::from_millis(500);

#[test]
fn a_command_waits_for_its_pipes_while_another_start_has_copies() {
    if !alone("a_command_waits_for_its_pipes_while_another_start_has_copies") {
        return;
    }
    let mut reads_input = spec(stage("cat", &[]));
    reads_input.stdin_mode = STDIN_MODE_PIPED;
    reads_input.stdin_bytes = b"whole".to_vec();
    for &moment in MOMENTS {
        for run in [spec(script("printf whole")), reads_input.clone()] {
            for kill in [false, true] {
                let (held, result) = run_beside(moment, run.clone());
                let early = result.recv_timeout(LONG);
                assert!(
                    matches!(early, Err(RecvTimeoutError::Timeout)),
                    "{moment:?}: {early:?}"
                );
                if kill {
                    held.kill()
                } else {
                    held.release()
                }
                let wire = result.recv_timeout(Duration::from_secs(20)).unwrap();
                assert_eq!(single(&wire.unwrap()).0, b"whole", "{moment:?}");
            }
        }
    }
}

#[test]
fn a_held_start_does_not_hide_a_pipe_that_stays_open() {
    if !alone("a_held_start_does_not_hide_a_pipe_that_stays_open") {
        return;
    }
    let open = || spec(script("sleep 30 &\nexit 0"));
    // A start that began after the command has no copies of its pipes.
    let job = Job::begin(open(), Mode::Capture).unwrap();
    let held = Held::new();
    assert!(matches!(job.collect(), Err(Fault::Incomplete)));
    held.release();
    // One that began earlier only delays the answer.
    let (held, result) = run_beside(Moment::Pipes, open());
    assert!(result.recv_timeout(LONG).is_err());
    held.release();
    let late = result.recv_timeout(Duration::from_secs(20)).unwrap();
    assert!(matches!(late, Err(Fault::Incomplete)));
    // The time limit of the command holds in any case.
    let mut limited = spec(script("exit 0"));
    limited.timeout_ms = 2000;
    let (held, result) = run_beside(Moment::Pipes, limited);
    let late = result.recv_timeout(Duration::from_secs(20)).unwrap();
    assert!(matches!(late, Err(Fault::Timeout(2000))), "{late:?}");
    held.release();
}

#[test]
fn a_failed_start_is_no_longer_under_way() {
    use rustix::process::{Resource, Rlimit, getrlimit, setrlimit};
    if !alone("a_failed_start_is_no_longer_under_way") {
        return;
    }
    // The program is missing, or the system refuses it after the fork.
    for program in ["/missing", "/dev/null"] {
        let failed = os_impl::run_spec(spec(stage(program, &[])));
        assert!(matches!(failed, Err(Fault::Launch(0, _, _))), "{failed:?}");
        assert!(!starting::any_before(u64::MAX), "{program}");
    }
    // The fork itself fails. This limit does not hold for root, as in a container.
    if rustix::process::geteuid().is_root() {
        return;
    }
    let run = spec(script("exit 0"));
    let one = Rlimit {
        current: Some(1),
        ..getrlimit(Resource::Nproc)
    };
    setrlimit(Resource::Nproc, one).unwrap();
    let failed = os_impl::run_spec(run);
    assert!(matches!(failed, Err(Fault::Launch(0, _, _))), "{failed:?}");
    assert!(!starting::any_before(u64::MAX));
}

/// The system closes the descriptors of a new program one after another. The start
/// must not return before the last one, also if that takes a while.
#[test]
fn a_started_child_has_closed_its_copies() {
    use rustix::fs::{OFlags, fcntl_setfl};
    use rustix::io::fcntl_dupfd_cloexec;
    if !alone("a_started_child_has_closed_its_copies") {
        return;
    }
    let mut child = spec(stage("/bin/cat", &[]));
    child.stdin_mode = STDIN_MODE_INTERACTIVE;
    let (mut reader, writer) = launch::pipe().unwrap();
    fcntl_setfl(&reader, OFlags::NONBLOCK).unwrap();
    // All of these have higher numbers than the pipe.
    let many: Vec<_> = (0..5000)
        .map(|_| fcntl_dupfd_cloexec(&reader, 3).unwrap())
        .collect();
    let job = Job::begin(child, Mode::Interactive).unwrap();
    drop(writer);
    let end = reader.read(&mut [0; 1]);
    drop(many);
    drop(job);
    assert!(matches!(end, Ok(0)), "{end:?}");
}
