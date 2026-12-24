//! macOS `kqueue` reactor (`EVFILT_READ`, `EVFILT_WRITE`, `EVFILT_USER`).
//!
//! Descriptor slots use stable `(slot_index, open_gen)` tokens packed into
//! `kevent.udata` so closing an FD and immediately reusing the same OS
//! descriptor number can never wake a stale or unrelated registration.

use std::io;
use std::os::fd::RawFd;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use super::poller::{
    EnqueueCallback, PollDirection, PollError, PollToken, RegisteredWaiter, SlotTable, TimerToken,
    deliver_closed_waiters,
};
use super::timers::TimerQueue;
use crate::sched::park::WakeReason;
use crate::sched::task::Task;

const WAKE_USER_IDENT: usize = 0;

/// Constructs a oneshot `EVFILT_READ`/`EVFILT_WRITE` `kevent` carrying `token` in `udata`.
pub(crate) fn build_kevent_io_arm(
    fd: RawFd,
    direction: PollDirection,
    token: PollToken,
) -> libc::kevent {
    let filter = match direction {
        PollDirection::Read => libc::EVFILT_READ,
        PollDirection::Write => libc::EVFILT_WRITE,
    };
    libc::kevent {
        ident: fd as usize,
        filter,
        flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT,
        fflags: 0,
        data: 0,
        udata: core::ptr::without_provenance_mut(token.to_u64() as usize),
    }
}

/// Constructs the two `EV_DELETE` `kevent` entries for retiring a descriptor's read/write filters.
pub(crate) fn build_kevent_fd_deletes(fd: RawFd) -> [libc::kevent; 2] {
    [
        libc::kevent {
            ident: fd as usize,
            filter: libc::EVFILT_READ,
            flags: libc::EV_DELETE,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        },
        libc::kevent {
            ident: fd as usize,
            filter: libc::EVFILT_WRITE,
            flags: libc::EV_DELETE,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        },
    ]
}

/// Real macOS `kqueue` reactor driving non-blocking sockets, listeners, timers,
/// and cross-thread `EVFILT_USER` wakeups.
pub struct KqueuePoller {
    kq: RawFd,
    slots: Mutex<SlotTable>,
    timers: TimerQueue,
    closed: AtomicBool,
    ignored_stale_events: AtomicUsize,
    delivered_events: AtomicUsize,
}

