//! Linux `io_uring`-first scheduler reactor, async completion engine, and transparent
//! `epoll` fallback (`guide/src/green-threads.md`).
//!
//! # Architecture
//! - **OS-independent core** (compiled on all targets so Kani and Miri verify the exact
//!   production logic on macOS as well as Linux):
//!   - 64-bit `user_data` tag packing/unpacking (`UringTag`, `pack_user_data`, `unpack_user_data`).
//!   - In-flight completion buffer ownership state machine (`InFlightPhase`,
//!     `transition_inflight_on_cqe`, `transition_inflight_on_waiter_resume`).
//!   - Overflow-safe `Timespec` / `epoll` timeout / CQE errno / linked-read outcome helpers.
//! - **Linux `IoUringPoller`** (`#[cfg(target_os = "linux")]`):
//!   - Uses real `io_uring` (`io-uring = "0.7"`) whenever available:
//!     - Readiness via `opcode::PollAdd` / `opcode::PollRemove` with unique 60-bit operation IDs
//!       so stale CQEs after disarm, re-arm, close, or FD reuse are deterministically ignored.
//!     - One wait bounded by the earliest scheduler deadline, shared with `epoll`.
//!     - Cross-thread `wake()` via `eventfd(EFD_NONBLOCK | EFD_CLOEXEC)` armed with `PollAdd`.
//!     - Cooperative completion-based green-thread ops (`uring_read_at`, `uring_write_at`,
//!       `uring_fsync`, `uring_accept`, `uring_connect`, `uring_recv`, `uring_send`) using
//!       heap-owned bounce buffers (`Box<[u8]>` / `Box<AcceptStorage>` / `Box<sockaddr_storage>`)
//!       that stay owned by the poller until the kernel posts their CQE — preventing DMA UAF
//!       even when a parked green thread is cancelled or wakes early (`opcode::AsyncCancel`).
//!   - Transparently falls back to an internal `epoll` + `eventfd` backend ONLY if
//!     `IoUring::new` fails with `ENOSYS` or `EPERM`.

#![cfg_attr(
    not(any(target_os = "linux", kani, feature = "kani-check")),
    allow(dead_code)
)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// At most one eventfd write per batch. A producer publishes its work
/// before requesting a wake. The reactor drains the counter *before*
/// acknowledging, then revisits the work queues and shutdown state.
/// Requests through the acknowledgement are part of this batch.
/// Later requests must signal the next batch, even on a second CQE.
#[derive(Default)]
pub(crate) struct WakePending(AtomicBool);

impl WakePending {
    pub(crate) fn request(&self) -> bool {
        !self.0.swap(true, Ordering::AcqRel)
    }

    pub(crate) fn acknowledge(&self) {
        self.0.swap(false, Ordering::AcqRel);
    }
}

// ---------------------------------------------------------------------------
// OS-independent pure kernels (verified by Kani & Miri on all targets)
// ---------------------------------------------------------------------------

/// Bit offset of the 4-bit [`UringTag`] inside a 64-bit `io_uring` `user_data` field.
pub(crate) const TAG_SHIFT: u32 = 60;

/// Mask covering the 60-bit payload inside a 64-bit `io_uring` `user_data` field.
pub(crate) const PAYLOAD_MASK: u64 = (1u64 << TAG_SHIFT) - 1;

/// High-4-bit discriminant stored in every `io_uring` SQE `user_data`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum UringTag {
    /// Internal `eventfd` wakeup `PollAdd`.
    Wake = 0,
    /// Descriptor readability `PollAdd(POLLIN)`.
    PollRead = 1,
    /// Descriptor writability `PollAdd(POLLOUT)`.
    PollWrite = 2,
    /// Cooperative green-thread async completion op (`Read`/`Write`/`Fsync`/`Accept`/etc.).
    AsyncOp = 3,
    /// Best-effort cancellation SQE (`PollRemove`/`AsyncCancel`).
    Cancel = 4,
}

impl UringTag {
    #[inline]
    pub(crate) const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Wake),
            1 => Some(Self::PollRead),
            2 => Some(Self::PollWrite),
            3 => Some(Self::AsyncOp),
            4 => Some(Self::Cancel),
            _ => None,
        }
    }
}

/// Packs `(tag, payload & PAYLOAD_MASK)` into a 64-bit `io_uring` `user_data` word.
#[inline]
pub(crate) const fn pack_user_data(tag: UringTag, payload: u64) -> u64 {
    ((tag as u64) << TAG_SHIFT) | (payload & PAYLOAD_MASK)
}

/// Unpacks a 64-bit `io_uring` `user_data` word into `(tag, payload)`.
#[inline]
pub(crate) const fn unpack_user_data(raw: u64) -> Option<(UringTag, u64)> {
    let tag_bits = (raw >> TAG_SHIFT) as u8;
    match UringTag::from_u8(tag_bits) {
        Some(tag) => Some((tag, raw & PAYLOAD_MASK)),
        None => None,
    }
}

/// Ownership lifecycle of an in-flight `io_uring` async completion op and its bounce buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InFlightPhase {
    /// SQE is queued/in-flight; green thread is waiting. Buffer MUST remain owned by poller.
    Pending,
    /// Kernel posted CQE before the green thread abandoned the op. Buffer awaits handover.
    Completed { result: i32 },
    /// Green thread woke early (cancelled/timed out) before CQE arrived; `AsyncCancel` queued.
    /// Buffer MUST remain owned by poller until the kernel posts the original CQE.
    Abandoned,
    /// Terminal state: buffer has been reclaimed (handed to waiter or dropped on late CQE).
    Reclaimed,
}

/// Action the poller thread must take when a CQE arrives for an in-flight op.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CqeAction {
    /// Wake the parked green thread with `WakeReason::Ready`.
    WakeWaiter,
    /// The waiter already abandoned this op; remove from map and drop the bounce buffer now.
    DropBufferNow,
    /// Duplicate or unexpected CQE; leave state unchanged.
    IgnoreDuplicate,
}

/// Action the green thread must take when resuming from `park_current_task` for an in-flight op.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaiterAction {
    /// CQE already arrived; remove from map and take ownership of `(result, buffer)`.
    TakeResultAndBuffer(i32),
    /// CQE has NOT arrived yet; keep buffer in map and submit `opcode::AsyncCancel`.
    SubmitAsyncCancelAndKeepBuffer,
    /// Entry was already handled or removed.
    AlreadyHandled,
}

/// Pure state transition when the kernel posts a CQE for an in-flight completion op.
#[inline]
pub(crate) const fn transition_inflight_on_cqe(
    phase: InFlightPhase,
    result: i32,
) -> (InFlightPhase, CqeAction) {
    match phase {
        InFlightPhase::Pending => (InFlightPhase::Completed { result }, CqeAction::WakeWaiter),
        InFlightPhase::Abandoned => (InFlightPhase::Reclaimed, CqeAction::DropBufferNow),
        InFlightPhase::Completed { .. } | InFlightPhase::Reclaimed => {
            (phase, CqeAction::IgnoreDuplicate)
        }
    }
}

/// Pure state transition when a waiting green thread resumes for an in-flight completion op.
#[inline]
pub(crate) const fn transition_inflight_on_waiter_resume(
    phase: InFlightPhase,
) -> (InFlightPhase, WaiterAction) {
    match phase {
        InFlightPhase::Completed { result } => (
            InFlightPhase::Reclaimed,
            WaiterAction::TakeResultAndBuffer(result),
        ),
        InFlightPhase::Pending => (
            InFlightPhase::Abandoned,
            WaiterAction::SubmitAsyncCancelAndKeepBuffer,
        ),
        InFlightPhase::Abandoned | InFlightPhase::Reclaimed => {
            (phase, WaiterAction::AlreadyHandled)
        }
    }
}

/// Converts a user timer `Duration` into `(tv_sec, tv_nsec)` clamped to `[1us, i64::MAX s]`.
///
/// Request at least a microsecond from `io_uring` so zero-duration
/// relative timers never trigger undefined or instant-cancel kernel behavior.
#[inline]
pub(crate) const fn duration_to_timer_timespec_parts(dur: Duration) -> (u64, u32) {
    let raw_secs = dur.as_secs();
    let raw_nanos = dur.subsec_nanos();
    let max_secs = i64::MAX as u64;
    if raw_secs == 0 && raw_nanos < 1_000 {
        (0, 1_000)
    } else if raw_secs > max_secs {
        (max_secs, 999_999_999)
    } else {
        (raw_secs, raw_nanos)
    }
}

