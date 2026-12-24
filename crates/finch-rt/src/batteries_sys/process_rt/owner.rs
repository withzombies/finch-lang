//! One owner drains output, feeds finite input and reaps the job. An
//! interactive caller writes its own input. Only parent endpoints are
//! nonblocking. A slow consumer exerts bounded backpressure.

use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsFd;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags};
use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use rustix::process::{Pid as ChildPid, WaitOptions, waitpid};

use super::*;
use crate::sched::{Task, current_task};

pub(super) const CHUNK: usize = 16 * 1024;
/// How long children have to end after a request, and how long a pipe may stay
/// open after they have ended.
const DRAIN: Duration = Duration::from_millis(250);
/// The longest pause between two looks at the pipes.
const PAUSE_MS: u16 = 5;
const QUEUE_DEPTH: usize = 4;
/// More than the pipes of both outputs can hold. A program may ask Linux for a
/// pipe of up to 1 MiB.
const BOTH_PIPES: usize = 2 * 1024 * 1024;

#[derive(PartialEq, Eq, Copy, Clone)]
pub(super) enum Mode {
    Capture,
    Interactive,
    Stream,
}

#[derive(Clone, Copy)]
pub(super) enum Target {
    Stdout,
    Stderr(usize),
}

impl Target {
    pub(super) fn slot(self) -> usize {
        usize::from(matches!(self, Self::Stderr(_)))
    }
}

pub(super) struct Pipe {
    pub reader: File,
    pub target: Target,
}

pub(super) type Status = (u8, i32);

#[derive(Default)]
pub(super) struct State {
    pub waiters: Vec<crate::sched::poller_kqueue::RegisteredWaiter>,
    pub interactive: Option<Arc<File>>,
    pub stdout: VecDeque<u8>,
    pub stderr: VecDeque<u8>,
    pub eof: [bool; 2],
    /// How many reads have removed data from each output.
    pub taken: [u64; 2],
    pub events: VecDeque<(usize, Vec<u8>)>,
    pub queued: [usize; 2],
    pub signal: Option<Signal>,
    pub stop: bool,
    pub done: Option<Result<Status, Fault>>,
}

impl State {
    pub(super) fn error(&self) -> Result<(), Fault> {
        match &self.done {
            Some(Err(e)) => Err(e.clone()),
            _ => Ok(()),
        }
    }
}

#[derive(Default)]
pub(super) struct Shared {
    pub data: Mutex<State>,
    pub changed: Condvar,
}

impl Shared {
    pub(super) fn lock(&self) -> MutexGuard<'_, State> {
        self.data.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn publish(&self, result: Result<Status, Fault>) {
        let mut state = self.lock();
        state.done = Some(result);
        state.eof = [true, true];
        state.interactive = None;
        self.notify(state);
    }
}

/// What one look at all pipes found.
#[derive(Default)]
struct Look {
    read: usize,
    closed: bool,
    /// A pipe was left alone, because the caller has to take its data first.
    skipped: bool,
}

/// The end of the output, after all children have ended. First everything that
/// they wrote is read, however long that takes. Only then does the limit begin
/// for a pipe that another process still holds open.
#[derive(Default)]
struct Tail {
    read: usize,
    /// A look after the end found nothing, or more was read than the pipes held.
    all_read: bool,
    since: Option<Instant>,
    waited: Duration,
}

impl Tail {
    /// True if the pipes have stayed open for too long.
    fn is_over(&mut self, look: &Look, now: Instant) -> bool {
        // A longer time between two looks means that this owner did not run.
        // The missing data and the end can both have arrived meanwhile.
        const LONGEST: Duration = Duration::from_millis(2 * PAUSE_MS as u64);
        if let Some(before) = self.since.take() {
            self.waited += now.duration_since(before).min(LONGEST);
        }
        self.read = self.read.saturating_add(look.read);
        self.all_read |= look.read == 0 && !look.skipped || self.read >= BOTH_PIPES;
        if !self.all_read || look.skipped {
            return false;
        }
        self.since = Some(now);
        self.waited >= DRAIN
    }
}

struct Stage {
    pid: Pid,
    status: Option<Status>,
    stderr: Vec<u8>,
}

pub(super) struct Job {
    pub(super) input: Option<File>,
    pending: VecDeque<u8>,
    pub(super) pipes: Vec<Pipe>,
    stages: Vec<Stage>,
    /// Only an earlier start can still have copies of the children's ends.
    pub(super) launched: u64,
    stdout: Vec<u8>,
    limit: usize,
    captured: usize,
    mode: Mode,
    pub(super) shared: Arc<Shared>,
    deadline: Option<Instant>,
    timeout_ms: i64,
    /// The task that waits for the whole job. Its cancellation ends the job.
    /// Nobody waits for a started child like that, and a `withTimeout` around
    /// other work in the starting task must not end it.
    caller: Option<Weak<Task>>,
}