impl KqueuePoller {
    /// Creates a new `kqueue` instance with `FD_CLOEXEC` and registers `EVFILT_USER`.
    pub fn new() -> io::Result<Self> {
        // SAFETY: `libc::kqueue()` takes no arguments and returns a new FD or `-1`.
        // KANI: proof_poller_kqueue_token_and_kevent_invariants
        let kq = unsafe { libc::kqueue() };
        if kq < 0 {
            return Err(io::Error::last_os_error());
        }

        // Set FD_CLOEXEC so child subprocesses never inherit the kqueue descriptor.
        // SAFETY: `kq` is a valid open file descriptor returned by `libc::kqueue()`.
        // KANI: proof_poller_kqueue_token_and_kevent_invariants
        let flags = unsafe { libc::fcntl(kq, libc::F_GETFD) };
        if flags >= 0 {
            // SAFETY: `kq` is valid and `flags | FD_CLOEXEC` is a valid descriptor flag mask.
            // KANI: proof_poller_kqueue_token_and_kevent_invariants
            unsafe {
                let _ = libc::fcntl(kq, libc::F_SETFD, flags | libc::FD_CLOEXEC);
            }
        }

        // Register persistent `EVFILT_USER` event for cross-thread wakeups.
        let wake_change = libc::kevent {
            ident: WAKE_USER_IDENT,
            filter: libc::EVFILT_USER,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: `kq` is valid; `wake_change` is a valid initialized 1-element changelist.
        // KANI: proof_poller_kqueue_token_and_kevent_invariants
        let rc = unsafe {
            libc::kevent(
                kq,
                &wake_change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            // SAFETY: Clean up `kq` on initialization failure.
            // KANI: proof_poller_kqueue_token_and_kevent_invariants
            unsafe {
                let _ = libc::close(kq);
            }
            return Err(err);
        }

        Ok(Self {
            kq,
            slots: Mutex::new(SlotTable::new()),
            timers: TimerQueue::new(),
            closed: AtomicBool::new(false),
            ignored_stale_events: AtomicUsize::new(0),
            delivered_events: AtomicUsize::new(0),
        })
    }

    /// Registers a non-blocking OS file descriptor, returning its generation-checked token.
    pub fn register_fd(&self, fd: RawFd) -> PollToken {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .allocate(fd)
    }

    /// Arms a level-triggered oneshot `EVFILT_READ` or `EVFILT_WRITE` wait for `token`.
    pub fn arm_waiter(
        &self,
        token: PollToken,
        direction: PollDirection,
        task: Arc<Task>,
        wait_gen: u64,
        on_enqueue: EnqueueCallback,
    ) -> Result<(), PollError> {
        let fd = {
            let mut table = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            let slot = table.slot_mut(token).ok_or(PollError::Closed)?;
            let waiter = RegisteredWaiter {
                task,
                wait_gen,
                on_enqueue,
            };
            *slot.waiter(direction) = Some(waiter);
            slot.fd
        };

        let change = build_kevent_io_arm(fd, direction, token);

        // SAFETY: `self.kq` is a live kqueue FD and `change` is a valid initialized `kevent`.
        // KANI: proof_poller_kqueue_token_and_kevent_invariants
        let rc = unsafe {
            libc::kevent(
                self.kq,
                &change,
                1,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error();
            self.disarm_waiter(token, direction, wait_gen);
            return Err(PollError::Os(err));
        }
        Ok(())
    }

    /// Disarms an active waiter if it still matches `expected_wait_gen`.
    pub fn disarm_waiter(
        &self,
        token: PollToken,
        direction: PollDirection,
        expected_wait_gen: u64,
    ) {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .disarm_matching(token, direction, expected_wait_gen);
    }

    /// Closes a descriptor token, retiring both directions, deleting active kqueue filters,
    /// and waking any parked read/write waiters with `WakeReason::Closed`.
    pub fn close_token(&self, token: PollToken) {
        let closed_info = self
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .close(token);

        if let Some((fd, read_w, write_w)) = closed_info {
            let deletes = build_kevent_fd_deletes(fd);
            // SAFETY: Best-effort filter deletion before FD close; `ENOENT`/`EBADF` are harmless.
            // KANI: proof_poller_kqueue_timer_and_slot_recycling
            unsafe {
                let _ = libc::kevent(
                    self.kq,
                    deletes.as_ptr(),
                    deletes.len() as i32,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                );
            }
            deliver_closed_waiters(read_w, write_w);
        }
    }

    /// Schedules a callback on the reactor thread.
    pub(crate) fn schedule_callback_timer(
        &self,
        duration: Duration,
        callback: Box<dyn FnOnce() + Send + 'static>,
    ) -> Result<TimerToken, PollError> {
        self.timers
            .schedule_callback(duration, callback, || self.wake())
    }

    /// Schedules a timer waking `task` with `WakeReason::TimedOut` after `duration`.
    pub fn schedule_timer(
        &self,
        duration: Duration,
        task: Arc<Task>,
        wait_gen: u64,
        on_enqueue: EnqueueCallback,
    ) -> Result<TimerToken, PollError> {
        self.timers
            .schedule_waiter(duration, task, wait_gen, on_enqueue, || self.wake())
    }

    /// Cancels a previously scheduled timer (harmless if it already fired).
    pub fn cancel_timer(&self, token: TimerToken) {
        self.timers.cancel(token);
    }

    /// Triggers `EVFILT_USER` to wake any thread blocked inside `poll_once`.
    pub fn wake(&self) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let trigger = libc::kevent {
            ident: WAKE_USER_IDENT,
            filter: libc::EVFILT_USER,
            flags: 0,
            fflags: libc::NOTE_TRIGGER,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        loop {
            // SAFETY: `self.kq` is live and `trigger` is a valid `kevent`.
            // KANI: proof_poller_kqueue_token_and_kevent_invariants
            let rc = unsafe {
                libc::kevent(
                    self.kq,
                    &trigger,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                )
            };
            if rc >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return;
            }
        }
    }

    /// Waits for up to `timeout` (or indefinitely if `None`) and dispatches ready `kevent`s.
    ///
    /// Returns the number of events processed.
    pub fn poll_once(&self, timeout: Option<Duration>) -> io::Result<usize> {
        let mut events: [libc::kevent; 64] = [libc::kevent {
            ident: 0,
            filter: 0,
            flags: 0,
            fflags: 0,
            data: 0,
            udata: std::ptr::null_mut(),
        }; 64];

        let ts = self.timers.prepare_wait(timeout).map(|delay| {
            let (seconds, nanos) = super::timers::kqueue_wait_parts(delay);
            libc::timespec {
                tv_sec: seconds as libc::time_t,
                tv_nsec: nanos as libc::c_long,
            }
        });
        let ts_ptr = ts.as_ref().map_or(std::ptr::null(), |t| t as *const _);

        // SAFETY: `self.kq` is a live kqueue FD and `events` is a valid writable buffer of 64 entries.
        // KANI: proof_poller_kqueue_token_and_kevent_invariants
        let n = unsafe {
            libc::kevent(
                self.kq,
                std::ptr::null(),
                0,
                events.as_mut_ptr(),
                events.len() as i32,
                ts_ptr,
            )
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                return Ok(0);
            }
            return Err(err);
        }

        let count = n as usize;
        for ev in &events[..count] {
            match ev.filter {
                libc::EVFILT_USER => {
                    // Cross-thread wakeup signal.
                }
                libc::EVFILT_READ | libc::EVFILT_WRITE => {
                    let token = PollToken::from_u64(ev.udata.addr() as u64);
                    let direction = if ev.filter == libc::EVFILT_READ {
                        PollDirection::Read
                    } else {
                        PollDirection::Write
                    };
                    let waiter = {
                        let mut table = self.slots.lock().unwrap_or_else(|e| e.into_inner());
                        table
                            .slot_mut(token)
                            .and_then(|slot| slot.waiter(direction).take())
                    };
                    if let Some(w) = waiter {
                        self.delivered_events.fetch_add(1, Ordering::Relaxed);
                        w.deliver(WakeReason::Ready);
                    } else {
                        self.ignored_stale_events.fetch_add(1, Ordering::Relaxed);
                    }
                }
                _ => {}
            }
        }
        let fired = self.timers.fire_due(events.len());
        self.delivered_events.fetch_add(fired, Ordering::Relaxed);
        Ok(count + fired)
    }

    /// Number of events ignored because of closed/stale generations.
    pub fn ignored_stale_events(&self) -> usize {
        self.ignored_stale_events.load(Ordering::Acquire)
    }

    /// Number of events delivered to live waiters.
    pub fn delivered_events(&self) -> usize {
        self.delivered_events.load(Ordering::Acquire)
    }
}

#[cfg(all(test, not(miri)))]
#[test]
fn a_distant_deadline_still_accepts_an_immediate_wake() {
    let poller = KqueuePoller::new().unwrap();
    let timer = poller
        .schedule_callback_timer(
            Duration::MAX,
            Box::new(|| panic!("distant deadline fired early")),
        )
        .unwrap();
    poller.wake();
    assert_eq!(poller.poll_once(None).unwrap(), 1);
    poller.cancel_timer(timer);
    assert_eq!(poller.delivered_events(), 0);
}

#[cfg(all(test, not(miri)))]
#[test]
fn earlier_timer_wakes_kqueue_and_the_later_timer_can_be_cancelled() {
    let poller = KqueuePoller::new().unwrap();
    super::timers::tests::check_timer_handoff(&poller, &poller.timers);
}

impl Drop for KqueuePoller {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
        // SAFETY: `self.kq` was opened in `KqueuePoller::new` and is closed exactly once here.
        // KANI: proof_poller_kqueue_timer_and_slot_recycling
        unsafe {
            let _ = libc::close(self.kq);
        }
    }
}