/// Converts a `poll_once` timeout `Duration` into `(tv_sec, tv_nsec)` allowing `(0, 0)`.
#[inline]
pub(crate) const fn duration_to_poll_timespec_parts(dur: Duration) -> (u64, u32) {
    let raw_secs = dur.as_secs();
    let max_secs = i64::MAX as u64;
    if raw_secs > max_secs {
        (max_secs, 999_999_999)
    } else {
        (raw_secs, dur.subsec_nanos())
    }
}

/// Converts a signed `io_uring` CQE `result` into `Ok(non_negative)` or `Err(positive_errno)`.
///
/// Guards against `i32::MIN` negation overflow by mapping it to `libc::EIO`.
#[inline]
pub(crate) const fn cqe_result_to_errno(res: i32) -> Result<usize, i32> {
    if res >= 0 {
        Ok(res as usize)
    } else if res == i32::MIN {
        Err(libc::EIO)
    } else {
        Err(-res)
    }
}

/// Returns `true` if `errno` indicates `io_uring` is unsupported or blocked by seccomp/policy.
#[inline]
pub(crate) const fn is_uring_unavailable_errno(errno: i32) -> bool {
    errno == libc::ENOSYS || errno == libc::EPERM
}

/// Both the scheduler and worker-local file operations must honor an
/// epoll-only test build. A normal build still propagates setup failures
/// other than a missing or forbidden syscall to the scheduler.
#[cfg(target_os = "linux")]
pub(super) fn open_ring(entries: u32) -> std::io::Result<Option<io_uring::IoUring>> {
    if cfg!(feature = "test-epoll") {
        return Ok(None);
    }
    match io_uring::IoUring::new(entries) {
        Ok(ring) => Ok(Some(ring)),
        Err(err) if err.raw_os_error().is_some_and(is_uring_unavailable_errno) => Ok(None),
        Err(err) => Err(err),
    }
}

/// Clamps a Rust slice length to `i32::MAX as u32` so `io_uring` CQE byte counts never wrap
/// into negative `i32` error codes.
#[inline]
pub(crate) const fn clamp_io_len(len: usize) -> u32 {
    if len > i32::MAX as usize {
        i32::MAX as u32
    } else {
        len as u32
    }
}

/// Classified result of an `IOSQE_IO_LINK` `Read` + `LinkTimeout` SQE pair.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LinkedReadOutcome {
    /// `Read` succeeded (or returned `0` on EOF).
    Bytes(usize),
    /// `LinkTimeout` cancelled the pending `Read` before data arrived.
    TimedOut,
    /// `Read` failed with a positive POSIX errno.
    Error(i32),
}

/// Classifies the paired `(read_res, timeout_res)` CQE results of a linked `Read` + `LinkTimeout`.
#[inline]
pub(crate) const fn classify_linked_read_outcome(
    read_res: i32,
    timeout_res: i32,
    ecanceled: i32,
    etime: i32,
) -> LinkedReadOutcome {
    if read_res >= 0 {
        LinkedReadOutcome::Bytes(read_res as usize)
    } else if read_res == -ecanceled && (timeout_res == -etime || timeout_res == 0) {
        LinkedReadOutcome::TimedOut
    } else {
        match cqe_result_to_errno(read_res) {
            Ok(n) => LinkedReadOutcome::Bytes(n),
            Err(errno) => LinkedReadOutcome::Error(errno),
        }
    }
}

/// Combines read/write readiness interest bits for `epoll_ctl`.
#[inline]
pub(crate) const fn epoll_mask_flags(
    has_read: bool,
    has_write: bool,
    in_bit: u32,
    out_bit: u32,
) -> u32 {
    let r = if has_read { in_bit } else { 0 };
    let w = if has_write { out_bit } else { 0 };
    r | w
}

/// One nonblocking epoll_ctl operation, chosen while the descriptor's
/// waiters and its installed interest are protected by the same lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EpollUpdate {
    Unchanged,
    Add,
    Modify,
    Remove,
}

#[inline]
pub(crate) const fn epoll_update(installed: u32, desired: u32) -> EpollUpdate {
    if installed == desired {
        EpollUpdate::Unchanged
    } else if desired == 0 {
        EpollUpdate::Remove
    } else if installed == 0 {
        EpollUpdate::Add
    } else {
        EpollUpdate::Modify
    }
}

/// Round a partial millisecond up so the kernel won't return just
/// before the timer and force another wait. The queue checks the full
/// deadline again after any wait longer than `poll` or `epoll_wait` can express.
#[inline]
pub(crate) fn deadline_to_poll_timeout_ms(remaining: Option<Duration>) -> i32 {
    let Some(delay) = remaining else { return -1 };
    // Clamp before multiplying. Only the subsecond part needs rounding.
    if delay.as_secs() > i32::MAX as u64 / 1_000 {
        return i32::MAX;
    }
    let millis = delay.as_secs() * 1_000 + u64::from(delay.subsec_nanos().div_ceil(1_000_000));
    millis.min(i32::MAX as u64) as i32
}

