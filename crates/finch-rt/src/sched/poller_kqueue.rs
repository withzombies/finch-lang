//! macOS `kqueue` reactor (`EVFILT_READ`, `EVFILT_WRITE`, `EVFILT_TIMER`, `EVFILT_USER`)
//! and deterministic `FakePoller` test driver (`guide/src/green-threads.md`).
//!
//! Descriptor slots use stable `(slot_index, open_gen)` tokens packed into `kevent.udata`
//! so closing an FD and immediately reusing the same OS descriptor number can never wake
//! a stale or unrelated registration.

#[cfg(target_os = "macos")]
use std::collections::HashMap;
use std::io;
use std::os::fd::RawFd;
#[cfg(target_os = "macos")]
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
#[cfg(target_os = "macos")]
use std::time::Duration;

use crate::sched::park::{WakeDecision, WakeReason};
use crate::sched::task::Task;

/// Callback invoked when a wake transition (`Parked -> Runnable`) requires enqueuing a task once.
pub type EnqueueCallback = Arc<dyn Fn(Arc<Task>) + Send + Sync>;

/// I/O readiness direction tracked independently on a poll descriptor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PollDirection {
    Read,
    Write,
}

/// Stable generation-checked token identifying one open descriptor registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PollToken {
    /// Index into the poller's descriptor slot table.
    pub slot_index: u32,
    /// Non-zero generation incremented whenever a slot is closed or recycled.
    pub open_gen: u32,
}

impl PollToken {
    /// Packs `(slot_index, open_gen)` into a 64-bit `kevent.udata` payload.
    pub const fn to_u64(self) -> u64 {
        ((self.open_gen as u64) << 32) | (self.slot_index as u64)
    }

    /// Unpacks a 64-bit `kevent.udata` payload back into a `PollToken`.
    pub const fn from_u64(raw: u64) -> Self {
        Self {
            slot_index: raw as u32,
            open_gen: (raw >> 32) as u32,
        }
    }
}

/// Token identifying a scheduled `EVFILT_TIMER` wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimerToken {
    /// Unique `kqueue` timer identifier (`>= 1`).
    pub id: u64,
}

/// Errors returned by poller registration and arming operations.
#[derive(Debug)]
pub enum PollError {
    /// Descriptor token is closed or stale (`open_gen` mismatch).
    Closed,
    /// Underlying OS `kqueue`/`kevent` error.
    Os(io::Error),
}

impl From<io::Error> for PollError {
    fn from(err: io::Error) -> Self {
        Self::Os(err)
    }
}

#[derive(Clone)]
pub(crate) struct RegisteredWaiter {
    pub(crate) task: Arc<Task>,
    pub(crate) wait_gen: u64,
    pub(crate) on_enqueue: EnqueueCallback,
}

impl RegisteredWaiter {
    pub(crate) fn deliver(self, reason: WakeReason) -> WakeDecision {
        let decision = self.task.park.wake(self.wait_gen, reason);
        if decision == WakeDecision::EnqueueOnce {
            (self.on_enqueue)(self.task);
        }
        decision
    }
}

pub(crate) struct DescriptorSlot {
    pub(crate) fd: RawFd,
    pub(crate) open_gen: u32,
    pub(crate) closing: bool,
    pub(crate) read_waiter: Option<RegisteredWaiter>,
    pub(crate) write_waiter: Option<RegisteredWaiter>,
    /// Linux's epoll fallback updates the installed mask under the same
    /// lock as the waiters. A recycled descriptor starts unregistered.
    #[cfg(target_os = "linux")]
    pub(crate) epoll_mask: u32,
    /// Used by `FakePoller` to model pre-registration level readiness.
    fake_read_ready: bool,
    fake_write_ready: bool,
}

pub(crate) struct SlotTable {
    slots: Vec<DescriptorSlot>,
    free_list: Vec<u32>,
}

impl SlotTable {
    pub(crate) fn new() -> Self {
        Self {
            slots: Vec::new(),
            free_list: Vec::new(),
        }
    }