impl Job {
    pub(super) fn begin(mut spec: ParsedProcessSpec, mode: Mode) -> Result<Self, Fault> {
        let start = Instant::now();
        let mut timeout_ms = spec.timeout_ms;
        let mut deadline = if timeout_ms > 0 {
            Some(
                start
                    .checked_add(Duration::from_millis(timeout_ms as u64))
                    .ok_or_else(|| Fault::invalid("timeout is too large"))?,
            )
        } else {
            None
        };
        if let Some(parent) = crate::scope::deadline::current()
            && deadline.is_none_or(|limit| parent < limit)
        {
            deadline = Some(parent);
            timeout_ms = parent
                .saturating_duration_since(start)
                .as_nanos()
                .div_ceil(1_000_000)
                .min(i64::MAX as u128) as i64;
        }
        if mode != Mode::Capture && spec.stages.len() != 1 {
            return Err(Fault::invalid(
                "interactive and streaming jobs require one command",
            ));
        }
        if spec.stdin_mode == STDIN_MODE_INTERACTIVE && mode != Mode::Interactive {
            return Err(Fault::invalid(
                "interactive input requires spawn or withChild",
            ));
        }
        let mut job = Self {
            input: None,
            pending: std::mem::take(&mut spec.stdin_bytes).into(),
            pipes: Vec::new(),
            stages: Vec::with_capacity(spec.stages.len()),
            launched: 0,
            stdout: Vec::new(),
            limit: spec.max_output_bytes as usize,
            captured: 0,
            mode,
            shared: Arc::default(),
            deadline,
            timeout_ms,
            caller: current_task()
                .filter(|_| mode == Mode::Capture)
                .as_ref()
                .map(Arc::downgrade),
        };
        {
            let mut state = job.shared.lock();
            state.eof = [
                spec.stdout_mode != STDOUT_MODE_PIPED,
                spec.stages[0].stderr_mode != STDERR_MODE_PIPED,
            ];
        }
        if let Err(e) = launch::pipeline(&mut job, &spec) {
            job.terminate();
            return Err(e);
        }
        if spec.stdin_mode == STDIN_MODE_INTERACTIVE {
            job.shared.lock().interactive = job.input.take().map(Arc::new);
        }
        Ok(job)
    }

    pub(super) fn register(&mut self, pid: Pid) {
        self.stages.push(Stage {
            pid,
            status: None,
            stderr: Vec::new(),
        });
    }

    pub(super) fn pid(&self) -> u32 {
        self.stages[0].pid.as_raw() as u32
    }

    pub(super) fn check(&self) -> Result<(), Fault> {
        if self.deadline.is_some_and(|t| Instant::now() >= t) {
            return Err(Fault::Timeout(self.timeout_ms));
        }
        if self
            .caller
            .as_ref()
            .and_then(Weak::upgrade)
            .is_some_and(|task| task.park.is_cancel_active())
        {
            return Err(Fault::cancelled());
        }
        Ok(())
    }

    fn read_ready(&mut self, target: Target, data: &[u8]) -> Result<(), Fault> {
        if self.mode == Mode::Capture {
            self.captured = charge(self.captured, data.len(), self.limit)
                .ok_or(Fault::Limit(self.limit as i64))?;
            match target {
                Target::Stdout => self.stdout.extend_from_slice(data),
                Target::Stderr(i) => self.stages[i].stderr.extend_from_slice(data),
            }
            return Ok(());
        }
        let mut state = self.shared.lock();
        if self.mode == Mode::Stream {
            let slot = target.slot();
            state.queued[slot] += 1;
            state.events.push_back((slot, data.to_owned()));
        } else {
            let unread = state.stdout.len().saturating_add(state.stderr.len());
            charge(unread, data.len(), self.limit).ok_or(Fault::Limit(self.limit as i64))?;
            match target {
                Target::Stdout => state.stdout.extend(data),
                Target::Stderr(_) => state.stderr.extend(data),
            }
        }
        self.shared.notify(state);
        Ok(())
    }

    fn full(&self, target: Target) -> bool {
        self.mode == Mode::Stream && self.shared.lock().queued[target.slot()] >= QUEUE_DEPTH
    }