// ---------------------------------------------------------------------------
// Linux `IoUringPoller` + `epoll` fallback implementation
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod linux_impl {
    use crate::io::file::lease::FileLease;
    use crate::sched::timers::TimerQueue;
    use std::collections::{HashMap, VecDeque};
    use std::io;
    use std::os::fd::{AsFd, AsRawFd, IntoRawFd, OwnedFd, RawFd};
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use io_uring::squeue;
    use io_uring::types::{Fd, SubmitArgs, Timespec};
    use io_uring::{IoUring, opcode};
    use nix::poll::{PollFd, PollFlags, PollTimeout, poll};

    use super::{
        CqeAction, EpollUpdate, InFlightPhase, PAYLOAD_MASK, UringTag, WaiterAction, WakePending,
        clamp_io_len, cqe_result_to_errno, deadline_to_poll_timeout_ms,
        duration_to_poll_timespec_parts, epoll_mask_flags, epoll_update, open_ring, pack_user_data,
        transition_inflight_on_cqe, transition_inflight_on_waiter_resume, unpack_user_data,
    };
    use crate::sched::park::WakeReason;
    use crate::sched::poller_kqueue::{
        DescriptorSlot, EnqueueCallback, PollDirection, PollError, PollToken, RegisteredWaiter,
        SlotTable, TimerAction, TimerToken,
    };
    use crate::sched::task::Task;
    use crate::sched::worker::{active_runtime_inner, current_task, park_current_task};

    const RING_ENTRIES: u32 = 1024;
    const EVENT_BATCH: usize = 64;
    const EPOLL_WAKE_UDATA: u64 = u64::MAX;

    fn create_eventfd() -> io::Result<RawFd> {
        // SAFETY: `eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC)` has no pointer arguments and
        // returns a fresh descriptor or `-1` with errno set.
        // KANI: proof_uring_user_data_tag_roundtrip
        let fd = unsafe { libc::eventfd(0, libc::EFD_NONBLOCK | libc::EFD_CLOEXEC) };
        if fd < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(fd)
        }
    }

    fn signal_eventfd(fd: RawFd) {
        let one: u64 = 1;
        loop {
            // SAFETY: `fd` is a valid non-blocking `eventfd` and `&one` is a readable 8-byte integer.
            // KANI: proof_uring_wake_coalescing_and_rearm
            let rc = unsafe {
                libc::write(
                    fd,
                    (&one as *const u64).cast::<libc::c_void>(),
                    core::mem::size_of::<u64>(),
                )
            };
            // A saturated counter is already readable. A signal that
            // interrupts the write before delivery needs a retry.
            if rc >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return;
            }
        }
    }

    fn finish_wake(fd: RawFd, pending: &WakePending) {
        let mut buf: u64 = 0;
        loop {
            // SAFETY: `fd` is a valid non-blocking `eventfd` and `&mut buf` is a writable 8-byte integer.
            // KANI: proof_uring_wake_coalescing_and_rearm
            let n = unsafe {
                libc::read(
                    fd,
                    (&mut buf as *mut u64).cast::<libc::c_void>(),
                    core::mem::size_of::<u64>(),
                )
            };
            // One eventfd read drains the entire accumulated counter.
            if n >= 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                break;
            }
        }
        // Observe state published by any overlapping, coalesced notifications
        // before returning control to the reactor loop.
        pending.acknowledge();
    }

    fn close_raw_fd(fd: RawFd) {
        // SAFETY: `fd` is owned exclusively by this poller and closed once on teardown/error.
        // KANI: proof_uring_user_data_tag_roundtrip
        unsafe {
            let _ = libc::close(fd);
        }
    }

    /// Heap-owned sockaddr + socklen storage for in-flight `io_uring` `Accept` SQEs.
    #[repr(C)]
    struct AcceptStorage {
        addr: libc::sockaddr_storage,
        len: libc::socklen_t,
        // Own a successful completion until the waiter claims it. When
        // cancellation wins, dropping this storage closes the connection.
        accepted: Option<OwnedFd>,
    }

    impl AcceptStorage {
        fn new() -> Self {
            // SAFETY: `sockaddr_storage` is a plain C POD struct where all-zeroes is valid.
            // KANI: proof_uring_inflight_buffer_ownership_lifecycle
            let addr: libc::sockaddr_storage = unsafe { core::mem::zeroed() };
            Self {
                addr,
                len: core::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t,
                accepted: None,
            }
        }
    }

    /// Heap-owned bounce buffer kept alive inside `IoUringBackend::in_flight` until the kernel
    /// posts the CQE for the owning operation.
    enum OwnedOpBuffer {
        None,
        Bytes(Box<[u8]>),
        Accept(Box<AcceptStorage>),
        Connect(Box<libc::sockaddr_storage>),
    }

    /// Descriptor of a queued cooperative green-thread async completion op.
    ///
    /// Does NOT store raw pointers: the poller thread extracts the stable heap pointer from
    /// `in_flight[op_id].buf` immediately before pushing the SQE, and skips submission if the
    /// op was already abandoned while sitting in `pending_sqes`.
    enum AsyncOpKind {
        ReadAt { offset: u64 },
        WriteAt { offset: u64 },
        Fsync,
        Accept,
        Connect { addrlen: libc::socklen_t },
        Recv { flags: i32 },
        Send { flags: i32 },
    }

    /// One command queued by a worker thread for the poller thread to submit into `IoUring`.
    enum PendingSqe {
        PollAdd {
            fd: RawFd,
            events: u32,
            user_data: u64,
        },
        PollRemove {
            target_ud: u64,
        },
        AsyncOp {
            op_id: u64,
            kind: AsyncOpKind,
        },
        AsyncCancel {
            target_ud: u64,
        },
    }

    /// The public low-level poller accepts a descriptor number. Pin its open
    /// description before queueing. Finch files instead transfer an existing
    /// permit, so ordinary reads and writes need no dup or extra descriptor.
    enum Descriptor<F> {
        External(F),
        File(FileLease),
    }

    impl Descriptor<RawFd> {
        fn pin(self) -> io::Result<Descriptor<OwnedFd>> {
            match self {
                Self::File(lease) => Ok(Descriptor::File(lease)),
                Self::External(fd) => {
                    crate::io::descriptor::duplicate(fd).map(Descriptor::External)
                }
            }
        }
    }

    impl AsRawFd for Descriptor<OwnedFd> {
        fn as_raw_fd(&self) -> RawFd {
            match self {
                Self::File(lease) => lease.as_raw_fd(),
                Self::External(fd) => fd.as_raw_fd(),
            }
        }
    }

    struct InFlightOp {
        owner: Descriptor<OwnedFd>,
        phase: InFlightPhase,
        waiter: Option<RegisteredWaiter>,
        buf: OwnedOpBuffer,
    }

    #[derive(Default)]
    struct PollRegistry {
        by_op_id: HashMap<u64, (PollToken, PollDirection, u64)>,
        by_slot: HashMap<(u32, u32, bool), u64>,
    }

    impl PollRegistry {
        fn key(token: PollToken, direction: PollDirection) -> (u32, u32, bool) {
            (
                token.slot_index,
                token.open_gen,
                matches!(direction, PollDirection::Write),
            )
        }

        fn insert(
            &mut self,
            op_id: u64,
            token: PollToken,
            direction: PollDirection,
            wait_gen: u64,
        ) -> Option<u64> {
            let k = Self::key(token, direction);
            let old = self.by_slot.insert(k, op_id);
            if let Some(prev_id) = old {
                self.by_op_id.remove(&prev_id);
            }
            self.by_op_id.insert(op_id, (token, direction, wait_gen));
            old
        }

        fn remove_by_op_id(&mut self, op_id: u64) -> Option<(PollToken, PollDirection, u64)> {
            let entry = self.by_op_id.remove(&op_id)?;
            let k = Self::key(entry.0, entry.1);
            if self.by_slot.get(&k).copied() == Some(op_id) {
                self.by_slot.remove(&k);
            }
            Some(entry)
        }

        fn remove_matching_slot(
            &mut self,
            token: PollToken,
            direction: PollDirection,
            expected_wait_gen: u64,
        ) -> Option<u64> {
            let k = Self::key(token, direction);
            let op_id = self.by_slot.get(&k).copied()?;
            if self
                .by_op_id
                .get(&op_id)
                .is_some_and(|(_, _, wg)| *wg == expected_wait_gen)
            {
                self.by_slot.remove(&k);
                self.by_op_id.remove(&op_id);
                Some(op_id)
            } else {
                None
            }
        }

        fn remove_slot(&mut self, token: PollToken) -> [Option<u64>; 2] {
            let mut out = [None, None];
            for (idx, is_write) in [false, true].into_iter().enumerate() {
                let k = (token.slot_index, token.open_gen, is_write);
                if let Some(op_id) = self.by_slot.remove(&k) {
                    self.by_op_id.remove(&op_id);
                    out[idx] = Some(op_id);
                }
            }
            out
        }
    }

    struct RingState {
        ring: IoUring,
        wake_armed: bool,
        extended_wait: bool,
    }

    impl RingState {
        fn submit_and_wait_for(&mut self, delay: Duration) -> io::Result<()> {
            if self.extended_wait {
                let (secs, nanos) = duration_to_poll_timespec_parts(delay);
                let ts = Timespec::new().sec(secs).nsec(nanos);
                let args = SubmitArgs::new().timespec(&ts);
                self.ring.submitter().submit_with_args(1, &args)?;
            } else {
                // Without IORING_FEAT_EXT_ARG, poll the ring descriptor
                // for completions. A timeout SQE could outlive this wait
                // and keep a pointer to a timespec we want to reuse.
                let start = std::time::Instant::now();
                self.ring.submit()?;
                let submitted = self.ring.submission().is_empty();
                if submitted && self.ring.completion().is_empty() {
                    let left = delay.saturating_sub(start.elapsed());
                    let millis = deadline_to_poll_timeout_ms(Some(left));
                    let timeout = PollTimeout::try_from(millis).unwrap_or(PollTimeout::MAX);
                    let mut fds = [PollFd::new(self.ring.as_fd(), PollFlags::POLLIN)];
                    poll(&mut fds, timeout)?;
                }
            }
            Ok(())
        }

        fn push_sqe(&mut self, entry: &squeue::Entry) -> io::Result<()> {
            // SAFETY: Any pointers in `entry` refer to an `OwnedOpBuffer`
            // kept in `in_flight` until its matching CQE is reaped.
            // KANI: proof_uring_inflight_buffer_ownership_lifecycle
            let pushed = unsafe { self.ring.submission().push(entry) };
            if pushed.is_err() {
                self.ring.submit()?;
                // SAFETY: Same lifetime invariant as above after flushing a full SQ.
                // KANI: proof_uring_inflight_buffer_ownership_lifecycle
                unsafe {
                    let _ = self.ring.submission().push(entry);
                }
            }
            Ok(())
        }
    }

    struct IoUringBackend {
        /// IMPORTANT: `ring_state` MUST be declared before `in_flight` so that when
        /// `IoUringBackend` drops, the `io_uring` file descriptor is closed (cancelling
        /// all pending kernel references) BEFORE any `OwnedOpBuffer` in `in_flight` is freed.
        ring_state: Mutex<RingState>,
        wake_fd: RawFd,
        wake_pending: WakePending,
        pending_sqes: Mutex<VecDeque<PendingSqe>>,
        poll_registry: Mutex<PollRegistry>,
        in_flight: Mutex<HashMap<u64, InFlightOp>>,
        next_op_id: AtomicU64,
    }

    impl IoUringBackend {
        fn new(ring: IoUring) -> io::Result<Self> {
            let wake_fd = create_eventfd()?;
            let mut ring_state = RingState {
                extended_wait: ring.params().is_feature_ext_arg(),
                ring,
                wake_armed: false,
            };
            let wake_entry = opcode::PollAdd::new(Fd(wake_fd), libc::POLLIN as u32)
                .build()
                .user_data(pack_user_data(UringTag::Wake, 0));
            if let Err(err) = ring_state.push_sqe(&wake_entry) {
                close_raw_fd(wake_fd);
                return Err(err);
            }
            ring_state.wake_armed = true;
            Ok(Self {
                ring_state: Mutex::new(ring_state),
                wake_fd,
                wake_pending: WakePending::default(),
                pending_sqes: Mutex::new(VecDeque::new()),
                poll_registry: Mutex::new(PollRegistry::default()),
                in_flight: Mutex::new(HashMap::new()),
                next_op_id: AtomicU64::new(1),
            })
        }

        #[inline]
        fn alloc_op_id(&self) -> u64 {
            let id = self.next_op_id.fetch_add(1, Ordering::Relaxed) & PAYLOAD_MASK;
            if id == 0 {
                self.next_op_id.fetch_add(1, Ordering::Relaxed) & PAYLOAD_MASK
            } else {
                id
            }
        }

        fn wake(&self) {
            if self.wake_pending.request() {
                signal_eventfd(self.wake_fd);
            }
        }

        fn enqueue_sqe(&self, cmd: PendingSqe) {
            {
                let mut q = self.pending_sqes.lock().unwrap_or_else(|e| e.into_inner());
                q.push_back(cmd);
            }
            self.wake();
        }

        fn drain_pending_sqes(&self, rs: &mut RingState) -> io::Result<()> {
            let cmds: Vec<PendingSqe> = {
                let mut q = self.pending_sqes.lock().unwrap_or_else(|e| e.into_inner());
                q.drain(..).collect()
            };
            for cmd in cmds {
                match cmd {
                    PendingSqe::PollAdd {
                        fd,
                        events,
                        user_data,
                    } => {
                        let entry = opcode::PollAdd::new(Fd(fd), events)
                            .build()
                            .user_data(user_data);
                        rs.push_sqe(&entry)?;
                    }
                    PendingSqe::PollRemove { target_ud } => {
                        let entry = opcode::PollRemove::new(target_ud)
                            .build()
                            .user_data(pack_user_data(UringTag::Cancel, target_ud));
                        rs.push_sqe(&entry)?;
                    }
                    PendingSqe::AsyncOp { op_id, kind } => {
                        let maybe_entry = {
                            let mut map = self.in_flight.lock().unwrap_or_else(|e| e.into_inner());
                            let should_remove = map
                                .get(&op_id)
                                .is_some_and(|op| op.phase != InFlightPhase::Pending);
                            if should_remove {
                                let removed = map.remove(&op_id);
                                drop(map);
                                drop(removed);
                                None
                            } else if let Some(op) = map.get_mut(&op_id) {
                                build_async_sqe(op_id, kind, op.owner.as_raw_fd(), &mut op.buf)
                            } else {
                                None
                            }
                        };
                        if let Some(entry) = maybe_entry {
                            rs.push_sqe(&entry)?;
                        }
                    }
                    PendingSqe::AsyncCancel { target_ud } => {
                        let entry = opcode::AsyncCancel::new(target_ud)
                            .build()
                            .user_data(pack_user_data(UringTag::Cancel, target_ud));
                        rs.push_sqe(&entry)?;
                    }
                }
            }
            if !rs.wake_armed {
                let wake_entry = opcode::PollAdd::new(Fd(self.wake_fd), libc::POLLIN as u32)
                    .build()
                    .user_data(pack_user_data(UringTag::Wake, 0));
                rs.push_sqe(&wake_entry)?;
                rs.wake_armed = true;
            }
            Ok(())
        }
    }

    impl Drop for IoUringBackend {
        fn drop(&mut self) {
            close_raw_fd(self.wake_fd);
        }
    }

    fn build_async_sqe(
        op_id: u64,
        kind: AsyncOpKind,
        fd: RawFd,
        buf: &mut OwnedOpBuffer,
    ) -> Option<squeue::Entry> {
        let ud = pack_user_data(UringTag::AsyncOp, op_id);
        match (kind, buf) {
            (AsyncOpKind::ReadAt { offset }, OwnedOpBuffer::Bytes(b)) => {
                let len = clamp_io_len(b.len());
                Some(
                    opcode::Read::new(Fd(fd), b.as_mut_ptr(), len)
                        .offset(offset)
                        .build()
                        .user_data(ud),
                )
            }
            (AsyncOpKind::WriteAt { offset }, OwnedOpBuffer::Bytes(b)) => {
                let len = clamp_io_len(b.len());
                Some(
                    opcode::Write::new(Fd(fd), b.as_ptr(), len)
                        .offset(offset)
                        .build()
                        .user_data(ud),
                )
            }
            (AsyncOpKind::Fsync, OwnedOpBuffer::None) => {
                Some(opcode::Fsync::new(Fd(fd)).build().user_data(ud))
            }
            (AsyncOpKind::Accept, OwnedOpBuffer::Accept(st)) => {
                let addr_ptr =
                    (&mut st.addr as *mut libc::sockaddr_storage).cast::<libc::sockaddr>();
                let len_ptr = &mut st.len as *mut libc::socklen_t;
                Some(
                    opcode::Accept::new(Fd(fd), addr_ptr, len_ptr)
                        .flags(libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC)
                        .build()
                        .user_data(ud),
                )
            }
            (AsyncOpKind::Connect { addrlen }, OwnedOpBuffer::Connect(addr)) => {
                let addr_ptr =
                    (addr.as_ref() as *const libc::sockaddr_storage).cast::<libc::sockaddr>();
                Some(
                    opcode::Connect::new(Fd(fd), addr_ptr, addrlen)
                        .build()
                        .user_data(ud),
                )
            }
            (AsyncOpKind::Recv { flags }, OwnedOpBuffer::Bytes(b)) => {
                let len = clamp_io_len(b.len());
                Some(
                    opcode::Recv::new(Fd(fd), b.as_mut_ptr(), len)
                        .flags(flags)
                        .build()
                        .user_data(ud),
                )
            }
            (AsyncOpKind::Send { flags }, OwnedOpBuffer::Bytes(b)) => {
                let len = clamp_io_len(b.len());
                Some(
                    opcode::Send::new(Fd(fd), b.as_ptr(), len)
                        .flags(flags | libc::MSG_NOSIGNAL)
                        .build()
                        .user_data(ud),
                )
            }
            _ => None,
        }
    }

    struct EpollBackend {
        epfd: RawFd,
        wake_fd: RawFd,
        wake_pending: WakePending,
    }

    impl EpollBackend {
        fn new() -> io::Result<Self> {
            // SAFETY: `epoll_create1(EPOLL_CLOEXEC)` takes no pointers and returns an FD or `-1`.
            // KANI: proof_uring_epoll_mask_and_deadline_bounds
            let epfd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
            if epfd < 0 {
                return Err(io::Error::last_os_error());
            }
            let wake_fd = match create_eventfd() {
                Ok(fd) => fd,
                Err(err) => {
                    close_raw_fd(epfd);
                    return Err(err);
                }
            };
            let mut ev = libc::epoll_event {
                events: libc::EPOLLIN as u32,
                u64: EPOLL_WAKE_UDATA,
            };
            // SAFETY: `epfd` and `wake_fd` are valid open descriptors and `&mut ev` is initialized.
            // KANI: proof_uring_epoll_mask_and_deadline_bounds
            let rc = unsafe { libc::epoll_ctl(epfd, libc::EPOLL_CTL_ADD, wake_fd, &mut ev) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                close_raw_fd(wake_fd);
                close_raw_fd(epfd);
                return Err(err);
            }
            Ok(Self {
                epfd,
                wake_fd,
                wake_pending: WakePending::default(),
            })
        }

        fn wake(&self) {
            if self.wake_pending.request() {
                signal_eventfd(self.wake_fd);
            }
        }

        // Borrow the live slot for the entire update. In particular, a read
        // can succeed on the worker's pre-park retry while this thread is
        // consuming readiness. A detached snapshot could issue DEL after
        // that worker had already armed its next read.
        fn sync_interest(&self, token: PollToken, slot: &mut DescriptorSlot) -> io::Result<()> {
            let mask = epoll_mask_flags(
                slot.read_waiter.is_some(),
                slot.write_waiter.is_some(),
                libc::EPOLLIN as u32,
                libc::EPOLLOUT as u32,
            );
            self.set_interest(token, slot, mask)
        }

        fn set_interest(
            &self,
            token: PollToken,
            slot: &mut DescriptorSlot,
            mask: u32,
        ) -> io::Result<()> {
            let op = match epoll_update(slot.epoll_mask, mask) {
                EpollUpdate::Unchanged => return Ok(()),
                EpollUpdate::Add => libc::EPOLL_CTL_ADD,
                EpollUpdate::Modify => libc::EPOLL_CTL_MOD,
                EpollUpdate::Remove => libc::EPOLL_CTL_DEL,
            };
            let mut ev = libc::epoll_event {
                events: mask,
                u64: token.to_u64(),
            };
            // SAFETY: The slot and epoll descriptors are live during this call.
            // `ev` is initialized and remains valid for all ops, including DEL.
            // KANI: proof_epoll_interest_transitions
            let rc = unsafe { libc::epoll_ctl(self.epfd, op, slot.fd, &mut ev) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                match (op, err.raw_os_error()) {
                    (libc::EPOLL_CTL_DEL, Some(libc::ENOENT)) => {}
                    (libc::EPOLL_CTL_MOD, Some(libc::ENOENT)) => {
                        // SAFETY: The same live descriptors and event are still
                        // protected by the slot lock during the retry.
                        // KANI: proof_epoll_interest_transitions
                        let rc = unsafe {
                            libc::epoll_ctl(self.epfd, libc::EPOLL_CTL_ADD, slot.fd, &mut ev)
                        };
                        if rc < 0 {
                            return Err(io::Error::last_os_error());
                        }
                    }
                    _ => return Err(err),
                }
            }
            slot.epoll_mask = mask;
            Ok(())
        }
    }

    impl Drop for EpollBackend {
        fn drop(&mut self) {
            close_raw_fd(self.wake_fd);
            close_raw_fd(self.epfd);
        }
    }

    enum Backend {
        IoUring(Box<IoUringBackend>),
        Epoll(EpollBackend),
    }

    /// Linux `io_uring`-first reactor driving non-blocking sockets, listeners, timers,
    /// cross-thread `eventfd` wakeups, and cooperative completion-based async I/O.
    ///
    /// Falls back transparently to an internal `epoll` + `eventfd` backend if `IoUring::new`
    /// returns `ENOSYS` or `EPERM`.
    pub struct IoUringPoller {
        backend: Backend,
        slots: Mutex<SlotTable>,
        deadlines: TimerQueue,
        closed: AtomicBool,
        ignored_stale_events: AtomicUsize,
        delivered_events: AtomicUsize,
    }

    impl IoUringPoller {
        /// Prefer a ring unless setup is unavailable or disabled in a test build.
        pub fn new() -> io::Result<Self> {
            let backend = match open_ring(RING_ENTRIES)? {
                Some(ring) => Backend::IoUring(Box::new(IoUringBackend::new(ring)?)),
                None => Backend::Epoll(EpollBackend::new()?),
            };
            Ok(Self::with_backend(backend))
        }

        fn with_backend(backend: Backend) -> Self {
            Self {
                backend,
                slots: Mutex::new(SlotTable::new()),
                deadlines: TimerQueue::new(),
                closed: AtomicBool::new(false),
                ignored_stale_events: AtomicUsize::new(0),
                delivered_events: AtomicUsize::new(0),
            }
        }

        /// Returns `true` when backed by a live Linux `io_uring` ring (and `false` on `epoll` fallback).
        pub fn is_io_uring_active(&self) -> bool {
            matches!(self.backend, Backend::IoUring(_))
        }

        /// Registers a non-blocking OS file descriptor, returning its generation-checked token.
        pub fn register_fd(&self, fd: RawFd) -> PollToken {
            self.slots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .allocate(fd)
        }

        /// Arms a oneshot readiness wait for `(token, direction)`.
        pub fn arm_waiter(
            &self,
            token: PollToken,
            direction: PollDirection,
            task: Arc<Task>,
            wait_gen: u64,
            on_enqueue: EnqueueCallback,
        ) -> Result<(), PollError> {
            let (fd, uring) = {
                let mut table = self.slots.lock().unwrap_or_else(|e| e.into_inner());
                let slot = table.slot_mut(token).ok_or(PollError::Closed)?;
                let waiter = RegisteredWaiter {
                    task,
                    wait_gen,
                    on_enqueue,
                };
                let previous = match direction {
                    PollDirection::Read => slot.read_waiter.replace(waiter),
                    PollDirection::Write => slot.write_waiter.replace(waiter),
                };
                match &self.backend {
                    Backend::IoUring(uring) => (slot.fd, uring),
                    Backend::Epoll(epoll) => {
                        if let Err(err) = epoll.sync_interest(token, slot) {
                            match direction {
                                PollDirection::Read => slot.read_waiter = previous,
                                PollDirection::Write => slot.write_waiter = previous,
                            }
                            return Err(PollError::Os(err));
                        }
                        return Ok(());
                    }
                }
            };
            let op_id = uring.alloc_op_id();
            let (tag, events) = match direction {
                PollDirection::Read => (UringTag::PollRead, libc::POLLIN as u32),
                PollDirection::Write => (UringTag::PollWrite, libc::POLLOUT as u32),
            };
            let old_op_id = uring
                .poll_registry
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(op_id, token, direction, wait_gen);
            if let Some(prev) = old_op_id {
                uring.enqueue_sqe(PendingSqe::PollRemove {
                    target_ud: pack_user_data(tag, prev),
                });
            }
            uring.enqueue_sqe(PendingSqe::PollAdd {
                fd,
                events,
                user_data: pack_user_data(tag, op_id),
            });
            Ok(())
        }

        /// Disarms an active waiter if it still matches `expected_wait_gen`.
        pub fn disarm_waiter(
            &self,
            token: PollToken,
            direction: PollDirection,
            expected_wait_gen: u64,
        ) {
            {
                let mut table = self.slots.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(slot) = table.slot_mut(token) {
                    let waiter = match direction {
                        PollDirection::Read => &mut slot.read_waiter,
                        PollDirection::Write => &mut slot.write_waiter,
                    };
                    if waiter
                        .as_ref()
                        .is_some_and(|w| w.wait_gen == expected_wait_gen)
                    {
                        *waiter = None;
                        if let Backend::Epoll(epoll) = &self.backend {
                            let _ = epoll.sync_interest(token, slot);
                        }
                    }
                }
            }
            if let Backend::IoUring(uring) = &self.backend {
                let removed_id = uring
                    .poll_registry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove_matching_slot(token, direction, expected_wait_gen);
                if let Some(op_id) = removed_id {
                    let tag = match direction {
                        PollDirection::Read => UringTag::PollRead,
                        PollDirection::Write => UringTag::PollWrite,
                    };
                    uring.enqueue_sqe(PendingSqe::PollRemove {
                        target_ud: pack_user_data(tag, op_id),
                    });
                }
            }
        }

        /// Closes a descriptor token, cancelling pending readiness waits and waking any
        /// parked read/write waiters with `WakeReason::Closed`.
        pub fn close_token(&self, token: PollToken) {
            let closed = {
                let mut table = self.slots.lock().unwrap_or_else(|e| e.into_inner());
                if let Backend::Epoll(epoll) = &self.backend
                    && let Some(slot) = table.slot_mut(token)
                {
                    let _ = epoll.set_interest(token, slot, 0);
                }
                table.close(token)
            };
            let Some((_, read_w, write_w)) = closed else {
                return;
            };

            if let Backend::IoUring(uring) = &self.backend {
                let removed = uring
                    .poll_registry
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove_slot(token);
                if let Some(op_id) = removed[0] {
                    uring.enqueue_sqe(PendingSqe::PollRemove {
                        target_ud: pack_user_data(UringTag::PollRead, op_id),
                    });
                }
                if let Some(op_id) = removed[1] {
                    uring.enqueue_sqe(PendingSqe::PollRemove {
                        target_ud: pack_user_data(UringTag::PollWrite, op_id),
                    });
                }
            }
            if let Some(w) = read_w {
                w.deliver(WakeReason::Closed);
            }
            if let Some(w) = write_w {
                w.deliver(WakeReason::Closed);
            }
        }

        /// Registers a oneshot timer invoking `callback` when `duration` elapses.
        pub(crate) fn schedule_callback_timer(
            &self,
            duration: Duration,
            callback: Box<dyn FnOnce() + Send + 'static>,
        ) -> Result<TimerToken, PollError> {
            self.schedule_timer_action(duration, TimerAction::Callback(callback))
        }

        /// Schedules a oneshot timer waking `task` with `WakeReason::TimedOut` after `duration`.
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
            self.deadlines.schedule(duration, action, || self.wake())
        }

        /// Cancels a previously scheduled timer (harmless if it already fired).
        pub fn cancel_timer(&self, token: TimerToken) {
            self.deadlines.cancel(token);
        }

        /// Wakes any thread blocked inside `poll_once`.
        pub fn wake(&self) {
            if self.closed.load(Ordering::Acquire) {
                return;
            }
            match &self.backend {
                Backend::IoUring(uring) => uring.wake(),
                Backend::Epoll(epoll) => epoll.wake(),
            }
        }

        /// Waits up to `timeout` (or indefinitely if `None`) and dispatches ready completions.
        pub fn poll_once(&self, timeout: Option<Duration>) -> io::Result<usize> {
            let dispatched = match &self.backend {
                Backend::IoUring(uring) => self.poll_once_uring(uring, timeout),
                Backend::Epoll(epoll) => self.poll_once_epoll(epoll, timeout),
            }?;
            // No backend lock may be held while a timer callback runs.
            // Bound each batch so ready descriptors also get a turn.
            let fired = self.deadlines.fire_due(EVENT_BATCH);
            self.delivered_events.fetch_add(fired, Ordering::Relaxed);
            Ok(dispatched + fired)
        }

        fn poll_once_uring(
            &self,
            uring: &IoUringBackend,
            timeout: Option<Duration>,
        ) -> io::Result<usize> {
            let mut cqes: Vec<(u64, i32)> = Vec::with_capacity(EVENT_BATCH);

            {
                let mut rs = uring.ring_state.lock().unwrap_or_else(|e| e.into_inner());
                uring.drain_pending_sqes(&mut rs)?;

                // Pick the deadline after preparing pending I/O. A timer
                // inserted after this point can interrupt the wait via
                // the same eventfd that signals new submissions.
                let timeout = self.deadlines.prepare_wait(timeout);
                let has_ready_cqes = !rs.ring.completion().is_empty();
                let is_zero_timeout = timeout.is_some_and(|d| d.is_zero());

                if has_ready_cqes || is_zero_timeout {
                    if let Err(err) = rs.ring.submit()
                        && err.kind() != io::ErrorKind::Interrupted
                    {
                        return Err(err);
                    }
                } else {
                    let has_more_pending = !uring
                        .pending_sqes
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_empty();
                    if has_more_pending {
                        uring.drain_pending_sqes(&mut rs)?;
                        if let Err(err) = rs.ring.submit()
                            && err.kind() != io::ErrorKind::Interrupted
                        {
                            return Err(err);
                        }
                    } else if let Some(dur) = timeout {
                        if let Err(err) = rs.submit_and_wait_for(dur) {
                            let raw = err.raw_os_error();
                            if raw != Some(libc::ETIME) && raw != Some(libc::EINTR) {
                                return Err(err);
                            }
                        }
                    } else if let Err(err) = rs.ring.submit_and_wait(1)
                        && err.kind() != io::ErrorKind::Interrupted
                    {
                        return Err(err);
                    }
                }

                for cqe in rs.ring.completion() {
                    cqes.push((cqe.user_data(), cqe.result()));
                }

                if cqes
                    .iter()
                    .any(|&(ud, _)| matches!(unpack_user_data(ud), Some((UringTag::Wake, _))))
                {
                    rs.wake_armed = false;
                    finish_wake(uring.wake_fd, &uring.wake_pending);
                    uring.drain_pending_sqes(&mut rs)?;
                    let _ = rs.ring.submit();
                    let start_extra = cqes.len();
                    for cqe in rs.ring.completion() {
                        cqes.push((cqe.user_data(), cqe.result()));
                    }
                    for &(ud, _) in &cqes[start_extra..] {
                        if matches!(unpack_user_data(ud), Some((UringTag::Wake, _))) {
                            rs.wake_armed = false;
                            finish_wake(uring.wake_fd, &uring.wake_pending);
                        }
                    }
                }
            }

            Ok(self.dispatch_uring_completions(uring, cqes))
        }

        // A Cancel CQE acknowledges the request to cancel. Only the original
        // AsyncOp CQE can retire an abandoned buffer, in either delivery order.
        fn dispatch_uring_completions(
            &self,
            uring: &IoUringBackend,
            cqes: impl IntoIterator<Item = (u64, i32)>,
        ) -> usize {
            let mut dispatched = 0usize;
            for (ud, res) in cqes {
                let Some((tag, payload)) = unpack_user_data(ud) else {
                    self.ignored_stale_events.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                match tag {
                    UringTag::Wake | UringTag::Cancel => {}
                    UringTag::PollRead | UringTag::PollWrite => {
                        let entry = uring
                            .poll_registry
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove_by_op_id(payload);
                        let waiter = if let Some((token, dir, wait_gen)) = entry {
                            let mut table = self.slots.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(slot) = table.slot_mut(token) {
                                match dir {
                                    PollDirection::Read
                                        if slot
                                            .read_waiter
                                            .as_ref()
                                            .is_some_and(|w| w.wait_gen == wait_gen) =>
                                    {
                                        slot.read_waiter.take()
                                    }
                                    PollDirection::Write
                                        if slot
                                            .write_waiter
                                            .as_ref()
                                            .is_some_and(|w| w.wait_gen == wait_gen) =>
                                    {
                                        slot.write_waiter.take()
                                    }
                                    _ => None,
                                }
                            } else {
                                None
                            }
                        } else {
                            None
                        };
                        if let Some(w) = waiter {
                            self.delivered_events.fetch_add(1, Ordering::Relaxed);
                            dispatched += 1;
                            w.deliver(WakeReason::Ready);
                        } else {
                            self.ignored_stale_events.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    UringTag::AsyncOp => {
                        let mut abandoned = None;
                        let waiter_to_wake = {
                            let mut map = uring.in_flight.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(op) = map.get_mut(&payload) {
                                let (next, action) = transition_inflight_on_cqe(op.phase, res);
                                op.phase = next;
                                if action != CqeAction::IgnoreDuplicate
                                    && let OwnedOpBuffer::Accept(storage) = &mut op.buf
                                {
                                    // SAFETY: Only a first, original, single-shot Accept
                                    // completion gives us a fresh descriptor. A cancel
                                    // acknowledgement and a byte count cannot enter here.
                                    // KANI: proof_descriptor_ownership
                                    storage.accepted =
                                        unsafe { crate::io::descriptor::take_new(res) };
                                }
                                match action {
                                    CqeAction::WakeWaiter => op.waiter.take(),
                                    CqeAction::DropBufferNow => {
                                        // Waiter abandoned early; kernel is now done with the buffer.
                                        abandoned = map.remove(&payload);
                                        None
                                    }
                                    CqeAction::IgnoreDuplicate => None,
                                }
                            } else {
                                None
                            }
                        };
                        // Release accepted sockets and file owners outside the map lock.
                        drop(abandoned);
                        if let Some(w) = waiter_to_wake {
                            self.delivered_events.fetch_add(1, Ordering::Relaxed);
                            dispatched += 1;
                            w.deliver(WakeReason::Ready);
                        }
                    }
                }
            }
            dispatched
        }

        // Publish the replacement interest before releasing the table.
        // Wake callbacks can re-enter the poller, so run them after unlocking.
        fn take_epoll_ready(
            &self,
            epoll: &EpollBackend,
            token: PollToken,
            ready_in: bool,
            ready_out: bool,
        ) -> (Option<RegisteredWaiter>, Option<RegisteredWaiter>) {
            let mut table = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            let Some(slot) = table.slot_mut(token) else {
                return (None, None);
            };
            let read = if ready_in {
                slot.read_waiter.take()
            } else {
                None
            };
            let write = if ready_out {
                slot.write_waiter.take()
            } else {
                None
            };
            let _ = epoll.sync_interest(token, slot);
            (read, write)
        }

        fn poll_once_epoll(
            &self,
            epoll: &EpollBackend,
            timeout: Option<Duration>,
        ) -> io::Result<usize> {
            let timeout_ms = deadline_to_poll_timeout_ms(self.deadlines.prepare_wait(timeout));

            let mut events = [libc::epoll_event { events: 0, u64: 0 }; EVENT_BATCH];
            // SAFETY: `epfd` is valid and `events` has space for the requested batch.
            // KANI: proof_uring_epoll_mask_and_deadline_bounds
            let n = unsafe {
                libc::epoll_wait(
                    epoll.epfd,
                    events.as_mut_ptr(),
                    events.len() as i32,
                    timeout_ms,
                )
            };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    return Ok(0);
                }
                return Err(err);
            }

            let mut dispatched = 0usize;
            for ev in &events[..(n as usize)] {
                if ev.u64 == EPOLL_WAKE_UDATA {
                    finish_wake(epoll.wake_fd, &epoll.wake_pending);
                    continue;
                }
                let token = PollToken::from_u64(ev.u64);
                let ready_in =
                    (ev.events & ((libc::EPOLLIN | libc::EPOLLERR | libc::EPOLLHUP) as u32)) != 0;
                let ready_out =
                    (ev.events & ((libc::EPOLLOUT | libc::EPOLLERR | libc::EPOLLHUP) as u32)) != 0;
                let (read_w, write_w) = self.take_epoll_ready(epoll, token, ready_in, ready_out);
                let mut any = false;
                if let Some(w) = read_w {
                    self.delivered_events.fetch_add(1, Ordering::Relaxed);
                    dispatched += 1;
                    any = true;
                    w.deliver(WakeReason::Ready);
                }
                if let Some(w) = write_w {
                    self.delivered_events.fetch_add(1, Ordering::Relaxed);
                    dispatched += 1;
                    any = true;
                    w.deliver(WakeReason::Ready);
                }
                if !any {
                    self.ignored_stale_events.fetch_add(1, Ordering::Relaxed);
                }
            }

            Ok(dispatched)
        }

        // -------------------------------------------------------------------
        // True completion-based green-thread operations (no `BlockingPool`)
        // -------------------------------------------------------------------

        fn submit_and_wait_op(
            &self,
            source: Descriptor<RawFd>,
            kind: AsyncOpKind,
            buf: OwnedOpBuffer,
        ) -> io::Result<(usize, OwnedOpBuffer)> {
            let Backend::IoUring(ref uring) = self.backend else {
                return Err(io::Error::from_raw_os_error(libc::ENOSYS));
            };
            let (Some(task), Some(rt)) = (current_task(), active_runtime_inner()) else {
                return Err(io::Error::from_raw_os_error(libc::ENOSYS));
            };
            if task.park.is_cancel_active() {
                return Err(io::Error::from_raw_os_error(libc::ECANCELED));
            }

            let owner = source.pin()?;
            let op_id = uring.alloc_op_id();
            let wait_gen = task.park.prepare_wait();
            let waiter = RegisteredWaiter {
                task: Arc::clone(&task),
                wait_gen,
                on_enqueue: rt.enqueue_callback(),
            };
            {
                let mut map = uring.in_flight.lock().unwrap_or_else(|e| e.into_inner());
                map.insert(
                    op_id,
                    InFlightOp {
                        owner,
                        phase: InFlightPhase::Pending,
                        waiter: Some(waiter),
                        buf,
                    },
                );
            }

            if task.park.is_cancel_active() {
                let mut map = uring.in_flight.lock().unwrap_or_else(|e| e.into_inner());
                if map
                    .get(&op_id)
                    .is_some_and(|op| op.phase == InFlightPhase::Pending)
                {
                    let removed = map.remove(&op_id);
                    drop(map);
                    drop(removed);
                }
                let _ = task.park.abort_wait_before_switch(wait_gen);
                return Err(io::Error::from_raw_os_error(libc::ECANCELED));
            }

            uring.enqueue_sqe(PendingSqe::AsyncOp { op_id, kind });
            let _outcome = park_current_task(wait_gen);

            let (action, finished) = {
                let mut map = uring.in_flight.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(op) = map.get_mut(&op_id) {
                    let (next, action) = transition_inflight_on_waiter_resume(op.phase);
                    op.phase = next;
                    op.waiter = None;
                    match action {
                        WaiterAction::TakeResultAndBuffer(res) => {
                            let removed = map.remove(&op_id);
                            (WaiterAction::TakeResultAndBuffer(res), removed)
                        }
                        WaiterAction::SubmitAsyncCancelAndKeepBuffer => {
                            // Keep the entry and its heap buffer alive until the CQE arrives.
                            (WaiterAction::SubmitAsyncCancelAndKeepBuffer, None)
                        }
                        WaiterAction::AlreadyHandled => (WaiterAction::AlreadyHandled, None),
                    }
                } else {
                    (WaiterAction::AlreadyHandled, None)
                }
            };

            match action {
                WaiterAction::TakeResultAndBuffer(res) => {
                    let ok_val = cqe_result_to_errno(res).map_err(io::Error::from_raw_os_error)?;
                    let finished =
                        finished.ok_or_else(|| io::Error::from_raw_os_error(libc::EIO))?;
                    Ok((ok_val, finished.buf))
                }
                WaiterAction::SubmitAsyncCancelAndKeepBuffer => {
                    let target_ud = pack_user_data(UringTag::AsyncOp, op_id);
                    uring.enqueue_sqe(PendingSqe::AsyncCancel { target_ud });
                    Err(io::Error::from_raw_os_error(libc::ECANCELED))
                }
                WaiterAction::AlreadyHandled => Err(io::Error::from_raw_os_error(libc::ECANCELED)),
            }
        }

        /// Cooperatively reads from `fd` at `offset` (`u64::MAX` for current file offset)
        /// into `buf` using an `io_uring` `Read` SQE and an owned heap bounce buffer.
        pub fn uring_read_at(&self, fd: RawFd, buf: &mut [u8], offset: u64) -> io::Result<usize> {
            self.read_with(Descriptor::External(fd), buf, offset)
        }

        pub(crate) fn read_lease(
            &self,
            lease: FileLease,
            buf: &mut [u8],
            offset: u64,
        ) -> io::Result<usize> {
            self.read_with(Descriptor::File(lease), buf, offset)
        }

        fn read_with(
            &self,
            source: Descriptor<RawFd>,
            buf: &mut [u8],
            offset: u64,
        ) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let len = clamp_io_len(buf.len()) as usize;
            let bounce = vec![0u8; len].into_boxed_slice();
            let (n, owned) = self.submit_and_wait_op(
                source,
                AsyncOpKind::ReadAt { offset },
                OwnedOpBuffer::Bytes(bounce),
            )?;
            if let OwnedOpBuffer::Bytes(b) = owned {
                let copy_len = n.min(buf.len()).min(b.len());
                buf[..copy_len].copy_from_slice(&b[..copy_len]);
                Ok(copy_len)
            } else {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
        }

        /// Cooperatively writes `buf` to `fd` at `offset` (`u64::MAX` for current file offset)
        /// using an `io_uring` `Write` SQE and an owned heap bounce buffer.
        pub fn uring_write_at(&self, fd: RawFd, buf: &[u8], offset: u64) -> io::Result<usize> {
            self.write_with(Descriptor::External(fd), buf, offset)
        }

        pub(crate) fn write_lease(
            &self,
            lease: FileLease,
            buf: &[u8],
            offset: u64,
        ) -> io::Result<usize> {
            self.write_with(Descriptor::File(lease), buf, offset)
        }

        fn write_with(
            &self,
            source: Descriptor<RawFd>,
            buf: &[u8],
            offset: u64,
        ) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let len = clamp_io_len(buf.len()) as usize;
            let bounce = buf[..len].to_vec().into_boxed_slice();
            let (n, _owned) = self.submit_and_wait_op(
                source,
                AsyncOpKind::WriteAt { offset },
                OwnedOpBuffer::Bytes(bounce),
            )?;
            Ok(n)
        }

        /// Cooperatively flushes `fd` using an `io_uring` `Fsync` SQE.
        pub fn uring_fsync(&self, fd: RawFd) -> io::Result<()> {
            self.sync_with(Descriptor::External(fd))
        }

        pub(crate) fn sync_lease(&self, lease: FileLease) -> io::Result<()> {
            self.sync_with(Descriptor::File(lease))
        }

        fn sync_with(&self, source: Descriptor<RawFd>) -> io::Result<()> {
            let _ = self.submit_and_wait_op(source, AsyncOpKind::Fsync, OwnedOpBuffer::None)?;
            Ok(())
        }

        /// Cooperatively accepts one connection from listening socket `fd` using `io_uring`
        /// `Accept` (`SOCK_NONBLOCK | SOCK_CLOEXEC`).
        pub fn uring_accept(
            &self,
            fd: RawFd,
        ) -> io::Result<(RawFd, libc::sockaddr_storage, libc::socklen_t)> {
            let storage = Box::new(AcceptStorage::new());
            let (_, owned) = self.submit_and_wait_op(
                Descriptor::External(fd),
                AsyncOpKind::Accept,
                OwnedOpBuffer::Accept(storage),
            )?;
            if let OwnedOpBuffer::Accept(mut st) = owned
                && let Some(socket) = st.accepted.take()
            {
                Ok((socket.into_raw_fd(), st.addr, st.len))
            } else {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
        }

        /// Cooperatively connects socket `fd` to `addr` using an `io_uring` `Connect` SQE.
        pub fn uring_connect(
            &self,
            fd: RawFd,
            addr: &libc::sockaddr_storage,
            addrlen: libc::socklen_t,
        ) -> io::Result<()> {
            if addrlen as usize > core::mem::size_of_val(addr) {
                return Err(io::Error::from_raw_os_error(libc::EINVAL));
            }
            let owned_addr = Box::new(*addr);
            let _ = self.submit_and_wait_op(
                Descriptor::External(fd),
                AsyncOpKind::Connect { addrlen },
                OwnedOpBuffer::Connect(owned_addr),
            )?;
            Ok(())
        }

        /// Cooperatively receives bytes from socket `fd` into `buf` using an `io_uring` `Recv` SQE.
        pub fn uring_recv(&self, fd: RawFd, buf: &mut [u8], flags: i32) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let len = clamp_io_len(buf.len()) as usize;
            let bounce = vec![0u8; len].into_boxed_slice();
            let (n, owned) = self.submit_and_wait_op(
                Descriptor::External(fd),
                AsyncOpKind::Recv { flags },
                OwnedOpBuffer::Bytes(bounce),
            )?;
            if let OwnedOpBuffer::Bytes(b) = owned {
                let copy_len = n.min(buf.len()).min(b.len());
                buf[..copy_len].copy_from_slice(&b[..copy_len]);
                Ok(copy_len)
            } else {
                Err(io::Error::from_raw_os_error(libc::EIO))
            }
        }

        /// Cooperatively sends `buf` on socket `fd` using an `io_uring` `Send` SQE
        /// (always ORs `libc::MSG_NOSIGNAL`).
        pub fn uring_send(&self, fd: RawFd, buf: &[u8], flags: i32) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let len = clamp_io_len(buf.len()) as usize;
            let bounce = buf[..len].to_vec().into_boxed_slice();
            let (n, _owned) = self.submit_and_wait_op(
                Descriptor::External(fd),
                AsyncOpKind::Send {
                    flags: flags | libc::MSG_NOSIGNAL,
                },
                OwnedOpBuffer::Bytes(bounce),
            )?;
            Ok(n)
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

    impl Drop for IoUringPoller {
        fn drop(&mut self) {
            self.closed.store(true, Ordering::Release);
            match &self.backend {
                Backend::IoUring(uring) => uring.wake(),
                Backend::Epoll(epoll) => epoll.wake(),
            }
        }
    }

    #[cfg(all(test, not(miri)))]
    mod epoll_tests;

    #[cfg(all(test, not(miri), not(feature = "test-epoll")))]
    mod completion_tests;
    #[cfg(all(test, not(miri), not(feature = "test-epoll")))]
    mod tests {
        use super::*;
        use crate::sched::sysmon::RuntimeConfig;
        use crate::sched::worker::{Runtime, active_runtime_inner};
        use std::os::fd::AsRawFd;

        #[test]
        fn io_uring_poller_is_active_on_linux_6_8() {
            let poller = IoUringPoller::new().expect("create IoUringPoller");
            assert!(
                poller.is_io_uring_active(),
                "expected real io_uring backend on Linux 6.8 kernel"
            );
        }

        #[test]
        fn io_uring_poller_async_file_read_write_fsync_and_cancel() {
            let cfg = RuntimeConfig {
                worker_permits: 2,
                ..RuntimeConfig::default()
            };
            let rt = Runtime::with_config(cfg).expect("boot runtime");
            let poller = rt.poller();
            assert!(poller.is_io_uring_active());

            let tmp_path = std::env::temp_dir().join(format!(
                "finch_uring_poller_test_{}.bin",
                std::process::id()
            ));
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(true)
                .read(true)
                .write(true)
                .open(&tmp_path)
                .expect("open temp file");
            let fd = file.as_raw_fd();

            let done = Arc::new(AtomicBool::new(false));
            let done_clone = Arc::clone(&done);
            let h = rt
                .spawn(move || {
                    let rt_inner = active_runtime_inner().expect("active runtime");
                    let payload = b"hello from io_uring completion engine!";
                    let written = rt_inner
                        .poller
                        .uring_write_at(fd, payload, 0)
                        .expect("uring_write_at");
                    assert_eq!(written, payload.len());
                    rt_inner.poller.uring_fsync(fd).expect("uring_fsync");

                    let mut read_back = vec![0u8; payload.len()];
                    let n = rt_inner
                        .poller
                        .uring_read_at(fd, &mut read_back, 0)
                        .expect("uring_read_at");
                    assert_eq!(n, payload.len());
                    assert_eq!(&read_back[..], payload);
                    done_clone.store(true, Ordering::Release);
                })
                .expect("spawn root");
            let _ = h.join_blocking();
            assert!(done.load(Ordering::Acquire));

            // Also test cancelling a blocked `uring_read_at` on an idle pipe (zero UAF!).
            let mut fds = [-1i32; 2];
            // SAFETY: `fds` is a valid 2-element `c_int` array.
            assert_eq!(unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) }, 0);
            let rfd = fds[0];
            let wfd = fds[1];
            let child = rt
                .spawn(move || {
                    let inner = active_runtime_inner().expect("inner");
                    let mut buf = [0u8; 64];
                    let res = inner.poller.uring_read_at(rfd, &mut buf, u64::MAX);
                    assert!(res.is_err(), "expected cancelled read to return Err");
                })
                .expect("spawn child");
            std::thread::sleep(Duration::from_millis(20));
            rt.cancel(&child, 0);
            let _ = child.join_blocking();
            // Give poller a moment to reap AsyncCancel CQE and free abandoned buffer.
            std::thread::sleep(Duration::from_millis(20));
            // SAFETY: Pipe descriptors are closed once here after child joined.
            unsafe {
                let _ = libc::close(rfd);
                let _ = libc::close(wfd);
            }

            drop(file);
            let _ = std::fs::remove_file(&tmp_path);
        }

        #[test]
        fn io_uring_poller_async_tcp_accept_connect_send_recv() {
            let rt = Runtime::new().expect("boot runtime");
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let local_addr = listener.local_addr().expect("local_addr");
            listener.set_nonblocking(true).expect("nonblocking");
            let lfd = listener.as_raw_fd();

            let port = local_addr.port();

            let server = rt
                .spawn(move || {
                    let inner = active_runtime_inner().expect("inner");
                    let (cfd, _addr, _len) = inner.poller.uring_accept(lfd).expect("uring_accept");
                    let mut buf = [0u8; 16];
                    let n = inner
                        .poller
                        .uring_recv(cfd, &mut buf, 0)
                        .expect("uring_recv");
                    assert_eq!(&buf[..n], b"ping");
                    let sent = inner
                        .poller
                        .uring_send(cfd, b"pong", 0)
                        .expect("uring_send");
                    assert_eq!(sent, 4);
                    close_raw_fd(cfd);
                })
                .expect("spawn server");

            let client = rt
                .spawn(move || {
                    let inner = active_runtime_inner().expect("inner");
                    // SAFETY: Creating a non-blocking TCP IPv4 socket with `SOCK_CLOEXEC`.
                    let sfd = unsafe {
                        libc::socket(
                            libc::AF_INET,
                            libc::SOCK_STREAM | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
                            0,
                        )
                    };
                    assert!(sfd >= 0);
                    // SAFETY: Zero-initialized `sockaddr_storage` followed by `sockaddr_in` fields.
                    let mut storage: libc::sockaddr_storage = unsafe { core::mem::zeroed() };
                    let sin = libc::sockaddr_in {
                        sin_family: libc::AF_INET as libc::sa_family_t,
                        sin_port: port.to_be(),
                        sin_addr: libc::in_addr {
                            s_addr: u32::from_ne_bytes([127, 0, 0, 1]),
                        },
                        sin_zero: [0; 8],
                    };
                    // SAFETY: `sockaddr_in` fits inside `sockaddr_storage`.
                    unsafe {
                        core::ptr::write(
                            (&mut storage as *mut libc::sockaddr_storage)
                                .cast::<libc::sockaddr_in>(),
                            sin,
                        );
                    }
                    let addrlen = core::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t;
                    inner
                        .poller
                        .uring_connect(sfd, &storage, addrlen)
                        .expect("uring_connect");
                    let sent = inner
                        .poller
                        .uring_send(sfd, b"ping", 0)
                        .expect("uring_send");
                    assert_eq!(sent, 4);
                    let mut buf = [0u8; 16];
                    let n = inner
                        .poller
                        .uring_recv(sfd, &mut buf, 0)
                        .expect("uring_recv");
                    assert_eq!(&buf[..n], b"pong");
                    close_raw_fd(sfd);
                })
                .expect("spawn client");

            let _ = server.join_blocking();
            let _ = client.join_blocking();
            drop(listener);
        }
    }
}

#[cfg(target_os = "linux")]
pub use linux_impl::IoUringPoller;
