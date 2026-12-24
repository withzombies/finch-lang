//! OS-independent reactor primitives shared by the macOS `kqueue` poller,
//! Linux `io_uring`/`epoll` poller, and deterministic `FakePoller`.
//!
//! Descriptor slots use stable `(slot_index, open_gen)` tokens so closing an FD
//! and immediately reusing the same OS descriptor number can never wake a stale
//! or unrelated registration.

use std::io;
use std::os::fd::RawFd;
use std::sync::Arc;
#[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
use std::sync::Mutex;
#[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::sched::park::{WakeDecision, WakeReason};
use crate::sched::task::Task;

/// Active OS reactor type (`KqueuePoller` on macOS, `IoUringPoller` on Linux).
#[cfg(target_os = "macos")]
pub type PlatformPoller = super::poller_kqueue::KqueuePoller;
/// Active OS reactor type (`KqueuePoller` on macOS, `IoUringPoller` on Linux).
#[cfg(target_os = "linux")]
pub type PlatformPoller = super::poller_io_uring::IoUringPoller;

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
    /// Non-zero generation advanced once per recyclable close. Never reused in this slot.
    pub open_gen: u32,
}

impl PollToken {
    /// Packs `(slot_index, open_gen)` into a 64-bit reactor user-data payload.
    pub const fn to_u64(self) -> u64 {
        ((self.open_gen as u64) << 32) | (self.slot_index as u64)
    }

    /// Unpacks a 64-bit reactor user-data payload back into a `PollToken`.
    pub const fn from_u64(raw: u64) -> Self {
        Self {
            slot_index: raw as u32,
            open_gen: (raw >> 32) as u32,
        }
    }
}

/// Token identifying a scheduled timer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TimerToken {
    /// Unique reactor timer identifier (`>= 1`).
    pub id: u64,
}

/// Errors returned by poller registration and arming operations.
#[derive(Debug)]
pub enum PollError {
    /// Descriptor token is closed or stale (`open_gen` mismatch).
    Closed,
    /// Underlying OS reactor error.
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

/// Delivers `WakeReason::Closed` to any read/write waiters removed on close.
pub(crate) fn deliver_closed_waiters(
    read_w: Option<RegisteredWaiter>,
    write_w: Option<RegisteredWaiter>,
) {
    for waiter in [read_w, write_w].into_iter().flatten() {
        waiter.deliver(WakeReason::Closed);
    }
}

/// The table moves waiters out on close. Only the reactor delivers a wake,
/// after releasing the table lock.
pub(crate) struct DescriptorSlot<W = RegisteredWaiter> {
    pub(crate) fd: RawFd,
    pub(crate) open_gen: u32,
    pub(crate) closing: bool,
    pub(crate) read_waiter: Option<W>,
    pub(crate) write_waiter: Option<W>,
    /// Linux's epoll fallback updates the installed mask under the same
    /// lock as the waiters. A recycled descriptor starts unregistered.
    #[cfg(target_os = "linux")]
    pub(crate) epoll_mask: u32,
    /// Used by `FakePoller` to model pre-registration level readiness.
    #[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
    fake_read_ready: bool,
    #[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
    fake_write_ready: bool,
}

impl<W> DescriptorSlot<W> {
    pub(crate) fn waiter(&mut self, direction: PollDirection) -> &mut Option<W> {
        match direction {
            PollDirection::Read => &mut self.read_waiter,
            PollDirection::Write => &mut self.write_waiter,
        }
    }

    #[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
    fn fake_ready(&mut self, direction: PollDirection) -> &mut bool {
        match direction {
            PollDirection::Read => &mut self.fake_read_ready,
            PollDirection::Write => &mut self.fake_write_ready,
        }
    }
}

impl DescriptorSlot {
    /// Takes the waiter of one wait. A later wait in its place stays.
    pub(crate) fn take_waiter(
        &mut self,
        direction: PollDirection,
        wait_gen: u64,
    ) -> Option<RegisteredWaiter> {
        self.waiter(direction).take_if(|w| w.wait_gen == wait_gen)
    }
}

pub(crate) struct SlotTable<W = RegisteredWaiter> {
    slots: Vec<DescriptorSlot<W>>,
    free_list: Vec<u32>,
}

#[cfg_attr(
    not(any(test, kani, feature = "kani-check", feature = "telemetry")),
    allow(dead_code)
)]
impl<W> SlotTable<W> {
    pub(crate) fn new() -> Self {
        Self {
            slots: Vec::new(),
            free_list: Vec::new(),
        }
    }

