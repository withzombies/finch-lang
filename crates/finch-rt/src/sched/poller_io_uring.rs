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
//!     - Timers via `opcode::Timeout` / `opcode::TimeoutRemove` with heap-pinned `Timespec`s
//!       kept alive until the corresponding `Timeout` CQE arrives.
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

use std::time::Duration;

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
    /// Scheduled user timer `Timeout`.
    Timer = 3,
    /// Cooperative green-thread async completion op (`Read`/`Write`/`Fsync`/`Accept`/etc.).
    AsyncOp = 4,
    /// Best-effort cancellation SQE (`PollRemove`/`TimeoutRemove`/`AsyncCancel`).
    Cancel = 5,
    /// Internal `poll_once` timeout SQE (used only on kernels without `IORING_FEAT_EXT_ARG`).
    PollTimeout = 6,
}

impl UringTag {
    #[inline]
    pub(crate) const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Wake),
            1 => Some(Self::PollRead),
            2 => Some(Self::PollWrite),
            3 => Some(Self::Timer),
            4 => Some(Self::AsyncOp),
            5 => Some(Self::Cancel),
            6 => Some(Self::PollTimeout),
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
/// Matches `build_kevent_timer_arm`'s minimum 1 microsecond timer granularity so zero-duration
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

/// Computes the `epoll_wait` millisecond timeout from optional timer and poll deadlines.
///
/// Returns `-1` for infinite wait, `0` for immediate poll, or `1..=i32::MAX` milliseconds
/// (rounding tiny positive sub-millisecond durations up to `1` ms to avoid busy-spinning).
#[inline]
pub(crate) fn deadline_to_epoll_timeout_ms(
    next_timer_remaining: Option<Duration>,
    wait_timeout: Option<Duration>,
) -> i32 {
    let effective = match (next_timer_remaining, wait_timeout) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    };
    let Some(dur) = effective else {
        return -1;
    };
    if dur.is_zero() {
        return 0;
    }
    let ms = dur.as_millis();
    if ms == 0 {
        1
    } else if ms > i32::MAX as u128 {
        i32::MAX
    } else {
        ms as i32
    }
}

// ---------------------------------------------------------------------------
// Linux `IoUringPoller` + `epoll` fallback implementation
// ---------------------------------------------------------------------------

#[cfg(target_os = "linux")]
mod linux_impl {
    use std::collections::{HashMap, VecDeque};
    use std::io;
    use std::os::fd::RawFd;
    use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use io_uring::squeue;
    use io_uring::types::{Fd, SubmitArgs, Timespec};
    use io_uring::{IoUring, opcode};

    use super::{
        CqeAction, InFlightPhase, PAYLOAD_MASK, UringTag, WaiterAction, clamp_io_len,
        cqe_result_to_errno, deadline_to_epoll_timeout_ms, duration_to_poll_timespec_parts,
        duration_to_timer_timespec_parts, epoll_mask_flags, is_uring_unavailable_errno,
        pack_user_data, transition_inflight_on_cqe, transition_inflight_on_waiter_resume,
        unpack_user_data,
    };
    use crate::sched::park::WakeReason;
    use crate::sched::poller_kqueue::{
        EnqueueCallback, PollDirection, PollError, PollToken, RegisteredWaiter, SlotTable,
        TimerAction, TimerToken,
    };
    use crate::sched::task::Task;
    use crate::sched::worker::{active_runtime_inner, current_task, park_current_task};

    const RING_ENTRIES: u32 = 1024;
    const EPOLL_WAKE_UDATA: u64 = u64::MAX;