    pub(crate) fn allocate(&mut self, fd: RawFd) -> PollToken {
        if let Some(idx) = self.free_list.pop() {
            let slot = &mut self.slots[idx as usize];
            let next_gen = slot.open_gen.wrapping_add(1).max(1);
            slot.fd = fd;
            slot.open_gen = next_gen;
            slot.closing = false;
            #[cfg(target_os = "linux")]
            {
                slot.epoll_mask = 0;
            }
            slot.read_waiter = None;
            slot.write_waiter = None;
            slot.fake_read_ready = false;
            slot.fake_write_ready = false;
            PollToken {
                slot_index: idx,
                open_gen: next_gen,
            }
        } else {
            let Ok(idx) = u32::try_from(self.slots.len()) else {
                eprintln!("finch runtime fatal: poller slot table overflow");
                std::process::abort();
            };
            self.slots.push(DescriptorSlot {
                fd,
                open_gen: 1,
                closing: false,
                #[cfg(target_os = "linux")]
                epoll_mask: 0,
                read_waiter: None,
                write_waiter: None,
                fake_read_ready: false,
                fake_write_ready: false,
            });
            PollToken {
                slot_index: idx,
                open_gen: 1,
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) fn is_live(&self, token: PollToken) -> bool {
        self.slots
            .get(token.slot_index as usize)
            .is_some_and(|slot| slot.open_gen == token.open_gen && !slot.closing)
    }

    pub(crate) fn slot_mut(&mut self, token: PollToken) -> Option<&mut DescriptorSlot> {
        let slot = self.slots.get_mut(token.slot_index as usize)?;
        if slot.open_gen == token.open_gen && !slot.closing {
            Some(slot)
        } else {
            None
        }
    }

    #[allow(dead_code)]
    pub(crate) fn close_slot_only(&mut self, token: PollToken) -> Option<RawFd> {
        self.close(token).map(|(fd, _, _)| fd)
    }

    pub(crate) fn close(
        &mut self,
        token: PollToken,
    ) -> Option<(RawFd, Option<RegisteredWaiter>, Option<RegisteredWaiter>)> {
        let slot = self.slots.get_mut(token.slot_index as usize)?;
        if slot.open_gen != token.open_gen || slot.closing {
            return None;
        }
        let fd = slot.fd;
        slot.closing = true;
        // Bump generation immediately so any in-flight event with the old token is ignored.
        slot.open_gen = slot.open_gen.wrapping_add(1).max(1);
        let read_w = slot.read_waiter.take();
        let write_w = slot.write_waiter.take();
        slot.fake_read_ready = false;
        slot.fake_write_ready = false;
        self.free_list.push(token.slot_index);
        Some((fd, read_w, write_w))
    }

    fn active_waiter_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| !s.closing)
            .map(|s| usize::from(s.read_waiter.is_some()) + usize::from(s.write_waiter.is_some()))
            .sum()
    }
}

#[cfg(target_os = "macos")]
const WAKE_USER_IDENT: usize = 0;

/// Constructs a oneshot `EVFILT_READ`/`EVFILT_WRITE` `kevent` carrying `token` in `udata`.
#[cfg(target_os = "macos")]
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

/// Constructs a oneshot microsecond `EVFILT_TIMER` `kevent` clamped to `[1, isize::MAX]`.
#[cfg(target_os = "macos")]
pub(crate) fn build_kevent_timer_arm(id: u64, duration: Duration) -> libc::kevent {
    let micros = duration.as_micros().clamp(1, isize::MAX as u128) as isize;
    libc::kevent {
        ident: id as usize,
        filter: libc::EVFILT_TIMER,
        flags: libc::EV_ADD | libc::EV_ENABLE | libc::EV_ONESHOT,
        fflags: libc::NOTE_USECONDS,
        data: micros,
        udata: core::ptr::without_provenance_mut(id as usize),
    }
}

/// Constructs the two `EV_DELETE` `kevent` entries for retiring a descriptor's read/write filters.
#[cfg(target_os = "macos")]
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