    pub(crate) fn allocate(&mut self, fd: RawFd) -> PollToken {
        if let Some(idx) = self.free_list.pop() {
            let slot = &mut self.slots[idx as usize];
            slot.fd = fd;
            slot.closing = false;
            #[cfg(target_os = "linux")]
            {
                slot.epoll_mask = 0;
            }
            slot.read_waiter = None;
            slot.write_waiter = None;
            #[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
            {
                slot.fake_read_ready = false;
                slot.fake_write_ready = false;
            }
            PollToken {
                slot_index: idx,
                open_gen: slot.open_gen,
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
                #[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
                fake_read_ready: false,
                #[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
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

    pub(crate) fn slot_mut(&mut self, token: PollToken) -> Option<&mut DescriptorSlot<W>> {
        let slot = self.slots.get_mut(token.slot_index as usize)?;
        if slot.open_gen == token.open_gen && !slot.closing {
            Some(slot)
        } else {
            None
        }
    }

    pub(crate) fn close(&mut self, token: PollToken) -> Option<(RawFd, Option<W>, Option<W>)> {
        let slot = self.slot_mut(token)?;
        let fd = slot.fd;
        slot.closing = true;
        let read_w = slot.read_waiter.take();
        let write_w = slot.write_waiter.take();
        #[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
        {
            slot.fake_read_ready = false;
            slot.fake_write_ready = false;
        }
        // Retire an exhausted slot permanently. Wrapping could make a delayed
        // event valid again. Reserve the all-ones generation so even the last
        // slot can never produce epoll's u64::MAX wake token.
        if slot.open_gen < u32::MAX - 1 {
            slot.open_gen += 1;
            self.free_list.push(token.slot_index);
        }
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

// io_uring keeps its own table of requests.
#[cfg(any(
    not(target_os = "linux"),
    test,
    kani,
    feature = "kani-check",
    feature = "telemetry"
))]
impl SlotTable {
    pub(crate) fn disarm_matching(
        &mut self,
        token: PollToken,
        direction: PollDirection,
        expected_wait_gen: u64,
    ) -> Option<RegisteredWaiter> {
        self.slot_mut(token)?
            .take_waiter(direction, expected_wait_gen)
    }
}

pub(crate) enum TimerAction {
    Wake(RegisteredWaiter),
    Callback(Box<dyn FnOnce() + Send + 'static>),
}

#[test]
fn an_exhausted_descriptor_slot_never_revives_an_old_event() {
    let mut table: SlotTable = SlotTable::new();
    let original = table.allocate(10);
    // Jump over repeated close/open pairs to the last usable generation.
    // The OS is free to return this same descriptor on every open.
    let last = PollToken {
        open_gen: u32::MAX - 1,
        ..original
    };
    table.slot_mut(original).expect("live slot").open_gen = last.open_gen;
    assert_eq!(table.close(last).map(|v| v.0), Some(10));
    let replacement = table.allocate(10);
    assert!(
        !table.is_live(original),
        "a delayed event now targets the replacement"
    );
    assert!(!table.is_live(last));
    assert!(table.close(original).is_none());
    assert!(table.close(last).is_none());
    assert!(table.is_live(replacement));
    assert_ne!(last.slot_index, replacement.slot_index);
    assert_eq!(table.close(replacement).map(|v| v.0), Some(10));
    let another = table.allocate(10);
    assert_eq!(another.slot_index, replacement.slot_index);
    assert!(!table.is_live(replacement));
    assert!(table.is_live(another));
}

/// Deterministic fake poller for falsifying the wait/parking/close/FD-reuse state machine
/// (`guide/src/green-threads.md`).
#[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
pub struct FakePoller {
    slots: Mutex<SlotTable>,
    delivered_events: AtomicUsize,
    ignored_stale_events: AtomicUsize,
    enqueued_wakes: AtomicUsize,
}

#[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
impl Default for FakePoller {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(any(test, kani, feature = "kani-check", feature = "telemetry"))]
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

    fn deliver(&self, waiter: RegisteredWaiter, reason: WakeReason) -> WakeDecision {
        self.delivered_events.fetch_add(1, Ordering::Relaxed);
        let decision = waiter.deliver(reason);
        if decision == WakeDecision::EnqueueOnce {
            self.enqueued_wakes.fetch_add(1, Ordering::Relaxed);
        }
        decision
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
            if std::mem::take(slot.fake_ready(direction)) {
                Some(waiter)
            } else {
                *slot.waiter(direction) = Some(waiter);
                None
            }
        };

        if let Some(w) = immediate {
            Ok(Some(self.deliver(w, WakeReason::Ready)))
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
        self.slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .disarm_matching(token, direction, expected_wait_gen);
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
            let existing = slot.waiter(direction).take();
            if existing.is_none() && reason == WakeReason::Ready {
                *slot.fake_ready(direction) = true;
                return WakeDecision::RecordedPending;
            }
            existing
        };

        if let Some(w) = waiter {
            self.deliver(w, reason)
        } else {
            self.ignored_stale_events.fetch_add(1, Ordering::Relaxed);
            WakeDecision::IgnoredStale
        }
    }

    /// Close the registration, wake both waiters with `WakeReason::Closed`
    /// and recycle the slot unless its generation space is exhausted.
    pub fn inject_close(&self, token: PollToken) -> bool {
        let closed_info = self
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .close(token);
        if let Some((_fd, read_w, write_w)) = closed_info {
            for waiter in [read_w, write_w].into_iter().flatten() {
                self.deliver(waiter, WakeReason::Closed);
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