    #[inline]
    fn timespec_from_parts(secs: u64, nanos: u32) -> Timespec {
        Timespec::new().sec(secs).nsec(nanos)
    }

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
        // SAFETY: `fd` is a valid non-blocking `eventfd` and `&one` is a readable 8-byte integer.
        // KANI: proof_uring_user_data_tag_roundtrip
        unsafe {
            let _ = libc::write(
                fd,
                (&one as *const u64).cast::<libc::c_void>(),
                core::mem::size_of::<u64>(),
            );
        }
    }

    fn drain_eventfd(fd: RawFd) {
        let mut buf: u64 = 0;
        loop {
            // SAFETY: `fd` is a valid non-blocking `eventfd` and `&mut buf` is a writable 8-byte integer.
            // KANI: proof_uring_user_data_tag_roundtrip
            let n = unsafe {
                libc::read(
                    fd,
                    (&mut buf as *mut u64).cast::<libc::c_void>(),
                    core::mem::size_of::<u64>(),
                )
            };
            if n <= 0 {
                break;
            }
        }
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
    }

    impl AcceptStorage {
        fn new() -> Self {
            // SAFETY: `sockaddr_storage` is a plain C POD struct where all-zeroes is valid.
            // KANI: proof_uring_inflight_buffer_ownership_lifecycle
            let addr: libc::sockaddr_storage = unsafe { core::mem::zeroed() };
            Self {
                addr,
                len: core::mem::size_of::<libc::sockaddr_storage>() as libc::socklen_t,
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
        ReadAt { fd: RawFd, offset: u64 },
        WriteAt { fd: RawFd, offset: u64 },
        Fsync { fd: RawFd },
        Accept { fd: RawFd },
        Connect { fd: RawFd, addrlen: libc::socklen_t },
        Recv { fd: RawFd, flags: i32 },
        Send { fd: RawFd, flags: i32 },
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
        Timeout {
            timer_id: u64,
            ts: Box<Timespec>,
        },
        TimeoutRemove {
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

    struct InFlightOp {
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
        timer_timespecs: HashMap<u64, Box<Timespec>>,
        poll_timeout_ts: Box<Timespec>,
        next_poll_timeout_seq: u64,
    }

    impl RingState {
        fn push_sqe(&mut self, entry: &squeue::Entry) -> io::Result<()> {
            // SAFETY: Caller guarantees every pointer referenced inside `entry` (such as
            // heap-pinned `Timespec` or `OwnedOpBuffer` in `in_flight`) stays valid until
            // its matching CQE is reaped.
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
        wake_pending: AtomicBool,
        pending_sqes: Mutex<VecDeque<PendingSqe>>,
        poll_registry: Mutex<PollRegistry>,
        in_flight: Mutex<HashMap<u64, InFlightOp>>,
        next_op_id: AtomicU64,
    }

    impl IoUringBackend {
        fn new(ring: IoUring) -> io::Result<Self> {
            let wake_fd = create_eventfd()?;
            let mut ring_state = RingState {
                ring,
                wake_armed: false,
                timer_timespecs: HashMap::new(),
                poll_timeout_ts: Box::new(Timespec::new()),
                next_poll_timeout_seq: 1,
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
                wake_pending: AtomicBool::new(false),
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
            if !self.wake_pending.swap(true, Ordering::SeqCst) {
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
                    PendingSqe::Timeout { timer_id, ts } => {
                        let ts_ptr: *const Timespec = ts.as_ref();
                        rs.timer_timespecs.insert(timer_id, ts);
                        let entry = opcode::Timeout::new(ts_ptr)
                            .build()
                            .user_data(pack_user_data(UringTag::Timer, timer_id));
                        rs.push_sqe(&entry)?;
                    }
                    PendingSqe::TimeoutRemove { target_ud } => {
                        let entry = opcode::TimeoutRemove::new(target_ud)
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
                                map.remove(&op_id);
                                None
                            } else if let Some(op) = map.get_mut(&op_id) {
                                build_async_sqe(op_id, kind, &mut op.buf)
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
        buf: &mut OwnedOpBuffer,
    ) -> Option<squeue::Entry> {
        let ud = pack_user_data(UringTag::AsyncOp, op_id);
        match (kind, buf) {
            (AsyncOpKind::ReadAt { fd, offset }, OwnedOpBuffer::Bytes(b)) => {
                let len = clamp_io_len(b.len());
                Some(
                    opcode::Read::new(Fd(fd), b.as_mut_ptr(), len)
                        .offset(offset)
                        .build()
                        .user_data(ud),
                )
            }
            (AsyncOpKind::WriteAt { fd, offset }, OwnedOpBuffer::Bytes(b)) => {
                let len = clamp_io_len(b.len());
                Some(
                    opcode::Write::new(Fd(fd), b.as_ptr(), len)
                        .offset(offset)
                        .build()
                        .user_data(ud),
                )
            }
            (AsyncOpKind::Fsync { fd }, OwnedOpBuffer::None) => {
                Some(opcode::Fsync::new(Fd(fd)).build().user_data(ud))
            }
            (AsyncOpKind::Accept { fd }, OwnedOpBuffer::Accept(st)) => {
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
            (AsyncOpKind::Connect { fd, addrlen }, OwnedOpBuffer::Connect(addr)) => {
                let addr_ptr =
                    (addr.as_ref() as *const libc::sockaddr_storage).cast::<libc::sockaddr>();
                Some(
                    opcode::Connect::new(Fd(fd), addr_ptr, addrlen)
                        .build()
                        .user_data(ud),
                )
            }
            (AsyncOpKind::Recv { fd, flags }, OwnedOpBuffer::Bytes(b)) => {
                let len = clamp_io_len(b.len());
                Some(
                    opcode::Recv::new(Fd(fd), b.as_mut_ptr(), len)
                        .flags(flags)
                        .build()
                        .user_data(ud),
                )
            }
            (AsyncOpKind::Send { fd, flags }, OwnedOpBuffer::Bytes(b)) => {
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
        wake_pending: AtomicBool,
        registered_fds: Mutex<HashMap<RawFd, u32>>,
        deadlines: Mutex<HashMap<u64, Instant>>,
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
                wake_pending: AtomicBool::new(false),
                registered_fds: Mutex::new(HashMap::new()),
                deadlines: Mutex::new(HashMap::new()),
            })
        }

        fn wake(&self) {
            if !self.wake_pending.swap(true, Ordering::SeqCst) {
                signal_eventfd(self.wake_fd);
            }
        }

        fn update_fd(
            &self,
            fd: RawFd,
            token: PollToken,
            has_read: bool,
            has_write: bool,
        ) -> io::Result<()> {
            let mask = epoll_mask_flags(
                has_read,
                has_write,
                libc::EPOLLIN as u32,
                libc::EPOLLOUT as u32,
            );
            let mut reg = self
                .registered_fds
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let prev = reg.get(&fd).copied();
            if mask == 0 {
                if prev.is_some() {
                    reg.remove(&fd);
                    // SAFETY: `epfd` is valid; removing `fd` with null event pointer is permitted on Linux >= 2.6.9.
                    // KANI: proof_uring_epoll_mask_and_deadline_bounds
                    unsafe {
                        let _ = libc::epoll_ctl(
                            self.epfd,
                            libc::EPOLL_CTL_DEL,
                            fd,
                            std::ptr::null_mut(),
                        );
                    }
                }
                return Ok(());
            }
            if prev == Some(mask) {
                return Ok(());
            }
            let op = if prev.is_some() {
                libc::EPOLL_CTL_MOD
            } else {
                libc::EPOLL_CTL_ADD
            };
            let mut ev = libc::epoll_event {
                events: mask,
                u64: token.to_u64(),
            };
            // SAFETY: `epfd` is valid and `&mut ev` is initialized.
            // KANI: proof_uring_epoll_mask_and_deadline_bounds
            let rc = unsafe { libc::epoll_ctl(self.epfd, op, fd, &mut ev) };
            if rc < 0 {
                let err = io::Error::last_os_error();
                if op == libc::EPOLL_CTL_MOD && err.raw_os_error() == Some(libc::ENOENT) {
                    // SAFETY: Retry as `EPOLL_CTL_ADD` when descriptor was closed/reopened.
                    // KANI: proof_uring_epoll_mask_and_deadline_bounds
                    let rc2 =
                        unsafe { libc::epoll_ctl(self.epfd, libc::EPOLL_CTL_ADD, fd, &mut ev) };
                    if rc2 < 0 {
                        return Err(io::Error::last_os_error());
                    }
                } else {
                    return Err(err);
                }
            }
            reg.insert(fd, mask);
            Ok(())
        }

        fn remove_fd(&self, fd: RawFd) {
            let mut reg = self
                .registered_fds
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if reg.remove(&fd).is_some() {
                // SAFETY: Best-effort removal from `epfd` before closing `fd`.
                // KANI: proof_uring_epoll_mask_and_deadline_bounds
                unsafe {
                    let _ =
                        libc::epoll_ctl(self.epfd, libc::EPOLL_CTL_DEL, fd, std::ptr::null_mut());
                }
            }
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
        timers: Mutex<HashMap<u64, TimerAction>>,
        next_timer_id: AtomicU64,
        closed: AtomicBool,
        ignored_stale_events: AtomicUsize,
        delivered_events: AtomicUsize,
    }

    impl IoUringPoller {
        /// Creates a new `IoUringPoller`, falling back to `epoll` only on `ENOSYS`/`EPERM`.
        pub fn new() -> io::Result<Self> {
            let backend = match IoUring::new(RING_ENTRIES) {
                Ok(ring) => Backend::IoUring(Box::new(IoUringBackend::new(ring)?)),
                Err(err) if err.raw_os_error().is_some_and(is_uring_unavailable_errno) => {
                    Backend::Epoll(EpollBackend::new()?)
                }
                Err(err) => return Err(err),
            };
            Ok(Self {
                backend,
                slots: Mutex::new(SlotTable::new()),
                timers: Mutex::new(HashMap::new()),
                next_timer_id: AtomicU64::new(1),
                closed: AtomicBool::new(false),
                ignored_stale_events: AtomicUsize::new(0),
                delivered_events: AtomicUsize::new(0),
            })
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
            let (fd, has_read, has_write) = {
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
                (
                    slot.fd,
                    slot.read_waiter.is_some(),
                    slot.write_waiter.is_some(),
                )
            };

            match &self.backend {
                Backend::IoUring(uring) => {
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
                Backend::Epoll(epoll) => {
                    if let Err(err) = epoll.update_fd(fd, token, has_read, has_write) {
                        self.clear_matching_slot_waiter(token, direction, wait_gen);
                        return Err(PollError::Os(err));
                    }
                    Ok(())
                }
            }
        }

        fn clear_matching_slot_waiter(
            &self,
            token: PollToken,
            direction: PollDirection,
            expected_wait_gen: u64,
        ) -> Option<(RawFd, bool, bool)> {
            let mut table = self.slots.lock().unwrap_or_else(|e| e.into_inner());
            let slot = table.slot_mut(token)?;
            let mut removed = false;
            match direction {
                PollDirection::Read => {
                    if slot
                        .read_waiter
                        .as_ref()
                        .is_some_and(|w| w.wait_gen == expected_wait_gen)
                    {
                        slot.read_waiter = None;
                        removed = true;
                    }
                }
                PollDirection::Write => {
                    if slot
                        .write_waiter
                        .as_ref()
                        .is_some_and(|w| w.wait_gen == expected_wait_gen)
                    {
                        slot.write_waiter = None;
                        removed = true;
                    }
                }
            }
            if removed {
                Some((
                    slot.fd,
                    slot.read_waiter.is_some(),
                    slot.write_waiter.is_some(),
                ))
            } else {
                None
            }
        }

        /// Disarms an active waiter if it still matches `expected_wait_gen`.
        pub fn disarm_waiter(
            &self,
            token: PollToken,
            direction: PollDirection,
            expected_wait_gen: u64,
        ) {
            let cleared = self.clear_matching_slot_waiter(token, direction, expected_wait_gen);
            match &self.backend {
                Backend::IoUring(uring) => {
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
                Backend::Epoll(epoll) => {
                    if let Some((fd, has_read, has_write)) = cleared {
                        let _ = epoll.update_fd(fd, token, has_read, has_write);
                    }
                }
            }
        }

        /// Closes a descriptor token, cancelling pending readiness waits and waking any
        /// parked read/write waiters with `WakeReason::Closed`.
        pub fn close_token(&self, token: PollToken) {
            let closed_info = self
                .slots
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .close(token);

            if let Some((fd, read_w, write_w)) = closed_info {
                match &self.backend {
                    Backend::IoUring(uring) => {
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
                    Backend::Epoll(epoll) => {
                        epoll.remove_fd(fd);
                    }
                }
                if let Some(w) = read_w {
                    w.deliver(WakeReason::Closed);
                }
                if let Some(w) = write_w {
                    w.deliver(WakeReason::Closed);
                }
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
            let raw_id = self.next_timer_id.fetch_add(1, Ordering::Relaxed) & PAYLOAD_MASK;
            let id = if raw_id == 0 {
                self.next_timer_id.fetch_add(1, Ordering::Relaxed) & PAYLOAD_MASK
            } else {
                raw_id
            };
            self.timers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(id, action);

            match &self.backend {
                Backend::IoUring(uring) => {
                    let (secs, nanos) = duration_to_timer_timespec_parts(duration);
                    let ts = Box::new(timespec_from_parts(secs, nanos));
                    uring.enqueue_sqe(PendingSqe::Timeout { timer_id: id, ts });
                }
                Backend::Epoll(epoll) => {
                    let deadline = Instant::now() + duration;
                    epoll
                        .deadlines
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .insert(id, deadline);
                    epoll.wake();
                }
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
                match &self.backend {
                    Backend::IoUring(uring) => {
                        uring.enqueue_sqe(PendingSqe::TimeoutRemove {
                            target_ud: pack_user_data(UringTag::Timer, token.id),
                        });
                    }
                    Backend::Epoll(epoll) => {
                        epoll
                            .deadlines
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&token.id);
                    }
                }
            }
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
            match &self.backend {
                Backend::IoUring(uring) => self.poll_once_uring(uring, timeout),
                Backend::Epoll(epoll) => self.poll_once_epoll(epoll, timeout),
            }
        }

        fn poll_once_uring(
            &self,
            uring: &IoUringBackend,
            timeout: Option<Duration>,
        ) -> io::Result<usize> {
            let mut cqes: Vec<(u64, i32)> = Vec::with_capacity(64);
            let mut wake_triggered = false;

            {
                let mut rs = uring.ring_state.lock().unwrap_or_else(|e| e.into_inner());
                uring.drain_pending_sqes(&mut rs)?;

                let has_ready_cqes = !rs.ring.completion().is_empty();
                let is_zero_timeout = timeout.is_some_and(|d| d.is_zero());

                if has_ready_cqes || is_zero_timeout {
                    if let Err(err) = rs.ring.submit()
                        && err.kind() != io::ErrorKind::Interrupted
                    {
                        return Err(err);
                    }
                } else {
                    uring.wake_pending.store(false, Ordering::SeqCst);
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
                        let (secs, nanos) = duration_to_poll_timespec_parts(dur);
                        let ts = timespec_from_parts(secs, nanos);
                        let wait_res = if rs.ring.params().is_feature_ext_arg() {
                            let args = SubmitArgs::new().timespec(&ts);
                            rs.ring.submitter().submit_with_args(1, &args)
                        } else {
                            *rs.poll_timeout_ts = ts;
                            let seq = rs.next_poll_timeout_seq & PAYLOAD_MASK;
                            rs.next_poll_timeout_seq = rs.next_poll_timeout_seq.wrapping_add(1);
                            let ts_ptr: *const Timespec = rs.poll_timeout_ts.as_ref();
                            let entry = opcode::Timeout::new(ts_ptr)
                                .count(1)
                                .build()
                                .user_data(pack_user_data(UringTag::PollTimeout, seq));
                            rs.push_sqe(&entry)?;
                            rs.ring.submit_and_wait(1)
                        };
                        if let Err(err) = wait_res {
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

                for &(ud, _) in &cqes {
                    match unpack_user_data(ud) {
                        Some((UringTag::Wake, _)) => {
                            rs.wake_armed = false;
                            wake_triggered = true;
                        }
                        Some((UringTag::Timer, timer_id)) => {
                            rs.timer_timespecs.remove(&timer_id);
                        }
                        _ => {}
                    }
                }

                if wake_triggered {
                    drain_eventfd(uring.wake_fd);
                    uring.wake_pending.store(false, Ordering::SeqCst);
                    uring.drain_pending_sqes(&mut rs)?;
                    let _ = rs.ring.submit();
                    let start_extra = cqes.len();
                    for cqe in rs.ring.completion() {
                        cqes.push((cqe.user_data(), cqe.result()));
                    }
                    for &(ud, _) in &cqes[start_extra..] {
                        if let Some((UringTag::Timer, timer_id)) = unpack_user_data(ud) {
                            rs.timer_timespecs.remove(&timer_id);
                        } else if matches!(unpack_user_data(ud), Some((UringTag::Wake, _))) {
                            rs.wake_armed = false;
                            drain_eventfd(uring.wake_fd);
                        }
                    }
                }
            }

            let mut dispatched = 0usize;
            for (ud, res) in cqes {
                let Some((tag, payload)) = unpack_user_data(ud) else {
                    self.ignored_stale_events.fetch_add(1, Ordering::Relaxed);
                    continue;
                };
                match tag {
                    UringTag::Wake | UringTag::Cancel | UringTag::PollTimeout => {}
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
                    UringTag::Timer => {
                        let action = self
                            .timers
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .remove(&payload);
                        if let Some(action) = action {
                            self.delivered_events.fetch_add(1, Ordering::Relaxed);
                            dispatched += 1;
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
                    UringTag::AsyncOp => {
                        let waiter_to_wake = {
                            let mut map = uring.in_flight.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(op) = map.get_mut(&payload) {
                                let (next, action) = transition_inflight_on_cqe(op.phase, res);
                                op.phase = next;
                                match action {
                                    CqeAction::WakeWaiter => op.waiter.take(),
                                    CqeAction::DropBufferNow => {
                                        // Waiter abandoned early; kernel is now done with the buffer.
                                        map.remove(&payload);
                                        None
                                    }
                                    CqeAction::IgnoreDuplicate => None,
                                }
                            } else {
                                None
                            }
                        };
                        if let Some(w) = waiter_to_wake {
                            self.delivered_events.fetch_add(1, Ordering::Relaxed);
                            dispatched += 1;
                            w.deliver(WakeReason::Ready);
                        }
                    }
                }
            }
            Ok(dispatched)
        }

        fn poll_once_epoll(
            &self,
            epoll: &EpollBackend,
            timeout: Option<Duration>,
        ) -> io::Result<usize> {
            let now = Instant::now();
            let next_remaining = {
                let dls = epoll.deadlines.lock().unwrap_or_else(|e| e.into_inner());
                dls.values()
                    .copied()
                    .min()
                    .map(|dl| dl.saturating_duration_since(now))
            };
            let timeout_ms = deadline_to_epoll_timeout_ms(next_remaining, timeout);

            let mut events = [libc::epoll_event { events: 0, u64: 0 }; 64];
            // SAFETY: `epfd` is valid and `events` is a writable 64-element buffer.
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
                    drain_eventfd(epoll.wake_fd);
                    epoll.wake_pending.store(false, Ordering::SeqCst);
                    continue;
                }
                let token = PollToken::from_u64(ev.u64);
                let ready_in =
                    (ev.events & ((libc::EPOLLIN | libc::EPOLLERR | libc::EPOLLHUP) as u32)) != 0;
                let ready_out =
                    (ev.events & ((libc::EPOLLOUT | libc::EPOLLERR | libc::EPOLLHUP) as u32)) != 0;
                let (read_w, write_w, update) = {
                    let mut table = self.slots.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(slot) = table.slot_mut(token) {
                        let rw = if ready_in {
                            slot.read_waiter.take()
                        } else {
                            None
                        };
                        let ww = if ready_out {
                            slot.write_waiter.take()
                        } else {
                            None
                        };
                        let upd = Some((
                            slot.fd,
                            slot.read_waiter.is_some(),
                            slot.write_waiter.is_some(),
                        ));
                        (rw, ww, upd)
                    } else {
                        (None, None, None)
                    }
                };
                if let Some((fd, hr, hw)) = update {
                    let _ = epoll.update_fd(fd, token, hr, hw);
                }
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

            // Fire expired timers.
            let after = Instant::now();
            let expired_ids: Vec<u64> = {
                let mut dls = epoll.deadlines.lock().unwrap_or_else(|e| e.into_inner());
                let mut ids = Vec::new();
                dls.retain(|&id, &mut dl| {
                    if dl <= after {
                        ids.push(id);
                        false
                    } else {
                        true
                    }
                });
                ids
            };
            for id in expired_ids {
                let action = self
                    .timers
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&id);
                if let Some(action) = action {
                    self.delivered_events.fetch_add(1, Ordering::Relaxed);
                    dispatched += 1;
                    match action {
                        TimerAction::Wake(w) => {
                            let _ = w.deliver(WakeReason::TimedOut);
                        }
                        TimerAction::Callback(cb) => cb(),
                    }
                }
            }
            Ok(dispatched)
        }

        // -------------------------------------------------------------------
        // True completion-based green-thread operations (no `BlockingPool`)
        // -------------------------------------------------------------------

        fn submit_and_wait_op(
            &self,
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
                    map.remove(&op_id);
                }
                let _ = task.park.abort_wait_before_switch(wait_gen);
                return Err(io::Error::from_raw_os_error(libc::ECANCELED));
            }

            uring.enqueue_sqe(PendingSqe::AsyncOp { op_id, kind });
            let _outcome = park_current_task(wait_gen);

            let (action, taken_buf) = {
                let mut map = uring.in_flight.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(op) = map.get_mut(&op_id) {
                    let (next, action) = transition_inflight_on_waiter_resume(op.phase);
                    op.phase = next;
                    op.waiter = None;
                    match action {
                        WaiterAction::TakeResultAndBuffer(res) => {
                            let removed = map.remove(&op_id);
                            (
                                WaiterAction::TakeResultAndBuffer(res),
                                removed.map(|e| e.buf),
                            )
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
                    Ok((ok_val, taken_buf.unwrap_or(OwnedOpBuffer::None)))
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
            if buf.is_empty() {
                return Ok(0);
            }
            let len = clamp_io_len(buf.len()) as usize;
            let bounce = vec![0u8; len].into_boxed_slice();
            let (n, owned) = self.submit_and_wait_op(
                AsyncOpKind::ReadAt { fd, offset },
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
            if buf.is_empty() {
                return Ok(0);
            }
            let len = clamp_io_len(buf.len()) as usize;
            let bounce = buf[..len].to_vec().into_boxed_slice();
            let (n, _owned) = self.submit_and_wait_op(
                AsyncOpKind::WriteAt { fd, offset },
                OwnedOpBuffer::Bytes(bounce),
            )?;
            Ok(n)
        }

        /// Cooperatively flushes `fd` using an `io_uring` `Fsync` SQE.
        pub fn uring_fsync(&self, fd: RawFd) -> io::Result<()> {
            let _ = self.submit_and_wait_op(AsyncOpKind::Fsync { fd }, OwnedOpBuffer::None)?;
            Ok(())
        }

        /// Cooperatively accepts one connection from listening socket `fd` using `io_uring`
        /// `Accept` (`SOCK_NONBLOCK | SOCK_CLOEXEC`).
        pub fn uring_accept(
            &self,
            fd: RawFd,
        ) -> io::Result<(RawFd, libc::sockaddr_storage, libc::socklen_t)> {
            let storage = Box::new(AcceptStorage::new());
            let (new_fd, owned) = self
                .submit_and_wait_op(AsyncOpKind::Accept { fd }, OwnedOpBuffer::Accept(storage))?;
            if let OwnedOpBuffer::Accept(st) = owned {
                Ok((new_fd as RawFd, st.addr, st.len))
            } else {
                close_raw_fd(new_fd as RawFd);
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
            let owned_addr = Box::new(*addr);
            let _ = self.submit_and_wait_op(
                AsyncOpKind::Connect { fd, addrlen },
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
                AsyncOpKind::Recv { fd, flags },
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
                AsyncOpKind::Send {
                    fd,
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