    fn drain(&mut self, scratch: &mut [u8]) -> Result<Look, Fault> {
        let mut look = Look::default();
        let mut i = 0;
        while i < self.pipes.len() {
            let target = self.pipes[i].target;
            if self.full(target) {
                look.skipped = true;
                i += 1;
                continue;
            }
            let cap = if self.mode == Mode::Capture {
                scratch
                    .len()
                    .min((self.limit - self.captured).saturating_add(1))
            } else {
                scratch.len()
            };
            match self.pipes[i].reader.read(&mut scratch[..cap]) {
                Ok(0) => {
                    self.pipes.swap_remove(i);
                    let mut state = self.shared.lock();
                    state.eof[target.slot()] = true;
                    self.shared.notify(state);
                    look.closed = true;
                    continue;
                }
                Ok(n) => {
                    self.read_ready(target, &scratch[..n])?;
                    look.read += n;
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(e) => return Err(e.into()),
            }
            i += 1;
        }
        Ok(look)
    }

    fn feed(&mut self) -> Result<bool, Fault> {
        let Some(input) = &mut self.input else {
            return Ok(false);
        };
        if !self.pending.is_empty() {
            let data = self.pending.as_slices().0;
            match input.write(&data[..data.len().min(CHUNK)]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => {
                    self.pending.drain(..n);
                    return Ok(true);
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) =>
                {
                    return Ok(false);
                }
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.input = None;
        Ok(true)
    }

    fn reap(&mut self, blocking: bool) -> Result<bool, Fault> {
        let mut running = false;
        let flags = if blocking {
            WaitOptions::empty()
        } else {
            WaitOptions::NOHANG
        };
        for stage in &mut self.stages {
            if stage.status.is_some() || stage.pid.as_raw() <= 0 {
                continue;
            }
            let Some(pid) = ChildPid::from_raw(stage.pid.as_raw()) else {
                continue;
            };
            loop {
                // Keep the raw number for real-time signals, which have no
                // corresponding named nix::Signal value on Linux.
                match waitpid(Some(pid), flags) {
                    Ok(Some((_, status))) => {
                        if let Some(code) = status.exit_status() {
                            stage.status = Some((0, code));
                        } else if let Some(number) = status.terminating_signal() {
                            stage.status = Some((1, number));
                        } else if blocking {
                            continue;
                        } else {
                            running = true;
                        }
                    }
                    Ok(None) => running = true,
                    Err(rustix::io::Errno::INTR) => continue,
                    Err(rustix::io::Errno::CHILD) => {
                        // Never signal a PID that an external reaper consumed.
                        stage.pid = Pid::from_raw(0);
                        return Err(Fault::system("child status unavailable"));
                    }
                    Err(e) => return Err(io::Error::from(e).into()),
                }
                break;
            }
        }
        Ok(!running)
    }

    fn signal_live(&self, signal: Signal) -> Result<(), Fault> {
        for stage in &self.stages {
            if stage.status.is_none() && stage.pid.as_raw() > 0 {
                match kill(stage.pid, signal) {
                    Ok(()) | Err(Errno::ESRCH) => {}
                    Err(e) => return Err(io::Error::from(e).into()),
                }
            }
        }
        Ok(())
    }

    fn terminate(&mut self) {
        self.input = None;
        self.pipes.clear();
        self.shared.lock().interactive = None;
        if self.stages.iter().all(|s| s.status.is_some()) {
            return;
        }
        let _ = self.signal_live(Signal::SIGTERM);
        let deadline = Instant::now() + DRAIN;
        loop {
            if matches!(self.reap(false), Ok(true)) {
                return;
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let _ = self.signal_live(Signal::SIGKILL);
        let _ = self.reap(true);
    }

    fn pause(&self) -> Result<(), Fault> {
        let ms = self.deadline.map_or(PAUSE_MS, |end| {
            end.saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(1, u128::from(PAUSE_MS)) as u16
        });
        // A full stream queue cannot use descriptor readiness as its
        // wake-up source. Check room while holding the same mutex as the
        // consumer, so a dequeue cannot race between the check and sleep.
        // Keep the timeout for signals, the other pipe and child exits.
        if self.mode == Mode::Stream {
            let state = self.shared.lock();
            if state.queued.iter().any(|&count| count >= QUEUE_DEPTH) {
                if !state.stop && state.signal.is_none() {
                    drop(
                        self.shared
                            .changed
                            .wait_timeout(state, Duration::from_millis(u64::from(ms)))
                            .unwrap_or_else(|poison| poison.into_inner()),
                    );
                }
                return Ok(());
            }
        }
        let mut fds: Vec<_> = self
            .pipes
            .iter()
            .map(|p| PollFd::new(p.reader.as_fd(), PollFlags::POLLIN))
            .collect();
        if let Some(input) = &self.input {
            fds.push(PollFd::new(input.as_fd(), PollFlags::POLLOUT));
        }
        super::wait::pipes(&mut fds, ms)
    }

    fn drive(&mut self) -> Result<Status, Fault> {
        let mut tail: Option<Tail> = None;
        let mut scratch = vec![0u8; CHUNK];
        loop {
            if self.mode == Mode::Capture {
                super::wait::yield_if_requested();
            }
            self.check()?;
            let signal = {
                let mut state = self.shared.lock();
                if state.stop {
                    return Err(Fault::closed());
                }
                state.signal.take()
            };
            if let Some(signal) = signal {
                self.signal_live(signal)?;
            }
            // Always start with output. A producer may fill both pipes
            // before it reads even the first byte from its stdin.
            let look = self.drain(&mut scratch)?;
            let fed = self.feed()?;
            if self.reap(false)? {
                if self.pipes.is_empty() {
                    return self
                        .stages
                        .last()
                        .and_then(|s| s.status)
                        .ok_or_else(|| Fault::system("missing child status"));
                }
                // Another process can hold a pipe and keep writing. A look
                // that began after the end sees all that the children wrote.
                // The limit is for other programs. A child of this one that is still
                // on its way to its program closes its copies soon.
                match &mut tail {
                    None if super::starting::any_before(self.launched) => {}
                    None => tail = Some(Tail::default()),
                    Some(tail) => {
                        if tail.is_over(&look, Instant::now()) {
                            return Err(Fault::Incomplete);
                        }
                    }
                }
            }
            if look.read == 0 && !look.closed && !fed {
                self.pause()?;
            }
        }
    }

    pub(super) fn collect(mut self) -> WireResult {
        if let Err(error) = self.drive() {
            // Reaping still runs to completion on a failed collection.
            let _foreign = crate::sched::worker::WorkerForeignGuard::enter();
            self.terminate();
            return Err(error);
        }
        // The output budget counts payload only. Reserve the success tag,
        // stage count and stdout length, plus each stage's index, status
        // kind, status code and stderr length.
        const HEADER: usize = 1 + 4 + 4;
        const PER_STAGE: usize = 4 + 1 + 4 + 4;
        let framing = HEADER + PER_STAGE * self.stages.len();
        let size = charge(self.captured, framing, isize::MAX as usize)
            .ok_or_else(|| Fault::invalid("process output too large"))?;
        let mut wire = WireWriter::with_capacity(size);
        wire.push_u8(WIRE_OK);
        wire.push_u32_be(self.stages.len() as u32);
        for (i, stage) in self.stages.iter().enumerate() {
            let (kind, code) = stage
                .status
                .ok_or_else(|| Fault::system("missing child status"))?;
            wire.push_u32_be(i as u32);
            wire.push_u8(kind);
            wire.push_bytes(&code.to_be_bytes());
            wire.push_len_prefixed_bytes(&stage.stderr)
                .map_err(Fault::invalid)?;
        }
        wire.push_len_prefixed_bytes(&self.stdout)
            .map_err(Fault::invalid)?;
        Ok(wire.into_vec())
    }

    pub(super) fn monitor(mut self) {
        let result = self.drive();
        if result.is_err() {
            self.terminate();
        }
        self.shared.publish(result);
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        // Covers thread creation failure and any early return before the
        // normal drive loop takes over, outside a Finch exit action.
        if self
            .stages
            .iter()
            .any(|s| s.status.is_none() && s.pid.as_raw() > 0)
        {
            self.terminate();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Looks at these times in milliseconds, each with what it read. Returns the
    /// number of the look that gives up.
    fn gives_up(looks: impl IntoIterator<Item = (u64, usize)>) -> Option<usize> {
        let (start, mut tail) = (Instant::now(), Tail::default());
        looks.into_iter().position(|(at, read)| {
            let look = Look {
                read,
                ..Look::default()
            };
            tail.is_over(&look, start + Duration::from_millis(at))
        })
    }

    #[test]
    fn only_an_open_pipe_that_was_read_to_its_end_uses_up_the_limit() {
        // An open and empty pipe: 250 ms after the first look, which found nothing.
        assert_eq!(gives_up((0..100).map(|i| (i * 5, 0))), Some(50));
        // The data of the children comes first, however rarely this owner runs.
        assert_eq!(gives_up((0..120).map(|i| (i * 1000, CHUNK))), None);
        // One long break after that counts as one short one.
        assert_eq!(gives_up([(0, 0), (9000, CHUNK), (18000, 0)]), None);
        // Another process that never stops writing does not hold up the end.
        let busy = gives_up((0..1000).map(|i| (i, CHUNK)));
        assert_eq!(busy, Some(BOTH_PIPES / CHUNK - 1 + 250));
    }

    #[test]
    fn the_limit_does_not_run_while_the_caller_has_to_take_data() {
        let (start, mut tail) = (Instant::now(), Tail::default());
        let full = Look {
            skipped: true,
            ..Look::default()
        };
        for i in 0..1000 {
            assert!(!tail.is_over(&full, start + Duration::from_millis(i * 5)));
        }
        assert_eq!(tail.waited, Duration::ZERO);
    }
}