pub(crate) enum TimerAction {
    Wake(RegisteredWaiter),
    Callback(Box<dyn FnOnce() + Send + 'static>),
}

/// Real macOS `kqueue` reactor driving non-blocking sockets, listeners, timers,
/// and cross-thread `EVFILT_USER` wakeups.
#[cfg(target_os = "macos")]
pub struct KqueuePoller {
    kq: RawFd,
    slots: Mutex<SlotTable>,
    timers: Mutex<HashMap<u64, TimerAction>>,
    next_timer_id: AtomicU64,
    closed: AtomicBool,
    ignored_stale_events: AtomicUsize,
    delivered_events: AtomicUsize,
}

#[cfg(target_os = "macos")]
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
            timers: Mutex::new(HashMap::new()),
            next_timer_id: AtomicU64::new(1),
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
            match direction {
                PollDirection::Read => slot.read_waiter = Some(waiter),
                PollDirection::Write => slot.write_waiter = Some(waiter),
            }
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
            // Clear the stored waiter on registration error.
            let mut table = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(slot) = table.slot_mut(token) {
                match direction {
                    PollDirection::Read => {
                        if slot
                            .read_waiter
                            .as_ref()
                            .is_some_and(|w| w.wait_gen == wait_gen)
                        {
                            slot.read_waiter = None;
                        }
                    }
                    PollDirection::Write => {
                        if slot
                            .write_waiter
                            .as_ref()
                            .is_some_and(|w| w.wait_gen == wait_gen)
                        {
                            slot.write_waiter = None;
                        }
                    }
                }
            }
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
        let mut table = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = table.slot_mut(token) {
            match direction {
                PollDirection::Read => {
                    if slot
                        .read_waiter
                        .as_ref()
                        .is_some_and(|w| w.wait_gen == expected_wait_gen)
                    {
                        slot.read_waiter = None;
                    }
                }
                PollDirection::Write => {
                    if slot
                        .write_waiter
                        .as_ref()
                        .is_some_and(|w| w.wait_gen == expected_wait_gen)
                    {
                        slot.write_waiter = None;
                    }
                }
            }
        }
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
            if let Some(w) = read_w {
                w.deliver(WakeReason::Closed);
            }
            if let Some(w) = write_w {
                w.deliver(WakeReason::Closed);
            }
        }
    }

    /// Registers `task` for a oneshot `EVFILT_TIMER`, or invokes an arbitrary callback.
    pub(crate) fn schedule_callback_timer(
        &self,
        duration: Duration,
        callback: Box<dyn FnOnce() + Send + 'static>,
    ) -> Result<TimerToken, PollError> {
        self.schedule_timer_action(duration, TimerAction::Callback(callback))
    }

    /// Schedules a oneshot `EVFILT_TIMER` waking `task` with `WakeReason::TimedOut` after `duration`.
    pub fn schedule_timer(
        &self,
        duration: Duration,
        task: Arc<Task>,
        wait_gen: u64,
        on_enqueue: EnqueueCallback,
    ) -> Result<TimerToken, PollError> {
        let waiter = RegisteredWaiter {
            task,
            wait_gen,
            on_enqueue,
        };
        self.schedule_timer_action(duration, TimerAction::Wake(waiter))
    }

    fn schedule_timer_action(
        &self,
        duration: Duration,
        action: TimerAction,
    ) -> Result<TimerToken, PollError> {
        let id = self.next_timer_id.fetch_add(1, Ordering::Relaxed);
        self.timers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, action);

        let change = build_kevent_timer_arm(id, duration);
        // SAFETY: `self.kq` is a live kqueue FD and `change` is a valid initialized `kevent`.
        // KANI: proof_poller_kqueue_timer_and_slot_recycling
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
            self.timers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&id);
            return Err(PollError::Os(err));
        }
        Ok(TimerToken { id })
    }

    /// Cancels a previously scheduled timer (harmless if it already fired).
    pub fn cancel_timer(&self, token: TimerToken) {
        let removed = self
            .timers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&token.id);
        if removed.is_some() {
            let change = libc::kevent {
                ident: token.id as usize,
                filter: libc::EVFILT_TIMER,
                flags: libc::EV_DELETE,
                fflags: 0,
                data: 0,
                udata: std::ptr::null_mut(),
            };
            // SAFETY: Best-effort deletion of a registered timer ident; `ENOENT` is harmless.
            // KANI: proof_poller_kqueue_timer_and_slot_recycling
            unsafe {
                let _ = libc::kevent(
                    self.kq,
                    &change,
                    1,
                    std::ptr::null_mut(),
                    0,
                    std::ptr::null(),
                );
            }
        }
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

        let ts = timeout.map(|d| libc::timespec {
            tv_sec: d.as_secs() as libc::time_t,
            tv_nsec: d.subsec_nanos() as libc::c_long,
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
                libc::EVFILT_TIMER => {
                    let timer_id = ev.ident as u64;
                    let action = self
                        .timers
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&timer_id);
                    if let Some(action) = action {
                        self.delivered_events.fetch_add(1, Ordering::Relaxed);
                        match action {
                            TimerAction::Wake(w) => {
                                let _ = w.deliver(WakeReason::TimedOut);
                            }
                            TimerAction::Callback(cb) => cb(),
                        }
                    } else {
                        self.ignored_stale_events.fetch_add(1, Ordering::Relaxed);
                    }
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
                        if let Some(slot) = table.slot_mut(token) {
                            match direction {
                                PollDirection::Read => slot.read_waiter.take(),
                                PollDirection::Write => slot.write_waiter.take(),
                            }
                        } else {
                            None
                        }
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
        Ok(count)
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

#[cfg(target_os = "macos")]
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

/// On Linux, alias `IoUringPoller` as `KqueuePoller` so existing cross-platform call sites
/// (`io::socket`, `sched_bridge`, `worker`) continue to work seamlessly without churn.
#[cfg(target_os = "linux")]
pub use crate::sched::poller_io_uring::IoUringPoller as KqueuePoller;

/// Deterministic fake poller for falsifying the wait/parking/close/FD-reuse state machine
/// (`guide/src/green-threads.md`).
pub struct FakePoller {
    slots: Mutex<SlotTable>,
    delivered_events: AtomicUsize,
    ignored_stale_events: AtomicUsize,
    enqueued_wakes: AtomicUsize,
}

impl Default for FakePoller {
    fn default() -> Self {
        Self::new()
    }
}

impl FakePoller {
    /// Creates an empty deterministic `FakePoller`.
    pub fn new() -> Self {
        Self {
            slots: Mutex::new(SlotTable::new()),
            delivered_events: AtomicUsize::new(0),
            ignored_stale_events: AtomicUsize::new(0),
            enqueued_wakes: AtomicUsize::new(0),
        }
    }

    /// Allocates a slot for `fd` (reusing a closed slot with a fresh `open_gen` if available).
    pub fn register_fd(&self, fd: RawFd) -> PollToken {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .allocate(fd)
    }

    /// Registers a waiter on `(token, direction)`.
    ///
    /// If level readiness was already injected *before* registration, delivers it
    /// immediately to the task's `ParkStateMachine` (just like level-triggered `kqueue`).
    pub fn arm_waiter(
        &self,
        token: PollToken,
        direction: PollDirection,
        task: Arc<Task>,
        wait_gen: u64,
        on_enqueue: EnqueueCallback,
    ) -> Result<Option<WakeDecision>, PollError> {
        let immediate = {
            let mut table = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            let slot = table.slot_mut(token).ok_or(PollError::Closed)?;
            let waiter = RegisteredWaiter {
                task,
                wait_gen,
                on_enqueue,
            };
            let already_ready = match direction {
                PollDirection::Read => {
                    let r = slot.fake_read_ready;
                    slot.fake_read_ready = false;
                    r
                }
                PollDirection::Write => {
                    let r = slot.fake_write_ready;
                    slot.fake_write_ready = false;
                    r
                }
            };
            if already_ready {
                Some(waiter)
            } else {
                match direction {
                    PollDirection::Read => slot.read_waiter = Some(waiter),
                    PollDirection::Write => slot.write_waiter = Some(waiter),
                }
                None
            }
        };

        if let Some(w) = immediate {
            self.delivered_events.fetch_add(1, Ordering::Relaxed);
            let decision = w.deliver(WakeReason::Ready);
            if decision == WakeDecision::EnqueueOnce {
                self.enqueued_wakes.fetch_add(1, Ordering::Relaxed);
            }
            Ok(Some(decision))
        } else {
            Ok(None)
        }
    }

    /// Retires an armed waiter matching `expected_wait_gen`.
    pub fn disarm_waiter(
        &self,
        token: PollToken,
        direction: PollDirection,
        expected_wait_gen: u64,
    ) {
        let mut table = self.slots.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot) = table.slot_mut(token) {
            match direction {
                PollDirection::Read => {
                    if slot
                        .read_waiter
                        .as_ref()
                        .is_some_and(|w| w.wait_gen == expected_wait_gen)
                    {
                        slot.read_waiter = None;
                    }
                }
                PollDirection::Write => {
                    if slot
                        .write_waiter
                        .as_ref()
                        .is_some_and(|w| w.wait_gen == expected_wait_gen)
                    {
                        slot.write_waiter = None;
                    }
                }
            }
        }
    }

    /// Injects a readiness/timeout/grant/cancel event for `token` and `direction`.
    ///
    /// - If `token` is closed or has a stale `open_gen`, records an ignored stale event and
    ///   returns `WakeDecision::IgnoredStale`.
    /// - If a waiter is armed, delivers `reason` to it (leaving the slot disarmed for oneshot
    ///   readiness, or if `reason` is duplicate while armed, callers can also invoke `inject_direct`).
    /// - If no waiter is armed yet and `reason == WakeReason::Ready`, latches level readiness
    ///   on the slot so an upcoming `arm_waiter` sees it ("before registration" race!).
    pub fn inject_event(
        &self,
        token: PollToken,
        direction: PollDirection,
        reason: WakeReason,
    ) -> WakeDecision {
        let waiter = {
            let mut table = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            let Some(slot) = table.slot_mut(token) else {
                self.ignored_stale_events.fetch_add(1, Ordering::Relaxed);
                return WakeDecision::IgnoredStale;
            };
            let existing = match direction {
                PollDirection::Read => slot.read_waiter.take(),
                PollDirection::Write => slot.write_waiter.take(),
            };
            if existing.is_none() && reason == WakeReason::Ready {
                match direction {
                    PollDirection::Read => slot.fake_read_ready = true,
                    PollDirection::Write => slot.fake_write_ready = true,
                }
                return WakeDecision::RecordedPending;
            }
            existing
        };

        if let Some(w) = waiter {
            self.delivered_events.fetch_add(1, Ordering::Relaxed);
            let decision = w.deliver(reason);
            if decision == WakeDecision::EnqueueOnce {
                self.enqueued_wakes.fetch_add(1, Ordering::Relaxed);
            }
            decision
        } else {
            self.ignored_stale_events.fetch_add(1, Ordering::Relaxed);
            WakeDecision::IgnoredStale
        }
    }

    /// Injects close on `token`, bumping `open_gen`, recycling the slot for future FD reuse,
    /// and waking any armed read/write waiters with `WakeReason::Closed`.
    pub fn inject_close(&self, token: PollToken) -> bool {
        let closed_info = self
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .close(token);
        if let Some((_fd, read_w, write_w)) = closed_info {
            if let Some(w) = read_w {
                self.delivered_events.fetch_add(1, Ordering::Relaxed);
                if w.deliver(WakeReason::Closed) == WakeDecision::EnqueueOnce {
                    self.enqueued_wakes.fetch_add(1, Ordering::Relaxed);
                }
            }
            if let Some(w) = write_w {
                self.delivered_events.fetch_add(1, Ordering::Relaxed);
                if w.deliver(WakeReason::Closed) == WakeDecision::EnqueueOnce {
                    self.enqueued_wakes.fetch_add(1, Ordering::Relaxed);
                }
            }
            true
        } else {
            false
        }
    }

    /// Returns the number of events delivered to active waiters.
    pub fn delivered_events(&self) -> usize {
        self.delivered_events.load(Ordering::Acquire)
    }

    /// Returns the number of stale/mismatched events discarded.
    pub fn ignored_stale_events(&self) -> usize {
        self.ignored_stale_events.load(Ordering::Acquire)
    }

    /// Returns the number of times a task transitioned `Parked -> Runnable` via this poller.
    pub fn enqueued_wakes(&self) -> usize {
        self.enqueued_wakes.load(Ordering::Acquire)
    }

    /// Returns the count of currently armed read/write registrations across live slots.
    pub fn active_waiter_count(&self) -> usize {
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active_waiter_count()
    }
}
